//! A deployment with no identity service and no program: the door lets
//! nobody apply, and `ordo apply` names the settings that turn the identity
//! service on (owner, 2026-12-27: the old paths are cleaned up). `--direct`
//! stays as break-glass. And the commands that read a deployment, over the
//! deployment as it boots, signed in through the identity service.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

mod support;

/// The identity service that signs the deployment owner in.
#[allow(dead_code)]
#[path = "../../ordo-host/tests/authz_support/identity.rs"]
mod identity;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use ordo_conformance::Pg;
use ordo_host::presence::PresencePolicy;
use ordo_host::runtime::{self, CustodyChoice, RuntimeConfig};
use ordo_identity::principal::{PrincipalId, Timestamp};
use ordo_identity::session::SessionClaim;
use ordo_identity::{TokenKey, TokenSpec};
use serde_json::Value;
use support::deployment::{self, Outcome};

const HOME: &str = "system";
const OWNER: &str = "usr_first_owner";
const STRANGER: &str = "usr_stranger";
const SECRET: [u8; 32] = [7; 32];
const PASSPHRASE: &str = "the first-apply suite's passphrase";

const PROGRAM: &str = r#"
entity note {
  title: text
}

op listNotes unbounded =
  note[title]
"#;

fn config(dir: &std::path::Path, db: &str) -> RuntimeConfig {
    let key = dir.join("master.key");
    let pass = dir.join("pass");
    std::fs::write(&pass, PASSPHRASE).expect("passphrase");
    // A second boot opens the custody the first one made.
    if !key.exists() {
        ordo_crypto::master::seal_master(&key, "first-apply-suite", PASSPHRASE.as_bytes())
            .expect("sealed");
    }
    RuntimeConfig {
        blob_routing: runtime::BlobRouting::Single,
        pg: ordo_exec::PoolConfig {
            db: db.into(),
            size: 6,
            ..ordo_exec::PoolConfig::from_env()
        },
        addr: "127.0.0.1:0".parse().expect("addr"),
        shutdown_grace: Duration::from_secs(5),
        space: ordo_crypto::SpaceId(HOME.into()),
        tightened: Vec::new(),
        custody: CustodyChoice::SealedMaster {
            path: key,
            passphrase: pass,
        },
        token_secret: SECRET,
        page_key: ordo_api::PageKey::from_secret(b"ordo-first-apply-test"),
        checkpoint: None,
        security_checkpoint: false,
        apex_domain: None,
        cors: None,
        blob: None,
        exit_bundles: None,
        import_bundles: None,
        replica: "first-apply-test".into(),
        usage_flush: Duration::from_secs(60),
        usage_rollup: Duration::from_secs(3600),
        sync: Default::default(),
        auth: None,
        credentials: None,
        // `high`: the level at which an apply asks for reauth.
        presence: PresencePolicy::everything_required().with_reads(false),
        pausing: Default::default(),
        version_moves: Default::default(),
        delegable: Default::default(),
        access_template: Default::default(),
        deployment_owners: Vec::new(),
        provisioning: Default::default(),
        recovery: Default::default(),
        second_factor: Default::default(),
        mail: None,
    }
}

/// A sign-in of `who` with a reauth `ago` seconds old.
fn session(who: &str, ago: Option<u64>) -> String {
    let now = runtime::now_secs();
    ordo_identity::mint(
        &TokenKey::from_secret(&SECRET),
        &TokenSpec {
            principal: PrincipalId(who.into()),
            expires: Timestamp(now + 900),
            client: None,
            user_presence_at: ago.map(|s| Timestamp(now - s)),
            capability: None,
            delegation: None,
            session: Some(SessionClaim {
                via: Some("first-apply".into()),
                ..SessionClaim::starting_at(Timestamp(now))
            }),
        },
    )
}

/// An empty database, a program file and a sealed master key.
struct Fresh {
    db: String,
    dir: PathBuf,
    program: String,
    server: tokio::runtime::Runtime,
}

/// One boot over a [`Fresh`] database.
struct Booted {
    addr: std::net::SocketAddr,
}

fn postgres() -> Pg {
    Pg {
        db: "postgres".into(),
        ..Pg::default()
    }
}

impl Fresh {
    fn new(name: &str) -> Fresh {
        support::isolate();
        let db = format!("ordo_first_apply_{name}");
        let admin = postgres();
        let _ = admin.exec(&format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)"));
        admin
            .exec(&format!("CREATE DATABASE {db}"))
            .expect("an empty database");
        let dir = std::env::temp_dir().join(format!("{db}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let program = dir.join("p.ordo");
        std::fs::write(&program, PROGRAM).expect("program");
        Fresh {
            db,
            program: program.display().to_string(),
            dir,
            server: support::door::runtime(),
        }
    }

    fn boot(&self, identity: Option<&identity::Issuer>) -> Booted {
        let booted = self.server.block_on(async {
            let rt = runtime::assemble(config(&self.dir, &self.db))
                .await
                .expect("assembles");
            if let Some(issuer) = identity {
                let keys = issuer.keys();
                keys.boot().await.expect("the identity service's keys");
                rt.access.wire_identity_keys(keys);
            }
            let app = runtime::door(&rt);
            // The served process beside it: its listener swaps the program in.
            tokio::spawn(runtime::serve(rt));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("addr");
            tokio::spawn(async move { axum::serve(listener, app).await });
            Booted { addr }
        });
        // An apply is heard only once the deploy channel is open.
        let listening = format!(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE datname = '{}' AND query = 'LISTEN \"ordo_pins\"'",
            self.db
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        while postgres().query(&listening).expect("activity")[0][0].as_deref() == Some("0") {
            assert!(Instant::now() < deadline, "no deploy channel");
            std::thread::sleep(Duration::from_millis(50));
        }
        booted
    }

    /// `ordo apply` through the door of `at`, signed in with `token`.
    fn apply(&self, at: &Booted, token: &str, more: &[&str]) -> Outcome {
        let mut args = vec![
            self.program.clone(),
            "--host".into(),
            format!("http://{}", at.addr),
            "--token".into(),
            token.into(),
            "--space".into(),
            HOME.into(),
        ];
        args.extend(more.iter().map(|a| a.to_string()));
        deployment::run("apply", &args)
    }

    /// `ordo apply --direct`, from where the database settings are.
    fn apply_direct(&self, more: &[&str]) -> Outcome {
        let mut args: Vec<String> = [
            self.program.as_str(),
            "--as",
            "ada",
            "--direct",
            "--db",
            self.db.as_str(),
        ]
        .map(String::from)
        .to_vec();
        args.extend(more.iter().map(|a| a.to_string()));
        deployment::run("apply", &args)
    }

    /// Ask until the door answers `ask` with success: the running node serves
    /// the first program some moments after it is applied.
    fn until_ok(&self, ask: impl Fn() -> Outcome) -> Outcome {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let done = ask();
            if done.code == 0 {
                return done;
            }
            assert!(Instant::now() < deadline, "{}", done.report);
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

fn refused_with(done: &Outcome, code: &str) {
    assert_eq!(done.code, 1, "{}", done.report);
    assert!(done.report.contains(code), "{}", done.report);
}

/// Nobody applies the first program through the door, and the refusal names
/// the settings to set. Break-glass still works, and an app owner of the
/// deployment's own space, just signed in, still applies nothing.
#[test]
fn without_the_identity_service_the_first_apply_is_refused_naming_its_settings() {
    let fresh = Fresh::new("refused");
    let at = fresh.boot(None);
    let owner = session(OWNER, Some(0));
    for who in [&owner, &session(STRANGER, Some(0))] {
        let refused = fresh.apply(&at, who, &["--no-wait"]);
        refused_with(&refused, "[access_denied]");
        for setting in [
            "ORDO_IDENTITY_DATABASE_URL",
            "ORDO_IDENTITY_DATABASE_URL_FILE",
            "ORDO_IDENTITY_SHARE_CONSOLE_DB_SERVER=true",
            "ORDO_IDENTITY_URL",
        ] {
            assert!(
                refused.report.contains(setting),
                "{setting}: {}",
                refused.report
            );
        }
        assert!(!refused.report.contains("--direct"), "{}", refused.report);
    }

    let first = fresh.apply_direct(&["--wait-secs", "60"]);
    assert_eq!(first.code, 0, "{}", first.report);
    let pg = Pg {
        db: fresh.db.clone(),
        ..Pg::default()
    };
    pg.exec(&format!(
        "INSERT INTO members (\"$space\", id, rev, principal, \"displayName\", kind, \
         \"memberCount\", role, status, joined) VALUES \
         ('{HOME}', 'mem_app_owner', 1, '{OWNER}', 'Ada', 'principal', 1, 'owner', 'active', \
         CURRENT_DATE)"
    ))
    .expect("an app owner of the home space");
    // A boot reads the row, so the refusal is the door's rule and not a
    // membership it has not seen.
    let at = fresh.boot(None);
    refused_with(&fresh.apply(&at, &owner, &["--no-wait"]), "[access_denied]");
}

/// A program whose version declares one listener.
const LISTENING: &str = r#"
domain board @ 0.1.0

entity cards {
  title: text
  seen: text = ""
}

op cardList =
  cards[title, seen]
  sort title
  take 50

routine follow {
  trigger when board.cards.created
  run:
    set cards(seen == "") { seen: "v1" }
}
"#;

/// The commands that once opened the database, over the deployment as it
/// boots: the ops are wired, and each reads what the running node holds.
#[test]
fn the_commands_that_read_a_deployment_read_it_through_its_door() {
    let fresh = Fresh::new("reads");
    std::fs::write(&fresh.program, LISTENING).expect("program");
    let issuer = identity::Issuer::start();
    let at = fresh.boot(Some(&issuer));
    let owner = issuer.person_fresh();
    let applied = fresh.apply_direct(&["--wait-secs", "60"]);
    assert_eq!(applied.code, 0, "{}", applied.report);

    let run = |command: &str, about: &str, more: &[&str]| {
        let mut args: Vec<String> = more.iter().map(|a| a.to_string()).collect();
        args.extend([about, HOME, "--host", &format!("http://{}", at.addr)].map(String::from));
        args.extend(["--token".into(), owner.clone()]);
        if matches!(command, "prune" | "triggers") {
            args.extend(["--home".into(), HOME.into()]);
        }
        deployment::run(command, &args)
    };

    let deploys = fresh.until_ok(|| run("deploys", "--space", &[]));
    assert!(
        deploys.report.starts_with("active     #1 · ") && deploys.report.contains("  <- active"),
        "{}",
        deploys.report
    );

    let floor = run("prune", "--space", &["--dry-run"]);
    assert_eq!(floor.code, 0, "{}", floor.report);
    assert!(
        floor.report.contains("policy  undoHorizon 90d"),
        "{}",
        floor.report
    );

    // One cursor the version declares, and one it does not.
    let pg = Pg {
        db: fresh.db.clone(),
        ..Pg::default()
    };
    pg.exec(&format!(
        "INSERT INTO \"$logconsumers\" \
         (\"space\", \"consumer\", \"kind\", \"position\", \"advanced_at\") VALUES \
         ('{HOME}', 'follow:board.cards.created', 'listener', 0, 1), \
         ('{HOME}', 'gone:board.cards.created', 'listener', 0, 1) \
         ON CONFLICT DO NOTHING"
    ))
    .expect("cursors");
    let ls = run("triggers", "--space", &["ls"]);
    assert_eq!(ls.code, 0, "{}", ls.report);
    let stands = |name: &str, word: &str| {
        assert!(
            ls.report
                .lines()
                .any(|l| l.starts_with(name) && l.ends_with(word)),
            "{name} is {word}: {}",
            ls.report
        );
    };
    stands("follow:", "live");
    stands("gone:", "orphaned");

    let show = run("triggers", "--space", &["show", "--run", "clock-1:none@v1"]);
    assert_eq!(show.code, 1, "{}", show.report);
    assert!(show.report.contains("NOT FOUND"), "{}", show.report);
    // Two replicas' closed periods, as `$usage` and `$usage_replica` hold
    // them: every column, and the totals summed over the replicas.
    const TENANT: &str = "spc_cli_usage";
    let (start, end) = ordo_exec::usage::period_of(1_700_000_000, 3_600);
    fresh.server.block_on(async {
        let pool = ordo_exec::Pool::connect(ordo_exec::PoolConfig {
            db: fresh.db.clone(),
            size: 1,
            ..ordo_exec::PoolConfig::from_env()
        })
        .await
        .expect("pool");
        let space = || ordo_commandlog::SpaceId(TENANT.into());
        let method = ordo_exec::usage::METHOD_VERSION.to_string();
        ordo_exec::usage::upsert_space(
            &pool,
            &ordo_exec::usage::SpaceRow {
                space: space(),
                period_start: start,
                period_end: end,
                chain_from: 1,
                chain_to: 9,
                writes: 4,
                rows_written: 10,
                bytes_sealed: 111,
                bytes_chain: 222,
                bytes_blob: 333,
                bytes_rows_estimated: 444,
                method_version: method.clone(),
            },
        )
        .await
        .expect("space row");
        for (replica, sql, rows) in [("r1", 2u64, 3u64), ("r2", 5, 7)] {
            ordo_exec::usage::add_replica(
                &pool,
                &ordo_exec::usage::ReplicaRow {
                    space: space(),
                    period_start: start,
                    period_end: end,
                    replica: replica.into(),
                    requests: [("sql".to_string(), sql)].into_iter().collect(),
                    rows_returned: rows,
                    worker_runs: 1,
                    state: ordo_exec::usage::ReplicaState::Closed,
                    method_version: method.clone(),
                },
            )
            .await
            .expect("replica row");
        }
    });
    let usage = |token: &str| {
        let args = [
            "--space",
            TENANT,
            "--from",
            "1699990000",
            "--to",
            "1700003600",
            "--host",
            &format!("http://{}", at.addr),
            "--token",
            token,
        ]
        .map(String::from);
        deployment::run("usage", &args)
    };
    let first = usage(&owner);
    assert_eq!(first.code, 0, "{}", first.report);
    assert_eq!(
        first.report,
        usage(&owner).report,
        "a closed period reads the same twice"
    );
    assert_eq!(first.report.lines().count(), 1, "{}", first.report);
    let v: Value = serde_json::from_str(&first.report).expect("one JSON record");
    for (key, want) in [
        ("period_start", start),
        ("chain_from", 1),
        ("chain_to", 9),
        ("writes", 4),
        ("rows_written", 10),
        ("bytes_sealed", 111),
        ("bytes_chain", 222),
        ("bytes_blob", 333),
        ("bytes_rows_estimated", 444),
    ] {
        assert_eq!(v[key], want, "{key}: {v}");
    }
    assert_eq!(v["space"], TENANT);
    assert_eq!(v["totals"]["requests"]["sql"], 7);
    assert_eq!(v["totals"]["rows_returned"], 10);
    assert_eq!(v["totals"]["worker_runs"], 2);
    assert_eq!(v["replicas"][0]["replica"], "r1");
    assert_eq!(v["replicas"][1]["replica"], "r2");
    refused_with(&usage(&session(STRANGER, Some(0))), "[access_denied]");
}
