//! The first program of a deployment with no identity service, end to end:
//! a booted deployment, a person at its door, and the CLI.
//!
//! Reported fix console-key-apply-403-on-fresh-deployment: the door refused
//! every first apply, because an owner is a row in `members`, a table the
//! first program makes. Now an owner `ORDO_DEPLOYMENT_OWNERS` names applies it
//! through the door (`ordo_host::first_program`), and the refusal names both
//! ways in.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ordo_api::{AccessChecker, AccessDecision};
use ordo_conformance::Pg;
use ordo_door_client::{DoorClient, DoorUrl};
use ordo_host::first_program::OPENED;
use ordo_host::presence::PresencePolicy;
use ordo_host::runtime::{self, CustodyChoice, RuntimeConfig, SwappableAccess};
use ordo_identity::principal::{PrincipalId, Timestamp};
use ordo_identity::session::SessionClaim;
use ordo_identity::software_authenticator::TestAuthenticator;
use ordo_identity::webauthn::b64url_encode;
use ordo_identity::{CompleteRequest, TokenKey, TokenSpec};
use serde_json::{json, Value};
use support::deployment::{self, Outcome};

const HOME: &str = "system";
const OWNER: &str = "usr_first_owner";
const STRANGER: &str = "usr_stranger";
const SECRET: [u8; 32] = [7; 32];
const PASSPHRASE: &str = "the first-apply suite's passphrase";

/// What the deployment's own space answers any signed-in person, about
/// themselves alone (`AccessEngine::open_to_any_person`).
const ANYONE_SIGNED_IN: [&str; 1] = ["std.person.tenants"];

const PROGRAM: &str = r#"
entity note {
  title: text
}

op listNotes unbounded =
  note[title]
"#;

fn config(dir: &std::path::Path, db: &str, owners: &[&str]) -> RuntimeConfig {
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
        auth: RuntimeConfig::auth_from_env().expect("sign-in"),
        credentials: None,
        // `high`: the level at which an apply asks for reauth.
        presence: PresencePolicy::everything_required().with_reads(false),
        pausing: Default::default(),
        version_moves: Default::default(),
        delegable: Default::default(),
        access_template: Default::default(),
        deployment_owners: owners.iter().map(|o| o.to_string()).collect(),
        provisioning: Default::default(),
        recovery: Default::default(),
        second_factor: Default::default(),
        mail: None,
    }
}

/// A sign-in of `who` through a console key, with a reauth `ago` seconds old.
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
                via: Some("console:ck-first-apply".into()),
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
    access: Arc<SwappableAccess>,
    platform: Vec<String>,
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

    fn boot(&self, owners: &[&str]) -> Booted {
        let booted = self.server.block_on(async {
            let rt = runtime::assemble(config(&self.dir, &self.db, owners))
                .await
                .expect("assembles");
            let app = runtime::door(&rt);
            let access = rt.access.clone();
            let platform = rt.deployment.platform_names();
            // The served process beside it: its listener swaps the program in.
            tokio::spawn(runtime::serve(rt));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("addr");
            tokio::spawn(async move { axum::serve(listener, app).await });
            Booted {
                addr,
                access,
                platform,
            }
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

    fn members_exist(&self) -> bool {
        let pg = Pg {
            db: self.db.clone(),
            ..Pg::default()
        };
        pg.query("SELECT to_regclass('members') IS NOT NULL")
            .expect("reads")[0][0]
            .as_deref()
            == Some("t")
    }
}

impl Booted {
    /// Every platform op the door lets this session call.
    fn open_to(&self, token: &str) -> Vec<String> {
        self.platform
            .iter()
            .filter(|op| {
                matches!(
                    self.access.check(token, HOME, op),
                    AccessDecision::Allow { .. }
                )
            })
            .cloned()
            .collect()
    }
}

fn refused_with(done: &Outcome, code: &str) {
    assert_eq!(done.code, 1, "{}", done.report);
    assert!(done.report.contains(code), "{}", done.report);
}

/// Sign-in is read from the environment, which this workspace cannot set in
/// its own process: the test runs itself again with passkeys on.
#[test]
fn a_named_owner_signs_in_with_a_passkey_and_applies_the_first_program_through_the_door() {
    const CHILD: &str = "ORDO_FIRST_APPLY_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return with_a_passkey();
    }
    let ran = std::process::Command::new(std::env::current_exe().expect("this test"))
        .args([
            "--exact",
            "a_named_owner_signs_in_with_a_passkey_and_applies_the_first_program_through_the_door",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("ORDO_AUTH_METHODS", "passkey")
        .env("ORDO_APEX_DOMAIN", "example.com")
        .env("ORDO_AUTH_ORIGINS", "https://app.example.com")
        .env("ORDO_AUTH_PROVISIONING", "auto-onboard")
        .status()
        .expect("runs");
    assert!(ran.success(), "{ran}");
}

fn with_a_passkey() {
    let fresh = Fresh::new("passkey");
    let device = TestAuthenticator {
        rp_id: "example.com".into(),
        origin: "https://app.example.com".into(),
        ..TestAuthenticator::es256()
    };

    // The person registers before anybody owns the deployment.
    let nobody_named = fresh.boot(&[]);
    let registered = fresh.server.block_on(register(&nobody_named, &device));
    let me = ordo_identity::verify(
        &TokenKey::from_secret(&SECRET),
        &registered,
        Timestamp(runtime::now_secs()),
    )
    .expect("a token of this door")
    .principal
    .0;
    refused_with(
        &fresh.apply(&nobody_named, &registered, &["--no-wait"]),
        "[access_denied]",
    );

    // The deployment is told who owns it and starts again. They sign in with
    // the passkey, which is the reauth the apply asks for.
    let named = fresh.boot(&[&me]);
    let token = fresh.server.block_on(sign_in(&named, &device));
    let first = fresh.apply(&named, &token, &["--wait-secs", "60"]);
    assert_eq!(first.code, 0, "{}", first.report);
    assert!(!named.access.before_members());

    // An ordinary owner from here on.
    let again = fresh.apply(&named, &token, &["--no-wait"]);
    assert_eq!(again.code, 0, "{}", again.report);
}

async fn call(at: &Booted, path: &str, body: Value) -> Value {
    let url = DoorUrl::parse(&format!("http://{}", at.addr)).expect("url");
    DoorClient::new(url)
        .post(path, None, None, &body)
        .await
        .unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn text(v: &Value, key: &str) -> String {
    v[key]
        .as_str()
        .unwrap_or_else(|| panic!("no {key}: {v}"))
        .to_string()
}

async fn register(at: &Booted, device: &TestAuthenticator) -> String {
    let begun = call(
        at,
        "/auth/register",
        json!({"method": "passkey", "display": "Deployment owner"}),
    )
    .await;
    let challenge = text(&begun, "challenge");
    let CompleteRequest::PasskeyRegistration {
        client_data_json,
        attestation_object,
        ..
    } = device.register(&challenge)
    else {
        unreachable!()
    };
    let done = call(
        at,
        "/auth/complete",
        json!({"method": "passkey", "kind": "passkey_registration", "challenge": challenge,
               "client_data_json": b64url_encode(&client_data_json),
               "attestation_object": b64url_encode(&attestation_object)}),
    )
    .await;
    text(&done, "token")
}

async fn sign_in(at: &Booted, device: &TestAuthenticator) -> String {
    let begun = call(at, "/auth/begin", json!({"method": "passkey"})).await;
    let CompleteRequest::PasskeyAssertion {
        challenge,
        credential_id,
        client_data_json,
        authenticator_data,
        signature,
    } = device.assert(&text(&begun, "challenge"))
    else {
        unreachable!()
    };
    let done = call(
        at,
        "/auth/complete",
        json!({"method": "passkey", "kind": "passkey_assertion", "challenge": challenge.0,
               "credential_id": b64url_encode(&credential_id),
               "client_data_json": b64url_encode(&client_data_json),
               "authenticator_data": b64url_encode(&authenticator_data),
               "signature": b64url_encode(&signature)}),
    )
    .await;
    text(&done, "token")
}

#[test]
fn before_the_first_program_only_a_named_owner_who_just_reauthed_may_apply_and_nothing_else() {
    let fresh = Fresh::new("refusals");
    let at = fresh.boot(&[OWNER]);
    let owner = session(OWNER, Some(0));

    // The whole list of platform ops, asked one by one.
    let mut opened = at.open_to(&owner);
    opened.sort();
    let mut expected = OPENED.map(String::from).to_vec();
    expected.sort();
    assert_eq!(opened, expected);
    assert_eq!(at.open_to(&session(STRANGER, Some(0))), ANYONE_SIGNED_IN);

    refused_with(
        &fresh.apply(&at, &session(STRANGER, Some(0)), &["--no-wait"]),
        "[access_denied]",
    );
    // No reauth, and one older than the window.
    for ago in [None, Some(3_600)] {
        refused_with(
            &fresh.apply(&at, &session(OWNER, ago), &["--no-wait"]),
            "presence_required",
        );
    }
    assert!(!fresh.members_exist(), "nothing was applied");
}

#[test]
fn the_first_program_closes_the_way_in_and_leaves_the_named_owner_an_owner() {
    let fresh = Fresh::new("closes");
    let at = fresh.boot(&[OWNER]);
    let owner = session(OWNER, Some(0));
    assert!(at.access.before_members());

    let first = fresh.apply(&at, &owner, &["--wait-secs", "60"]);
    assert_eq!(first.code, 0, "{}", first.report);

    // The door is the ordinary one: the owner by their row, with an owner's
    // ops, and the stranger refused as before.
    assert!(!at.access.before_members());
    assert!(at.open_to(&owner).len() > OPENED.len());
    refused_with(
        &fresh.apply(&at, &session(STRANGER, Some(0)), &["--no-wait"]),
        "[access_denied]",
    );
    refused_with(
        &fresh.apply(&at, &session(OWNER, None), &["--no-wait"]),
        "presence_required",
    );
}

#[test]
fn a_first_apply_that_activates_nothing_does_not_lock_the_owner_out() {
    let fresh = Fresh::new("staged");
    let at = fresh.boot(&[OWNER]);
    let owner = session(OWNER, Some(0));

    let staged = fresh.apply(&at, &owner, &["--no-activate"]);
    assert_eq!(staged.code, 0, "{}", staged.report);
    assert!(fresh.members_exist());
    assert!(!at.access.before_members());

    // The same running node, with no restart.
    let activated = fresh.apply(&at, &owner, &["--wait-secs", "60"]);
    assert_eq!(activated.code, 0, "{}", activated.report);
}

#[test]
fn members_made_behind_the_door_closes_the_way_in_at_the_next_call() {
    let fresh = Fresh::new("behind");
    let at = fresh.boot(&[OWNER]);
    // Nothing is activated, so nothing tells the running node.
    let staged = fresh.apply_direct(&["--no-activate"]);
    assert_eq!(staged.code, 0, "{}", staged.report);

    let owner = session(OWNER, Some(0));
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let applied = fresh.apply(&at, &owner, &["--no-wait"]);
        // Whatever this call was answered, the way in is closed after it.
        assert!(!at.access.before_members(), "{}", applied.report);
        if applied.code == 0 {
            break;
        }
        assert!(
            applied.report.contains("server_busy"),
            "asks to be sent again: {}",
            applied.report
        );
        assert!(Instant::now() < deadline, "{}", applied.report);
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn with_no_owner_named_the_refusal_names_both_ways_and_the_direct_one_works() {
    let fresh = Fresh::new("unset");
    let at = fresh.boot(&[]);
    let owner = session(OWNER, Some(0));
    assert_eq!(at.open_to(&owner), ANYONE_SIGNED_IN);

    let refused = fresh.apply(&at, &owner, &["--no-wait"]);
    refused_with(&refused, "[access_denied]");
    let command = format!("ordo apply {} --as <you> --direct", fresh.program);
    for way in ["ORDO_DEPLOYMENT_OWNERS", command.as_str()] {
        assert!(refused.report.contains(way), "{}", refused.report);
    }

    // That command, as typed. It waits until the running node serves it.
    let first = fresh.apply_direct(&["--wait-secs", "60"]);
    assert_eq!(first.code, 0, "{}", first.report);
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
    let at = fresh.boot(&[OWNER]);
    let owner = session(OWNER, Some(0));
    let applied = fresh.apply(&at, &owner, &["--wait-secs", "60"]);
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

    let deploys = run("deploys", "--space", &[]);
    assert_eq!(deploys.code, 0, "{}", deploys.report);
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
