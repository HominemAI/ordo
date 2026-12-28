//! `ordo apply --direct` and `ordo rollback --direct` against a real
//! identity service and a real granter door (owner, 2026-11-30, ask 28).
//!
//! `--direct` writes the database from the owner's machine when no host can
//! be up. Since ask 28 it checks a `peer` block against each granter itself,
//! with the client the host builds (`peer_client::for_deployment`), from
//! the same settings: `ORDO_SPACE`, `ORDO_KEY_PROVIDER`, `ORDO_IDENTITY_*`
//! and `ORDO_PEER_<NAME>_*`. So a direct apply behaves as one through the
//! door.
//!
//! What it proves:
//!
//! - a key the identity service does not hold refuses the apply, naming
//!   how to register it; `--direct` does not register it;
//! - an op the granter does not grant refuses the apply by name, and
//!   nothing is stored;
//! - a granted program is stored, and what the granter serves is kept here;
//! - a missing setting refuses the apply, naming the setting;
//! - a rollback to a stored version with a `peer` block is activated with
//!   no granter settings at all: an activation stores no version, so it
//!   runs no grant check, through the door or here.
//!
//! A regression looks like a direct apply that stores a version the granter
//! never granted, or one that refuses a granted program.
//!
//! The command reads the process's settings, so each test sets them under
//! one lock. Needs the conformance cluster; databases prefixed
//! `ordo_peerc_`.

#![allow(dead_code, unused_imports)]

include!("peer_support/harness.rs");

/// The settings each test changes, held one test at a time under
/// `cargo test` (nextest gives each test a process of its own).
static SETTINGS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The settings the grantee's host has, which `--direct` reads too.
fn set_grantee_settings(ids: &Ids, granter: &Granter) {
    let config = std::env::temp_dir().join(format!("ordo-peer-direct-{}", std::process::id()));
    std::fs::create_dir_all(&config).expect("a config folder");
    std::env::set_var("ORDO_CONFIG_DIR", &config);
    for k in ["ORDO_TOKEN", "ORDO_MACHINE_KEY", "ORDO_MACHINE_KEY_FILE"] {
        std::env::remove_var(k);
    }
    std::env::set_var("ORDO_SPACE", HOME);
    std::env::set_var("ORDO_KEY_PROVIDER", "test");
    std::env::set_var(ordo_crypto::master::DEV_FLAG, "1");
    for (k, v) in grantee_vars(ids, granter, "viewer") {
        std::env::set_var(k, v);
    }
}

/// The grantee's database, empty, every tenant moved at once.
async fn grantee_db(name: &str) -> (Pg, Pool) {
    let pg = Pg::scoped(&format!("ordo_peerc_direct_{name}"));
    pg.exec("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .expect("reset");
    let pool = Pool::connect(PoolConfig {
        db: pg.db.clone(),
        size: 2,
        ..PoolConfig::from_env()
    })
    .await
    .expect("a pool");
    ordo_host::rollouts::Rollouts::on(&pool)
        .set_setting("rollout.strategy", Some("all"), "test", "at once", 0)
        .await
        .expect("rollout.strategy all");
    (pg, pool)
}

/// The grantee key registered at the service, as `ordo peers
/// register-key` leaves it: derived from the same custody `--direct`
/// opens.
async fn register_custody_key(ids: &Ids, pool: &Pool) {
    let vars: HashMap<String, String> = std::env::vars().collect();
    let clock = ids.clock.clone();
    let built = ordo_host::peer_client::for_deployment(
        Arc::new(ordo_crypto::TestProvider::with_space(HOME)),
        HOME,
        pool.clone(),
        Arc::new(move |k: &str| vars.get(k).cloned()),
        Arc::new(move || clock.now()),
    )
    .await
    .expect("the key derives");
    assert!(built.warning.is_none(), "{:?}", built.warning);
    built
        .client
        .register_key(&ids.admin_token("viewer").await)
        .await
        .expect("registered");
}

/// `ordo <cmd> <args> --db <db> --direct --as test`, on a thread of its
/// own: the command runs its own runtime. The command signs with the wall
/// clock, so the service's clock is brought up to it first, and 5 seconds
/// past it: the service takes no assertion issued after its own now, and
/// the command may cross a second before it signs.
async fn ordo(
    ids: &Ids,
    cmd: &'static str,
    args: Vec<String>,
    db: &str,
) -> ordo_cli::deployment::Outcome {
    let wall = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after 1970")
        .as_secs();
    ids.clock
        .advance((wall + 5).saturating_sub(ids.clock.now()));
    let mut args = args;
    args.extend(["--db", db, "--direct", "--as", "test"].map(String::from));
    tokio::task::spawn_blocking(move || {
        std::thread::spawn(move || ordo_cli::deployment::run(cmd, &args))
            .join()
            .expect("the command ran")
    })
    .await
    .expect("joined")
}

fn program_file(name: &str, source: &str) -> String {
    let dir = std::env::temp_dir().join(format!("ordo-peer-direct-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a folder");
    let path = dir.join("viewer.ordo");
    std::fs::write(&path, source).expect("written");
    path.display().to_string()
}

async fn stored(pool: &Pool) -> Vec<String> {
    let v = Versions::on(pool);
    v.ensure().await.expect("tables");
    v.stored().await.unwrap().into_iter().map(|s| s.0).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_direct_apply_is_checked_against_the_granter_as_through_the_door() {
    let _g = SETTINGS.lock().await;
    let ids = Ids::start("direct_apply").await;
    let (_cookie, ada) = ids.sign_up("viewer", "Ada", 81).await;
    let granter = Granter::start("direct_apply", &ids, &ada).await;
    let (pg, pool) = grantee_db("apply").await;
    set_grantee_settings(&ids, &granter);

    // The key is not registered yet: refused, naming how to register it.
    // `--direct` holds no token for the deployment's admin, so it does not
    // register the key itself.
    let calls = program_file(
        "granted",
        &grantee_source("1.0.0", &["std.journal.list", "addEntry"]),
    );
    let out = ordo(&ids, "apply", vec![calls.clone()], &pg.db).await;
    assert_ne!(out.code, 0, "{}", out.report);
    assert!(
        out.report.contains("peer_unreachable in `peer notes`"),
        "{}",
        out.report
    );
    assert!(
        out.report.contains("std.peer.registerKey"),
        "{}",
        out.report
    );
    assert!(
        out.report
            .contains("`ordo peers key --direct` when no host is up"),
        "{}",
        out.report
    );
    assert!(stored(&pool).await.is_empty());

    register_custody_key(&ids, &pool).await;

    // An op the granter does not grant: refused by name, nothing stored.
    let ungranted = program_file(
        "ungranted",
        &grantee_source("1.0.0", &["std.journal.list", "archiveEntry"]),
    );
    let out = ordo(&ids, "apply", vec![ungranted], &pg.db).await;
    assert_ne!(out.code, 0, "{}", out.report);
    assert!(
        out.report
            .contains("peer_op_not_granted in `peer notes`: `archiveEntry` is not granted"),
        "{}",
        out.report
    );
    assert!(stored(&pool).await.is_empty());

    // Granted: stored, and what the granter serves is kept here. The granter
    // keeps nothing about this deployment (owner, 2026-11-30, ask 29).
    let out = ordo(&ids, "apply", vec![calls], &pg.db).await;
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(
        out.report
            .contains("notes: 2 op(s) granted: std.journal.list (read"),
        "{}",
        out.report
    );
    assert_eq!(stored(&pool).await, ["1.0.0"]);
    assert!(
        out.report.contains("notes serves 1.0.0 (Ordo"),
        "{}",
        out.report
    );
    let seen = peer_ops::granters(&pool).await.unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(
        (seen[0].peer.as_str(), seen[0].version.as_str()),
        ("notes", "1.0.0")
    );
    drop(granter);
}

/// A deployment with no program and no admin yet: `ordo peers key
/// --direct` prints the key and the identity service's admin command, the
/// admin runs that command, and the first `--direct` apply then passes.
/// A regression looks like a printed key the direct apply does not sign
/// with, or a first apply of a grantee that the refusal's own steps
/// cannot bring through.
#[tokio::test(flavor = "multi_thread")]
async fn a_first_direct_apply_passes_once_the_admin_registers_the_printed_key() {
    let _g = SETTINGS.lock().await;
    let ids = Ids::start("direct_first").await;
    let (_cookie, ada) = ids.sign_up("viewer", "Ada", 84).await;
    let granter = Granter::start("direct_first", &ids, &ada).await;
    let (pg, pool) = grantee_db("first").await;
    set_grantee_settings(&ids, &granter);

    let db = pg.db.clone();
    // On a thread of its own: the command runs its own runtime.
    let out = tokio::task::spawn_blocking(move || {
        std::thread::spawn(move || {
            let args = ["key", "--db", &db, "--direct"].map(String::from);
            ordo_cli::deployment::run("peers", &args)
        })
        .join()
        .expect("the command ran")
    })
    .await
    .expect("joined");
    assert_eq!(out.code, 0, "{}", out.report);
    let line = out
        .report
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("ordo-identity-service deployment grantee-key viewer "))
        .unwrap_or_else(|| panic!("no admin command: {}", out.report))
        .to_string();
    let args: Vec<String> = line.split_whitespace().skip(1).map(String::from).collect();
    let (code, said) = ordo_identity_service::commands::run(&ids.svc, &args, "test").await;
    assert_eq!(code, 0, "{said}");

    let calls = program_file(
        "first",
        &grantee_source("1.0.0", &["std.journal.list", "addEntry"]),
    );
    let out = ordo(&ids, "apply", vec![calls], &pg.db).await;
    assert_eq!(out.code, 0, "{}", out.report);
    assert_eq!(stored(&pool).await, ["1.0.0"]);
    // The granter keeps nothing; the grantee keeps what it serves (G10).
    let seen = peer_ops::granters(&pool).await.unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].version, "1.0.0");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_direct_apply_with_a_setting_missing_is_refused_naming_it() {
    let _g = SETTINGS.lock().await;
    let ids = Ids::start("direct_missing").await;
    let (_cookie, ada) = ids.sign_up("viewer", "Ada", 82).await;
    let granter = Granter::start("direct_missing", &ids, &ada).await;
    let (pg, pool) = grantee_db("missing").await;
    set_grantee_settings(&ids, &granter);
    register_custody_key(&ids, &pool).await;
    let calls = program_file("missing", &grantee_source("1.0.0", &["std.journal.list"]));

    for (setting, named) in [
        ("ORDO_PEER_NOTES_URL", "ORDO_PEER_NOTES_URL"),
        ("ORDO_IDENTITY_URL", "ORDO_IDENTITY_URL"),
        ("ORDO_KEY_PROVIDER", "ORDO_KEY_PROVIDER is not set"),
        ("ORDO_SPACE", "ORDO_SPACE is not set"),
    ] {
        set_grantee_settings(&ids, &granter);
        std::env::remove_var(setting);
        let out = ordo(&ids, "apply", vec![calls.clone()], &pg.db).await;
        assert_ne!(out.code, 0, "{setting}: {}", out.report);
        assert!(out.report.contains(named), "{setting}: {}", out.report);
        assert!(stored(&pool).await.is_empty(), "{setting}");
    }
    assert!(peer_ops::granters(&pool).await.unwrap().is_empty());

    // A program that calls no other deployment reads none of them.
    for k in [
        "ORDO_PEER_NOTES_URL",
        "ORDO_IDENTITY_URL",
        "ORDO_KEY_PROVIDER",
    ] {
        std::env::remove_var(k);
    }
    let alone = program_file(
        "alone",
        "domain viewer @ 1.0.0\n\nentity bookmark {\n  title: text\n}\n\n\
         op bookmarks unbounded =\n  bookmark[title]\n",
    );
    let out = ordo(&ids, "apply", vec![alone], &pg.db).await;
    assert_eq!(out.code, 0, "{}", out.report);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_direct_rollback_to_a_version_with_a_peer_block_needs_no_granter() {
    let _g = SETTINGS.lock().await;
    let ids = Ids::start("direct_rollback").await;
    let (_cookie, ada) = ids.sign_up("viewer", "Ada", 83).await;
    let granter = Granter::start("direct_rollback", &ids, &ada).await;
    let (pg, pool) = grantee_db("rollback").await;
    set_grantee_settings(&ids, &granter);
    register_custody_key(&ids, &pool).await;

    for (tag, version, ops) in [
        ("v1", "1.0.0", &["std.journal.list", "addEntry"][..]),
        ("v2", "1.1.0", &["std.journal.list"][..]),
    ] {
        let file = program_file(tag, &grantee_source(version, ops));
        let out = ordo(&ids, "apply", vec![file], &pg.db).await;
        assert_eq!(out.code, 0, "{version}: {}", out.report);
    }
    let before = peer_ops::granters(&pool).await.unwrap();
    assert_eq!(before.len(), 1, "{before:?}");

    // The recovery case ask 28 names: no host, and the granter's settings
    // gone. The rollback activates a version stored after its check, so it
    // reads none of them.
    for k in [
        "ORDO_PEER_NOTES_URL",
        "ORDO_IDENTITY_URL",
        "ORDO_KEY_PROVIDER",
    ] {
        std::env::remove_var(k);
    }
    let out = ordo(
        &ids,
        "rollback",
        vec![
            "--version".into(),
            "1.0.0".into(),
            "--confirm-deployment".into(),
            "viewer".into(),
        ],
        &pg.db,
    )
    .await;
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(
        out.report.contains("rolled back to 1.0.0"),
        "{}",
        out.report
    );
    let active = Versions::on(&pool).active_version().await.unwrap();
    assert_eq!(active.as_deref(), Some("1.0.0"));
    // The granter was not asked: what this deployment kept of it is as it
    // was.
    assert_eq!(peer_ops::granters(&pool).await.unwrap(), before);
    drop(granter);
}
