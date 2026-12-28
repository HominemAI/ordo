//! The first program of a deployment with no identity service, end to end:
//! a booted deployment, a console key's session at its door, and the CLI.
//!
//! Reported fix console-key-apply-403-on-fresh-deployment: the door refuses
//! the first apply because an owner is a row in `members`, a table the first
//! program makes. The way in is `ordo apply --direct`, and the refusal says so.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

mod support;

use std::time::{Duration, Instant};

use ordo_conformance::Pg;
use ordo_host::runtime::{self, CustodyChoice, RuntimeConfig};
use ordo_identity::principal::{PrincipalId, Timestamp};
use ordo_identity::session::SessionClaim;
use ordo_identity::{TokenKey, TokenSpec};
use support::deployment;

const DB: &str = "ordo_first_apply";
const HOME: &str = "system";
const OWNER: &str = "usr_first_owner";
const SECRET: [u8; 32] = [7; 32];
const PASSPHRASE: &str = "the first-apply suite's passphrase";

const PROGRAM: &str = r#"
entity note {
  title: text
}

op listNotes unbounded =
  note[title]
"#;

fn config(dir: &std::path::Path) -> RuntimeConfig {
    let key = dir.join("master.key");
    let pass = dir.join("pass");
    std::fs::write(&pass, PASSPHRASE).expect("passphrase");
    ordo_crypto::master::seal_master(&key, "first-apply-suite", PASSPHRASE.as_bytes())
        .expect("sealed");
    RuntimeConfig {
        blob_routing: runtime::BlobRouting::Single,
        pg: ordo_exec::PoolConfig {
            db: DB.into(),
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
        presence: Default::default(),
        pausing: Default::default(),
        version_moves: Default::default(),
        delegable: Default::default(),
        access_template: Default::default(),
        deployment_owners: vec![OWNER.into()],
        provisioning: Default::default(),
        recovery: Default::default(),
        second_factor: Default::default(),
        mail: None,
    }
}

/// The owner's console key session, just after the reauth the page relays.
fn console_session() -> String {
    let now = runtime::now_secs();
    ordo_identity::mint(
        &TokenKey::from_secret(&SECRET),
        &TokenSpec {
            principal: PrincipalId(OWNER.into()),
            expires: Timestamp(now + 900),
            client: None,
            user_presence_at: Some(Timestamp(now)),
            capability: None,
            delegation: None,
            session: Some(SessionClaim {
                via: Some("console:ck-first-apply".into()),
                ..SessionClaim::starting_at(Timestamp(now))
            }),
        },
    )
}

#[test]
fn a_fresh_deployment_with_no_identity_service_takes_its_first_program_by_the_documented_path() {
    support::isolate();
    let admin = Pg {
        db: "postgres".into(),
        ..Pg::default()
    };
    let _ = admin.exec(&format!("DROP DATABASE IF EXISTS {DB} WITH (FORCE)"));
    admin
        .exec(&format!("CREATE DATABASE {DB}"))
        .expect("an empty database");
    let dir = std::env::temp_dir().join(format!("ordo-first-apply-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let program = dir.join("p.ordo");
    std::fs::write(&program, PROGRAM).expect("program");
    let program = program.display().to_string();

    let server = support::door::runtime();
    let addr = server.block_on(async {
        let rt = runtime::assemble(config(&dir)).await.expect("assembles");
        let app = runtime::door(&rt);
        // The served process beside it: its listener swaps the program in.
        tokio::spawn(runtime::serve(rt));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move { axum::serve(listener, app).await });
        addr
    });
    // An apply is heard only once the deploy channel is open.
    let listening = format!(
        "SELECT count(*) FROM pg_stat_activity \
         WHERE datname = '{DB}' AND query = 'LISTEN \"ordo_pins\"'"
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    while admin.query(&listening).expect("activity")[0][0].as_deref() == Some("0") {
        assert!(Instant::now() < deadline, "no deploy channel");
        std::thread::sleep(Duration::from_millis(50));
    }

    let token = console_session();
    let at_the_door = || {
        deployment::run(
            "apply",
            &[
                program.clone(),
                "--host".into(),
                format!("http://{addr}"),
                "--token".into(),
                token.clone(),
                "--space".into(),
                HOME.into(),
                "--no-wait".into(),
            ],
        )
    };

    // Nobody owns the deployment yet. The refusal names the command to run.
    let refused = at_the_door();
    assert_eq!(refused.code, 1, "{}", refused.report);
    assert!(
        refused.report.contains("[access_denied]"),
        "{}",
        refused.report
    );
    let command = format!("ordo apply {program} --as <you> --direct");
    assert!(refused.report.contains(&command), "{}", refused.report);

    // That command, as typed. It waits until the running node serves it.
    let first = deployment::run(
        "apply",
        &[
            program.clone(),
            "--as".into(),
            "ada".into(),
            "--direct".into(),
            "--db".into(),
            DB.into(),
            "--wait-secs".into(),
            "60".into(),
        ],
    );
    assert_eq!(first.code, 0, "{}", first.report);

    // The named owner's row came with it, so the console key's session now
    // applies through the door, with no restart.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let again = at_the_door();
        if again.code == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "{}", again.report);
        std::thread::sleep(Duration::from_millis(200));
    }
}
