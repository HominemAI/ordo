//! R2c — `PgKeyStore`: `LocalKeyProvider` over Postgres.
//!
//! The properties `plan-runtime.md` §2.4's done-when names: custody boots
//! over Postgres, seals and opens **across a process restart**, and
//! `drop_space` removes an SMK and every DEK under it in one act.
//!
//! "Across a process restart" is simulated the only way a test can and the
//! only way that means anything: the store, the provider, and every byte of
//! in-memory cache are **dropped**, and a second store is opened against
//! the same database with the same master key. Nothing survives except the
//! rows, which is exactly the claim.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use ordo_crypto::{KeyError, KeyProvider, LocalKeyProvider, Purpose, SpaceId, WrappedKeyStore};
use ordo_exec::keystore::{self, PgKeyStore};
use ordo_exec::{Pool, PoolConfig};

const MASTER: &[u8] = b"an-operator-master-key-for-r2c-tests";

fn cfg(db: &str) -> PoolConfig {
    PoolConfig {
        db: db.to_string(),
        size: 2,
        ..PoolConfig::from_env()
    }
}

/// A database of this test's own, with `$keycustody` in it.
async fn prepared(db: &str) -> Pool {
    let admin = Pool::connect(cfg("postgres")).await.expect("admin pool");
    // `CREATE DATABASE` fails if it exists, which is the ordinary case on a
    // rerun. Nothing else in this suite depends on it having been new.
    let _ = admin.rows(&format!("CREATE DATABASE {db}")).await;
    let pool = Pool::connect(cfg(db)).await.expect("pool boots");
    pool.rows(r#"DROP TABLE IF EXISTS "$keycustody""#)
        .await
        .expect("clean");
    keystore::ensure_tables(&pool).await.expect("custody table");
    pool
}

fn store(db: &str) -> PgKeyStore {
    PgKeyStore::open(cfg(db)).expect("the store opens")
}

/// How many wrapped keys the table holds for a space.
async fn rows_for(pool: &Pool, space: &str) -> i64 {
    pool.rows(&format!(
        r#"SELECT count(*) FROM "$keycustody" WHERE "space" = '{space}'"#
    ))
    .await
    .expect("count")[0][0]
        .as_deref()
        .expect("a count is never null")
        .parse()
        .expect("a count is a number")
}

/// Custody survives the process. Seal in one, open in the next.
#[tokio::test(flavor = "multi_thread")]
async fn custody_seals_in_one_process_and_opens_in_the_next() {
    const DB: &str = "ordo_rt_keystore_restart";
    let pool = prepared(DB).await;
    let space = SpaceId("acme".into());

    // Process one: provision, then seal.
    let sealed = {
        let p = LocalKeyProvider::new(MASTER, Box::new(store(DB)));
        p.create_space(&space).expect("custody minted");
        let lease = p.release(&space, Purpose::Write, "r2c").expect("lease");
        p.seal_at(
            &lease,
            "customers",
            "email",
            ordo_crypto::Anchor::Row("r1"),
            b"ada@example.com",
        )
        .expect("sealed")
    };
    // Everything the first process held is gone — the store, its cache, its
    // connection, and the unwrapped master.

    // Process two: the same master over the same database, nothing else
    // shared.
    let p = LocalKeyProvider::new(MASTER, Box::new(store(DB)));
    let lease = p
        .release(&space, Purpose::Read, "r2c")
        .expect("custody was found, not re-minted");
    assert_eq!(
        p.open_at(
            &lease,
            "customers",
            "email",
            ordo_crypto::Anchor::Row("r1"),
            &sealed
        )
        .expect("the envelope opens under the restored custody"),
        b"ada@example.com",
    );

    // And the blind index — SMK-derived, so it is the sharper test of the
    // same fact: a digest computed in the second process must address the
    // row the first one wrote.
    let first = LocalKeyProvider::new(MASTER, Box::new(store(DB)))
        .blind_index(
            &space,
            "customers",
            "email",
            ordo_crypto::BlindValue::Text("ada@example.com"),
        )
        .expect("digest");
    let second = p
        .blind_index(
            &space,
            "customers",
            "email",
            ordo_crypto::BlindValue::Text("ada@example.com"),
        )
        .expect("digest");
    assert_eq!(first, second, "the SMK did not survive the restart");

    // Only *wrapped* material reached the table, and the shape says so: a
    // key is 32 bytes, an envelope is longer — nonce, ciphertext and tag.
    // A row that was exactly 32 bytes would be a key somebody stored raw
    // in a table that goes into the backup.
    let rows = pool
        .rows(r#"SELECT min(octet_length("wrapped")) FROM "$keycustody""#)
        .await
        .expect("scan");
    let shortest: usize = rows[0][0].as_deref().expect("rows").parse().expect("len");
    assert!(
        shortest > 32,
        "a {shortest}-byte row is unwrapped key material"
    );
}

/// A different master opens nothing, and says so indistinctly.
#[tokio::test(flavor = "multi_thread")]
async fn a_different_master_key_unwraps_nothing() {
    const DB: &str = "ordo_rt_keystore_master";
    prepared(DB).await;
    let space = SpaceId("acme".into());

    let p = LocalKeyProvider::new(MASTER, Box::new(store(DB)));
    p.create_space(&space).expect("custody minted");
    let lease = p.release(&space, Purpose::Write, "r2c").expect("lease");
    let sealed = p
        .seal_at(
            &lease,
            "orders",
            "memo",
            ordo_crypto::Anchor::Row("r1"),
            b"secret",
        )
        .expect("sealed");

    // The wrapped rows are there and are readable; what is not there is the
    // key that unwraps them. This is the whole point of storing only
    // wrapped material.
    let wrong = LocalKeyProvider::new(b"a-different-operator-master-key", Box::new(store(DB)));
    let lease = wrong
        .release(&space, Purpose::Read, "r2c")
        .expect("the SPACE exists — that is not the secret");
    let refused = wrong.open_at(
        &lease,
        "orders",
        "memo",
        ordo_crypto::Anchor::Row("r1"),
        &sealed,
    );
    assert!(
        matches!(refused, Err(KeyError::Seal)),
        "the wrong master opened a sealed value: {refused:?}"
    );
}

/// `drop_space` takes the SMK and every DEK under it, in one statement.
#[tokio::test(flavor = "multi_thread")]
async fn dropping_a_space_takes_its_smk_and_every_epoch_at_once() {
    const DB: &str = "ordo_rt_keystore_drop";
    let pool = prepared(DB).await;
    let (a, b) = (SpaceId("acme".into()), SpaceId("beta".into()));

    let p = LocalKeyProvider::new(MASTER, Box::new(store(DB)));
    for s in [&a, &b] {
        p.create_space(s).expect("custody minted");
    }
    // Three epochs, so "every DEK under it" is a claim with more than one
    // row behind it.
    assert_eq!(p.rotate(&a, "test").expect("rotate"), 2);
    assert_eq!(p.rotate(&a, "test").expect("rotate"), 3);

    assert_eq!(rows_for(&pool, "acme").await, 4, "one SMK and three DEKs");

    p.destroy_space(&a).expect("erased");

    assert_eq!(
        rows_for(&pool, "acme").await,
        0,
        "erasure left rows behind — partial crypto-erasure is not erasure"
    );
    // The neighbouring space is untouched: `drop_space` is scoped by the
    // space, and a `DELETE` that took the wrong rows would be the worst
    // possible bug in this file.
    assert_eq!(rows_for(&pool, "beta").await, 2, "its SMK and epoch 1");

    // And it is gone for the next process too, not only for this cache.
    let next = LocalKeyProvider::new(MASTER, Box::new(store(DB)));
    assert!(
        matches!(
            next.release(&a, Purpose::Read, "r2c"),
            Err(KeyError::UnknownSpace)
        ),
        "an erased space came back on restart"
    );
    next.release(&b, Purpose::Read, "r2c")
        .expect("the neighbour still has custody");
}

/// `ordo keys init` has not been run: the store says which command is
/// missing rather than reporting an empty custody table.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_custody_table_names_the_command_that_creates_it() {
    const DB: &str = "ordo_rt_keystore_uninit";
    let pool = prepared(DB).await;
    pool.rows(r#"DROP TABLE "$keycustody""#)
        .await
        .expect("dropped");

    let refused = PgKeyStore::open(cfg(DB));
    let Err(KeyError::Store(text)) = refused else {
        panic!("a store with no table must refuse");
    };
    assert!(
        text.reason().contains("ordo keys init"),
        "the refusal does not name the remedy: {text}"
    );
}

/// A second process's `ordo keys init` is visible without a restart.
///
/// The cache is loaded at `open`, so a space provisioned afterwards is a
/// miss — and a miss for an SMK is looked up rather than answered from a
/// snapshot, because "no custody for that space" is a refusal an operator
/// would otherwise have to restart their way out of.
#[tokio::test(flavor = "multi_thread")]
async fn custody_provisioned_by_another_process_is_found_without_a_restart() {
    const DB: &str = "ordo_rt_keystore_late";
    prepared(DB).await;
    let space = SpaceId("acme".into());

    // The serving process, opened before the space exists.
    let serving = LocalKeyProvider::new(MASTER, Box::new(store(DB)));
    assert!(matches!(
        serving.release(&space, Purpose::Read, "r2c"),
        Err(KeyError::UnknownSpace)
    ));

    // The operator, in another process.
    LocalKeyProvider::new(MASTER, Box::new(store(DB)))
        .create_space(&space)
        .expect("custody minted");

    // And the serving process finds it, including the epoch — an SMK
    // without its DEKs would be custody that cannot seal.
    let lease = serving
        .release(&space, Purpose::Write, "r2c")
        .expect("the late provision is visible");
    assert_eq!(serving.current_epoch(&space).expect("epoch"), 1);
    let sealed = serving
        .seal_at(
            &lease,
            "orders",
            "memo",
            ordo_crypto::Anchor::Row("r1"),
            b"late",
        )
        .expect("seal");
    let read = serving
        .release(&space, Purpose::Read, "r2c")
        .expect("lease");
    assert_eq!(
        serving
            .open_at(
                &read,
                "orders",
                "memo",
                ordo_crypto::Anchor::Row("r1"),
                &sealed
            )
            .expect("open"),
        b"late"
    );
}

/// The epoch of a space another process made is found when it is the
/// FIRST question asked. `Spaces::resolve` asks `current_epoch` before
/// anything calls `release`, and it reads only the DEKs. Answered from the
/// cache, a replica that served no request for a tenant made on another
/// replica refused every routine run for it with "no key custody"
/// (notes v2's two-server reminder test, 2026-10-31).
#[tokio::test(flavor = "multi_thread")]
async fn the_epoch_of_a_space_made_by_another_process_is_found_first() {
    const DB: &str = "ordo_rt_keystore_late_epoch";
    prepared(DB).await;
    let space = SpaceId("acme".into());

    let serving = LocalKeyProvider::new(MASTER, Box::new(store(DB)));
    assert!(matches!(
        serving.current_epoch(&space),
        Err(KeyError::UnknownSpace)
    ));

    LocalKeyProvider::new(MASTER, Box::new(store(DB)))
        .create_space(&space)
        .expect("custody minted");

    assert_eq!(
        serving
            .current_epoch(&space)
            .expect("the late provision's epoch is visible"),
        1
    );
    serving
        .release(&space, Purpose::Write, "r2c")
        .expect("and its keys");
}

/// The store is a `WrappedKeyStore` like the in-memory one, and the two are
/// substitutable — including the one method whose contract is about
/// atomicity rather than about values.
#[tokio::test(flavor = "multi_thread")]
async fn the_store_answers_the_trait_the_way_the_memory_one_does() {
    const DB: &str = "ordo_rt_keystore_trait";
    prepared(DB).await;
    let space = SpaceId("acme".into());

    let pg = store(DB);
    let mem = ordo_crypto::MemoryKeyStore::new();
    for s in [&pg as &dyn WrappedKeyStore, &mem as &dyn WrappedKeyStore] {
        assert_eq!(s.smk(&space).expect("smk"), None);
        assert!(!s.add_dek(&space, 1, b"no-smk").expect("add"), "no SMK");
        assert!(s
            .mint(&space, b"wrapped-smk", b"wrapped-dek-1")
            .expect("mint"));
        assert!(!s.mint(&space, b"other", b"other").expect("mint"), "once");
        assert_eq!(s.smk(&space).expect("smk"), Some(b"wrapped-smk".to_vec()));
        assert!(s.add_dek(&space, 2, b"wrapped-dek-2").expect("add"));
        assert!(!s.add_dek(&space, 2, b"other").expect("add"), "once");
        assert_eq!(
            s.deks(&space).expect("deks"),
            vec![
                (1u8, b"wrapped-dek-1".to_vec()),
                (2u8, b"wrapped-dek-2".to_vec())
            ],
            "DEKs come back by ascending epoch"
        );
        s.drop_dek(&space, 1).expect("drop");
        assert_eq!(
            s.deks(&space).expect("deks"),
            vec![(2u8, b"wrapped-dek-2".to_vec())]
        );
        s.drop_space(&space).expect("drop");
        assert_eq!(s.smk(&space).expect("smk"), None);
        assert!(s.deks(&space).expect("deks").is_empty());
        assert!(!s.add_dek(&space, 3, b"late").expect("add"), "erased");
    }
}

// ── custody is minted once (2026-12-30) ──────────────────────────────────
//
// `crates/ordo-crypto/tests/custody_mint_once.rs` states the property over
// the in-memory store. These hold it over two `PgKeyStore`s, each with a
// cache of its own: two replicas, or a replica and a command.

fn provider(db: &str) -> LocalKeyProvider {
    LocalKeyProvider::new(MASTER, Box::new(store(db)))
}

fn seal(p: &LocalKeyProvider, space: &SpaceId, value: &[u8]) -> Vec<u8> {
    let lease = p.release(space, Purpose::Write, "once").expect("lease");
    p.seal_at(
        &lease,
        "note",
        "body",
        ordo_crypto::Anchor::Row("r1"),
        value,
    )
    .expect("sealed")
}

fn open(p: &LocalKeyProvider, space: &SpaceId, sealed: &[u8]) -> Result<Vec<u8>, KeyError> {
    let lease = p.release(space, Purpose::Read, "once").expect("lease");
    p.open_at(
        &lease,
        "note",
        "body",
        ordo_crypto::Anchor::Row("r1"),
        sealed,
    )
}

/// Open with a provider that starts from the rows alone.
fn open_afresh(db: &str, space: &SpaceId, sealed: &[u8]) -> Result<Vec<u8>, KeyError> {
    open(&provider(db), space, sealed)
}

/// What runs between a store's first look for an SMK and its answer.
type Between = std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>;

/// A `PgKeyStore` whose first miss answers only after another store has
/// minted.
struct Overtaken {
    inner: PgKeyStore,
    between: Between,
}

impl WrappedKeyStore for Overtaken {
    fn smk(&self, s: &SpaceId) -> Result<Option<Vec<u8>>, KeyError> {
        let found = self.inner.smk(s)?;
        if found.is_none() {
            let run = self.between.lock().expect("between").take();
            if let Some(run) = run {
                run();
            }
        }
        Ok(found)
    }
    fn mint(&self, s: &SpaceId, smk: &[u8], dek: &[u8]) -> Result<bool, KeyError> {
        self.inner.mint(s, smk, dek)
    }
    fn deks(&self, s: &SpaceId) -> Result<Vec<(u8, Vec<u8>)>, KeyError> {
        self.inner.deks(s)
    }
    fn add_dek(&self, s: &SpaceId, e: u8, w: &[u8]) -> Result<bool, KeyError> {
        self.inner.add_dek(s, e, w)
    }
    fn drop_dek(&self, s: &SpaceId, e: u8) -> Result<(), KeyError> {
        self.inner.drop_dek(s, e)
    }
    fn drop_space(&self, s: &SpaceId) -> Result<(), KeyError> {
        self.inner.drop_space(s)
    }
}

/// Another store mints and seals between this one's look and its write.
#[tokio::test(flavor = "multi_thread")]
async fn a_mint_overtaken_by_another_store_keeps_its_keys() {
    const DB: &str = "ordo_rt_keystore_overtaken";
    let pool = prepared(DB).await;
    let space = SpaceId("acme".into());

    let (tx, rx) = std::sync::mpsc::channel();
    let (winner, theirs) = (provider(DB), space.clone());
    let loser = LocalKeyProvider::new(
        MASTER,
        Box::new(Overtaken {
            inner: store(DB),
            between: std::sync::Mutex::new(Some(Box::new(move || {
                winner.create_space(&theirs).expect("the winner mints");
                tx.send(seal(&winner, &theirs, b"first")).expect("sent");
            }))),
        }),
    );
    loser.create_space(&space).expect("the loser answers Ok");

    let first = rx.recv().expect("the winner sealed");
    assert_eq!(
        open_afresh(DB, &space, &first).expect("the winner's value still opens"),
        b"first"
    );
    // The loser's cache holds the winner's keys, not the ones it drew.
    let second = seal(&loser, &space, b"second");
    assert_eq!(
        open_afresh(DB, &space, &second).expect("the loser seals under them too"),
        b"second"
    );
    assert_eq!(rows_for(&pool, "acme").await, 2, "one SMK and one DEK");
}

/// The first boot of several replicas on an empty database, as
/// `runtime::assemble` does it: make the table, open a store, mint the
/// system space. `ordo keys init` run twice at once is the same three steps.
#[tokio::test(flavor = "multi_thread")]
async fn replicas_booting_together_agree_on_one_custody() {
    const DB: &str = "ordo_rt_keystore_first_boot";
    const REPLICAS: usize = 4;
    let pool = prepared(DB).await;
    for round in 0..5 {
        pool.rows(r#"DROP TABLE "$keycustody""#)
            .await
            .expect("empty");
        let space = SpaceId("system".into());
        let start = std::sync::Barrier::new(REPLICAS);
        let rt = tokio::runtime::Handle::current();
        let sealed: Vec<Vec<u8>> = std::thread::scope(|scope| {
            let replicas: Vec<_> = (0..REPLICAS)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        rt.block_on(keystore::ensure_tables(&pool)).expect("table");
                        let p = provider(DB);
                        start.wait();
                        p.create_space(&space).expect("custody");
                        seal(&p, &space, b"mine")
                    })
                })
                .collect();
            replicas
                .into_iter()
                .map(|r| r.join().expect("replica"))
                .collect()
        });
        for value in &sealed {
            assert_eq!(
                open_afresh(DB, &space, value).expect("every replica's value opens"),
                b"mine",
                "round {round}"
            );
        }
        assert_eq!(rows_for(&pool, "system").await, 2, "round {round}");
    }
}

/// An SMK with no data key, which a crash between two writes used to leave.
#[tokio::test(flavor = "multi_thread")]
async fn custody_with_no_data_key_is_finished_by_a_retry() {
    const DB: &str = "ordo_rt_keystore_half";
    let pool = prepared(DB).await;
    let space = SpaceId("acme".into());
    provider(DB).create_space(&space).expect("custody");
    pool.rows(r#"DELETE FROM "$keycustody" WHERE "kind" = 'dek'"#)
        .await
        .expect("the crash");

    let p = provider(DB);
    p.create_space(&space).expect("the retry");
    let sealed = seal(&p, &space, b"after");
    assert_eq!(open_afresh(DB, &space, &sealed).expect("opens"), b"after");
}

/// A store that has not seen another's rotation rotates to an epoch of its
/// own. It needs no race: the cache alone is enough to pick a taken number.
/// Each rotation leaves a re-seal pass for the epoch it replaced.
#[tokio::test(flavor = "multi_thread")]
async fn a_rotation_from_a_stale_cache_never_reuses_an_epoch() {
    const DB: &str = "ordo_rt_keystore_stale_rotate";
    let pool = prepared(DB).await;
    ordo_exec::reseal::ensure_tables(&pool)
        .await
        .expect("$reseal");
    pool.rows(r#"DELETE FROM "$reseal""#).await.expect("clean");
    let space = SpaceId("acme".into());
    let a = provider(DB);
    a.create_space(&space).expect("custody");
    let b = provider(DB);

    let rotate = |p| ordo_exec::reseal::enqueue_rotation(&pool, p, &space, "test", 1);
    assert_eq!(rotate(&a).await.expect("rotates"), 2);
    let sealed = seal(&a, &space, b"under 2");
    let minted = rotate(&b).await.expect("rotates");

    assert_eq!(
        open_afresh(DB, &space, &sealed).expect("epoch 2 still opens"),
        b"under 2"
    );
    assert_eq!(minted, 3);
    let mut from: Vec<_> = ordo_exec::reseal::passes(&pool, &space)
        .await
        .expect("passes")
        .iter()
        .map(|p| p.from_epoch)
        .collect();
    from.dedup();
    assert_eq!(from, [1, 2], "both replaced epochs have a pass");
}

/// An erasure that meets a rotation under way takes the epoch it adds too.
/// The rotation holds the SMK row; the erasure waits for it, and must then
/// see the DEK that was written while it waited. One left behind has no SMK,
/// and the space's id could never be given custody again.
#[tokio::test(flavor = "multi_thread")]
async fn an_erasure_that_waited_for_a_rotation_leaves_no_key() {
    const DB: &str = "ordo_rt_keystore_erase_rotate";
    let pool = prepared(DB).await;
    let space = SpaceId("acme".into());
    let p = provider(DB);
    p.create_space(&space).expect("custody");

    // What `add_dek` sends, held open before its commit.
    let rotation = pool.begin().await.expect("begin");
    rotation
        .rows(
            r#"INSERT INTO "$keycustody" ("space", "kind", "epoch", "wrapped")
               SELECT "space", 'dek', 2, "wrapped" FROM "$keycustody"
               WHERE "space" = 'acme' AND "kind" = 'smk' FOR KEY SHARE"#,
        )
        .await
        .expect("epoch 2");
    let erasing = {
        let space = space.clone();
        std::thread::spawn(move || {
            p.destroy_space(&space).expect("erased");
            p
        })
    };
    let waiting = r#"SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock'
                     AND query LIKE '%$keycustody%' AND datname = current_database()"#;
    let started = std::time::Instant::now();
    while pool.rows(waiting).await.expect("activity").is_empty() {
        assert!(started.elapsed().as_secs() < 10, "the erasure never waited");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    rotation.commit().await.expect("the rotation lands");
    let p = erasing.join().expect("the erasure ends");

    assert_eq!(
        rows_for(&pool, "acme").await,
        0,
        "a key outlived the erasure"
    );
    p.create_space(&space).expect("the id takes custody again");
}

// ── a rotation reaches the replicas that are running (2026-12-30) ────────

/// Two replicas over one database. One rotates and seals; the other was open
/// before that, and holds a cache that ends at epoch 1. It answered "epoch 2
/// is not available", which reads as a destroyed key.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_store_opens_what_another_sealed_after_a_rotation() {
    const DB: &str = "ordo_rt_keystore_rotated_open";
    prepared(DB).await;
    let space = SpaceId("acme".into());
    let rotating = provider(DB);
    rotating.create_space(&space).expect("custody");
    let running = provider(DB);
    assert_eq!(running.current_epoch(&space).expect("epoch"), 1);

    assert_eq!(rotating.rotate(&space, "test").expect("rotates"), 2);
    let sealed = seal(&rotating, &space, b"under 2");

    assert_eq!(open(&running, &space, &sealed).expect("opens"), b"under 2");
    // And what it seals from here is under the new epoch too.
    let mine = seal(&running, &space, b"mine");
    assert_eq!(ordo_crypto::envelope_epoch(&mine), Some(2));

    // An epoch nobody holds is still refused, as itself.
    rotating.destroy_epoch(&space, 1).expect("destroyed");
    let mut gone = sealed.clone();
    gone[0] = 9;
    assert!(matches!(
        open(&running, &space, &gone),
        Err(KeyError::UnknownEpoch(9))
    ));
}

/// A replica as the host runs one: on a shared pool, reading the whole table
/// again every `every`.
fn replica(pool: &Pool, every: std::time::Duration) -> LocalKeyProvider {
    replica_until(pool, every, std::time::Duration::from_secs(300))
}

/// The same, sealing until its last read is `max_age` old.
fn replica_until(
    pool: &Pool,
    refresh_every: std::time::Duration,
    max_age: std::time::Duration,
) -> LocalKeyProvider {
    let fresh = keystore::Freshness {
        refresh_every,
        max_age,
    };
    let store = PgKeyStore::open_on(pool.clone(), fresh).expect("the store opens");
    LocalKeyProvider::new(MASTER, Box::new(store))
}

/// Wait up to 10 seconds for `space`'s current epoch to be `epoch` here.
async fn reaches(p: &LocalKeyProvider, space: &SpaceId, epoch: u8) {
    let started = std::time::Instant::now();
    while p.current_epoch(space).expect("epoch") != epoch {
        assert!(started.elapsed().as_secs() < 10, "never reached {epoch}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// With no notice heard, the refresh alone brings a rotation to a running
/// replica, and takes away the key of an epoch destroyed elsewhere.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_store_seals_under_the_new_epoch_after_its_refresh() {
    const DB: &str = "ordo_rt_keystore_refresh";
    let pool = prepared(DB).await;
    let space = SpaceId("acme".into());
    let command = provider(DB);
    command.create_space(&space).expect("custody");
    let running = replica(&pool, std::time::Duration::from_millis(100));
    let old = seal(&running, &space, b"old");
    assert_eq!(ordo_crypto::envelope_epoch(&old), Some(1));

    command.rotate(&space, "test").expect("rotates");
    reaches(&running, &space, 2).await;
    let new = seal(&running, &space, b"new");
    assert_eq!(ordo_crypto::envelope_epoch(&new), Some(2));

    command.destroy_epoch(&space, 1).expect("destroyed");
    let started = std::time::Instant::now();
    while open(&running, &space, &old).is_ok() {
        assert!(started.elapsed().as_secs() < 10, "epoch 1 still opens");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(matches!(
        open(&running, &space, &old),
        Err(KeyError::UnknownEpoch(1))
    ));
}

/// A rotation and a destruction each announce the space, and a store that
/// forgets it on that notice answers with the keys as they are now.
#[tokio::test(flavor = "multi_thread")]
async fn a_rotation_and_a_destruction_are_announced() {
    const DB: &str = "ordo_rt_keystore_announced";
    prepared(DB).await;
    let space = SpaceId("acme".into());
    let command = provider(DB);
    command.create_space(&space).expect("custody");
    let running = provider(DB);
    let (_listener, mut heard) =
        ordo_exec::jobs::listen(&cfg(DB), &[ordo_exec::jobs::KEYS_CHANNEL])
            .await
            .expect("listens");
    let ten = std::time::Duration::from_secs(10);

    command.rotate(&space, "test").expect("rotates");
    let note = tokio::time::timeout(ten, heard.recv()).await;
    assert_eq!(note.expect("in time").expect("a notice").payload, "acme");
    running.forget(&space);
    let sealed = seal(&running, &space, b"new");
    assert_eq!(ordo_crypto::envelope_epoch(&sealed), Some(2));

    command.destroy_epoch(&space, 1).expect("destroyed");
    let note = tokio::time::timeout(ten, heard.recv()).await;
    assert_eq!(note.expect("in time").expect("a notice").payload, "acme");
}

/// `ordo keys rewrap-master` leaves a running replica working. It holds the
/// old master, so a refresh that took the new wrapping would stop every
/// sealed read until a restart. It still learns of a rotation made under the
/// new master, and of a space erased and made again.
#[tokio::test(flavor = "multi_thread")]
async fn a_master_rewrap_leaves_a_running_store_working() {
    const DB: &str = "ordo_rt_keystore_rewrap_running";
    const NEW: &[u8] = b"the-master-key-after-the-rewrap-act";
    let pool = prepared(DB).await;
    let space = SpaceId("acme".into());
    provider(DB).create_space(&space).expect("custody");
    let running = replica(&pool, std::time::Duration::from_millis(100));
    let sealed = seal(&running, &space, b"before");

    let derive = ordo_crypto::master::derive_from_secret;
    keystore::rewrap_master(&pool, &derive(MASTER), &derive(NEW), false)
        .await
        .expect("re-wrapped");
    let command = LocalKeyProvider::new(NEW, Box::new(store(DB)));
    command.rotate(&space, "test").expect("rotates");
    reaches(&running, &space, 2).await;
    assert_eq!(open(&running, &space, &sealed).expect("opens"), b"before");
    running.forget(&space);
    let mine = seal(&running, &space, b"after");
    assert_eq!(open(&command, &space, &mine).expect("opens"), b"after");

    // A new SMK is not the old one in another wrapping: this replica's
    // master does not open it, and it must not go on under the erased one.
    command.destroy_space(&space).expect("erased");
    command.create_space(&space).expect("made again");
    running.forget(&space);
    assert!(matches!(open(&running, &space, &mine), Err(KeyError::Seal)));
}

/// A server that cannot read the keys goes on for a while, and then seals
/// nothing: a key it holds may have been replaced and destroyed. The refusal
/// is busy, so the caller tries again. What is stored still opens, and
/// sealing comes back with the first read that works.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_refresh_stops_sealing_once_the_keys_are_too_old() {
    const DB: &str = "ordo_rt_keystore_failed_refresh";
    let pool = prepared(DB).await;
    let ms = std::time::Duration::from_millis;
    let space = SpaceId("acme".into());
    provider(DB).create_space(&space).expect("custody");
    let running = replica_until(&pool, ms(100), ms(1_500));
    let kept = seal(&running, &space, b"kept");
    let read = running.last_read().expect("it says when it read");

    let away = r#"ALTER TABLE "$keycustody" RENAME TO "$keycustody_away""#;
    pool.rows(away).await.expect("the reads fail from here");
    tokio::time::sleep(ms(300)).await;
    seal(&running, &space, b"one failed read does not stop it");

    let lease = running
        .release(&space, Purpose::Write, "test")
        .expect("a lease");
    let write = || running.seal_at(&lease, "t", "f", ordo_crypto::Anchor::Row("r"), b"late");
    let started = std::time::Instant::now();
    let refused = loop {
        match write() {
            Err(e) => break e,
            Ok(_) => assert!(started.elapsed().as_secs() < 10, "it never stopped"),
        }
        tokio::time::sleep(ms(20)).await;
    };
    assert!(refused.is_busy(), "{refused:?}");
    assert!(
        refused.to_string().contains("ORDO_KEYS_MAX_AGE_SECS"),
        "{refused}"
    );
    assert_eq!(open(&running, &space, &kept).expect("still opens"), b"kept");

    let back = r#"ALTER TABLE "$keycustody_away" RENAME TO "$keycustody""#;
    pool.rows(back).await.expect("back");
    let started = std::time::Instant::now();
    while write().is_err() {
        assert!(started.elapsed().as_secs() < 10, "it never sealed again");
        tokio::time::sleep(ms(20)).await;
    }
    assert!(running.last_read().expect("read").at_ms > read.at_ms);
}

/// Erasing a tenant is announced as a rotation is, and a store that hears it
/// drops the tenant's keys without anything using them again.
#[tokio::test(flavor = "multi_thread")]
async fn an_erased_space_leaves_the_memory_of_a_running_store() {
    const DB: &str = "ordo_rt_keystore_erased_elsewhere";
    let pool = prepared(DB).await;
    let hour = std::time::Duration::from_secs(3_600);
    let space = SpaceId("acme".into());
    let command = provider(DB);
    command.create_space(&space).expect("custody");
    command
        .create_space(&SpaceId("other".into()))
        .expect("custody");
    let fresh = keystore::Freshness {
        refresh_every: hour,
        max_age: hour * 2,
    };
    let running = PgKeyStore::open_on(pool.clone(), fresh).expect("the store opens");
    let wrapped = running.smk(&space).expect("read").expect("a key");
    assert!(running.holds_bytes(&wrapped));
    let (_listener, mut heard) =
        ordo_exec::jobs::listen(&cfg(DB), &[ordo_exec::jobs::KEYS_CHANNEL])
            .await
            .expect("listens");

    command.destroy_space(&space).expect("erased");
    let note = tokio::time::timeout(std::time::Duration::from_secs(10), heard.recv()).await;
    assert_eq!(note.expect("in time").expect("a notice").payload, "acme");
    running.forget(&space);
    running.read_again();
    let started = std::time::Instant::now();
    while running.holds_bytes(&wrapped) {
        assert!(started.elapsed().as_secs() < 10, "the keys are still held");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(running.smk(&space).expect("read").is_none());
}

/// A list of rows under a destroyed epoch does not read the custody table
/// once for each. With the table away a read would be a store failure, so
/// "not available" was said from memory. A newer epoch is still looked up.
#[tokio::test(flavor = "multi_thread")]
async fn a_destroyed_epoch_is_refused_without_a_read() {
    const DB: &str = "ordo_rt_keystore_miss";
    let pool = prepared(DB).await;
    let space = SpaceId("acme".into());
    let p = provider(DB);
    p.create_space(&space).expect("custody");
    let old = seal(&p, &space, b"old");
    p.rotate(&space, "test").expect("rotates");
    p.destroy_epoch(&space, 1).expect("destroyed");

    pool.rows(r#"DROP TABLE "$keycustody""#)
        .await
        .expect("gone");
    assert!(matches!(
        open(&p, &space, &old),
        Err(KeyError::UnknownEpoch(1))
    ));
    let mut newer = old;
    newer[0] = 3;
    let looked = open(&p, &space, &newer).expect_err("it looked");
    assert!(looked.is_store_fault(), "{looked:?}");
}

/// A write that attaches what it sealed earlier holds the key's row. The
/// destruction waits for it, counts after it, and leaves the key. The next
/// such write finds the key gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_destruction_counts_after_the_write_that_holds_the_key() {
    const DB: &str = "ordo_rt_keystore_destroy_race";
    let pool = prepared(DB).await;
    let space = SpaceId("acme".into());
    let p = provider(DB);
    p.create_space(&space).expect("custody");
    p.rotate(&space, "test").expect("rotates");
    pool.rows("DROP TABLE IF EXISTS written; CREATE TABLE written (n int)")
        .await
        .expect("a table");

    let writing = pool.begin().await.expect("begin");
    let held = writing.rows(&keystore::stands_sql(&space, 1)).await;
    assert_eq!(held.expect("both keys").len(), 2);
    let destroying = |space: SpaceId| async move {
        let pool = Pool::connect(cfg(DB)).await.expect("its own pool");
        let count = async {
            let n = pool.rows("SELECT count(*) FROM written").await;
            n.map(|r| r[0][0].clone().expect("a count"))
                .map_err(|e| KeyError::broken(e.to_string()))
        };
        keystore::destroy_epoch_when(&pool, &space, 1, count, |n| n == "0")
            .await
            .expect("an answer")
    };
    let waits = tokio::spawn(destroying(space.clone()));
    let waiting = r#"SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock'
                     AND query LIKE '%FOR UPDATE%' AND datname = current_database()"#;
    let started = std::time::Instant::now();
    while pool.rows(waiting).await.expect("activity").is_empty() {
        assert!(started.elapsed().as_secs() < 10, "it did not wait");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    writing
        .rows("INSERT INTO written VALUES (1)")
        .await
        .expect("written");
    writing.commit().await.expect("commits");
    assert_eq!(waits.await.expect("ends"), "1");
    let epochs = keystore::epochs(&pool, &space).await.expect("epochs");
    assert_eq!(epochs, [1, 2], "the key under a written value stays");

    pool.rows("DELETE FROM written").await.expect("moved");
    assert_eq!(destroying(space.clone()).await, "0");
    let epochs = keystore::epochs(&pool, &space).await.expect("epochs");
    assert_eq!(epochs, [2]);
    let left = pool.rows(&keystore::stands_sql(&space, 1)).await;
    assert_eq!(left.expect("read"), [[Some("smk".to_string())]]);
}

/// A new deployment has no key when its server starts. It makes the first one
/// and seals under it at once. The time of the read came on the rows, so an
/// empty table counted as never read, and a first boot sealed nothing until
/// its next refresh.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_opened_before_the_first_key_seals_at_once() {
    let pool = prepared("ordo_rt_keystore_first_key").await;
    let running = replica(&pool, std::time::Duration::from_secs(3_600));
    assert!(running.last_read().is_some(), "an empty table was read");
    let space = SpaceId("acme".into());
    assert!(matches!(
        running.current_epoch(&space),
        Err(KeyError::UnknownSpace)
    ));
    running.create_space(&space).expect("custody");
    let sealed = seal(&running, &space, b"first");
    assert_eq!(open(&running, &space, &sealed).expect("opens"), b"first");
}

/// A server seals no longer than its row in `$nodes` says, though it goes on
/// reading the keys: `ordo keys destroy` waits for what the row says and no
/// longer. One with no row seals nothing. What is stored still opens.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_whose_row_is_too_old_seals_nothing_though_it_reads_the_keys() {
    const DB: &str = "ordo_rt_keystore_row_too_old";
    let pool = prepared(DB).await;
    let ms = std::time::Duration::from_millis;
    let space = SpaceId("acme".into());
    provider(DB).create_space(&space).expect("custody");
    let running = replica_until(&pool, ms(50), ms(60_000));
    let kept = seal(&running, &space, b"kept");
    let lease = running
        .release(&space, Purpose::Write, "test")
        .expect("a lease");
    let write = || running.seal_at(&lease, "t", "f", ordo_crypto::Anchor::Row("r"), b"late");
    let refused = |why: &str| {
        let e = write().expect_err(why);
        assert!(e.is_busy(), "{e:?}");
        assert!(e.to_string().contains("`$nodes`"), "{e}");
    };

    running.seal_until(None);
    refused("it has no row");
    running.seal_until(Some(ordo_crypto::Moment::now().after(ms(1_000))));
    write().expect("its row is new");
    let read = running.last_read().expect("read").at_ms;
    tokio::time::sleep(ms(1_200)).await;
    refused("its row is too old");
    assert!(
        running.last_read().expect("read").at_ms > read,
        "it reads on"
    );
    assert_eq!(open(&running, &space, &kept).expect("opens"), b"kept");
    running.seal_until(Some(ordo_crypto::Moment::now().after(ms(60_000))));
    write().expect("it wrote its row again");
}
