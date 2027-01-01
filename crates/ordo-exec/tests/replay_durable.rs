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
    KeyBinding, ReplayCache, ReplayClaim, ReplayKey, RequestFingerprint, ReservedBy, StoredResponse,
};
use ordo_conformance::Pg;
use ordo_crypto::custody::{KeyProvider, TestProvider};
use ordo_exec::replay_cache::{forget_expired, PgReplayCache};
use ordo_exec::stored_key::stored_key;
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
            "DELETE FROM \"$idempotency\" WHERE \"key\" = '{}'",
            h(k)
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

/// `k` as its row has it.
fn h(k: &str) -> String {
    stored_key(k).text
}

/// The one caller of a test with no second one.
fn me() -> ReservedBy {
    ReservedBy("me".into())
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
            c.claim(&key("k1"), &fp(1), KeyBinding::UntilExpiry, &me())
                .await,
            ReplayClaim::Reserved
        );
        c.put(key("k1"), fp(1), resp(), KeyBinding::UntilExpiry, &me())
            .await;
        // Drop everything: pool, connections, in-process state.
    }

    let fresh = cache_with(db, custody).await;
    match fresh
        .claim(&key("k1"), &fp(1), KeyBinding::UntilExpiry, &me())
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
    let (by_a, by_b) = (ReservedBy::unique(), ReservedBy::unique());
    let (ra, rb) = tokio::join!(
        a.claim(&k, &f, KeyBinding::UntilExpiry, &by_a),
        b.claim(&k, &f, KeyBinding::UntilExpiry, &by_b)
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
        a.claim(&key("k3"), &fp(1), KeyBinding::UntilExpiry, &me())
            .await,
        ReplayClaim::Reserved
    );
    a.put(key("k3"), fp(1), resp(), KeyBinding::UntilExpiry, &me())
        .await;

    let b = cache(db).await;
    assert_eq!(
        b.claim(&key("k3"), &fp(2), KeyBinding::UntilExpiry, &me())
            .await,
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
        c.claim(&key("k4"), &fp(1), KeyBinding::UntilExpiry, &me())
            .await,
        ReplayClaim::Reserved
    );
    // …and now the winner "crashes": it never puts and never abandons.
    assert_eq!(
        c.claim(&key("k4"), &fp(1), KeyBinding::UntilExpiry, &me())
            .await,
        ReplayClaim::InFlight,
        "while the holder is live, nobody else may execute"
    );

    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(
        c.claim(&key("k4"), &fp(1), KeyBinding::UntilExpiry, &me())
            .await,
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
    c.claim(&key("k5"), &fp(1), KeyBinding::UntilExpiry, &me())
        .await;
    c.put(key("k5"), fp(1), resp(), KeyBinding::UntilExpiry, &me())
        .await;

    let p = pool(db).await;
    let rows = p
        .rows(&format!(
            "SELECT encode(\"response\", 'escape') FROM \"$idempotency\" WHERE \"key\" = '{}'",
            h("k5")
        ))
        .await
        .unwrap();
    let stored = rows[0][0].clone().unwrap_or_default();
    assert!(
        !stored.contains("ord_1") && !stored.contains("95.00"),
        "the response body must not be legible in the table: {stored}"
    );

    // …and it is genuinely the same response coming back, so the sealing is
    // not achieved by storing nothing useful.
    match c
        .claim(&key("k5"), &fp(1), KeyBinding::UntilExpiry, &me())
        .await
    {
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
        c.claim(&key("k6"), &fp(1), KeyBinding::UntilExpiry, &me())
            .await,
        ReplayClaim::Reserved
    );
    c.abandon(&key("k6"), &me()).await;
    assert_eq!(
        c.claim(&key("k6"), &fp(1), KeyBinding::UntilExpiry, &me())
            .await,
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
            c.claim(&key(k), &fp(1), KeyBinding::UntilExpiry, &me())
                .await,
            ReplayClaim::Reserved
        );
        c.put(key(k), fp(1), resp(), KeyBinding::UntilExpiry, &me())
            .await;
    }
    for k in ["k7a", "k7b"] {
        assert!(
            matches!(
                c.claim(&key(k), &fp(1), KeyBinding::UntilExpiry, &me())
                    .await,
                ReplayClaim::Hit(_)
            ),
            "{k} replays its own response"
        );
    }

    let p = pool(db).await;
    p.rows(&format!(
        "UPDATE \"$idempotency\" SET \"response\" = \
           (SELECT \"response\" FROM \"$idempotency\" WHERE \"key\" = '{}') \
         WHERE \"key\" = '{}'",
        h("k7a"),
        h("k7b")
    ))
    .await
    .expect("the operator's UPDATE");

    assert!(
        !matches!(
            c.claim(&key("k7b"), &fp(1), KeyBinding::UntilExpiry, &me())
                .await,
            ReplayClaim::Hit(_)
        ),
        "a response sealed for one record must not replay from another"
    );
    assert!(matches!(
        c.claim(&key("k7a"), &fp(1), KeyBinding::UntilExpiry, &me())
            .await,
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
        c.claim(&key("k-before"), &fp(1), KeyBinding::UntilExpiry, &me())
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
        .claim(&key("k-once"), &fp(1), KeyBinding::UntilExpiry, &me())
        .await;
    assert!(
        matches!(claim, ReplayClaim::Unavailable(_)),
        "a key nobody holds, on a database that cannot answer, is not in flight: {claim:?}"
    );
}

/// `n` characters of a key that Postgres cannot compress.
fn no_repeats(n: usize) -> String {
    let mut x = 0x9E37_79B9_7F4A_7C15_u64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        char::from(b'!' + ((x >> 20) % 94) as u8)
    };
    (0..n).map(|_| next()).collect()
}

/// **A key of any length the setting takes is stored, and its text is not.** An
/// index row has 2704 bytes, so a key with no repeats failed past 2684 while
/// its text was in the index. 2 keys that differ in their last character are 2
/// keys.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_of_any_length_is_stored_as_its_hash() {
    let db = "ordo_rt_replay_longkey";
    let c = cache(db).await;
    let p = pool(db).await;
    let most = ordo_api::idempotency::KEY_MAX.default() as usize;
    for len in [1, 2_685, most] {
        p.rows("DELETE FROM \"$idempotency\"").await.unwrap();
        let text = no_repeats(len);
        let k = key(&text);
        let claim = |of: u8| {
            let (c, k) = (&c, &k);
            async move { c.claim(k, &fp(of), KeyBinding::UntilExpiry, &me()).await }
        };
        assert_eq!(claim(1).await, ReplayClaim::Reserved, "{len}");
        assert_eq!(claim(1).await, ReplayClaim::InFlight, "{len}");
        assert_eq!(c.keep(&k, &me()).await, Ok(true), "{len}");
        c.put(k.clone(), fp(1), resp(), KeyBinding::UntilExpiry, &me())
            .await;
        assert_eq!(claim(1).await, ReplayClaim::Hit(resp()), "{len}");
        assert_eq!(claim(2).await, ReplayClaim::Mismatch, "{len}");
        let row = "SELECT \"key\", \"key_version\", \"sealed_version\" FROM \"$idempotency\"";
        let one = || Some("1".to_string());
        assert_eq!(p.rows(row).await.unwrap(), [[Some(h(&text)), one(), one()]]);
        assert_eq!(h(&text).len(), 64);

        let other = key(&format!("{}~~", &text[..len - 1]));
        let claimed = c
            .claim(&other, &fp(1), KeyBinding::UntilExpiry, &me())
            .await;
        assert_eq!(claimed, ReplayClaim::Reserved, "{len}: another key");
        c.abandon(&other, &me()).await;
        assert_eq!(stored(&p).await, [h(&text)], "{len}: and it is freed");
    }
}

/// Every answer of `k` was stored `secs` ago.
async fn age(p: &Pool, k: &str, secs: u64) {
    p.rows(&format!(
        "UPDATE \"$idempotency\" SET \"reserved_at\" = now() - interval '{secs} seconds', \
           \"stored_at\" = \"stored_at\" - interval '{secs} seconds' WHERE \"key\" = '{}'",
        h(k)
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
        let claimed = c
            .claim(&key(k), &fp(1), KeyBinding::UntilExpiry, &me())
            .await;
        assert_eq!(claimed, ReplayClaim::Reserved);
        if k != "crashed" {
            c.put(key(k), fp(1), resp(), KeyBinding::UntilExpiry, &me())
                .await;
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
    assert_eq!(stored(&p).await, [h("kept")]);

    let kept = c
        .claim(&key("kept"), &fp(1), KeyBinding::UntilExpiry, &me())
        .await;
    assert_eq!(kept, ReplayClaim::Hit(resp()));
    let gone = c
        .claim(&key("old"), &fp(2), KeyBinding::UntilExpiry, &me())
        .await;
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
        c.claim(&key(k), &fp(1), KeyBinding::UntilExpiry, &me())
            .await;
        c.put(key(k), fp(1), resp(), KeyBinding::UntilExpiry, &me())
            .await;
    }
    p.rows(&format!(
        "UPDATE \"$idempotency\" SET \"response\" = decode('01' || repeat('00', 60), 'hex') \
         WHERE \"key\" = '{}'",
        h("shut")
    ))
    .await
    .expect("damaged");
    let shut = c
        .claim(&key("shut"), &fp(1), KeyBinding::UntilExpiry, &me())
        .await;
    assert_eq!(shut, ReplayClaim::InFlight, "inside the window");
    for k in ["opens", "shut"] {
        age(&p, k, 3700).await;
        let first = c
            .claim(&key(k), &fp(1), KeyBinding::UntilExpiry, &me())
            .await;
        assert_eq!(first, ReplayClaim::Reserved, "{k}");
        let second = c
            .claim(&key(k), &fp(1), KeyBinding::UntilExpiry, &me())
            .await;
        assert_eq!(second, ReplayClaim::InFlight, "{k}: one caller has it");
        c.put(key(k), fp(1), resp(), KeyBinding::UntilExpiry, &me())
            .await;
        let third = c
            .claim(&key(k), &fp(1), KeyBinding::UntilExpiry, &me())
            .await;
        assert_eq!(third, ReplayClaim::Hit(resp()), "{k}: a window of its own");
    }
}

/// The sweep takes a reservation nobody kept, and none that is kept. The answer
/// of a call whose reservation it took all the same is still stored.
#[tokio::test(flavor = "multi_thread")]
async fn the_sweep_leaves_a_kept_reservation_and_takes_a_left_one() {
    let db = "ordo_idem_long_call";
    let c = cache(db).await;
    let p = pool(db).await;
    p.rows("DELETE FROM \"$idempotency\"").await.unwrap();
    let (k, of, by) = (key("k"), fp(1), me());
    c.claim(&k, &of, KeyBinding::Permanent, &by).await;
    age(&p, "k", 3700).await;
    assert_eq!(c.keep(&k, &by).await, Ok(true));
    assert_eq!(forget_expired(&p, HOUR, 10).await.unwrap(), 0);
    age(&p, "k", 3700).await;
    assert_eq!(forget_expired(&p, HOUR, 10).await.unwrap(), 1);
    assert_eq!(c.keep(&k, &by).await, Ok(false));
    c.put(k.clone(), of, resp(), KeyBinding::Permanent, &by)
        .await;
    let again = c.claim(&k, &of, KeyBinding::Permanent, &by).await;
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
        async move {
            c.claim(&key(k), &fp(of), KeyBinding::Permanent, &me())
                .await
        }
    };
    for k in ["made", "shut"] {
        assert_eq!(claim(k, 1).await, ReplayClaim::Reserved);
        c.put(key(k), fp(1), resp(), KeyBinding::Permanent, &me())
            .await;
        assert_eq!(claim(k, 1).await, ReplayClaim::Hit(resp()));
    }
    p.rows(&format!(
        "UPDATE \"$idempotency\" SET \"response\" = decode('01' || repeat('00', 60), 'hex') \
         WHERE \"key\" = '{}'",
        h("shut")
    ))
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
    let mut both = ["made", "shut"].map(h);
    both.sort();
    assert_eq!(stored(&p).await, both);

    // A longer window set later brings no answer back, and frees no key.
    let longer = PgReplayCache::new(p.clone(), keys()).with_bounds(HOUR * 24, HOUR);
    let again = longer
        .claim(&key("made"), &fp(1), KeyBinding::Permanent, &me())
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
    let (k, of, by) = (key("k"), fp(1), me());
    let claim = || c.claim(&k, &of, KeyBinding::Permanent, &by);
    assert_eq!(claim().await, ReplayClaim::Reserved);
    assert_eq!(claim().await, ReplayClaim::InFlight);
    age(&p, "k", 5).await;
    assert_eq!(claim().await, ReplayClaim::Reserved);
}

/// A call that is alive keeps its reservation past the timeout. One that is
/// not loses it, and then neither its answer, nor its refusal, nor a refresh
/// touches the row of the caller that took it over.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_call_that_reserved_touches_its_row() {
    let db = "ordo_idem_reserved_by";
    let c = cache(db).await;
    let p = pool(db).await;
    p.rows("DELETE FROM \"$idempotency\"").await.unwrap();
    let (a, b) = (ReservedBy::unique(), ReservedBy::unique());
    let (k, of) = (key("k"), fp(1));
    let claim = |by: &ReservedBy| {
        let (c, k, of, by) = (&c, &k, &of, by.clone());
        async move { c.claim(k, of, KeyBinding::Permanent, &by).await }
    };
    assert_eq!(claim(&a).await, ReplayClaim::Reserved);
    let kept = "SELECT \"permanent\" FROM \"$idempotency\"";
    assert_eq!(p.rows(kept).await.unwrap(), [[Some("t".to_string())]]);
    age(&p, "k", 5).await;
    assert_eq!(c.keep(&k, &a).await, Ok(true));
    assert_eq!(claim(&b).await, ReplayClaim::InFlight, "a is alive");
    age(&p, "k", 5).await;
    assert_eq!(claim(&b).await, ReplayClaim::Reserved, "a is gone");

    let late = StoredResponse {
        status: 200,
        body: json!({"late": true}),
    };
    let put = |of: RequestFingerprint, answer: StoredResponse, by: &ReservedBy| {
        let (c, k, by) = (&c, k.clone(), by.clone());
        async move { c.put(k, of, answer, KeyBinding::Permanent, &by).await }
    };
    assert_eq!(c.keep(&k, &a).await, Ok(false));
    c.abandon(&k, &a).await;
    put(fp(2), late.clone(), &a).await;
    assert_eq!(claim(&a).await, ReplayClaim::InFlight, "it is b's");
    put(of, resp(), &b).await;
    put(fp(2), late, &a).await;
    assert_eq!(claim(&a).await, ReplayClaim::Hit(resp()));
}

/// The effect was made and its answer cannot be sealed. A creating key is
/// marked as used, with nothing sealed. Any other is free again.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_cannot_be_sealed_still_binds_a_creating_key() {
    let db = "ordo_idem_unsealed";
    // No space has a key here.
    let none = ordo_crypto::LocalKeyProvider::from_master(
        [7; 32],
        Box::new(ordo_crypto::custody::MemoryKeyStore::default()),
    );
    let c = cache_with(db, Arc::new(none)).await;
    let p = pool(db).await;
    p.rows("DELETE FROM \"$idempotency\"").await.unwrap();
    for (k, binding, then) in [
        ("creates", KeyBinding::Permanent, ReplayClaim::Applied),
        ("other", KeyBinding::UntilExpiry, ReplayClaim::Reserved),
    ] {
        let k = key(k);
        assert_eq!(
            c.claim(&k, &fp(1), binding, &me()).await,
            ReplayClaim::Reserved
        );
        c.put(k.clone(), fp(1), resp(), binding, &me()).await;
        assert_eq!(c.claim(&k, &fp(1), binding, &me()).await, then);
        let other = c.claim(&k, &fp(2), binding, &me()).await;
        assert_eq!(other, ReplayClaim::Mismatch);
    }
    let sealed = "SELECT 1 FROM \"$idempotency\" WHERE \"response\" IS NOT NULL";
    assert!(p.rows(sealed).await.unwrap().is_empty());
}

/// The sweep reads an index of what it may take, not the keys it keeps.
#[tokio::test(flavor = "multi_thread")]
async fn the_sweep_reads_its_index() {
    let db = "ordo_idem_index";
    let _ = cache(db).await;
    let p = pool(db).await;
    p.rows("DELETE FROM \"$idempotency\"").await.unwrap();
    p.rows(
        "INSERT INTO \"$idempotency\" (\"$space\", \"principal\", \"op\", \"key\", \
           \"fingerprint\", \"state\", \"reserved_at\", \"stored_at\", \"permanent\") \
         SELECT 'conformance', 'usr_a', 'op', n::text, 'f', 'done', \
           now() - interval '2 hours', now() - interval '2 hours', true \
         FROM generate_series(1, 5000) n",
    )
    .await
    .expect("kept keys");
    p.rows("ANALYZE \"$idempotency\"").await.expect("analyzed");
    for page in ordo_exec::replay_cache::sweep_pages(HOUR, 1000) {
        let plan = p.rows(&format!("EXPLAIN {page}")).await.expect("a plan");
        let plan = format!("{plan:?}");
        assert!(plan.contains("$idempotency_sweep"), "{plan}");
    }
}

/// The table as an Ordo before this one made it gains what is new, and its rows
/// stay (`scripts/upgrade-continuity.sh` boots a whole server over one).
#[tokio::test(flavor = "multi_thread")]
async fn a_table_of_an_earlier_ordo_gains_the_new_columns() {
    let db = "ordo_idem_earlier";
    let _ = cache(db).await;
    let p = pool(db).await;
    p.rows(
        "DELETE FROM \"$idempotency\"; \
         ALTER TABLE \"$idempotency\" DROP COLUMN \"permanent\", DROP COLUMN \"reserved_by\", \
           DROP COLUMN \"key_version\", DROP COLUMN \"sealed_version\"; \
         INSERT INTO \"$idempotency\" (\"$space\", \"principal\", \"op\", \"key\", \
           \"fingerprint\", \"state\", \"reserved_at\") \
         VALUES ('conformance', 'usr_a', 'op', 'old', 'f', 'pending', now())",
    )
    .await
    .expect("the earlier table");
    let c = cache(db).await;
    let claimed = c
        .claim(&key("k"), &fp(1), KeyBinding::Permanent, &me())
        .await;
    assert_eq!(claimed, ReplayClaim::Reserved);
    let kept = p.rows("SELECT 1 FROM \"$idempotency\"").await.unwrap();
    assert_eq!(kept.len(), 2);
}

/// The table as the Ordo before the hash made it.
const PLAIN_TABLE: &str = r#"
DROP TABLE IF EXISTS "$idempotency";
CREATE TABLE "$idempotency" (
    "$space" text NOT NULL, "principal" text NOT NULL, "op" text NOT NULL, "key" text NOT NULL,
    "fingerprint" text NOT NULL, "state" text NOT NULL, "status" int, "response" bytea,
    "reserved_at" timestamptz NOT NULL, "stored_at" timestamptz,
    "permanent" boolean NOT NULL DEFAULT false, "reserved_by" text,
    PRIMARY KEY ("$space", "principal", "op", "key")
)"#;

/// **A key sent before the upgrade still finds its row after it**, whatever the
/// row says, and a second run changes nothing. The database and Rust make the
/// same hash of every text, and a client that sent the hash of its other key as
/// a key has 2 rows still.
#[tokio::test(flavor = "multi_thread")]
async fn rows_with_the_text_of_their_key_are_hashed_once_and_found() {
    let db = "ordo_idem_plain_rows";
    let p = pool(db).await;
    p.rows(PLAIN_TABLE).await.expect("the earlier table");
    let custody = keys();
    let space = ordo_crypto::SpaceId("conformance".into());
    let lease = custody
        .release(&space, ordo_crypto::Purpose::Write, "test")
        .expect("a lease");
    let hash_of_done = h("done");
    let odd = "it's \u{e9}\u{4e2d}\u{1f511}\u{1f}\\x";
    let long = "k".repeat(230_000);
    let all = [
        // Key, has an answer, permanent, state.
        ("pending", false, false, "pending"),
        ("done", true, false, "done"),
        (hash_of_done.as_str(), true, false, "done"),
        ("made", true, true, "done"),
        ("stripped", false, true, "done"),
        (odd, true, false, "done"),
        (long.as_str(), true, false, "done"),
    ];
    for (k, answered, permanent, state) in all {
        let body = json!({ "of": h(k) }).to_string();
        let anchor = format!("usr_a\u{1f}placeOrder\u{1f}{k}");
        let at = ordo_crypto::Anchor::Key(&anchor);
        let sealed = custody
            .seal_at(&lease, "$idempotency", "response", at, body.as_bytes())
            .expect("sealed");
        let (status, response) = match answered {
            true => ("201".into(), format!("'\\x{}'", ordo_crypto::hex(&sealed))),
            false => ("NULL".to_string(), "NULL".to_string()),
        };
        let at = if state == "done" { "now()" } else { "NULL" };
        p.rows(&format!(
            "INSERT INTO \"$idempotency\" VALUES ('conformance', 'usr_a', 'placeOrder', '{}', \
               '{}', '{state}', {status}, {response}, now(), {at}, {permanent}, 'me')",
            k.replace('\'', "''"),
            fp(1).hex(),
        ))
        .await
        .expect("an earlier row");
    }

    let mut want = all.map(|(k, ..)| h(k));
    want.sort();
    let whole = "SELECT * FROM \"$idempotency\" ORDER BY \"key\"";
    let mut before = None;
    for run in 1..=2 {
        // A cache of its own each time, as a server that starts has.
        let c = PgReplayCache::new(p.clone(), custody.clone()).with_bounds(HOUR, HOUR);
        c.ensure_table().await.expect("converted");
        assert_eq!(stored(&p).await, want, "run {run}");
        let rows = p.rows(whole).await.unwrap();
        assert_eq!(*before.get_or_insert(rows.clone()), rows, "run {run}");
        for (k, answered, permanent, state) in all {
            let binding = match permanent {
                true => KeyBinding::Permanent,
                false => KeyBinding::UntilExpiry,
            };
            let claimed = c.claim(&key(k), &fp(1), binding, &me()).await;
            let expected = match (answered, state) {
                (true, _) => ReplayClaim::Hit(StoredResponse {
                    status: 201,
                    body: json!({ "of": h(k) }),
                }),
                (false, "pending") => ReplayClaim::InFlight,
                (false, _) => ReplayClaim::Applied,
            };
            let name = &k[..k.len().min(12).min(k.find('\u{e9}').unwrap_or(12))];
            assert_eq!(claimed, expected, "run {run}: {name}");
            let other = c.claim(&key(k), &fp(2), binding, &me()).await;
            assert_eq!(other, ReplayClaim::Mismatch, "run {run}: {name}");
        }
    }

    // The call that was running completes its row, and its answer is sealed
    // at the hash.
    let c = cache_with(db, custody.clone()).await;
    let k = key("pending");
    c.put(k.clone(), fp(1), resp(), KeyBinding::UntilExpiry, &me())
        .await;
    let again = c.claim(&k, &fp(1), KeyBinding::UntilExpiry, &me()).await;
    assert_eq!(again, ReplayClaim::Hit(resp()));

    // Past the window no answer that was sealed at the text is left, the one of
    // a key that stays included.
    p.rows(
        "UPDATE \"$idempotency\" SET \"reserved_at\" = now() - interval '2 hours', \
           \"stored_at\" = now() - interval '2 hours'",
    )
    .await
    .expect("aged");
    forget_expired(&p, HOUR, 100).await.expect("swept");
    let answers = "SELECT 1 FROM \"$idempotency\" WHERE \"response\" IS NOT NULL";
    assert!(p.rows(answers).await.unwrap().is_empty());
    let mut kept = ["made", "stripped"].map(h);
    kept.sort();
    assert_eq!(stored(&p).await, kept);
}

/// An earlier row of `k`, with its text.
async fn plain(p: &Pool, k: &str, of: u8, state: &str, ago: &str) {
    p.rows(&format!(
        "INSERT INTO \"$idempotency\" (\"$space\", \"principal\", \"op\", \"key\", \
           \"fingerprint\", \"state\", \"reserved_at\", \"stored_at\", \"reserved_by\") \
         VALUES ('conformance', 'usr_a', 'placeOrder', '{k}', '{}', '{state}', \
           now() - interval '{ago}', \
           CASE WHEN '{state}' = 'done' THEN now() - interval '{ago}' END, 'me')",
        fp(of).hex()
    ))
    .await
    .expect("an earlier row");
}

/// A converted row is as any other: an expired answer and a reservation nobody
/// kept are reserved anew. Where the key has a hashed row already, that one
/// stays. 2 servers that convert at once lose no row.
#[tokio::test(flavor = "multi_thread")]
async fn converted_rows_expire_go_stale_and_give_way_to_a_hashed_one() {
    let db = "ordo_idem_converted";
    let p = pool(db).await;
    let c = cache(db).await;
    p.rows("DELETE FROM \"$idempotency\"").await.unwrap();
    let until = KeyBinding::UntilExpiry;
    c.claim(&key("both"), &fp(1), until, &me()).await;
    c.put(key("both"), fp(1), resp(), until, &me()).await;
    plain(&p, "both", 2, "done", "0").await;
    plain(&p, "expired", 1, "done", "2 hours").await;
    plain(&p, "stale", 1, "pending", "1 minute").await;
    for n in 0..500 {
        plain(&p, &format!("n{n}"), 1, "pending", "0").await;
    }

    let (q, r) = (pool(db).await, pool(db).await);
    let boot = |p: Pool| async move {
        let c = PgReplayCache::new(p, keys()).with_bounds(HOUR, Duration::from_secs(1));
        c.ensure_table().await.expect("converted");
    };
    tokio::join!(boot(q), boot(r));
    let left = "SELECT count(*), count(*) FILTER (WHERE \"key_version\" = 1) FROM \"$idempotency\"";
    let all = || Some("503".to_string());
    assert_eq!(p.rows(left).await.unwrap(), [[all(), all()]]);

    let both = c.claim(&key("both"), &fp(1), until, &me()).await;
    assert!(
        matches!(both, ReplayClaim::InFlight | ReplayClaim::Hit(_)),
        "the hashed row stays: {both:?}"
    );
    let other = c.claim(&key("both"), &fp(2), until, &me()).await;
    assert_eq!(other, ReplayClaim::Mismatch);
    for k in ["expired", "stale"] {
        let again = c.claim(&key(k), &fp(2), until, &me()).await;
        assert_eq!(again, ReplayClaim::Reserved, "{k}");
        c.put(key(k), fp(2), resp(), until, &me()).await;
    }
}

/// An earlier Ordo beside this one may leave a row whose text is the hash of
/// another key. The call that takes that row over, or completes it, makes it its
/// own, so the next conversion does not hash the hash.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_row_in_the_place_of_a_hash_is_taken_over_as_hashed() {
    let db = "ordo_idem_plain_beside";
    let p = pool(db).await;
    let c = cache(db).await;
    p.rows("DELETE FROM \"$idempotency\"").await.unwrap();
    plain(&p, &h("taken"), 1, "pending", "2 hours").await;
    plain(&p, &h("put"), 1, "pending", "0").await;
    let until = KeyBinding::UntilExpiry;
    let taken = c.claim(&key("taken"), &fp(1), until, &me()).await;
    assert_eq!(taken, ReplayClaim::Reserved);
    c.put(key("put"), fp(1), resp(), until, &me()).await;
    cache(db).await;
    let mut want = ["taken", "put"].map(h);
    want.sort();
    assert_eq!(stored(&p).await, want);
    let plain = "SELECT 1 FROM \"$idempotency\" WHERE \"key_version\" <> 1";
    assert!(p.rows(plain).await.unwrap().is_empty());
}
