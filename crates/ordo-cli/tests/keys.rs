//! R2b — the key ceremony, run as commands.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use std::path::PathBuf;

mod support;
use support::deployment;

const PASS: &str = "correct horse battery staple";

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ordo-keys-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&d).expect("tmp");
    d
}

fn args(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn passfile(d: &std::path::Path, name: &str, text: &str) -> String {
    let p = d.join(name);
    std::fs::write(&p, text).expect("write");
    p.display().to_string()
}

/// S6-009: the env master is development only for the deployment commands too.
/// `ordo keys init` mints wrapped keys that reach backups, so with no file
/// flags and no development flag it refuses before it dials, and says what
/// to use instead.
#[test]
fn the_env_master_is_refused_by_ordo_keys_outside_development() {
    std::env::remove_var("ORDO_DEV_UNSAFE_TEST_KEYS");
    // A database of its own. The default one is what other tests left in it,
    // and one that looks like a tenant's is refused before the master is.
    let pg = ordo_conformance::Pg::named("ordo_rt_keys_env_master");
    let out = deployment::run(
        "keys",
        &args(&[
            "init",
            "--space",
            "acme",
            "--as",
            "adam@example.com",
            "--db",
            &pg.db,
        ]),
    );
    assert_ne!(out.code, 0, "{}", out.report);
    for needle in ["ORDO_MASTER_KEY", "sealed-master", "seal-master"] {
        assert!(out.report.contains(needle), "{needle}: {}", out.report);
    }
}

/// The whole ceremony, in the order a deployment owner performs it: seal a master,
/// initialise a space, and prove the deployment's own custody opens under
/// it.
#[test]
fn seal_master_then_init_provisions_a_space() {
    let d = dir("ceremony");
    let master = d.join("master.key");
    let _ = std::fs::remove_file(&master);
    let pass = passfile(&d, "pass", PASS);

    let out = deployment::run(
        "keys",
        &args(&[
            "seal-master",
            "--out",
            &master.display().to_string(),
            "--key-id",
            "acme-1",
            "--passphrase-file",
            &pass,
        ]),
    );
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(out.report.contains("key-id  acme-1"), "{}", out.report);
    assert!(out.report.contains("fp      "), "{}", out.report);
    // The ceremony never prints the key, and it always prints the loss
    // table — a deployment owner who is told once and acts on it is worth more
    // than a paragraph nobody finishes.
    assert!(!out.report.contains(PASS), "{}", out.report);
    assert!(out.report.contains("no escrow"), "{}", out.report);

    // A second seal over the same path is refused: clobbering a master key
    // file erases every space's custody.
    let again = deployment::run(
        "keys",
        &args(&[
            "seal-master",
            "--out",
            &master.display().to_string(),
            "--passphrase-file",
            &pass,
        ]),
    );
    assert_eq!(again.code, 1, "{}", again.report);
    assert!(
        again.report.contains("never overwritten"),
        "{}",
        again.report
    );

    // A too-short passphrase is refused with the reason, because there is
    // one derivation between it and every space's keys.
    let weak = passfile(&d, "weak", "short");
    let refused = deployment::run(
        "keys",
        &args(&[
            "seal-master",
            "--out",
            &d.join("weak.key").display().to_string(),
            "--passphrase-file",
            &weak,
        ]),
    );
    assert_eq!(refused.code, 1, "{}", refused.report);
    assert!(refused.report.contains("argon2id"), "{}", refused.report);

    // `init`, twice: idempotent, and the second run says nothing was
    // minted rather than reporting success indistinguishable from the
    // first.
    let db = "ordo_rt_keys_ceremony";
    let admin = ordo_conformance::Pg {
        db: "postgres".into(),
        ..ordo_conformance::Pg::default()
    };
    let _ = admin.exec(&format!("CREATE DATABASE {db}"));
    let pg = ordo_conformance::Pg {
        db: db.into(),
        ..ordo_conformance::Pg::default()
    };
    pg.exec(r#"DROP TABLE IF EXISTS "$keycustody""#).ok();

    let init = |space: &str| {
        deployment::run(
            "keys",
            &args(&[
                "init",
                "--space",
                space,
                "--as",
                "user:ada",
                "--db",
                db,
                "--master-key-file",
                &master.display().to_string(),
                "--passphrase-file",
                &pass,
            ]),
        )
    };
    let first = init("acme");
    assert_eq!(first.code, 0, "{}", first.report);
    assert!(
        first.report.contains("status  provisioned"),
        "{}",
        first.report
    );
    assert!(first.report.contains("epoch   1"), "{}", first.report);
    // A decision about a space belongs in the security-event stream.
    assert!(
        first.report.contains("audit   recorded"),
        "{}",
        first.report
    );

    let second = init("acme");
    assert_eq!(second.code, 0, "{}", second.report);
    assert!(
        second.report.contains("already provisioned"),
        "a second init must not read as a second tenant: {}",
        second.report
    );

    // The custody is real: it opens under the same sealed file and under
    // nothing else.
    let m = ordo_crypto::master::open_sealed_master(&master, PASS.as_bytes()).expect("opens");
    let store = ordo_exec::keystore::PgKeyStore::open(ordo_exec::PoolConfig {
        db: db.into(),
        size: 2,
        ..ordo_exec::PoolConfig::from_env()
    })
    .expect("store");
    let provider = ordo_crypto::LocalKeyProvider::from_master(m, Box::new(store));
    let space = ordo_crypto::SpaceId("acme".into());
    ordo_crypto::KeyProvider::blind_index(
        &provider,
        &space,
        "$custody",
        "probe",
        ordo_crypto::BlindValue::Null,
    )
    .expect("the ceremony's master opens the ceremony's custody");

    std::fs::remove_dir_all(&d).ok();
}

/// `rewrap-master` moves the wrapping and nothing else: the space's SMK is
/// unchanged, so every blind-index digest is unchanged, which is the whole
/// difference between a re-wrap and an SMK rotation.
#[test]
fn rewrap_master_moves_the_wrapping_and_no_digest() {
    let d = dir("rewrap");
    let old = d.join("old.key");
    let new = d.join("new.key");
    let _ = std::fs::remove_file(&old);
    let _ = std::fs::remove_file(&new);
    let old_pass = passfile(&d, "old-pass", PASS);
    let new_pass = passfile(&d, "new-pass", "a different passphrase entirely");

    for (path, p, id) in [(&old, &old_pass, "old"), (&new, &new_pass, "new")] {
        let out = deployment::run(
            "keys",
            &args(&[
                "seal-master",
                "--out",
                &path.display().to_string(),
                "--key-id",
                id,
                "--passphrase-file",
                p,
            ]),
        );
        assert_eq!(out.code, 0, "{}", out.report);
    }

    let db = "ordo_rt_keys_rewrap";
    let admin = ordo_conformance::Pg {
        db: "postgres".into(),
        ..ordo_conformance::Pg::default()
    };
    let _ = admin.exec(&format!("CREATE DATABASE {db}"));
    let pg = ordo_conformance::Pg {
        db: db.into(),
        ..ordo_conformance::Pg::default()
    };
    pg.exec(r#"DROP TABLE IF EXISTS "$keycustody""#).ok();

    for space in ["acme", "beta"] {
        let out = deployment::run(
            "keys",
            &args(&[
                "init",
                "--space",
                space,
                "--as",
                "user:ada",
                "--db",
                db,
                "--master-key-file",
                &old.display().to_string(),
                "--passphrase-file",
                &old_pass,
            ]),
        );
        assert_eq!(out.code, 0, "{}", out.report);
    }

    let cfg = || ordo_exec::PoolConfig {
        db: db.into(),
        size: 2,
        ..ordo_exec::PoolConfig::from_env()
    };
    let digest = |m: [u8; 32], space: &str| {
        let store = ordo_exec::keystore::PgKeyStore::open(cfg()).expect("store");
        let p = ordo_crypto::LocalKeyProvider::from_master(m, Box::new(store));
        ordo_crypto::KeyProvider::blind_index(
            &p,
            &ordo_crypto::SpaceId(space.into()),
            "customers",
            "email",
            ordo_crypto::BlindValue::Text("ada@example.com"),
        )
        .expect("digest")
    };
    let old_m = ordo_crypto::master::open_sealed_master(&old, PASS.as_bytes()).expect("opens");
    let new_m = ordo_crypto::master::open_sealed_master(&new, b"a different passphrase entirely")
        .expect("opens");
    let before = digest(old_m, "acme");

    // A dry run does every unwrap and re-wrap and rolls back, so an
    // deployment owner finds out the old passphrase is wrong before anything moves.
    let dry = deployment::run(
        "keys",
        &args(&[
            "rewrap-master",
            "--from",
            &old.display().to_string(),
            "--from-passphrase-file",
            &old_pass,
            "--to",
            &new.display().to_string(),
            "--to-passphrase-file",
            &new_pass,
            "--as",
            "user:ada",
            "--db",
            db,
            "--dry-run",
        ]),
    );
    assert_eq!(dry.code, 0, "{}", dry.report);
    assert!(dry.report.contains("would re-wrap  2"), "{}", dry.report);
    // Nothing moved: the old master still opens.
    assert_eq!(digest(old_m, "acme"), before, "a dry run moved rows");

    let real = deployment::run(
        "keys",
        &args(&[
            "rewrap-master",
            "--from",
            &old.display().to_string(),
            "--from-passphrase-file",
            &old_pass,
            "--to",
            &new.display().to_string(),
            "--to-passphrase-file",
            &new_pass,
            "--as",
            "user:ada",
            "--db",
            db,
        ]),
    );
    assert_eq!(real.code, 0, "{}", real.report);
    assert!(real.report.contains("re-wrapped  2"), "{}", real.report);
    assert!(
        real.report.contains("not an SMK rotation"),
        "the report must not let the two be confused: {}",
        real.report
    );

    // **The digest did not move.** BIKs are SMK-derived and the SMK is
    // unchanged, so every `sealed indexed` column still addresses its rows.
    // If this ever fails, a re-wrap has become a re-index and the cost
    // model in the docs is wrong by orders of magnitude.
    assert_eq!(digest(new_m, "acme"), before);
    // And the old master no longer opens anything.
    let store = ordo_exec::keystore::PgKeyStore::open(cfg()).expect("store");
    let stale = ordo_crypto::LocalKeyProvider::from_master(old_m, Box::new(store));
    assert!(
        ordo_crypto::KeyProvider::blind_index(
            &stale,
            &ordo_crypto::SpaceId("acme".into()),
            "customers",
            "email",
            ordo_crypto::BlindValue::Text("ada@example.com"),
        )
        .is_err(),
        "the retired master still opens custody"
    );

    // Re-wrapping to the same key is refused: a no-op that looks like it
    // worked is the worst answer available.
    let same = deployment::run(
        "keys",
        &args(&[
            "rewrap-master",
            "--from",
            &new.display().to_string(),
            "--from-passphrase-file",
            &new_pass,
            "--to",
            &new.display().to_string(),
            "--to-passphrase-file",
            &new_pass,
            "--as",
            "user:ada",
            "--db",
            db,
        ]),
    );
    assert_eq!(same.code, 1, "{}", same.report);
    assert!(same.report.contains("no-op"), "{}", same.report);

    std::fs::remove_dir_all(&d).ok();
}

/// K2 and K3 as commands. One database, one story, in the order an
/// deployment owner lives it: a payload sealed under epoch 1; `rotate` mints 2 and
/// enqueues the pass; `status` shows it; `destroy 1` refuses by name with
/// the count; the pass runs; `destroy` without the token prints the
/// consequence and stops; a token for the wrong epoch refuses; the right
/// token destroys, and the envelope captured before the pass no longer
/// opens; `reseal` afterwards has nothing to do.
#[test]
fn rotate_status_and_destroy_walk_the_epoch_lifecycle() {
    let d = dir("lifecycle");
    let master = d.join("master.key");
    let _ = std::fs::remove_file(&master);
    let pass = passfile(&d, "pass", PASS);
    let out = deployment::run(
        "keys",
        &args(&[
            "seal-master",
            "--out",
            &master.display().to_string(),
            "--passphrase-file",
            &pass,
        ]),
    );
    assert_eq!(out.code, 0, "{}", out.report);

    let db = "ordo_rt_keys_lifecycle";
    let admin = ordo_conformance::Pg {
        db: "postgres".into(),
        ..ordo_conformance::Pg::default()
    };
    let _ = admin.exec(&format!("CREATE DATABASE {db}"));
    let pg = ordo_conformance::Pg {
        db: db.into(),
        ..ordo_conformance::Pg::default()
    };
    for t in [
        "$keycustody",
        "$reseal",
        "$sealedpayload",
        "$artifacts",
        "$activations",
    ] {
        pg.exec(&format!(r#"DROP TABLE IF EXISTS "{t}""#)).ok();
    }

    let keys = |sub: &str, extra: &[&str]| {
        let mut v = vec![
            sub,
            "--space",
            "acme",
            "--as",
            "user:ada",
            "--db",
            db,
            "--master-key-file",
        ];
        let m = master.display().to_string();
        v.push(&m);
        v.push("--passphrase-file");
        v.push(&pass);
        v.extend_from_slice(extra);
        deployment::run("keys", &args(&v))
    };
    let init = keys("init", &[]);
    assert_eq!(init.code, 0, "{}", init.report);

    // One payload under epoch 1, written the way the write protocol writes
    // one, through the ceremony's own custody.
    let cfg = || ordo_exec::PoolConfig {
        db: db.into(),
        size: 2,
        ..ordo_exec::PoolConfig::from_env()
    };
    let m = ordo_crypto::master::open_sealed_master(&master, PASS.as_bytes()).expect("opens");
    let provider = || {
        let store = ordo_exec::keystore::PgKeyStore::open(cfg()).expect("store");
        ordo_crypto::LocalKeyProvider::from_master(m, Box::new(store))
    };
    let space = ordo_crypto::SpaceId("acme".into());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let pool = rt.block_on(ordo_exec::Pool::connect(cfg())).expect("pool");
    rt.block_on(pool.ensure_platform_tables()).expect("tables");
    let p = provider();
    let lease = ordo_crypto::KeyProvider::release(&p, &space, ordo_crypto::Purpose::Write, "seed")
        .expect("lease");
    let handle = ordo_crypto::KeyProvider::mint_sealed_ref(&p, &lease, 1).expect("handle");
    let captured = ordo_crypto::KeyProvider::seal_at(
        &p,
        &lease,
        "orders",
        "memo",
        ordo_crypto::Anchor::Row("ord_1"),
        b"exposed",
    )
    .expect("seal");
    rt.block_on(pool.rows(&ordo_crypto::sealed::insert_sql(
        &space,
        &handle,
        1,
        "orders",
        "memo",
        "row:ord_1",
        "cg_seed",
        &captured,
    )))
    .expect("seeded");
    drop(p);

    // The current epoch cannot be destroyed, by name.
    let current = keys("destroy", &["--epoch", "1"]);
    assert_eq!(current.code, 1, "{}", current.report);
    assert!(current.report.contains("rotate"), "{}", current.report);

    let rotated = keys("rotate", &["--reason", "exposure"]);
    assert_eq!(rotated.code, 0, "{}", rotated.report);
    assert!(
        rotated.report.contains("rotated  1 -> 2"),
        "{}",
        rotated.report
    );
    assert!(rotated.report.contains("payloads 1"), "{}", rotated.report);
    assert!(
        rotated.report.contains("audit    recorded"),
        "{}",
        rotated.report
    );

    let status = keys("status", &[]);
    assert_eq!(status.code, 0, "{}", status.report);
    assert!(
        status.report.contains("current  epoch 2"),
        "{}",
        status.report
    );
    assert!(
        status.report.contains("pass pending on payloads"),
        "{}",
        status.report
    );
    assert!(status.report.contains("payloads"), "{}", status.report);

    // Refused by name, with the count.
    let refused = keys("destroy", &["--epoch", "1", "--confirm", "acme:1"]);
    assert_eq!(refused.code, 1, "{}", refused.report);
    assert!(
        refused
            .report
            .contains("refused: 1 payloads still under epoch 1"),
        "{}",
        refused.report
    );

    // A second `reseal` while the pass is open enqueues nothing new.
    let again = keys("reseal", &[]);
    assert_eq!(again.code, 0, "{}", again.report);
    assert!(again.report.contains("already open"), "{}", again.report);

    // The pass, driven here the way the worker drives it.
    let p = provider();
    let schema = ordo_schema::build(&ordo_syntax::parse_program("").expect("parses"))
        .expect("an empty schema");
    let engine = ordo_exec::reseal::Reseal {
        pool: &pool,
        tenant: None,
        keys: &p,
        schema: &schema,
        space: &space,
        chunk: 8,
        stores: None,
    };
    let mut completed = false;
    for _ in 0..32 {
        match rt.block_on(engine.step(1)).expect("a step") {
            ordo_exec::reseal::Step::Idle => break,
            ordo_exec::reseal::Step::Completed { .. } => completed = true,
            _ => {}
        }
    }
    assert!(completed);
    drop(p);

    // The consequence, then the token.
    let unconfirmed = keys("destroy", &["--epoch", "1"]);
    assert_eq!(unconfirmed.code, 1, "{}", unconfirmed.report);
    assert!(
        unconfirmed
            .report
            .contains("backups and archived log bundles taken before"),
        "{}",
        unconfirmed.report
    );
    assert!(
        unconfirmed.report.contains("--confirm acme:1"),
        "{}",
        unconfirmed.report
    );

    let wrong = keys("destroy", &["--epoch", "1", "--confirm", "acme:2"]);
    assert_eq!(wrong.code, 1, "{}", wrong.report);
    assert!(
        wrong.report.contains("does not name this space and epoch"),
        "{}",
        wrong.report
    );

    let destroyed = keys("destroy", &["--epoch", "1", "--confirm", "acme:1"]);
    assert_eq!(destroyed.code, 0, "{}", destroyed.report);
    assert!(
        destroyed.report.contains("destroyed epoch 1"),
        "{}",
        destroyed.report
    );
    assert!(
        destroyed.report.contains("audit     recorded"),
        "{}",
        destroyed.report
    );

    // The envelope captured before the pass refuses under a fresh provider;
    // the live payload still opens.
    let p = provider();
    let lease = ordo_crypto::KeyProvider::release(&p, &space, ordo_crypto::Purpose::Read, "check")
        .expect("lease");
    assert_eq!(
        ordo_crypto::KeyProvider::open_at(
            &p,
            &lease,
            "orders",
            "memo",
            ordo_crypto::Anchor::Row("ord_1"),
            &captured
        ),
        Err(ordo_crypto::KeyError::UnknownEpoch(1))
    );
    let row = rt
        .block_on(pool.rows(&ordo_crypto::sealed::lookup_sql(&space, &handle)))
        .expect("row");
    let stored = ordo_crypto::sealed::payload_of(&row[0]).expect("a payload");
    assert_eq!(stored.epoch, 2);
    assert_eq!(
        stored.anchor, "row:ord_1",
        "the payload kept the row's label"
    );
    assert_eq!(
        ordo_crypto::KeyProvider::open_at(
            &p,
            &lease,
            "orders",
            "memo",
            ordo_crypto::Anchor::parse(&stored.anchor).expect("an anchor"),
            &stored.bytes
        )
        .expect("opens"),
        b"exposed"
    );

    let status = keys("status", &[]);
    assert_eq!(status.code, 0, "{}", status.report);
    let epochs = status.report.split("PASSES").next().unwrap_or_default();
    assert!(
        !epochs.contains("\n  1 "),
        "epoch 1 is gone from the epoch table: {}",
        status.report
    );
    let nothing = keys("reseal", &[]);
    assert_eq!(nothing.code, 0, "{}", nothing.report);
    assert!(
        nothing.report.contains("nothing to re-seal"),
        "{}",
        nothing.report
    );

    std::fs::remove_dir_all(&d).ok();
}

/// Destroying an epoch waits for every running server to have read the keys
/// since, and then for what was being written. Each refusal destroys nothing,
/// names who is in the way and says what to do.
#[test]
fn destroy_waits_for_the_servers_and_for_what_is_being_written() {
    use ordo_exec::nodes::{self, Node};
    let t = OwnDatabase::sealed_in("servers", false);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let pool = rt
        .block_on(ordo_exec::Pool::connect(OwnDatabase::cfg(&t.control)))
        .expect("pool");
    let destroy = || {
        t.keys(
            "destroy",
            &["--epoch", "1", "--confirm", "acme:1", "--wait-secs", "1"],
        )
    };
    let refused_by = |what: &[&str]| {
        let out = destroy();
        assert_eq!(out.code, 1, "{}", out.report);
        for needle in what.iter().chain(&["nothing was destroyed", "--wait-secs"]) {
            assert!(out.report.contains(needle), "{needle}: {}", out.report);
        }
        let space = ordo_crypto::SpaceId("acme".into());
        let epochs = rt.block_on(ordo_exec::keystore::epochs(&pool, &space));
        assert_eq!(epochs.expect("epochs"), [1, 2]);
    };
    let says = |at_ms: Option<u64>| {
        let node = Node {
            node: "replica-a".into(),
            beat_secs: 600,
            keys_read: at_ms.map(|at_ms| ordo_crypto::KeysRead {
                at_ms,
                max_age_secs: 300,
            }),
            ..Node::default()
        };
        rt.block_on(async {
            nodes::ensure_table(&pool).await.expect("$nodes");
            nodes::beat(&pool, &node).await.expect("a beat");
        });
    };

    says(Some(1));
    refused_by(&[
        "replica-a: last read the keys",
        "restart or stop the servers",
    ]);
    says(None);
    refused_by(&["replica-a: does not say", "upgrade it or stop it"]);

    // A server that was killed: nothing to do but wait, and for how long.
    says(Some(1));
    rt.block_on(pool.rows(
        "UPDATE \"$nodes\" SET \"beat_secs\" = 5, \
         \"seen_at\" = extract(epoch from clock_timestamp())::bigint - 100",
    ))
    .expect("it says nothing now");
    // The replicas delete the rows of servers that are gone. Not this one: it
    // may be cut off, and seal under the old key for another 205 s.
    let forgotten = |silent_secs: u64| {
        rt.block_on(async {
            pool.rows(&format!(
                "UPDATE \"$nodes\" SET \"seen_at\" = \
                   extract(epoch from clock_timestamp())::bigint - {silent_secs}"
            ))
            .await
            .expect("aged");
            nodes::forget_gone(&pool).await.expect("asked");
            pool.rows("SELECT 1 FROM \"$nodes\"")
                .await
                .unwrap()
                .is_empty()
        })
    };
    assert!(!forgotten(100), "destroy still waits for it");
    refused_by(&[
        "replica-a: has said nothing for",
        "a server that was killed",
    ]);
    // Whatever slack that command runs with, up to twice the time.
    assert!(!forgotten(609), "destroy may still wait for it");
    assert!(forgotten(620), "it stopped sealing long ago");
    // One that does not say may have the longest limit there is.
    says(None);
    assert!(!forgotten(100_000), "destroy may still wait for it");

    // Every server has read them. A transaction that was open before is not
    // over yet.
    says(Some(u64::MAX >> 1));
    let writing = rt.block_on(pool.begin()).expect("begin");
    rt.block_on(writing.rows("SELECT 1")).expect("open");
    refused_by(&["(process ", "let them finish"]);
    rt.block_on(writing.commit()).expect("over");

    let done = destroy();
    assert_eq!(done.code, 0, "{}", done.report);
    for needle in ["every server has read the keys", "destroyed epoch 1"] {
        assert!(done.report.contains(needle), "{needle}: {}", done.report);
    }
}

/// A tenant as production keeps one: its keys in the control database, its
/// rows in a database of its own, 1 live value sealed under epoch 1, and the
/// epoch rotated to 2.
struct OwnDatabase {
    dir: PathBuf,
    control: String,
    own: String,
    master: String,
    pass: String,
    sealed: Vec<u8>,
}

impl OwnDatabase {
    fn new(name: &str) -> OwnDatabase {
        Self::sealed_in(name, true)
    }

    /// Without `own_rows` the tenant has no database of its own: its rows are
    /// in the control database, and it has none.
    fn sealed_in(name: &str, own_rows: bool) -> OwnDatabase {
        use ordo_crypto::{Anchor, KeyProvider, Purpose, SpaceId};
        use ordo_exec::{spacedb, Pool};

        let dir = dir(name);
        let master = dir.join("master.key").display().to_string();
        let _ = std::fs::remove_file(&master);
        let pass = passfile(&dir, "pass", PASS);
        let mut t = OwnDatabase {
            dir,
            control: format!("ordo_rt_keys_{name}_control"),
            own: format!("ordo_rt_keys_{name}_tenant"),
            master,
            pass,
            sealed: Vec::new(),
        };
        let made = deployment::run(
            "keys",
            &args(&[
                "seal-master",
                "--out",
                &t.master,
                "--passphrase-file",
                &t.pass,
            ]),
        );
        assert_eq!(made.code, 0, "{}", made.report);

        let admin = ordo_conformance::Pg {
            db: "postgres".into(),
            ..ordo_conformance::Pg::default()
        };
        for db in [&t.control, &t.own] {
            let _ = admin.exec(&format!("CREATE DATABASE {db}"));
            let pg = ordo_conformance::Pg {
                db: db.clone(),
                ..ordo_conformance::Pg::default()
            };
            for table in [
                "$keycustody",
                "$reseal",
                "$sealedpayload",
                "$spacedb",
                "$artifacts",
                "$activations",
                "$nodes",
                "$migrations",
                "$keyfence",
            ] {
                pg.exec(&format!(r#"DROP TABLE IF EXISTS "{table}""#)).ok();
            }
        }
        let init = t.keys("init", &[]);
        assert_eq!(init.code, 0, "{}", init.report);

        // As `std.space.create` leaves a tenant: the directory in the control
        // database names the tenant's own, and its rows are there.
        let space = SpaceId("acme".into());
        let own = Self::cfg(&t.own);
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        t.sealed = rt.block_on(async {
            let control = Pool::connect(Self::cfg(&t.control)).await.expect("control");
            spacedb::ensure_table(&control).await.expect("$spacedb");
            let to = spacedb::DbAttachment {
                host: own.host.clone(),
                port: own.port,
                user: own.user.clone(),
                db: t.own.clone(),
                credential: "$deployment".into(),
                custody: spacedb::DbCustody::PlatformManaged,
                attached_at: 1,
                attached_by: "user:ada".into(),
            };
            if own_rows {
                spacedb::attach(&control, &space, &to)
                    .await
                    .expect("attached");
            }

            let tenant = Pool::connect(own).await.expect("tenant");
            tenant.ensure_platform_tables().await.expect("tables");
            let p = t.provider();
            let lease = p.release(&space, Purpose::Write, "seed").expect("lease");
            let handle = p.mint_sealed_ref(&lease, 1).expect("handle");
            let sealed = p
                .seal_at(&lease, "orders", "memo", Anchor::Row("ord_1"), b"live")
                .expect("sealed");
            tenant
                .rows(&ordo_crypto::sealed::insert_sql(
                    &space,
                    &handle,
                    1,
                    "orders",
                    "memo",
                    "row:ord_1",
                    "cg_seed",
                    &sealed,
                ))
                .await
                .expect("seeded");
            sealed
        });
        let rotated = t.keys("rotate", &["--reason", "exposure"]);
        assert_eq!(rotated.code, 0, "{}", rotated.report);
        t
    }

    fn cfg(db: &str) -> ordo_exec::PoolConfig {
        ordo_exec::PoolConfig {
            db: db.into(),
            size: 2,
            ..ordo_exec::PoolConfig::from_env()
        }
    }

    fn provider(&self) -> ordo_crypto::LocalKeyProvider {
        let master = ordo_crypto::master::open_sealed_master(
            std::path::Path::new(&self.master),
            PASS.as_bytes(),
        )
        .expect("opens");
        let store = ordo_exec::keystore::PgKeyStore::open(Self::cfg(&self.control)).expect("store");
        ordo_crypto::LocalKeyProvider::from_master(master, Box::new(store))
    }

    fn keys(&self, sub: &str, extra: &[&str]) -> deployment::Outcome {
        let mut v = vec![sub, "--space", "acme", "--as", "user:ada"];
        v.extend(["--db", &self.control, "--master-key-file", &self.master]);
        v.extend(["--passphrase-file", &self.pass]);
        v.extend_from_slice(extra);
        deployment::run("keys", &args(&v))
    }

    /// Record in the tenant's database that it is at the program `source`, and
    /// store that program in the control database.
    fn at_version(&self, rt: &tokio::runtime::Runtime, source: &str) {
        use ordo_exec::{migrate, registry, Pool};
        rt.block_on(async {
            let control = Pool::connect(Self::cfg(&self.control))
                .await
                .expect("control");
            registry::ensure_tables(&control).await.expect("$artifacts");
            let stored = registry::Artifact {
                version: "v_theirs".into(),
                artifact: "{}".into(),
                source: source.into(),
                ddl: String::new(),
                applied_at: ordo_commandlog::Timestamp(1),
                actor: "user:ada".into(),
            };
            registry::store(&control, &stored).await.expect("stored");
            let tenant = Pool::connect(Self::cfg(&self.own)).await.expect("tenant");
            for sql in [
                migrate::MIGRATIONS_DDL,
                "INSERT INTO \"$migrations\" (\"kind\", \"to_version\", \"actor\", \"at\", \
                   \"changes\", \"ddl\", \"phase\") \
                 VALUES ('create', 'v_theirs', 'user:ada', 1, '', '', 'applied')",
            ] {
                tenant.rows(sql).await.expect("a version");
            }
        });
    }

    /// Point the directory at a database that is not there.
    fn is_away(&mut self, rt: &tokio::runtime::Runtime) {
        let gone = format!("{}_gone", self.own);
        rt.block_on(async {
            let control = ordo_exec::Pool::connect(Self::cfg(&self.control)).await;
            let sql = format!("UPDATE \"$spacedb\" SET \"db\" = '{gone}'");
            control.expect("control").rows(&sql).await.expect("moved");
        });
        self.own = gone;
    }

    /// The report names the tenant and its database, and says that nothing in
    /// it was counted.
    fn says_why(&self, report: &str) {
        for needle in [
            "`acme`",
            &self.own,
            "could not be counted",
            "Keep every epoch",
        ] {
            assert!(report.contains(needle), "{needle}: {report}");
        }
    }
}

impl Drop for OwnDatabase {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

/// A tenant's own database that does not answer, or whose version is not
/// known: every command names it and none counts 0 there. `status` calls no
/// epoch destroyable, `rotate` and `reseal` enqueue the pass that is then owed,
/// and `destroy` refuses. The value still opens.
#[test]
fn a_tenants_database_that_cannot_be_counted_keeps_every_epoch() {
    use ordo_crypto::{Anchor, KeyProvider, Purpose, SpaceId};
    let mut t = OwnDatabase::new("own_away");
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    for away in [false, true] {
        if away {
            t.is_away(&rt);
        }
        let status = t.keys("status", &[]);
        assert_eq!(status.code, 0, "{}", status.report);
        assert!(!status.report.contains("destroyable"), "{}", status.report);
        for needle in ["epochs   1, 2", "?", "cannot count the tenant's rows"] {
            assert!(status.report.contains(needle), "{}", status.report);
        }
        t.says_why(&status.report);
        let refused = t.keys("destroy", &["--epoch", "1", "--confirm", "acme:1"]);
        assert_eq!(refused.code, 1, "{}", refused.report);
        assert!(
            refused.report.contains("was not destroyed"),
            "{}",
            refused.report
        );
        t.says_why(&refused.report);
    }
    let rotated = t.keys("rotate", &["--reason", "again"]);
    assert_eq!(rotated.code, 0, "{}", rotated.report);
    assert!(
        rotated.report.contains("rotated  2 -> 3"),
        "{}",
        rotated.report
    );
    assert!(!rotated.report.contains("payloads"), "{}", rotated.report);
    t.says_why(&rotated.report);
    let control = rt
        .block_on(ordo_exec::Pool::connect(OwnDatabase::cfg(&t.control)))
        .expect("control");
    rt.block_on(control.rows(r#"DELETE FROM "$reseal""#))
        .expect("no pass");
    let enqueued = t.keys("reseal", &[]);
    assert_eq!(enqueued.code, 0, "{}", enqueued.report);
    for needle in ["epoch 1: pass enqueued", "epoch 2: pass enqueued"] {
        assert!(enqueued.report.contains(needle), "{}", enqueued.report);
    }
    t.says_why(&enqueued.report);

    let p = t.provider();
    let lease = p
        .release(&SpaceId("acme".into()), Purpose::Read, "check")
        .expect("lease");
    let live = p.open_at(&lease, "orders", "memo", Anchor::Row("ord_1"), &t.sealed);
    assert_eq!(live.expect("the tenant's live value still opens"), b"live");
}

/// Over a tenant's own database: `status` counts it, `destroy` refuses with the
/// count, and once the pass has moved it, waits for a transaction open in that
/// database and destroys the epoch.
#[test]
fn an_epoch_of_a_tenant_with_its_own_database_is_destroyed_once_it_is_empty() {
    use ordo_crypto::SpaceId;
    let t = OwnDatabase::new("own_destroy");
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    t.at_version(&rt, "");
    let standing = |report: &str| {
        let line = report.lines().find(|l| l.starts_with("  1 "));
        line.unwrap_or_else(|| panic!("{report}")).to_string()
    };
    let status = t.keys("status", &[]);
    let line = standing(&status.report);
    assert_eq!(line.split_whitespace().nth(1), Some("1"), "{line}");
    let destroy = |extra: &[&str]| {
        let mut args = vec!["--epoch", "1", "--confirm", "acme:1"];
        args.extend(extra);
        t.keys("destroy", &args)
    };
    let refused = destroy(&[]);
    assert_eq!(refused.code, 1, "{}", refused.report);
    assert!(
        refused.report.contains("1 payloads still under epoch 1"),
        "{}",
        refused.report
    );

    let pool = |db: &str| {
        rt.block_on(ordo_exec::Pool::connect(OwnDatabase::cfg(db)))
            .expect("a pool")
    };
    let (control, own) = (pool(&t.control), pool(&t.own));
    let schema = ordo_schema::build(&ordo_syntax::parse_program("").expect("parses"))
        .expect("an empty schema");
    let (keys, space) = (t.provider(), SpaceId("acme".into()));
    let engine = ordo_exec::reseal::Reseal {
        pool: &control,
        tenant: Some(&own),
        keys: &keys,
        schema: &schema,
        space: &space,
        chunk: 8,
        stores: None,
    };
    let mut steps = Vec::new();
    while steps.last() != Some(&ordo_exec::reseal::Step::Idle) {
        assert!(steps.len() < 20, "{steps:?}");
        steps.push(rt.block_on(engine.step(1)).expect("a step"));
    }
    let status = t.keys("status", &[]);
    assert!(
        standing(&status.report).contains("destroyable"),
        "{}",
        status.report
    );

    let open = rt.block_on(own.begin()).expect("a transaction");
    rt.block_on(open.rows("SELECT 1")).expect("open");
    let held = destroy(&["--no-wait"]);
    assert_eq!(held.code, 1, "{}", held.report);
    assert!(
        held.report.contains(&format!("in `{}`", t.own)),
        "{}",
        held.report
    );
    rt.block_on(open.rollback()).expect("over");

    let gone = destroy(&[]);
    assert_eq!(gone.code, 0, "{}", gone.report);
    let left = rt.block_on(ordo_exec::keystore::epochs(&control, &space));
    assert_eq!(left.expect("epochs"), [2]);
}

/// What Ordo keeps sealed in the control database moves without the tenant's own. `status`
/// counts it by kind beside rows it cannot count, `reseal` enqueues it, and
/// neither calls the old epoch destroyable.
#[test]
fn ordos_own_values_of_a_tenant_with_its_own_database_are_counted_and_resealed() {
    use ordo_crypto::{Anchor, KeyProvider, Purpose, SpaceId};
    let t = OwnDatabase::new("own_kinds");
    let space = SpaceId("acme".into());
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let control = rt
        .block_on(ordo_exec::Pool::connect(OwnDatabase::cfg(&t.control)))
        .expect("control");
    let p = t.provider();
    let lease = p.release(&space, Purpose::Write, "seed").expect("lease");
    let row = Anchor::Row("mail");
    let sealed = p
        .seal_at(&lease, "$secrets", "value", row, b"secret")
        .expect("sealed");
    assert_eq!(ordo_crypto::envelope_epoch(&sealed), Some(2));
    for sql in [
        r#"DROP TABLE IF EXISTS "$secrets""#.to_string(),
        r#"CREATE TABLE "$secrets" ("name" text PRIMARY KEY, "value" bytea NOT NULL)"#.into(),
        format!(
            r#"INSERT INTO "$secrets" VALUES ('mail', '\x{}'::bytea)"#,
            ordo_crypto::hex(&sealed)
        ),
    ] {
        rt.block_on(control.rows(&sql)).expect("a secret");
    }
    let rotated = t.keys("rotate", &["--reason", "again"]);
    assert_eq!(rotated.code, 0, "{}", rotated.report);

    let status = t.keys("status", &[]);
    assert_eq!(status.code, 0, "{}", status.report);
    for needle in ["cannot count", "1 value(s) in `$secrets`"] {
        assert!(status.report.contains(needle), "{}", status.report);
    }
    assert!(!status.report.contains("destroyable"), "{}", status.report);

    // The rotation enqueued a pass already. Without it, `reseal` does.
    rt.block_on(control.rows(r#"DELETE FROM "$reseal""#))
        .expect("no pass");
    let enqueued = t.keys("reseal", &[]);
    assert_eq!(enqueued.code, 0, "{}", enqueued.report);
    for needle in ["epoch 2: pass enqueued (own 1)", "Keep every epoch"] {
        assert!(enqueued.report.contains(needle), "{}", enqueued.report);
    }
    let schema = ordo_schema::build(&ordo_syntax::parse_program("").expect("parses"))
        .expect("an empty schema");
    let rotated = t.provider();
    let engine = ordo_exec::reseal::Reseal {
        pool: &control,
        tenant: None,
        keys: &rotated,
        schema: &schema,
        space: &space,
        chunk: 8,
        stores: None,
    };
    let mut steps = Vec::new();
    while steps.last() != Some(&ordo_exec::reseal::Step::Idle) {
        assert!(steps.len() < 8, "{steps:?}");
        steps.push(rt.block_on(engine.step(1)).expect("a step"));
    }
    assert!(steps.contains(&ordo_exec::reseal::Step::OwnMoved { from_epoch: 2 }));

    let after = t.keys("status", &[]);
    // Moved: the one value is under the current epoch, and none under the old.
    let of_kind: Vec<Vec<&str>> = after
        .report
        .lines()
        .filter(|l| l.contains("value(s) in `$secrets`"))
        .map(|l| l.split_whitespace().take(2).collect())
        .collect();
    assert_eq!(of_kind, [["3", "1"]], "{}", after.report);
    assert!(after.report.contains("cannot count"), "{}", after.report);
    assert!(!after.report.contains("destroyable"), "{}", after.report);
    let refused = t.keys("destroy", &["--epoch", "2", "--confirm", "acme:2"]);
    assert_eq!(refused.code, 1, "{}", refused.report);
}

/// A tenant's sign-in connections are in the tenant's own database. `status`
/// counts them there, in a column of their own, and `destroy` refuses with the
/// table. Counted beside the keys they were 0, and the key was destroyed.
#[test]
fn a_sign_in_connection_in_the_tenants_own_database_keeps_its_epoch() {
    use ordo_host::tenant_providers::{Kind, Settings, TenantProviderStore};
    let t = OwnDatabase::new("own_connection");
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    t.at_version(&rt, "");
    let own = rt
        .block_on(ordo_exec::Pool::connect(OwnDatabase::cfg(&t.own)))
        .expect("the tenant's");
    let settings = Settings {
        kind: Kind::Oidc,
        issuer: Some("https://id.example.com".into()),
        authorize_url: None,
        token_url: None,
        jwks_url: None,
        userinfo_url: None,
        client_id: "ordo".into(),
        scope: "openid".into(),
        display_claims: Vec::new(),
        avatar_claim: None,
        use_email: false,
        subject_claim: "sub".into(),
        email_claim: None,
        email_verified_claim: None,
        role: "member".into(),
    };
    let store = TenantProviderStore::new(std::sync::Arc::new(t.provider()));
    rt.block_on(async {
        own.rows(r#"DROP TABLE IF EXISTS "$tenantconnection""#)
            .await
            .expect("none yet");
        store.ensure(&own, "acme").await.expect("the table");
        store
            .insert(
                &own,
                "acme",
                "okta",
                Kind::Oidc,
                &settings,
                "s",
                "user:ada",
                1,
            )
            .await
            .expect("a connection");
    });
    let rotated = t.keys("rotate", &["--reason", "again"]);
    assert_eq!(rotated.code, 0, "{}", rotated.report);
    assert!(
        rotated.report.contains("connections 1, own 0"),
        "{}",
        rotated.report
    );
    let status = t.keys("status", &[]).report;
    let line = status.lines().find(|l| l.starts_with("  2 "));
    let line = line.unwrap_or_else(|| panic!("{status}"));
    let counts: Vec<&str> = line.split_whitespace().skip(1).take(7).collect();
    assert_eq!(counts, ["0", "0", "0", "0", "0", "1", "0"], "{status}");
    assert!(!line.contains("destroyable"), "{status}");
    let refused = t.keys("destroy", &["--epoch", "2", "--confirm", "acme:2"]);
    assert_eq!(refused.code, 1, "{}", refused.report);
    assert!(
        refused.report.contains("`$tenantconnection`"),
        "{}",
        refused.report
    );
}

/// The fence in a tenant's own database, as the commands leave it. A destroy
/// that a server or a transaction stops lowers what it raised. One that was
/// killed leaves it, `status` says so with the command that clears it, and that
/// command wants the confirmation and lets through no epoch whose key is gone.
#[test]
fn a_fence_is_shown_and_does_not_outlast_a_destroy_that_was_refused() {
    use ordo_crypto::SpaceId;
    use ordo_exec::{keystore, nodes};
    let t = OwnDatabase::new("own_fence");
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    t.at_version(&rt, "");
    let pool = |db: &str| {
        rt.block_on(ordo_exec::Pool::connect(OwnDatabase::cfg(db)))
            .expect("a pool")
    };
    let (control, own) = (pool(&t.control), pool(&t.own));
    let space = SpaceId("acme".into());
    rt.block_on(own.rows("DELETE FROM \"$sealedpayload\""))
        .expect("nothing under it");
    let lowest = || {
        let fence = rt.block_on(keystore::fence_of(&own, &space));
        fence.expect("read").map(|f| f.lowest)
    };
    let destroy = || {
        t.keys(
            "destroy",
            &["--epoch", "1", "--confirm", "acme:1", "--no-wait"],
        )
    };

    // A server that reads the keys and does not know the fence.
    let node = nodes::Node {
        node: "replica-old".into(),
        beat_secs: 600,
        keys_read: Some(ordo_crypto::KeysRead {
            at_ms: u64::MAX >> 1,
            max_age_secs: 300,
        }),
        ..nodes::Node::default()
    };
    rt.block_on(async {
        nodes::ensure_table(&control).await.expect("$nodes");
        nodes::beat(&control, &node).await.expect("a beat");
        let older = "UPDATE \"$nodes\" SET \"fences_at\" = NULL";
        control.rows(older).await.expect("an older Ordo's");
    });
    let refused = destroy();
    assert_eq!(refused.code, 1, "{}", refused.report);
    for needle in ["replica-old: runs an Ordo", "upgrade it or stop it"] {
        assert!(refused.report.contains(needle), "{}", refused.report);
    }
    assert_eq!(lowest(), None, "nothing was raised yet");
    rt.block_on(nodes::beat(&control, &node)).expect("upgraded");

    let open = rt.block_on(own.begin()).expect("a transaction");
    rt.block_on(open.rows("SELECT 1")).expect("open");
    let refused = destroy();
    assert_eq!(refused.code, 1, "{}", refused.report);
    assert!(
        refused.report.contains("may have sealed"),
        "{}",
        refused.report
    );
    assert_eq!(lowest(), Some(1), "it was raised and lowered again");
    rt.block_on(open.rollback()).expect("over");
    let shown = t.keys("status", &[]).report;
    assert!(shown.contains("refuses epochs below 1"), "{shown}");
    assert!(!shown.contains("clear-fence"), "{shown}");

    // A destroy that was killed there. The next one that is refused cannot
    // know that, so it leaves the fence and says so.
    rt.block_on(keystore::raise_fence(&own, &space, 1))
        .expect("raised");
    let open = rt.block_on(own.begin()).expect("a transaction");
    rt.block_on(open.rows("SELECT 1")).expect("open");
    let refused = destroy();
    rt.block_on(open.rollback()).expect("over");
    assert!(refused.report.contains("clear-fence"), "{}", refused.report);
    assert_eq!(lowest(), Some(2));
    let shown = t.keys("status", &[]).report;
    for needle in [
        "refuses epochs below 2",
        "held     by 1 `ordo keys destroy`",
        "epoch 1 is refused",
        "clear-fence",
    ] {
        assert!(shown.contains(needle), "{needle}: {shown}");
    }
    let asked = t.keys("clear-fence", &[]);
    assert_eq!(asked.code, 1, "{}", asked.report);
    assert!(asked.report.contains("--confirm acme"), "{}", asked.report);
    assert_eq!(lowest(), Some(2));
    let cleared = t.keys("clear-fence", &["--confirm", "acme"]);
    assert_eq!(cleared.code, 0, "{}", cleared.report);
    assert_eq!(lowest(), Some(1));
    let shown = t.keys("status", &[]).report;
    assert!(!shown.contains("held "), "{shown}");

    // An answer that no key opens, given to nobody any more, keeps the epoch.
    for sql in [
        ordo_exec::replay_cache::IDEMPOTENCY_DDL,
        "INSERT INTO \"$idempotency\" (\"$space\", \"principal\", \"op\", \"key\", \
           \"fingerprint\", \"state\", \"response\", \"reserved_at\", \"stored_at\") \
         VALUES ('acme', 'ada', 'op', 'k', 'f', 'done', \
           decode('01' || repeat('00', 60), 'hex'), now(), now() - interval '2 days')",
    ] {
        rt.block_on(own.rows(sql)).expect("an answer");
    }
    let shown = t.keys("status", &[]).report;
    for needle in [
        "1 answer(s) in `$idempotency` that no key opens",
        "1 of them past the 24 h",
    ] {
        assert!(shown.contains(needle), "{needle}: {shown}");
    }

    // One of an earlier Ordo, whose row was hashed since. It is sound.
    rt.block_on(own.rows("UPDATE \"$idempotency\" SET \"key_version\" = 1, \"stored_at\" = now()"))
        .expect("an earlier answer");
    let shown = t.keys("status", &[]).report;
    for needle in [
        "1 answer(s) in `$idempotency` from before this Ordo stored request keys as hashes",
        "They are sound",
        "at most 24 h after they were stored (ORDO_IDEMPOTENCY_WINDOW_SECS",
    ] {
        assert!(shown.contains(needle), "{needle}: {shown}");
    }
    assert!(!shown.contains("no key opens"), "{shown}");
    let refused = destroy();
    assert_eq!(refused.code, 1, "{}", refused.report);
    for needle in [
        "refused: 1 answers still under epoch 1",
        "sound ones from before this Ordo stored request keys as hashes",
        "more than `ORDO_IDEMPOTENCY_WINDOW_SECS` (24 h as this command is set)",
    ] {
        assert!(
            refused.report.contains(needle),
            "{needle}: {}",
            refused.report
        );
    }
    rt.block_on(own.rows("DELETE FROM \"$idempotency\""))
        .expect("deleted");

    let gone = destroy();
    assert_eq!(gone.code, 0, "{}", gone.report);
    let again = t.keys("clear-fence", &["--confirm", "acme"]);
    assert!(
        again.report.contains("nothing to clear"),
        "{}",
        again.report
    );
    assert_eq!(lowest(), Some(2), "its key is gone");
}

/// The 2 waits of `destroy` over a tenant's own database, against a server that
/// writes its row as every server does and a write that sealed before the
/// rotation. It waits for the server to have read the keys and to say so, then
/// for the write to be over, and then counts what that write stored.
#[test]
fn destroy_waits_for_a_server_and_then_for_a_write_in_the_tenants_database() {
    use ordo_crypto::{Anchor, KeyProvider, Purpose, SpaceId};
    use ordo_exec::keystore::{self, Freshness, PgKeyStore};
    use ordo_host::node_status::NodeStatus;
    use std::time::Duration;
    let t = OwnDatabase::new("own_waits");
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    t.at_version(&rt, "");
    let pool = |db: &str| {
        rt.block_on(ordo_exec::Pool::connect(OwnDatabase::cfg(db)))
            .expect("a pool")
    };
    let (control, own) = (pool(&t.control), pool(&t.own));
    let space = SpaceId("acme".into());
    rt.block_on(own.rows("DELETE FROM \"$sealedpayload\""))
        .expect("nothing under it");

    // A server. It hears no notice here, so it reads the keys at its refresh.
    let fresh = Freshness {
        refresh_every: Duration::from_secs(1),
        max_age: Duration::from_secs(3600),
    };
    let master =
        ordo_crypto::master::open_sealed_master(std::path::Path::new(&t.master), PASS.as_bytes())
            .expect("opens");
    let store = PgKeyStore::open_fresh(OwnDatabase::cfg(&t.control), fresh).expect("store");
    let keys: std::sync::Arc<dyn KeyProvider> = std::sync::Arc::new(
        ordo_crypto::LocalKeyProvider::from_master(master, Box::new(store)),
    );
    let lease = keys
        .release(&space, Purpose::Write, "a write")
        .expect("lease");
    let beat = Duration::from_secs(1);
    let server = NodeStatus::new(control.clone(), "replica-real".into(), beat);
    server.seals_with(
        keys.clone(),
        std::sync::Arc::new(ordo_host::metrics::Metrics::new()),
    );
    rt.block_on(async {
        ordo_exec::nodes::ensure_table(&control)
            .await
            .expect("$nodes");
        server.write().await;
    });

    // Its write, under way when the epoch is replaced.
    let writing = rt.block_on(own.begin()).expect("a transaction");
    rt.block_on(writing.rows("SELECT 1")).expect("open");
    let sealed = keys
        .seal_at(&lease, "orders", "memo", Anchor::Row("ord_2"), b"late")
        .expect("sealed");
    assert_eq!(ordo_crypto::envelope_epoch(&sealed), Some(2));
    let handle = keys.mint_sealed_ref(&lease, 1).expect("handle");
    rt.block_on(writing.rows(&ordo_crypto::sealed::insert_sql(
        &space,
        &handle,
        2,
        "orders",
        "memo",
        "row:ord_2",
        "cg_late",
        &sealed,
    )))
    .expect("stored, and not committed");
    let rotated = t.keys("rotate", &["--reason", "again"]);
    assert_eq!(rotated.code, 0, "{}", rotated.report);

    let destroy = |wait: &'static [&'static str]| {
        let mut args = vec!["--epoch", "2", "--confirm", "acme:2"];
        args.extend(wait);
        t.keys("destroy", &args)
    };
    let refused = destroy(&["--no-wait"]);
    assert_eq!(refused.code, 1, "{}", refused.report);
    for needle in ["replica-real: last read the keys", "nothing was destroyed"] {
        assert!(refused.report.contains(needle), "{}", refused.report);
    }
    let fence = || rt.block_on(keystore::fence_of(&own, &space)).expect("read");
    assert!(fence().is_none(), "the servers come first");

    let heartbeat = {
        let _in = rt.enter();
        server.spawn_heartbeat()
    };
    let until = |what: &str, done: &dyn Fn() -> bool| {
        let started = std::time::Instant::now();
        while !done() {
            assert!(started.elapsed().as_secs() < 30, "never: {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let held = std::thread::scope(|scope| {
        let destroying = scope.spawn(|| destroy(&["--wait-secs", "60"]));
        until("the fence is raised", &|| fence().is_some());
        std::thread::sleep(Duration::from_secs(1));
        assert!(!destroying.is_finished(), "the write is not over");
        rt.block_on(writing.commit()).expect("over");
        destroying.join().expect("it ends")
    });
    assert_eq!(held.code, 1, "{}", held.report);
    assert!(
        held.report.contains("1 payloads still under epoch 2"),
        "{}",
        held.report
    );
    let opened = t.provider();
    let read = opened
        .release(&space, Purpose::Read, "check")
        .expect("lease");
    let late = opened.open_at(&read, "orders", "memo", Anchor::Row("ord_2"), &sealed);
    assert_eq!(late.expect("its key is there"), b"late");

    rt.block_on(own.rows("DELETE FROM \"$sealedpayload\""))
        .expect("nothing under it");
    let gone = destroy(&["--wait-secs", "60"]);
    assert_eq!(gone.code, 0, "{}", gone.report);
    heartbeat.abort();

    // Gone from `$nodes`, so nothing waits for it, and it seals nothing.
    rt.block_on(server.leave());
    let lease = keys.release(&space, Purpose::Write, "late").expect("lease");
    let after = keys.seal_at(&lease, "orders", "memo", Anchor::Row("ord_3"), b"x");
    assert!(after.is_err_and(|e| e.is_busy()));
}

/// `status` and `rotate` of a space whose rows are here say how many of Ordo's
/// own values are under the old epoch, by table. `status` called the epoch
/// destroyable over them.
#[test]
fn status_and_rotate_count_what_ordo_keeps_by_kind() {
    use ordo_crypto::{Anchor, KeyProvider, Purpose, SpaceId};
    let t = OwnDatabase::sealed_in("kinds", false);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let control = rt
        .block_on(ordo_exec::Pool::connect(OwnDatabase::cfg(&t.control)))
        .expect("control");
    let p = t.provider();
    let lease = p
        .release(&SpaceId("acme".into()), Purpose::Write, "seed")
        .expect("lease");
    let sealed = p
        .seal_at(&lease, "$secrets", "value", Anchor::Row("mail"), b"v")
        .expect("sealed");
    for sql in [
        r#"DROP TABLE IF EXISTS "$secrets""#.to_string(),
        r#"CREATE TABLE "$secrets" ("name" text PRIMARY KEY, "value" bytea NOT NULL)"#.into(),
        format!(
            r#"INSERT INTO "$secrets" VALUES ('mail', '\x{}'::bytea)"#,
            ordo_crypto::hex(&sealed)
        ),
    ] {
        rt.block_on(control.rows(&sql)).expect("a secret");
    }
    let rotated = t.keys("rotate", &["--reason", "again"]);
    assert_eq!(rotated.code, 0, "{}", rotated.report);
    let status = t.keys("status", &[]);
    assert_eq!(status.code, 0, "{}", status.report);
    for report in [&rotated.report, &status.report] {
        assert!(report.contains("1 value(s) in `$secrets`"), "{report}");
    }
    let standing = |epoch: &str| {
        let line = status.report.lines().find(|l| l.starts_with(epoch));
        line.unwrap_or_else(|| panic!("{}", status.report))
            .to_string()
    };
    assert!(
        !standing("  2 ").contains("destroyable"),
        "{}",
        standing("  2 ")
    );
    // Nothing is under the first, and all of it was counted.
    assert!(
        standing("  1 ").contains("destroyable"),
        "{}",
        standing("  1 ")
    );
}

/// A value no key opens is named by table and row, never by what is in it, with
/// what to do about it. So is a column of plain bytes that a version let go and
/// that begins like a sealed one: it was called a sealed column.
#[test]
fn what_keeps_an_epoch_is_named_with_the_way_out() {
    let t = OwnDatabase::sealed_in("named", false);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let control = rt
        .block_on(ordo_exec::Pool::connect(OwnDatabase::cfg(&t.control)))
        .expect("control");
    let run = |sql: &str| rt.block_on(control.rows(sql)).expect("runs");
    run(r#"DROP TABLE IF EXISTS "$secrets", "notes""#);
    run(r#"CREATE TABLE "$secrets" ("name" text PRIMARY KEY, "value" bytea NOT NULL)"#);
    run(r#"INSERT INTO "$secrets" VALUES ('mail', '\x01c0ffee'::bytea)"#);
    let destroy = || t.keys("destroy", &["--epoch", "1", "--confirm", "acme:1"]);
    for report in [t.keys("status", &[]).report, destroy().report] {
        for needle in ["`$secrets` (row `mail`)", "std.deployment.setSecret"] {
            assert!(report.contains(needle), "{needle}: {report}");
        }
        assert!(!report.contains("c0ffee"), "{report}");
    }

    run(r#"DELETE FROM "$secrets""#);
    run(r#"CREATE TABLE "notes" ("$space" text, "id" text, "old" bytea)"#);
    // As long as a sealed value, which plain bytes may be.
    let bytes = "c0ffee".repeat(ordo_crypto::MIN_ENVELOPE);
    run(&format!(
        r#"INSERT INTO "notes" VALUES ('acme', 'n1', '\x01{bytes}'::bytea)"#
    ));
    for report in [t.keys("status", &[]).report, destroy().report] {
        for needle in [
            "`notes`.`old` begin with the number of epoch 1",
            "plain bytes",
        ] {
            assert!(report.contains(needle), "{needle}: {report}");
        }
        assert!(!report.contains("sealed column"), "{report}");
    }
    run(r#"DROP TABLE "notes""#);
}

/// `status` without a space says which spaces have a pass that is blocked, and
/// which one still open. It takes no master key.
#[test]
fn status_without_a_space_names_the_blocked_ones() {
    let t = OwnDatabase::sealed_in("all", false);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let control = rt
        .block_on(ordo_exec::Pool::connect(OwnDatabase::cfg(&t.control)))
        .expect("control");
    let run = |sql: &str| rt.block_on(control.rows(sql)).expect("runs");
    let all = || {
        let flags = ["status", "--as", "user:ada", "--db", &t.control];
        let said = deployment::run("keys", &args(&flags));
        assert_eq!(said.code, 0, "{}", said.report);
        said.report
    };
    // `acme` was rotated by the setup, and no server runs.
    run(
        r#"INSERT INTO "$reseal" ("space", "from_epoch", "to_epoch", "population", "state",
           "reason", "started_at", "advanced_at")
           VALUES ('birch', 1, 2, 'own', 'blocked', 'test', 1, 1),
                  ('cedar', 1, 2, 'own', 'blocked', 'test', 1, 1),
                  ('dune', 1, 2, 'own', 'done', 'test', 1, 1)"#,
    );
    let report = all();
    for needle in ["2 space(s): birch, cedar", "1 space(s): acme"] {
        assert!(report.contains(needle), "{needle}: {report}");
    }
    assert!(!report.contains("dune"), "{report}");
    run(r#"DELETE FROM "$reseal""#);
    assert!(all().contains("blocked  0 space(s)"));
}

// ── seal-master --from-env ───────────────────────────────────────────────
//
// A deployment that ran on `ORDO_KEY_PROVIDER=local` moves to `sealed-master`
// with the key it already has (owner, `the-live-deployment-stopped-starting-
// after`, ask 1). These run the `ordo` binary, so each case owns its
// ORDO_MASTER_KEY and none can see another's.

/// The value a deployment ran on, and the words it must never print.
const LIVE_SECRET: &str = "a-live-deployment-master-key-value";

/// `ordo keys seal-master --from-env ...` with ORDO_MASTER_KEY as given
/// (`None` unsets it). Returns the exit code and both streams.
fn seal_from_env(out: &std::path::Path, pass: &str, secret: Option<&str>) -> (i32, String) {
    let mut c = support::ordo();
    c.args([
        "keys",
        "seal-master",
        "--from-env",
        "--out",
        &out.display().to_string(),
        "--passphrase-file",
        pass,
        "--key-id",
        "live-1",
    ]);
    c.env_remove("ORDO_MASTER_KEY_FILE");
    match secret {
        Some(s) => c.env("ORDO_MASTER_KEY", s),
        None => c.env_remove("ORDO_MASTER_KEY"),
    };
    let o = c.output().expect("runs ordo");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    (o.status.code().unwrap_or(-1), text)
}

/// The sealed file holds the bytes the env provider derives from the same
/// variable: byte equality, and the report says where the key came from
/// without printing it.
#[test]
fn seal_master_from_env_seals_the_running_key() {
    let d = dir("from-env");
    let master = d.join("master.key");
    let _ = std::fs::remove_file(&master);
    let pass = passfile(&d, "pass", PASS);

    let (code, report) = seal_from_env(&master, &pass, Some(LIVE_SECRET));
    assert_eq!(code, 0, "{report}");
    assert!(report.contains("key-id  live-1"), "{report}");
    assert!(report.contains("source  ORDO_MASTER_KEY"), "{report}");
    assert!(!report.contains(LIVE_SECRET), "{report}");
    assert!(report.contains("no escrow"), "{report}");

    let sealed = ordo_crypto::master::open_sealed_master(&master, PASS.as_bytes()).expect("opens");
    assert_eq!(
        sealed,
        ordo_crypto::master::derive_from_secret(LIVE_SECRET.as_bytes()),
        "the sealed file must hold the key the env provider derives, not a fresh one"
    );
    assert_ne!(sealed.as_slice(), LIVE_SECRET.as_bytes());
}

/// A `sealed-master` provider over the file opens what the env provider
/// sealed: the migration re-wraps nothing.
#[test]
fn a_sealed_master_from_env_opens_what_the_env_provider_sealed() {
    use ordo_crypto::{Anchor, KeyProvider, LocalKeyProvider, Purpose, SpaceId};

    let d = dir("from-env-roundtrip");
    let master = d.join("master.key");
    let _ = std::fs::remove_file(&master);
    let pass = passfile(&d, "pass", PASS);
    let (code, report) = seal_from_env(&master, &pass, Some(LIVE_SECRET));
    assert_eq!(code, 0, "{report}");

    // The deployment as it ran: the `local` provider over the variable.
    let space = SpaceId("acme".into());
    let store = SharedStore::default();
    let before = LocalKeyProvider::new(LIVE_SECRET.as_bytes(), Box::new(store.clone()));
    before.create_space(&space).expect("custody");
    let lease = before
        .release(&space, Purpose::Write, "from-env")
        .expect("lease");
    let sealed = before
        .seal_at(
            &lease,
            "orders",
            "memo",
            Anchor::Row("r1"),
            b"kept across the move",
        )
        .expect("sealed");

    // The deployment after the move: `sealed-master` over the file, same
    // `$keycustody` rows, nothing re-wrapped.
    let after = LocalKeyProvider::from_master(
        ordo_crypto::master::open_sealed_master(&master, PASS.as_bytes()).expect("opens"),
        Box::new(store.clone()),
    );
    let read = after
        .release(&space, Purpose::Read, "from-env")
        .expect("lease");
    assert_eq!(
        after
            .open_at(&read, "orders", "memo", Anchor::Row("r1"), &sealed)
            .expect("the same master opens it"),
        b"kept across the move"
    );
}

/// No variable, or one too short to be a key: refused by name, and no file
/// is written.
#[test]
fn seal_master_from_env_refuses_an_unset_or_short_variable() {
    let d = dir("from-env-unset");
    let pass = passfile(&d, "pass", PASS);

    let unset = d.join("unset.key");
    let (code, report) = seal_from_env(&unset, &pass, None);
    assert_ne!(code, 0, "{report}");
    assert!(report.contains("ORDO_MASTER_KEY"), "{report}");
    assert!(report.contains("--from-env"), "{report}");
    assert!(!unset.exists(), "a refused ceremony wrote a file");

    let short = d.join("short.key");
    let (code, report) = seal_from_env(&short, &pass, Some("short"));
    assert_ne!(code, 0, "{report}");
    assert!(report.contains("ORDO_MASTER_KEY"), "{report}");
    assert!(!short.exists(), "a refused ceremony wrote a file");
}

/// A shareable in-memory store, so two providers can be pointed at the same
/// wrapped rows: the only way to ask "are these two masters the same"
/// without a provider handing its master out.
#[derive(Default, Clone)]
struct SharedStore(std::sync::Arc<ordo_crypto::MemoryKeyStore>);

impl ordo_crypto::WrappedKeyStore for SharedStore {
    fn smk(&self, s: &ordo_crypto::SpaceId) -> Result<Option<Vec<u8>>, ordo_crypto::KeyError> {
        self.0.smk(s)
    }
    fn mint(
        &self,
        s: &ordo_crypto::SpaceId,
        smk: &[u8],
        dek: &[u8],
    ) -> Result<bool, ordo_crypto::KeyError> {
        self.0.mint(s, smk, dek)
    }
    fn deks(&self, s: &ordo_crypto::SpaceId) -> Result<Vec<(u8, Vec<u8>)>, ordo_crypto::KeyError> {
        self.0.deks(s)
    }
    fn add_dek(
        &self,
        s: &ordo_crypto::SpaceId,
        e: u8,
        w: &[u8],
    ) -> Result<bool, ordo_crypto::KeyError> {
        self.0.add_dek(s, e, w)
    }
    fn drop_dek(&self, s: &ordo_crypto::SpaceId, e: u8) -> Result<(), ordo_crypto::KeyError> {
        self.0.drop_dek(s, e)
    }
    fn drop_space(&self, s: &ordo_crypto::SpaceId) -> Result<(), ordo_crypto::KeyError> {
        self.0.drop_space(s)
    }
}
