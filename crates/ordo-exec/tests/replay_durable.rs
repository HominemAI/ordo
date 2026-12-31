//! Checklist 8q — the replay cache survives a restart and holds across
//! connections.
//!
//! `MemoryReplayCache` passes every semantic test in `ordo-api` and is still
//! wrong for a real deployment, because what it gets wrong is not visible to
//! one process: two replicas hold two maps, so a retry landing on the other
//! one misses and executes. The tests here are the ones that can only fail
//! for the in-memory implementation — a second, independent connection, and
//! a pool dropped and rebuilt.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use std::sync::Arc;
use std::time::Duration;

use ordo_api::idempotency::{
    KeyBinding, ReplayCache, ReplayClaim, ReplayKey, RequestFingerprint, StoredResponse,
};
use ordo_conformance::Pg;
use ordo_crypto::custody::{KeyProvider, TestProvider};
use ordo_exec::replay_cache::{forget_expired, PgReplayCache};
use ordo_exec::{Pool, PoolConfig};
use serde_json::json;

async fn pool(db: &str) -> Pool {
    let _ = Pg::named(db);
    Pool::connect(PoolConfig {
        db: db.into(),
        size: 4,
        acquire_timeout: Duration::from_secs(5),
        ..PoolConfig::from_env()
    })
    .await
    .expect("boot")
}

fn keys() -> Arc<dyn KeyProvider> {
    Arc::new(TestProvider::default())
}

async fn cache(db: &str) -> PgReplayCache {
    cache_with(db, keys()).await
}

/// Two replicas of one deployment share key custody; two *deployments* do
/// not. Which is why the durability test threads one provider through both
/// instances rather than building a second — a replica that cannot open a
/// stored response is not a replica, and the cache answers a miss rather
/// than a wrong response, which is the safe direction but not the property
/// under test here.
async fn cache_with(db: &str, keys: Arc<dyn KeyProvider>) -> PgReplayCache {
    let c = PgReplayCache::new(pool(db).await, keys)
        .with_bounds(Duration::from_secs(3600), Duration::from_secs(1));
    c.ensure_table().await.expect("platform table");
    c
}

/// These databases outlive a test RUN, so a previous run's finished entry
/// would be found by the next one's first claim — and, sealed under a
/// provider that no longer exists, would read as an unopenable hit. Clearing
/// the row unconditionally is setup, where `abandon` is behaviour under test
/// (it deliberately releases only a *pending* reservation).
async fn reset(db: &str, k: &str) {
    let p = pool(db).await;
    let _ = p
        .rows(&format!(
            "DELETE FROM \"$idempotency\" WHERE \"key\" = '{k}'"
        ))
        .await;
}

fn key(k: &str) -> ReplayKey {
    ReplayKey {
        space: "conformance".into(),
        principal: "usr_a".into(),
        op: "placeOrder".into(),
        key: k.into(),
    }
}

fn fp(n: u8) -> RequestFingerprint {
    RequestFingerprint([n; 32])
}

fn resp() -> StoredResponse {
    StoredResponse {
        status: 201,
        body: json!({"id": "ord_1", "total": "95.00"}),
    }
}

/// The property the in-memory cache cannot have. A response stored through
/// one pool is replayed through a **different** pool built afterwards — which
/// is what a retry landing on a second replica, or on the same replica after
/// a deploy, actually looks like.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_response_survives_the_process_that_stored_it() {
    let db = "ordo_idem_durable";
    let custody = keys();
    {
        let c = cache_with(db, custody.clone()).await;
        reset(db, "k1").await;
        assert_eq!(
            c.claim(&key("k1"), &fp(1), KeyBinding::UntilExpiry).await,
            ReplayClaim::Reserved
        );
        c.put(key("k1"), fp(1), resp(), KeyBinding::UntilExpiry)
            .await;
        // Drop everything: pool, connections, in-process state.
    }

    let fresh = cache_with(db, custody).await;
    match fresh
        .claim(&key("k1"), &fp(1), KeyBinding::UntilExpiry)
        .await
    {
        ReplayClaim::Hit(s) => {
            assert_eq!(s.status, 201);
            assert_eq!(s.body, resp().body, "replayed verbatim");
        }
        other => panic!("a durable cache must replay across processes: {other:?}"),
    }
}

/// Two independent connections racing one key. Exactly one reserves — the
/// unique constraint decides, in the statement that acts on it, so there is
/// no window between looking and taking.
#[tokio::test(flavor = "multi_thread")]
async fn exactly_one_of_two_connections_reserves() {
    let db = "ordo_idem_race";
    let a = cache(db).await;
    let b = cache(db).await;
    reset(db, "k2").await;

    let (k, f) = (key("k2"), fp(1));
    let (ra, rb) = tokio::join!(
        a.claim(&k, &f, KeyBinding::UntilExpiry),
        b.claim(&k, &f, KeyBinding::UntilExpiry)
    );
    let reserved = [&ra, &rb]
        .into_iter()
        .filter(|r| **r == ReplayClaim::Reserved)
        .count();
    assert_eq!(reserved, 1, "exactly one executes: {ra:?} / {rb:?}");
    assert!(
        [ra, rb].contains(&ReplayClaim::InFlight),
        "and the loser waits rather than executing"
    );
}

/// Same key, different payload, across connections — a mismatch, not a
/// second reservation and not the first payload's response.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_payload_is_a_mismatch_not_a_replay() {
    let db = "ordo_idem_mismatch";
    let a = cache(db).await;
    reset(db, "k3").await;
    assert_eq!(
        a.claim(&key("k3"), &fp(1), KeyBinding::UntilExpiry).await,
        ReplayClaim::Reserved
    );
    a.put(key("k3"), fp(1), resp(), KeyBinding::UntilExpiry)
        .await;

    let b = cache(db).await;
    assert_eq!(
        b.claim(&key("k3"), &fp(2), KeyBinding::UntilExpiry).await,
        ReplayClaim::Mismatch,
        "a different payload under a used key can never be answered"
    );
}

/// A winner that never completes must not park the key forever — that turns
/// one crash into a permanent denial of service against one caller's retry.
/// After the reservation timeout the next caller takes it over.
#[tokio::test(flavor = "multi_thread")]
async fn a_crashed_winner_does_not_park_the_key_forever() {
    let db = "ordo_idem_stale";
    let c = cache(db).await; // 1s reservation timeout
    reset(db, "k4").await;
    assert_eq!(
        c.claim(&key("k4"), &fp(1), KeyBinding::UntilExpiry).await,
        ReplayClaim::Reserved
    );
    // …and now the winner "crashes": it never puts and never abandons.
    assert_eq!(
        c.claim(&key("k4"), &fp(1), KeyBinding::UntilExpiry).await,
        ReplayClaim::InFlight,
        "while the holder is live, nobody else may execute"
    );

    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(
        c.claim(&key("k4"), &fp(1), KeyBinding::UntilExpiry).await,
        ReplayClaim::Reserved,
        "past the timeout the key is takeable — at most twice, and only \
         after a crash, which is the honest bound"
    );
}

/// The stored body is **sealed at rest**. A replay cache is a plaintext
/// mirror of every write response; keeping it in cleartext beside the data it
/// was sealed away from would undo the sealing for anything a caller wrote
/// and retried.
#[tokio::test(flavor = "multi_thread")]
async fn the_stored_response_is_not_readable_from_the_table() {
    let db = "ordo_idem_sealed";
    let c = cache(db).await;
    reset(db, "k5").await;
    c.claim(&key("k5"), &fp(1), KeyBinding::UntilExpiry).await;
    c.put(key("k5"), fp(1), resp(), KeyBinding::UntilExpiry)
        .await;

    let p = pool(db).await;
    let rows = p
        .rows("SELECT encode(\"response\", 'escape') FROM \"$idempotency\" WHERE \"key\" = 'k5'")
        .await
        .unwrap();
    let stored = rows[0][0].clone().unwrap_or_default();
    assert!(
        !stored.contains("ord_1") && !stored.contains("95.00"),
        "the response body must not be legible in the table: {stored}"
    );

    // …and it is genuinely the same response coming back, so the sealing is
    // not achieved by storing nothing useful.
    match c.claim(&key("k5"), &fp(1), KeyBinding::UntilExpiry).await {
        ReplayClaim::Hit(s) => assert_eq!(s.body, resp().body),
        other => panic!("{other:?}"),
    }
}

/// `abandon` frees the key immediately rather than parking it until the
/// timeout — a retry after a `not_found` must re-run against current state.
#[tokio::test(flavor = "multi_thread")]
async fn abandon_frees_the_key_at_once() {
    let db = "ordo_idem_abandon";
    let c = cache(db).await;
    reset(db, "k6").await;
    assert_eq!(
        c.claim(&key("k6"), &fp(1), KeyBinding::UntilExpiry).await,
        ReplayClaim::Reserved
    );
    c.abandon(&key("k6")).await;
    assert_eq!(
        c.claim(&key("k6"), &fp(1), KeyBinding::UntilExpiry).await,
        ReplayClaim::Reserved,
        "an abandoned key is free now, not in a minute"
    );
}

/// A stored response is sealed at the record it belongs to (S6-003). Copy
/// the sealed body of one finished record onto another finished record, in
/// the table, and the second replays nothing: the envelope was sealed at the
/// first record's key, so it does not open at the second's. The cache
/// answers as it does for any unopenable entry, which is a miss.
#[tokio::test(flavor = "multi_thread")]
async fn a_response_moved_to_another_record_does_not_replay() {
    let db = "ordo_idem_moved";
    let c = cache(db).await;
    for k in ["k7a", "k7b"] {
        reset(db, k).await;
        assert_eq!(
            c.claim(&key(k), &fp(1), KeyBinding::UntilExpiry).await,
            ReplayClaim::Reserved
        );
        c.put(key(k), fp(1), resp(), KeyBinding::UntilExpiry).await;
    }
    for k in ["k7a", "k7b"] {
        assert!(
            matches!(
                c.claim(&key(k), &fp(1), KeyBinding::UntilExpiry).await,
                ReplayClaim::Hit(_)
            ),
            "{k} replays its own response"
        );
    }

    let p = pool(db).await;
    p.rows(
        "UPDATE \"$idempotency\" SET \"response\" = \
           (SELECT \"response\" FROM \"$idempotency\" WHERE \"key\" = 'k7a') \
         WHERE \"key\" = 'k7b'",
    )
    .await
    .expect("the operator's UPDATE");

    assert!(
        !matches!(
            c.claim(&key("k7b"), &fp(1), KeyBinding::UntilExpiry).await,
            ReplayClaim::Hit(_)
        ),
        "a response sealed for one record must not replay from another"
    );
    assert!(matches!(
        c.claim(&key("k7a"), &fp(1), KeyBinding::UntilExpiry).await,
        ReplayClaim::Hit(_)
    ));
}

/// **A cache whose database is gone says so; it does not say "in flight".**
/// The authz matrix's Postgres crashed mid-run (a backend exited with code
/// 2 and the cluster restarted into recovery), and a key the client had
/// sent once was answered `idempotency_in_flight`, because every failed
/// claim statement was reported as somebody else holding the key (reported
/// fix `replay-down-reads-as-in-flight`). Here the database is dropped
/// under a working cache, which fails the claim the same way: no
/// reservation, and the class of the database's own error.
#[tokio::test(flavor = "multi_thread")]
async fn a_claim_on_a_database_that_is_gone_is_unavailable_not_in_flight() {
    let pg = Pg::scoped("ordo_idem_gone");
    let c = PgReplayCache::new(pool(&pg.db).await, keys());
    c.ensure_table().await.expect("platform table");
    assert_eq!(
        c.claim(&key("k-before"), &fp(1), KeyBinding::UntilExpiry)
            .await,
        ReplayClaim::Reserved,
        "the cache works before the database goes"
    );

    let admin = Pg {
        db: "postgres".into(),
        ..Pg::default()
    };
    admin
        .exec(&format!("DROP DATABASE {} WITH (FORCE)", pg.db))
        .expect("drop the cache's database");

    let claim = c
        .claim(&key("k-once"), &fp(1), KeyBinding::UntilExpiry)
        .await;
    assert!(
        matches!(claim, ReplayClaim::Unavailable(_)),
        "a key nobody holds, on a database that cannot answer, is not in flight: {claim:?}"
    );
}

/// Every answer of `k` was stored `secs` ago.
async fn age(p: &Pool, k: &str, secs: u64) {
    p.rows(&format!(
        "UPDATE \"$idempotency\" SET \"reserved_at\" = now() - interval '{secs} seconds', \
           \"stored_at\" = \"stored_at\" - interval '{secs} seconds' WHERE \"key\" = '{k}'"
    ))
    .await
    .expect("aged");
}

async fn stored(p: &Pool) -> Vec<String> {
    let rows = p
        .rows("SELECT \"key\" FROM \"$idempotency\" ORDER BY 1")
        .await;
    let rows = rows.expect("read");
    rows.into_iter().filter_map(|r| r[0].clone()).collect()
}

const HOUR: Duration = Duration::from_secs(3600);

/// The sweep deletes what is past the window, an answer and a reservation
/// nobody completed alike, and keeps the rest, which is still given again. A
/// deleted key is one nobody sent, and is reserved for any payload.
#[tokio::test(flavor = "multi_thread")]
async fn answers_past_the_window_are_deleted_and_the_others_still_replay() {
    let db = "ordo_idem_sweep";
    let c = cache(db).await;
    let p = pool(db).await;
    p.rows("DELETE FROM \"$idempotency\"").await.unwrap();
    for k in ["old", "crashed", "kept"] {
        let claimed = c.claim(&key(k), &fp(1), KeyBinding::UntilExpiry).await;
        assert_eq!(claimed, ReplayClaim::Reserved);
        if k != "crashed" {
            c.put(key(k), fp(1), resp(), KeyBinding::UntilExpiry).await;
        }
    }
    age(&p, "old", 3700).await;
    age(&p, "crashed", 3700).await;
    age(&p, "kept", 3500).await;
    assert_eq!(
        forget_expired(&p, HOUR, 1).await.unwrap(),
        1,
        "a batch of 1"
    );
    assert_eq!(forget_expired(&p, HOUR, 10).await.unwrap(), 1);
    assert_eq!(forget_expired(&p, HOUR, 10).await.unwrap(), 0);
    assert_eq!(stored(&p).await, ["kept"]);

    let kept = c.claim(&key("kept"), &fp(1), KeyBinding::UntilExpiry).await;
    assert_eq!(kept, ReplayClaim::Hit(resp()));
    let gone = c.claim(&key("old"), &fp(2), KeyBinding::UntilExpiry).await;
    assert_eq!(gone, ReplayClaim::Reserved);
}

/// 2 servers that sweep at once delete each row once, and neither fails.
#[tokio::test(flavor = "multi_thread")]
async fn two_sweeps_at_once_are_harmless() {
    let db = "ordo_idem_sweep_two";
    let _ = cache(db).await;
    let (a, b) = (pool(db).await, pool(db).await);
    a.rows("DELETE FROM \"$idempotency\"").await.unwrap();
    a.rows(
        "INSERT INTO \"$idempotency\" (\"$space\", \"principal\", \"op\", \"key\", \
           \"fingerprint\", \"state\", \"reserved_at\", \"stored_at\") \
         SELECT 'conformance', 'usr_a', 'op', n::text, 'f', 'done', \
           now() - interval '2 hours', now() - interval '2 hours' \
         FROM generate_series(1, 500) n",
    )
    .await
    .expect("stored");
    let sweep = |p: Pool| async move {
        let mut gone = 0;
        // Bounded: a pass over rows the other holds deletes none of them.
        for _ in 0..200 {
            gone += forget_expired(&p, HOUR, 7).await.expect("swept");
        }
        gone
    };
    let (x, y) = tokio::join!(tokio::spawn(sweep(a.clone())), tokio::spawn(sweep(b)));
    assert_eq!(x.unwrap() + y.unwrap(), 500);
    assert_eq!(stored(&a).await, Vec::<String>::new());
}

/// An expired answer is none before the sweep has been, whether it opens or
/// not. It was `idempotency_in_flight` for as long as the row was there. Inside
/// the window one that does not open is still in flight: the write was made.
#[tokio::test(flavor = "multi_thread")]
async fn an_expired_answer_is_reserved_anew_whether_it_opens_or_not() {
    let db = "ordo_idem_expired";
    let c = cache(db).await;
    let p = pool(db).await;
    p.rows("DELETE FROM \"$idempotency\"").await.unwrap();
    for k in ["opens", "shut"] {
        c.claim(&key(k), &fp(1), KeyBinding::UntilExpiry).await;
        c.put(key(k), fp(1), resp(), KeyBinding::UntilExpiry).await;
    }
    p.rows(
        "UPDATE \"$idempotency\" SET \"response\" = decode('01' || repeat('00', 60), 'hex') \
         WHERE \"key\" = 'shut'",
    )
    .await
    .expect("damaged");
    let shut = c.claim(&key("shut"), &fp(1), KeyBinding::UntilExpiry).await;
    assert_eq!(shut, ReplayClaim::InFlight, "inside the window");
    for k in ["opens", "shut"] {
        age(&p, k, 3700).await;
        let first = c.claim(&key(k), &fp(1), KeyBinding::UntilExpiry).await;
        assert_eq!(first, ReplayClaim::Reserved, "{k}");
        let second = c.claim(&key(k), &fp(1), KeyBinding::UntilExpiry).await;
        assert_eq!(second, ReplayClaim::InFlight, "{k}: one caller has it");
        c.put(key(k), fp(1), resp(), KeyBinding::UntilExpiry).await;
        let third = c.claim(&key(k), &fp(1), KeyBinding::UntilExpiry).await;
        assert_eq!(third, ReplayClaim::Hit(resp()), "{k}: a window of its own");
    }
}

/// A call that ran for longer than the window keeps its answer, though the
/// sweep took its reservation.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_is_stored_though_its_reservation_was_swept() {
    let db = "ordo_idem_long_call";
    let c = cache(db).await;
    let p = pool(db).await;
    p.rows("DELETE FROM \"$idempotency\"").await.unwrap();
    c.claim(&key("k"), &fp(1), KeyBinding::UntilExpiry).await;
    age(&p, "k", 3700).await;
    assert_eq!(forget_expired(&p, HOUR, 10).await.unwrap(), 1);
    c.put(key("k"), fp(1), resp(), KeyBinding::UntilExpiry)
        .await;
    let again = c.claim(&key("k"), &fp(1), KeyBinding::UntilExpiry).await;
    assert_eq!(again, ReplayClaim::Hit(resp()));
}

/// The key of an op that creates is bound to its payload for good. Past the
/// window it is never reserved, before the sweep and after it. The sweep takes
/// the sealed answer and leaves the key.
#[tokio::test(flavor = "multi_thread")]
async fn a_creating_key_past_the_window_is_applied_and_never_reserved() {
    let db = "ordo_idem_permanent";
    let c = cache(db).await;
    let p = pool(db).await;
    p.rows("DELETE FROM \"$idempotency\"").await.unwrap();
    let claim = |k: &'static str, of: u8| {
        let c = &c;
        async move { c.claim(&key(k), &fp(of), KeyBinding::Permanent).await }
    };
    for k in ["made", "shut"] {
        assert_eq!(claim(k, 1).await, ReplayClaim::Reserved);
        c.put(key(k), fp(1), resp(), KeyBinding::Permanent).await;
        assert_eq!(claim(k, 1).await, ReplayClaim::Hit(resp()));
    }
    p.rows(
        "UPDATE \"$idempotency\" SET \"response\" = decode('01' || repeat('00', 60), 'hex') \
         WHERE \"key\" = 'shut'",
    )
    .await
    .expect("damaged");
    assert_eq!(claim("shut", 1).await, ReplayClaim::InFlight, "as before");
    for k in ["made", "shut"] {
        age(&p, k, 3700).await;
    }
    for swept in [false, true] {
        if swept {
            assert_eq!(forget_expired(&p, HOUR, 10).await.unwrap(), 2);
            assert_eq!(forget_expired(&p, HOUR, 10).await.unwrap(), 0, "once");
        }
        for k in ["made", "shut"] {
            assert_eq!(claim(k, 1).await, ReplayClaim::Applied, "{k} {swept}");
            assert_eq!(claim(k, 2).await, ReplayClaim::Mismatch, "{k} {swept}");
        }
    }
    let sealed = "SELECT 1 FROM \"$idempotency\" \
                  WHERE \"response\" IS NOT NULL OR \"status\" IS NOT NULL";
    assert!(p.rows(sealed).await.unwrap().is_empty());
    assert_eq!(stored(&p).await, ["made", "shut"]);

    // A longer window set later brings no answer back, and frees no key.
    let longer = PgReplayCache::new(p.clone(), keys()).with_bounds(HOUR * 24, HOUR);
    let again = longer
        .claim(&key("made"), &fp(1), KeyBinding::Permanent)
        .await;
    assert_eq!(again, ReplayClaim::Applied);
}

/// A creating call that died before it stored an answer frees its key after the
/// reservation timeout, as any other does.
#[tokio::test(flavor = "multi_thread")]
async fn a_creating_reservation_nobody_completed_is_taken_over() {
    let db = "ordo_idem_permanent_crash";
    let c = cache(db).await;
    let p = pool(db).await;
    p.rows("DELETE FROM \"$idempotency\"").await.unwrap();
    let (k, of) = (key("k"), fp(1));
    let claim = || c.claim(&k, &of, KeyBinding::Permanent);
    assert_eq!(claim().await, ReplayClaim::Reserved);
    assert_eq!(claim().await, ReplayClaim::InFlight);
    age(&p, "k", 5).await;
    assert_eq!(claim().await, ReplayClaim::Reserved);
}
