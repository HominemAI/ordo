//! K1 and K2: the re-seal pass and the destruction gate, run against the
//! market fixture.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`). Every
//! test owns its own database, as `tests/sealed.rs` does.
//!
//! What has to be true for K1 and K2 to count as landed:
//!
//! - a pass moves **every** payload row and every live sealed column off
//!   the old epoch, and every blind-index digest is byte-identical after
//!   it;
//! - every value read through the ordinary path is byte-identical before
//!   and after, while every envelope has changed;
//! - a pass killed mid-way resumes from its cursor and counts every row
//!   exactly once;
//! - a row written during the pass is skipped, never clobbered, and the
//!   skip is a real race and not a mock;
//! - a re-sealed value that does not open back to what was read aborts the
//!   chunk with nothing committed;
//! - the gate refuses by population name with the exact count, and once
//!   it clears and the epoch is destroyed, every envelope captured before
//!   the pass refuses to open while every live value still reads.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ordo_commandlog::{SpaceId, Timestamp, Value};
use ordo_conformance::{Fixture, Pg, RunOnPsql, WriteLog};
use ordo_crypto::{
    Anchor, BlindValue, Epoch, KeyError, KeyLease, KeyProvider, NonceBase, Purpose, SealedHandle,
    SpaceId as CryptoSpace,
};
use ordo_exec::keystore::{self, Fence};
use ordo_exec::reseal::{self, Gate, PassState, Population, Reseal, ResealError, Step};
use ordo_exec::sealed::{self, Reader, Resolved};
use ordo_exec::{undo, Executor, LoggedExecutor, Pool, PoolConfig};
use ordo_schema::Schema;

// ── plumbing ─────────────────────────────────────────────────────────────

struct Env {
    pool: Pool,
    fixture: Arc<Fixture>,
    schema: Schema,
    log: Arc<Mutex<WriteLog>>,
    pg: Pg,
    space: CryptoSpace,
}

async fn env(db: &str) -> Env {
    let f = Fixture::load().expect("fixture");
    let admin = Pg {
        db: "postgres".into(),
        ..Pg::default()
    };
    let _ = admin.exec(&format!("CREATE DATABASE {db}"));
    let pg = Pg {
        db: db.to_string(),
        ..Pg::default()
    };
    f.reset(&pg).expect("seeded");
    let pool = Pool::connect(PoolConfig {
        db: db.to_string(),
        size: 4,
        acquire_timeout: Duration::from_secs(5),
        ..PoolConfig::from_env()
    })
    .await
    .expect("boot");
    pool.ensure_platform_tables()
        .await
        .expect("platform tables");
    reseal::ensure_tables(&pool).await.expect("$reseal");
    pool.rows("DELETE FROM \"$commandlog\"").await.unwrap();
    pool.rows("DELETE FROM \"$checkpoints\"").await.unwrap();
    pool.rows("DELETE FROM \"$sealedpayload\"").await.unwrap();
    pool.rows("DELETE FROM \"$reseal\"").await.unwrap();
    let schema = f.schema.clone();
    Env {
        pool,
        fixture: Arc::new(f),
        schema,
        log: Arc::new(Mutex::new(WriteLog::new())),
        pg,
        space: space(),
    }
}

fn space() -> CryptoSpace {
    CryptoSpace("conformance".into())
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Env {
    fn keys(&self) -> &dyn KeyProvider {
        self.fixture.keys.as_ref()
    }

    fn executor(&self) -> LoggedExecutor {
        LoggedExecutor::new(
            Executor {
                pool: self.pool.clone(),
                schema: self.fixture.schema.clone(),
                registry: self.fixture.registry.clone(),
                keys: self.fixture.keys.clone(),
                space: ordo_conformance::fixture_space(),
            },
            "conformance",
        )
    }

    async fn write(&self, call: &str) {
        self.executor()
            .write_as(
                self.fixture.clone(),
                self.log.clone(),
                call.to_string(),
                "mem_1".to_string(),
            )
            .await
            .unwrap_or_else(|e| panic!("write `{call}`: {e}"));
    }

    fn engine<'a>(&'a self, keys: &'a dyn KeyProvider, chunk: usize) -> Reseal<'a> {
        Reseal {
            pool: &self.pool,
            tenant: None,
            keys,
            schema: &self.schema,
            space: &self.space,
            chunk,
            stores: None,
        }
    }

    /// Step until idle, returning every step taken.
    async fn drain(&self, keys: &dyn KeyProvider, chunk: usize) -> Vec<Step> {
        let engine = self.engine(keys, chunk);
        let mut steps = Vec::new();
        for _ in 0..10_000 {
            let s = engine.step(now()).await.expect("a step");
            let idle = s == Step::Idle;
            steps.push(s);
            if idle {
                return steps;
            }
        }
        panic!("the pass did not terminate: {steps:?}");
    }

    fn lease(&self) -> KeyLease {
        self.keys()
            .release(&space(), Purpose::Write, "test")
            .expect("release")
    }

    async fn rows(&self, sql: &str) -> Vec<Vec<Option<String>>> {
        self.pool.rows(sql).await.unwrap()
    }

    async fn one(&self, sql: &str) -> Option<String> {
        self.rows(sql).await.first()?.first()?.clone()
    }

    async fn one_as_text(&self, sql: &str) -> String {
        self.one(sql).await.unwrap_or_default()
    }

    /// The `orders.memo` envelope on a row, raw.
    async fn memo_envelope(&self, id: &str) -> Vec<u8> {
        let raw = self
            .one(&format!(
                "SELECT encode(\"memo\", 'hex') FROM \"orders\" WHERE \"id\" = '{id}'"
            ))
            .await
            .expect("a row");
        ordo_crypto::sealed::unhex(&format!("\\x{raw}")).unwrap()
    }

    /// The `orders.memo` envelope on a row, opened.
    async fn memo_of(&self, id: &str) -> Option<String> {
        let bytes = self.memo_envelope(id).await;
        if bytes.is_empty() {
            return None;
        }
        let plain = self
            .keys()
            .open_at(&self.lease(), "orders", "memo", Anchor::Row(id), &bytes)
            .expect("the row's own envelope opens");
        Some(String::from_utf8(plain).unwrap())
    }

    /// Every `email$bidx`, by customer.
    async fn digests(&self) -> BTreeMap<String, String> {
        self.rows("SELECT \"id\", encode(\"email$bidx\", 'hex') FROM \"customers\" ORDER BY \"id\"")
            .await
            .into_iter()
            .map(|r| (r[0].clone().unwrap(), r[1].clone().unwrap()))
            .collect()
    }

    /// Every payload row: handle to `(epoch, envelope hex)`.
    async fn payloads(&self) -> BTreeMap<String, (u8, String)> {
        self.rows(
            "SELECT encode(\"ref\", 'hex'), \"epoch\", encode(\"payload\", 'hex') \
             FROM \"$sealedpayload\" ORDER BY \"ref\"",
        )
        .await
        .into_iter()
        .map(|r| {
            (
                r[0].clone().unwrap(),
                (
                    r[1].clone().unwrap().parse().unwrap(),
                    r[2].clone().unwrap(),
                ),
            )
        })
        .collect()
    }

    async fn resolve(&self, handle: &SealedHandle) -> Resolved {
        sealed::resolve(
            Reader::Pool(&self.pool),
            self.keys(),
            &self.lease(),
            &space(),
            handle,
        )
        .await
        .expect("the store answers")
    }

    /// Every handle any image in the chain carries for `orders.memo`.
    async fn handles(&self) -> Vec<SealedHandle> {
        let rows = self
            .rows("SELECT \"body\" FROM \"$commandlog\" WHERE \"space\" = 'conformance' ORDER BY \"idx\"")
            .await;
        let mut out = Vec::new();
        for r in rows {
            let body = ordo_crypto::sealed::unhex(r[0].as_deref().unwrap()).unwrap();
            let group = ordo_commandlog::chain::decode_group(&body).unwrap();
            for c in &group.commands {
                for image in [c.before.as_ref(), c.after.as_ref()].into_iter().flatten() {
                    if let Some(Value::SealedRef(h)) = image.get("memo") {
                        out.push(*h);
                    }
                }
            }
        }
        out
    }

    async fn remaining(&self, epoch: Epoch) -> reseal::Remaining {
        reseal::remaining(&self.pool, &self.schema, self.keys(), &space(), epoch)
            .await
            .unwrap()
    }
}

// ── an interposing provider ──────────────────────────────────────────────

/// A population name and the act to run once, on the first `seal` under a
/// `Reseal` lease for that population.
type Hook = (String, Box<dyn FnOnce() + Send>);

/// A provider that forwards everything and lets a test act **between** the
/// pass reading a row and the pass writing it back. The hook runs on the
/// first `seal` under a `Reseal` lease whose correlation names the given
/// population, which is the moment the pass holds the old bytes in hand.
struct Interposed {
    inner: Arc<dyn KeyProvider>,
    on_seal: Mutex<Option<Hook>>,
    /// Corrupt what `open` returns for envelopes under this epoch, under a
    /// `Reseal` lease only: the verification's second `open` sees a
    /// different plaintext and the chunk must abort.
    corrupt_open_under: Option<Epoch>,
}

impl Interposed {
    fn new(inner: Arc<dyn KeyProvider>) -> Interposed {
        Interposed {
            inner,
            on_seal: Mutex::new(None),
            corrupt_open_under: None,
        }
    }
}

impl KeyProvider for Interposed {
    fn name(&self) -> &'static str {
        "Interposed"
    }
    fn release(&self, s: &CryptoSpace, p: Purpose, c: &str) -> Result<KeyLease, KeyError> {
        self.inner.release(s, p, c)
    }
    fn seal_at(
        &self,
        l: &KeyLease,
        e: &str,
        f: &str,
        a: Anchor<'_>,
        v: &[u8],
    ) -> Result<Vec<u8>, KeyError> {
        // Outside a pass it names the table a writer seals for.
        if l.purpose == Purpose::Reseal || e.starts_with('$') {
            let hook = {
                let mut g = self.on_seal.lock().unwrap();
                match g.take() {
                    Some((of, hook)) if of == e || l.correlation.ends_with(&format!(":{of}")) => {
                        Some(hook)
                    }
                    other => {
                        *g = other;
                        None
                    }
                }
            };
            if let Some(hook) = hook {
                hook();
            }
        }
        self.inner.seal_at(l, e, f, a, v)
    }
    fn open_at(
        &self,
        l: &KeyLease,
        e: &str,
        f: &str,
        a: Anchor<'_>,
        v: &[u8],
    ) -> Result<Vec<u8>, KeyError> {
        let mut plain = self.inner.open_at(l, e, f, a, v)?;
        if l.purpose == Purpose::Reseal
            && self.corrupt_open_under.is_some()
            && ordo_crypto::envelope_epoch(v) == self.corrupt_open_under
        {
            if let Some(b) = plain.first_mut() {
                *b ^= 1;
            } else {
                plain.push(1);
            }
        }
        Ok(plain)
    }
    #[allow(clippy::too_many_arguments)]
    fn seal_chunk(
        &self,
        l: &KeyLease,
        e: &str,
        f: &str,
        a: Anchor<'_>,
        ep: Epoch,
        b: &NonceBase,
        c: u32,
        last: bool,
        v: &[u8],
    ) -> Result<Vec<u8>, KeyError> {
        self.inner.seal_chunk(l, e, f, a, ep, b, c, last, v)
    }
    #[allow(clippy::too_many_arguments)]
    fn open_chunk(
        &self,
        l: &KeyLease,
        e: &str,
        f: &str,
        a: Anchor<'_>,
        ep: Epoch,
        b: &NonceBase,
        c: u32,
        last: bool,
        v: &[u8],
    ) -> Result<Vec<u8>, KeyError> {
        self.inner.open_chunk(l, e, f, a, ep, b, c, last, v)
    }
    fn blind_index(
        &self,
        s: &CryptoSpace,
        e: &str,
        f: &str,
        v: BlindValue<'_>,
    ) -> Result<[u8; 32], KeyError> {
        self.inner.blind_index(s, e, f, v)
    }
    fn current_epoch(&self, s: &CryptoSpace) -> Result<Epoch, KeyError> {
        self.inner.current_epoch(s)
    }
    fn rotate(&self, s: &CryptoSpace, r: &str) -> Result<Epoch, KeyError> {
        self.inner.rotate(s, r)
    }
    fn create_space(&self, s: &CryptoSpace) -> Result<(), KeyError> {
        self.inner.create_space(s)
    }
    fn destroy_epoch(&self, s: &CryptoSpace, e: Epoch) -> Result<(), KeyError> {
        self.inner.destroy_epoch(s, e)
    }
    fn destroy_space(&self, s: &CryptoSpace) -> Result<(), KeyError> {
        self.inner.destroy_space(s)
    }
}

// ── K1 ───────────────────────────────────────────────────────────────────

/// **K1's done-when, first half.** A pass moves every payload row and
/// every live sealed column, the digests do not move, and every value
/// reads back byte-identical through both the column and the handle.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_moves_every_population_and_no_digest() {
    let e = env("ordo_reseal_pass").await;
    e.write(r#"setMemo($order: "ord_1", $memo: "first")"#).await;
    e.write(r#"setMemo($order: "ord_2", $memo: "second")"#)
        .await;
    e.write(r#"setMemo($order: "ord_1", $memo: "third")"#).await;

    let old: Epoch = e.keys().current_epoch(&space()).unwrap();
    let digests_before = e.digests().await;
    let payloads_before = e.payloads().await;
    let memos_before: Vec<(String, Option<String>)> = {
        let mut v = Vec::new();
        for id in ["ord_1", "ord_2", "ord_3"] {
            v.push((id.into(), e.memo_of(id).await));
        }
        v
    };
    let envelopes_before: Vec<Vec<u8>> = {
        let mut v = Vec::new();
        for id in ["ord_1", "ord_2"] {
            v.push(e.memo_envelope(id).await);
        }
        v
    };
    let handles = e.handles().await;
    assert!(
        handles.len() >= 4,
        "three converges image at least four payloads"
    );
    let mut resolved_before = Vec::new();
    for h in &handles {
        resolved_before.push(e.resolve(h).await);
    }
    assert!(payloads_before.values().all(|(ep, _)| *ep == old));
    let before = e.remaining(old).await;
    assert_eq!(before.payloads, payloads_before.len() as i64);
    assert_eq!(
        before.columns, 2,
        "ord_1 and ord_2 carry envelopes; ord_3 is empty"
    );

    let new = reseal::enqueue_rotation(&e.pool, e.keys(), &space(), "test", now())
        .await
        .expect("rotation");
    assert_eq!(new, old + 1);
    assert_eq!(e.keys().current_epoch(&space()).unwrap(), new);
    // Rotation alone moved nothing and broke nothing.
    assert_eq!(e.remaining(old).await, before);
    assert_eq!(e.memo_of("ord_1").await.as_deref(), Some("third"));

    let steps = e.drain(e.keys(), 2).await;
    let completed = steps
        .iter()
        .filter(|s| matches!(s, Step::Completed { .. }))
        .count();
    assert_eq!(completed, 1, "completed exactly once: {steps:?}");
    assert!(
        !steps.iter().any(|s| matches!(s, Step::Blocked { .. })),
        "nothing is blocked in a space with no objects: {steps:?}"
    );

    // The done-when's numbers.
    assert_eq!(e.remaining(old).await.total(), 0);
    assert_eq!(
        sealed::epoch_payload_count(&e.pool, &space(), old)
            .await
            .unwrap(),
        0
    );
    let no_old_column = e
        .one(&format!(
            "SELECT count(*) FROM \"orders\" WHERE length(\"memo\") > 0 AND get_byte(\"memo\", 0) = {old}"
        ))
        .await;
    assert_eq!(no_old_column.as_deref(), Some("0"));

    // Digests did not move.
    assert_eq!(e.digests().await, digests_before);

    // Every value reads back identical, through the column and through the
    // handle, and every envelope changed.
    for (id, memo) in &memos_before {
        assert_eq!(&e.memo_of(id).await, memo, "{id}");
    }
    for (i, id) in ["ord_1", "ord_2"].iter().enumerate() {
        let after = e.memo_envelope(id).await;
        assert_ne!(after, envelopes_before[i], "{id}'s envelope did not change");
        assert_eq!(ordo_crypto::envelope_epoch(&after), Some(new));
    }
    for (h, before) in handles.iter().zip(&resolved_before) {
        assert_eq!(&e.resolve(h).await, before);
    }
    let payloads_after = e.payloads().await;
    assert_eq!(
        payloads_after.len(),
        payloads_before.len(),
        "no row added or lost"
    );
    for (r, (ep, bytes)) in &payloads_after {
        assert_eq!(*ep, new, "{r} is not under the new epoch");
        assert_ne!(
            bytes, &payloads_before[r].1,
            "{r}'s envelope did not change"
        );
    }

    // The pass rows say so.
    let rows = reseal::passes(&e.pool, &space()).await.unwrap();
    assert_eq!(rows.len(), Population::ALL.len());
    for r in &rows {
        assert_eq!(r.state, PassState::Done, "{r:?}");
        assert!(r.finished_at.is_some());
        assert_eq!(r.from_epoch, old);
        assert_eq!(r.to_epoch, new);
    }
    let done: i64 = rows.iter().map(|r| r.rows_done).sum();
    assert_eq!(done, before.payloads + before.columns);
    assert_eq!(rows.iter().map(|r| r.rows_skipped).sum::<i64>(), 0);
}

/// A pass stopped after three chunks resumes from its cursor under a new
/// engine, and the counts show every row processed exactly once.
#[tokio::test(flavor = "multi_thread")]
async fn a_killed_pass_resumes_from_its_cursor() {
    let e = env("ordo_reseal_resume").await;
    for (id, memo) in [
        ("ord_1", "a"),
        ("ord_2", "b"),
        ("ord_3", "c"),
        ("ord_1", "d"),
    ] {
        e.write(&format!(r#"setMemo($order: "{id}", $memo: "{memo}")"#))
            .await;
    }
    let old = e.keys().current_epoch(&space()).unwrap();
    let before = e.remaining(old).await;
    let total = before.payloads + before.columns;
    assert!(total >= 8, "{before:?}");
    reseal::enqueue_rotation(&e.pool, e.keys(), &space(), "test", now())
        .await
        .unwrap();

    {
        let engine = e.engine(e.keys(), 1);
        for _ in 0..3 {
            let s = engine.step(now()).await.unwrap();
            assert!(matches!(s, Step::Moved { done: 1, .. }), "{s:?}");
        }
        // The engine is dropped here: the state is in `$reseal`, not in it.
    }
    let rows = reseal::passes(&e.pool, &space()).await.unwrap();
    let payloads = rows
        .iter()
        .find(|r| r.population == Population::Payloads)
        .unwrap();
    assert_eq!(payloads.state, PassState::Running);
    assert_eq!(payloads.rows_done, 3);
    assert!(payloads.cursor.is_some(), "the cursor is persisted");
    assert_eq!(e.remaining(old).await.total(), total - 3);

    let steps = e.drain(e.keys(), 1).await;
    assert_eq!(
        steps
            .iter()
            .filter(|s| matches!(s, Step::Completed { .. }))
            .count(),
        1
    );
    assert_eq!(e.remaining(old).await.total(), 0);
    let rows = reseal::passes(&e.pool, &space()).await.unwrap();
    assert_eq!(rows.iter().map(|r| r.rows_done).sum::<i64>(), total);
    assert_eq!(rows.iter().map(|r| r.rows_skipped).sum::<i64>(), 0);
    for id in ["ord_2", "ord_3"] {
        assert!(e.memo_of(id).await.is_some(), "{id}");
    }
    assert_eq!(e.memo_of("ord_1").await.as_deref(), Some("d"));
}

/// **The race, real.** Between the pass reading `ord_1`'s envelope and
/// writing it back, another writer commits a new value under the new
/// epoch. The CAS on the old bytes finds no row, the pass counts a skip,
/// and the row holds the newer value.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_written_during_the_pass_is_skipped_not_clobbered() {
    let e = env("ordo_reseal_race").await;
    e.write(r#"setMemo($order: "ord_1", $memo: "stale")"#).await;
    let old = e.keys().current_epoch(&space()).unwrap();
    reseal::enqueue_rotation(&e.pool, e.keys(), &space(), "test", now())
        .await
        .unwrap();

    let keys = Interposed::new(e.fixture.keys.clone());
    let pg = e.pg.clone();
    let inner = e.fixture.keys.clone();
    *keys.on_seal.lock().unwrap() = Some((
        "columns".into(),
        Box::new(move || {
            // A concurrent writer: seals "fresh" under the current (new)
            // epoch and commits it on its own connection while the pass
            // holds the stale bytes.
            let lease = inner.release(&space(), Purpose::Write, "writer").unwrap();
            let env = inner
                .seal_at(&lease, "orders", "memo", Anchor::Row("ord_1"), b"fresh")
                .unwrap();
            pg.exec(&format!(
                "UPDATE \"orders\" SET \"memo\" = '\\x{}'::bytea WHERE \"id\" = 'ord_1'",
                ordo_crypto::hex(&env)
            ))
            .expect("the concurrent write commits");
        }),
    ));

    let steps = e.drain(&keys, 8).await;
    assert!(steps.iter().any(|s| matches!(s, Step::Completed { .. })));
    assert!(
        keys.on_seal.lock().unwrap().is_none(),
        "the concurrent write ran"
    );
    assert_eq!(e.memo_of("ord_1").await.as_deref(), Some("fresh"));
    assert_eq!(e.remaining(old).await.total(), 0);
    let rows = reseal::passes(&e.pool, &space()).await.unwrap();
    let columns = rows
        .iter()
        .find(|r| r.population == Population::Columns)
        .unwrap();
    assert_eq!(columns.rows_skipped, 1, "{columns:?}");
    assert_eq!(columns.rows_done, 0, "{columns:?}");
}

/// A re-sealed value that does not open back to what was read aborts the
/// chunk: nothing committed, the cursor where it was, and the attempt
/// counted.
#[tokio::test(flavor = "multi_thread")]
async fn a_verification_mismatch_aborts_the_chunk() {
    let e = env("ordo_reseal_verify").await;
    e.write(r#"setMemo($order: "ord_1", $memo: "kept")"#).await;
    let old = e.keys().current_epoch(&space()).unwrap();
    let new = reseal::enqueue_rotation(&e.pool, e.keys(), &space(), "test", now())
        .await
        .unwrap();
    let before = e.payloads().await;

    let mut keys = Interposed::new(e.fixture.keys.clone());
    keys.corrupt_open_under = Some(new);
    let engine = e.engine(&keys, 8);
    let err = engine.step(now()).await.expect_err("the chunk aborts");
    assert!(
        matches!(
            err,
            ResealError::Verify {
                population: Population::Payloads,
                ..
            }
        ),
        "{err}"
    );
    let text = err.to_string();
    assert!(text.contains("not committed"), "{text}");
    assert!(
        !text.contains("kept"),
        "the refusal never names a value: {text}"
    );

    assert_eq!(e.payloads().await, before, "nothing committed");
    assert_eq!(e.remaining(old).await.payloads, before.len() as i64);
    let rows = reseal::passes(&e.pool, &space()).await.unwrap();
    let payloads = rows
        .iter()
        .find(|r| r.population == Population::Payloads)
        .unwrap();
    assert_eq!(payloads.rows_done, 0);
    assert!(payloads.cursor.is_none(), "{payloads:?}");
    assert_eq!(payloads.attempts, 1, "{payloads:?}");

    // The honest provider finishes what the corrupting one could not.
    let steps = e.drain(e.keys(), 8).await;
    assert!(steps.iter().any(|s| matches!(s, Step::Completed { .. })));
    assert_eq!(e.memo_of("ord_1").await.as_deref(), Some("kept"));
}

// ── K2 ───────────────────────────────────────────────────────────────────

/// **K2's done-when.** The gate refuses by name with the exact count while
/// anything is under the epoch, and clears once the pass has run. After
/// `destroy_epoch`, every envelope captured before the pass refuses to
/// open, every live value still reads, and a payload re-tagged under the
/// destroyed epoch resolves `Destroyed` and refuses the revert with the
/// typed rejection.
#[tokio::test(flavor = "multi_thread")]
async fn the_gate_refuses_by_name_with_the_count() {
    let e = env("ordo_reseal_gate").await;
    e.write(r#"setMemo($order: "ord_1", $memo: "one")"#).await;
    e.write(r#"setMemo($order: "ord_2", $memo: "two")"#).await;
    let old = e.keys().current_epoch(&space()).unwrap();

    // The write epoch is named as such, before anything is counted.
    assert_eq!(
        reseal::destroy_gate(&e.pool, &e.schema, e.keys(), &space(), old)
            .await
            .unwrap(),
        Gate::Current
    );

    let captured: Vec<(String, Vec<u8>)> = {
        let mut v = Vec::new();
        for id in ["ord_1", "ord_2"] {
            v.push((id.to_string(), e.memo_envelope(id).await));
        }
        v
    };
    let captured_payloads = e.payloads().await;
    let plain_before: Vec<Option<String>> = {
        let mut v = Vec::new();
        for id in ["ord_1", "ord_2"] {
            v.push(e.memo_of(id).await);
        }
        v
    };

    reseal::enqueue_rotation(&e.pool, e.keys(), &space(), "test", now())
        .await
        .unwrap();

    // Refused by name, with the number.
    let gate = reseal::destroy_gate(&e.pool, &e.schema, e.keys(), &space(), old)
        .await
        .unwrap();
    assert_eq!(
        gate,
        Gate::Refused {
            population: Population::Payloads,
            count: captured_payloads.len() as i64
        }
    );

    let steps = e.drain(e.keys(), 8).await;
    assert!(steps.iter().any(|s| matches!(s, Step::Completed { .. })));
    let gate = reseal::destroy_gate(&e.pool, &e.schema, e.keys(), &space(), old)
        .await
        .unwrap();
    let Gate::Clear { resealed_at } = gate else {
        panic!("{gate:?}");
    };
    assert!(
        resealed_at.is_some(),
        "the pass's finish is the date printed"
    );

    e.keys().destroy_epoch(&space(), old).expect("destroy");

    // Every envelope captured before the pass refuses, per row.
    let lease = e.lease();
    for (id, env) in &captured {
        let refused = e
            .keys()
            .open_at(&lease, "orders", "memo", Anchor::Row(id), env);
        assert_eq!(refused, Err(KeyError::UnknownEpoch(old)), "{id}");
    }
    for (r, (_, hex)) in &captured_payloads {
        let bytes = ordo_crypto::sealed::unhex(&format!("\\x{hex}")).unwrap();
        let refused = e
            .keys()
            .open_at(&lease, "orders", "memo", Anchor::Row("ord_1"), &bytes);
        assert_eq!(refused, Err(KeyError::UnknownEpoch(old)), "{r}");
    }
    // Every live value still reads, byte-identical.
    for (i, id) in ["ord_1", "ord_2"].iter().enumerate() {
        assert_eq!(e.memo_of(id).await, plain_before[i], "{id}");
    }
    for h in e.handles().await {
        assert!(matches!(e.resolve(&h).await, Resolved::Payload(_)));
    }

    // A payload left under the destroyed epoch (put back by the test, as a
    // backup restored over this deployment would) resolves `Destroyed`
    // and the revert refuses with the typed rejection, never an empty
    // value.
    let handles = e.handles().await;
    let target = handles[0];
    let (_, hex) = &captured_payloads[&ordo_crypto::hex(&target)];
    e.rows(&format!(
        "UPDATE \"$sealedpayload\" SET \"payload\" = '\\x{hex}'::bytea, \"epoch\" = {old} \
         WHERE \"ref\" = '\\x{}'::bytea",
        ordo_crypto::hex(&target)
    ))
    .await;
    assert_eq!(e.resolve(&target).await, Resolved::Destroyed(old));
    let first = e
        .one("SELECT \"correlation\" FROM \"$commandlog\" WHERE \"idx\" = 0")
        .await
        .unwrap();
    let refused = undo::revert(
        &e.pool,
        &e.schema,
        Some(e.keys()),
        None,
        None,
        &SpaceId("conformance".into()),
        &ordo_commandlog::CorrelationId(first),
        "mem_1",
        Timestamp(20),
    )
    .await
    .expect_err("a revert cannot invent a value whose key is gone");
    let msg = refused.to_string();
    assert!(msg.contains("destroyed"), "{msg}");
}

// ── K1d: objects ─────────────────────────────────────────────────────────

/// A one-entity schema with one external blob field, the shape
/// `tests/blobgc.rs` uses for the same reason: what is under test is the
/// object move, and a wide schema would only add columns nothing reads.
const BLOB_SRC: &str = "\
domain k @ 1.0.0
entity docs (key: doc) {
  title: text
  scan:  blob?
}
";

struct BlobEnv {
    pool: Pool,
    schema: Schema,
    dir: std::path::PathBuf,
    stores: ordo_blob::SingleStore,
    pipe: ordo_blob::BlobPipeline,
    keys: Arc<dyn KeyProvider>,
}

impl Drop for BlobEnv {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

async fn blob_env(db: &str) -> BlobEnv {
    use ordo_syntax::parse_program;
    let admin = Pg {
        db: "postgres".into(),
        ..Pg::default()
    };
    let _ = admin.exec(&format!("CREATE DATABASE {db}"));
    let pg = Pg {
        db: db.to_string(),
        ..Pg::default()
    };
    Fixture::load()
        .expect("fixture")
        .reset(&pg)
        .expect("seeded");
    let pool = Pool::connect(PoolConfig {
        db: db.to_string(),
        size: 4,
        acquire_timeout: Duration::from_secs(5),
        ..PoolConfig::from_env()
    })
    .await
    .expect("boot");
    pool.ensure_platform_tables()
        .await
        .expect("platform tables");
    reseal::ensure_tables(&pool).await.expect("$reseal");
    let schema = ordo_schema::build(&parse_program(BLOB_SRC).expect("parses")).expect("builds");
    pool.rows("DROP TABLE IF EXISTS \"docs\"").await.unwrap();
    for stmt in ordo_schema::ddl_for(&schema)
        .expect("ddl")
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.contains("\"docs\""))
    {
        pool.rows(stmt)
            .await
            .unwrap_or_else(|e| panic!("{stmt}: {e}"));
    }
    for t in ["$blobref", "$blobtomb", "$sealedpayload", "$reseal"] {
        pool.rows(&format!("DELETE FROM \"{t}\"")).await.unwrap();
    }
    let dir = std::env::temp_dir().join(format!("ordo-reseal-{db}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = ordo_blob::FsStore::shared(&dir).expect("store");
    let keys: Arc<dyn KeyProvider> = Arc::new(ordo_crypto::TestProvider::with_space("conformance"));
    BlobEnv {
        pool,
        schema,
        dir,
        stores: ordo_blob::SingleStore::new(Arc::clone(&store)),
        pipe: ordo_blob::BlobPipeline::new(
            Arc::new(ordo_blob::SingleStore::new(store)),
            keys.clone(),
            ordo_blob::BlobPolicy::DEFAULT,
        ),
        keys,
    }
}

impl BlobEnv {
    /// Upload an object and leave the state a successful upload leaves:
    /// the row naming it and the `$blobref` row.
    async fn attach(&self, row_id: &str, bytes: &[u8]) -> ordo_crypto::BlobHandle {
        let stored = self
            .pipe
            .put(
                &ordo_blob::Upload {
                    space: &space(),
                    entity: "docs",
                    field: "scan",
                    mime: "application/pdf",
                    plain_len: bytes.len() as u64,
                    correlation: "test",
                    intent: None,
                },
                ordo_blob::once(bytes.to_vec()),
            )
            .await
            .expect("put");
        self.pool
            .rows(&format!(
                "INSERT INTO \"docs\" (\"$space\", \"id\", \"rev\", \"title\", \"scan\") \
                 VALUES ('conformance', '{row_id}', 1, 'a doc', '{}')",
                ordo_crypto::hex(stored.handle())
            ))
            .await
            .expect("row");
        self.pool
            .rows(&ordo_crypto::blobref::insert_sql(
                &space(),
                stored.handle(),
                stored.epoch(),
                "docs",
                "scan",
                stored.mime(),
                stored.size(),
                stored.integrity(),
                stored.bytes(),
                1,
                "",
            ))
            .await
            .expect("the reference row");
        *stored.handle()
    }

    async fn column(&self, row_id: &str) -> String {
        self.pool
            .rows(&format!(
                "SELECT \"scan\" FROM \"docs\" WHERE \"id\" = '{row_id}'"
            ))
            .await
            .unwrap()[0][0]
            .clone()
            .unwrap()
    }

    async fn blob_ref(&self, handle: &ordo_crypto::BlobHandle) -> Option<ordo_crypto::BlobRef> {
        let rows = self
            .pool
            .rows(&ordo_crypto::blobref::lookup_sql(&space(), handle))
            .await
            .unwrap();
        rows.first()
            .and_then(|r| ordo_crypto::blobref::blob_ref_of(r))
    }

    async fn read(&self, handle: &ordo_crypto::BlobHandle, len: u64) -> Vec<u8> {
        self.pipe
            .get(&space(), "docs", "scan", handle, len, 0, None, "test")
            .await
            .expect("the object reads")
    }

    fn engine(&self, chunk: usize) -> Reseal<'_> {
        Reseal {
            pool: &self.pool,
            tenant: None,
            keys: self.keys.as_ref(),
            schema: &self.schema,
            space: self.space_ref(),
            chunk,
            stores: Some(&self.stores),
        }
    }

    fn space_ref(&self) -> &'static CryptoSpace {
        use std::sync::OnceLock;
        static S: OnceLock<CryptoSpace> = OnceLock::new();
        S.get_or_init(space)
    }
}

/// **K1d's done-when.** An external object under the old epoch is moved
/// to a new handle under the new one; the row points at the new handle;
/// the new object reads and verifies; the old row and object stay for the
/// image that names them; the object population stays counted and blocked
/// until the old pair is collected; and then the gate clears.
#[tokio::test(flavor = "multi_thread")]
async fn an_external_object_is_resealed_to_a_new_handle() {
    let e = blob_env("ordo_reseal_objects").await;
    // Two chunks and a bit, so the chunk loop and the `last` flag are both
    // exercised.
    let bytes: Vec<u8> = (0..(ordo_crypto::CHUNK * 2 + 777))
        .map(|i| (i % 251) as u8)
        .collect();
    let old_handle = e.attach("doc_1", &bytes).await;
    let unreferenced = e.attach("doc_2", b"orphan").await;
    e.pool
        .rows("DELETE FROM \"docs\" WHERE \"id\" = 'doc_2'")
        .await
        .unwrap();

    let old = e.keys.current_epoch(&space()).unwrap();
    let before = reseal::remaining(&e.pool, &e.schema, e.keys.as_ref(), &space(), old)
        .await
        .unwrap();
    assert_eq!(before.objects, 2, "{before:?}");
    assert_eq!(before.blobrefs, 2, "{before:?}");

    let new = reseal::enqueue_rotation(&e.pool, e.keys.as_ref(), &space(), "test", now())
        .await
        .unwrap();
    let engine = e.engine(8);
    let mut steps = Vec::new();
    for _ in 0..64 {
        let s = engine.step(now()).await.expect("a step");
        let idle = s == Step::Idle;
        steps.push(s);
        if idle {
            break;
        }
    }
    // The live object moved, the orphan was skipped, and the population
    // is blocked on what only blobgc can retire.
    assert!(
        steps.iter().any(|s| matches!(
            s,
            Step::Blocked {
                population: Population::Objects,
                count: 2,
                ..
            }
        )),
        "{steps:?}"
    );
    assert!(
        !steps.iter().any(|s| matches!(s, Step::Completed { .. })),
        "not complete while old pairs remain: {steps:?}"
    );

    let new_hex = e.column("doc_1").await;
    let new_handle = ordo_crypto::blobref::parse_handle(&new_hex).expect("a handle");
    assert_ne!(new_handle, old_handle, "the column moved to a new handle");

    // The new row and object: under the new epoch, and the bytes read
    // back identical through the pipeline, which also verifies the sealed
    // digest.
    let new_ref = e.blob_ref(&new_handle).await.expect("the new row");
    assert_eq!(new_ref.epoch, new);
    assert_eq!(e.read(&new_handle, bytes.len() as u64).await, bytes);
    assert!(e
        .pipe
        .verify(
            &space(),
            "docs",
            "scan",
            &new_handle,
            bytes.len() as u64,
            &new_ref.integrity,
            "test"
        )
        .await
        .expect("verifies"));
    for env in [&new_ref.mime, &new_ref.size, &new_ref.integrity] {
        assert_eq!(ordo_crypto::envelope_epoch(env), Some(new));
    }

    // The old row and object are untouched: the image that names the old
    // handle still resolves through them.
    let old_ref = e.blob_ref(&old_handle).await.expect("the old row stays");
    assert_eq!(
        old_ref.epoch, old,
        "the old row's epoch is the old object's"
    );
    assert_eq!(e.read(&old_handle, bytes.len() as u64).await, bytes);
    // The orphan was neither moved nor touched.
    assert!(e.blob_ref(&unreferenced).await.is_some());
    assert_eq!(
        e.pool
            .rows("SELECT count(*) FROM \"$blobref\"")
            .await
            .unwrap()[0][0]
            .as_deref(),
        Some("3"),
        "one new row, two old ones"
    );

    // The gate refuses by name until blobgc has retired the old pairs.
    let left = reseal::remaining(&e.pool, &e.schema, e.keys.as_ref(), &space(), old)
        .await
        .unwrap();
    assert_eq!(left.objects, 2, "{left:?}");
    assert_eq!(left.blobrefs, 0, "the envelopes were re-sealed in place");
    assert_eq!(
        reseal::destroy_gate(&e.pool, &e.schema, e.keys.as_ref(), &space(), old)
            .await
            .unwrap(),
        Gate::Refused {
            population: Population::Objects,
            count: 2
        }
    );
    let rows = reseal::passes(&e.pool, &space()).await.unwrap();
    let objects = rows
        .iter()
        .find(|r| r.population == Population::Objects)
        .unwrap();
    assert_eq!(objects.state, PassState::Blocked);
    assert_eq!((objects.rows_done, objects.rows_skipped), (1, 1));

    // What blobgc does once no live row and no retained image names them:
    // the old rows go. Then the gate clears and a forced re-seal has
    // nothing left to do.
    for h in [&old_handle, &unreferenced] {
        e.pool
            .rows(&format!(
                "DELETE FROM \"$blobref\" WHERE \"ref\" = '\\x{}'::bytea",
                ordo_crypto::hex(h)
            ))
            .await
            .unwrap();
    }
    let gate = reseal::destroy_gate(&e.pool, &e.schema, e.keys.as_ref(), &space(), old)
        .await
        .unwrap();
    assert!(matches!(gate, Gate::Clear { .. }), "{gate:?}");
    assert!(
        reseal::enqueue_pass(&e.pool, &space(), old, new, "again", now())
            .await
            .unwrap(),
        "a blocked row re-opens"
    );
    let mut completed = false;
    for _ in 0..16 {
        match engine.step(now()).await.expect("a step") {
            Step::Idle => break,
            Step::Completed { .. } => completed = true,
            _ => {}
        }
    }
    assert!(completed, "with the old pairs gone the pass completes");
}

// ── what Ordo keeps sealed for itself ────────────────────────────────────

/// A stored secret, sealed as `ordo_host::secrets` seals one.
fn kept(keys: &dyn KeyProvider, whose: &CryptoSpace, name: &str, plain: &str) -> Vec<u8> {
    let lease = keys.release(whose, Purpose::Write, "seed").expect("lease");
    keys.seal_at(
        &lease,
        "$secrets",
        "value",
        Anchor::Row(name),
        plain.as_bytes(),
    )
    .expect("sealed")
}

impl Env {
    /// The tables Ordo's own values and custody are in, empty.
    async fn own_tables(&self) {
        ordo_exec::keystore::ensure_tables(&self.pool)
            .await
            .expect("custody");
        for sql in [
            "DROP TABLE IF EXISTS \"$secrets\"",
            "CREATE TABLE \"$secrets\" (\"name\" text PRIMARY KEY, \"value\" bytea NOT NULL)",
            "DROP TABLE IF EXISTS \"$spacedb\"",
        ] {
            self.pool.rows(sql).await.expect("tables");
        }
    }

    async fn put_secret(&self, name: &str, sealed: &[u8]) {
        self.pool
            .rows(&format!(
                "INSERT INTO \"$secrets\" VALUES ('{name}', '\\x{}'::bytea)",
                ordo_crypto::hex(sealed)
            ))
            .await
            .expect("stored");
    }

    async fn secret(&self, name: &str) -> (Option<Epoch>, String) {
        let hex = self
            .one(&format!(
                "SELECT encode(\"value\", 'hex') FROM \"$secrets\" WHERE \"name\" = '{name}'"
            ))
            .await
            .expect("a row");
        let sealed = ordo_crypto::sealed::unhex(&format!("\\x{hex}")).unwrap();
        let plain = self
            .keys()
            .open_at(
                &self.lease(),
                "$secrets",
                "value",
                Anchor::Row(name),
                &sealed,
            )
            .expect("opens");
        (
            ordo_crypto::envelope_epoch(&sealed),
            String::from_utf8(plain).unwrap(),
        )
    }

    async fn own_pass(&self) -> reseal::PassRow {
        let rows = reseal::passes(&self.pool, &space()).await.expect("passes");
        rows.into_iter()
            .find(|r| r.population == Population::Own)
            .expect("a pass over Ordo's own values")
    }
}

/// A pass that stops after any chunk goes on from its cursor: 5 values, 2 at a
/// time, each step by an engine that knows nothing of the last. Each value is
/// moved once and opens as before.
#[tokio::test(flavor = "multi_thread")]
async fn ordos_own_values_move_in_chunks_and_resume() {
    let e = env("ordo_reseal_own").await;
    e.own_tables().await;
    let old = e.keys().current_epoch(&space()).unwrap();
    for i in 0..5 {
        let name = format!("s{i}");
        let sealed = kept(e.keys(), &space(), &name, &format!("v{i}"));
        e.put_secret(&name, &sealed).await;
    }
    let new = reseal::enqueue_rotation(&e.pool, e.keys(), &space(), "test", now())
        .await
        .unwrap();
    assert_eq!(e.remaining(old).await.own, 5);

    let mut moved = Vec::new();
    loop {
        match e.engine(e.keys(), 2).step(now()).await.expect("a step") {
            Step::Moved {
                population: Population::Own,
                done,
                skipped,
                ..
            } => {
                assert_eq!(skipped, 0);
                moved.push(done);
            }
            Step::Completed { .. } => break,
            Step::Idle => panic!("idle before the pass completed: {moved:?}"),
            _ => {}
        }
    }
    assert_eq!(moved, [2, 2, 1]);
    assert_eq!(e.remaining(old).await.total(), 0);
    for i in 0..5 {
        let got = e.secret(&format!("s{i}")).await;
        assert_eq!(got, (Some(new), format!("v{i}")));
    }
    let pass = e.own_pass().await;
    assert_eq!((pass.state, pass.rows_done), (PassState::Done, 5));
}

/// A secret set again between the pass's read and its write stays as it was
/// set.
#[tokio::test(flavor = "multi_thread")]
async fn a_secret_set_during_the_pass_is_not_overwritten() {
    let e = env("ordo_reseal_own_race").await;
    e.own_tables().await;
    e.put_secret("mail", &kept(e.keys(), &space(), "mail", "stale"))
        .await;
    let new = reseal::enqueue_rotation(&e.pool, e.keys(), &space(), "test", now())
        .await
        .unwrap();
    let keys = Interposed::new(e.fixture.keys.clone());
    let (pg, inner) = (e.pg.clone(), e.fixture.keys.clone());
    *keys.on_seal.lock().unwrap() = Some((
        "$secrets".into(),
        Box::new(move || {
            let fresh = kept(inner.as_ref(), &space(), "mail", "fresh");
            pg.exec(&format!(
                "UPDATE \"$secrets\" SET \"value\" = '\\x{}'::bytea",
                ordo_crypto::hex(&fresh)
            ))
            .expect("set again");
        }),
    ));
    let steps = e.drain(&keys, 8).await;
    assert!(steps.iter().any(|s| matches!(s, Step::Completed { .. })));
    assert!(keys.on_seal.lock().unwrap().is_none(), "it was set again");
    assert_eq!(e.secret("mail").await, (Some(new), "fresh".into()));
    let pass = e.own_pass().await;
    assert_eq!((pass.rows_done, pass.rows_skipped), (0, 1));
}

/// A damaged value holds up none of the others. The pass ends blocked, not
/// complete, the gate still refuses, and once the value is gone another sweep
/// completes.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_no_key_opens_blocks_the_pass_and_not_the_others() {
    let e = env("ordo_reseal_own_damaged").await;
    e.own_tables().await;
    let old = e.keys().current_epoch(&space()).unwrap();
    e.put_secret("a", &[old, 0xff, 0xff]).await;
    e.put_secret("b", &kept(e.keys(), &space(), "b", "good"))
        .await;
    let new = reseal::enqueue_rotation(&e.pool, e.keys(), &space(), "test", now())
        .await
        .unwrap();
    let steps = e.drain(e.keys(), 1).await;
    assert!(
        !steps.iter().any(|s| matches!(s, Step::Completed { .. })),
        "{steps:?}"
    );
    assert!(steps.contains(&Step::Blocked {
        from_epoch: old,
        population: Population::Own,
        count: 1
    }));
    assert_eq!(e.own_pass().await.state, PassState::Blocked);
    assert_eq!(e.secret("b").await, (Some(new), "good".into()));
    let table = "$secrets";
    assert_eq!(
        reseal::own_left(&e.pool, e.keys(), &space(), old)
            .await
            .unwrap(),
        [reseal::OwnLeft {
            population: Population::Own,
            table,
            kept: 0,
            unreadable: vec!["a".into()]
        }]
    );
    let gate = || async { reseal::destroy_gate(&e.pool, &e.schema, e.keys(), &space(), old).await };
    assert_eq!(
        gate().await.unwrap(),
        Gate::Unreadable {
            table,
            rows: vec!["a".into()]
        }
    );

    e.pool
        .rows("DELETE FROM \"$secrets\" WHERE \"name\" = 'a'")
        .await
        .unwrap();
    assert!(
        reseal::enqueue_pass(&e.pool, &space(), old, new, "again", now())
            .await
            .unwrap()
    );
    let steps = e.drain(e.keys(), 1).await;
    assert!(steps.iter().any(|s| matches!(s, Step::Completed { .. })));
    assert!(matches!(gate().await.unwrap(), Gate::Clear { .. }));
}

/// A tenant whose own database is not reached: a rotation enqueues every
/// population. What Ordo keeps of it moves, the rest is owed, the pass never
/// says it completed, and the epoch is still refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_whose_database_is_away_has_only_ordos_values_moved() {
    use ordo_exec::spacedb;
    let e = env("ordo_reseal_own_elsewhere").await;
    e.own_tables().await;
    e.write(r#"setMemo($order: "ord_1", $memo: "here")"#).await;
    let old = e.keys().current_epoch(&space()).unwrap();
    e.put_secret("mail", &kept(e.keys(), &space(), "mail", "value"))
        .await;
    spacedb::ensure_table(&e.pool).await.expect("$spacedb");
    let own = PoolConfig::from_env();
    let to = spacedb::DbAttachment {
        host: own.host.clone(),
        port: own.port,
        user: own.user.clone(),
        db: "its_own".into(),
        credential: "$deployment".into(),
        custody: spacedb::DbCustody::PlatformManaged,
        attached_at: 1,
        attached_by: "user:ada".into(),
    };
    spacedb::attach(&e.pool, &space(), &to)
        .await
        .expect("attached");
    let new = reseal::enqueue_rotation(&e.pool, e.keys(), &space(), "test", now())
        .await
        .unwrap();
    let queued: Vec<_> = reseal::passes(&e.pool, &space()).await.unwrap();
    assert_eq!(queued.len(), Population::ALL.len(), "{queued:?}");
    let waiting = reseal::OpenSpace {
        space: space(),
        waiting: true,
    };
    assert_eq!(
        reseal::open_spaces(&e.pool).await.unwrap(),
        std::slice::from_ref(&waiting)
    );

    let payloads = e.payloads().await;
    let steps = e.drain(e.keys(), 8).await;
    assert!(steps.contains(&Step::OwnMoved { from_epoch: old }));
    assert!(!steps.iter().any(|s| matches!(s, Step::Completed { .. })));
    assert_eq!(e.secret("mail").await, (Some(new), "value".into()));
    assert_eq!(e.payloads().await, payloads);
    assert_eq!(reseal::open_spaces(&e.pool).await.unwrap(), [waiting]);
    let refused = reseal::destroy_gate(&e.pool, &e.schema, e.keys(), &space(), old).await;
    assert!(
        matches!(refused, Err(ResealError::RowsElsewhere { .. })),
        "{refused:?}"
    );
}

/// Columns that the version of the rows does not declare: the one a change
/// fills beside the plaintext, one a version let go, and one of plain bytes
/// that begin like a sealed value. The pass moves what is sealed in them, with
/// the binding its writer used, and passes over the rest, which keeps the
/// epoch. The pass moved none of them.
#[tokio::test(flavor = "multi_thread")]
async fn sealed_columns_of_other_versions_are_moved() {
    let e = env("ordo_reseal_undeclared").await;
    e.own_tables().await;
    let old = e.keys().current_epoch(&space()).unwrap();
    let sealed = |field: &str, plain: &[u8]| {
        let row = Anchor::Row("ord_1");
        let sealed = e
            .keys()
            .seal_at(&e.lease(), "orders", field, row, plain)
            .unwrap();
        ordo_crypto::hex(&sealed)
    };
    for sql in [
        "ALTER TABLE \"orders\" ADD COLUMN \"note$seal\" bytea, ADD COLUMN \"gone\" bytea, \
         ADD COLUMN \"plain\" bytea"
            .to_string(),
        // A blind index is a digest, and is no value under any epoch.
        format!(
            "ALTER TABLE \"orders\" ADD COLUMN \"note$bidx$next\" bytea DEFAULT '\\x{old:02x}00'"
        ),
        format!(
            "UPDATE \"orders\" SET \"note$seal\" = '\\x{}'::bytea, \"gone\" = '\\x{}'::bytea, \
             \"plain\" = '\\x{old:02x}{}'::bytea WHERE \"id\" = 'ord_1'",
            sealed("note", b"new"),
            sealed("gone", b"kept"),
            "ab".repeat(ordo_crypto::MIN_ENVELOPE),
        ),
    ] {
        e.pool.rows(&sql).await.expect("the change under way");
    }
    let found = reseal::undeclared(&e.pool, &e.schema, &space(), old)
        .await
        .unwrap();
    let found: Vec<_> = found.iter().map(|u| (u.column.as_str(), u.count)).collect();
    assert_eq!(found, [("gone", 1), ("note$seal", 1), ("plain", 1)]);

    let new = reseal::enqueue_rotation(&e.pool, e.keys(), &space(), "test", now())
        .await
        .unwrap();
    let steps = e.drain(e.keys(), 1).await;
    assert!(
        steps.contains(&Step::Blocked {
            from_epoch: old,
            population: Population::Columns,
            count: 1
        }),
        "{steps:?}"
    );
    for (column, field, plain) in [("note$seal", "note", "new"), ("gone", "gone", "kept")] {
        let hex = e
            .one(&format!(
                "SELECT encode(\"{column}\", 'hex') FROM \"orders\" WHERE \"id\" = 'ord_1'"
            ))
            .await
            .expect("a value");
        let sealed = ordo_crypto::sealed::unhex(&format!("\\x{hex}")).unwrap();
        assert_eq!(ordo_crypto::envelope_epoch(&sealed), Some(new));
        let row = Anchor::Row("ord_1");
        let opened = e.keys().open_at(&e.lease(), "orders", field, row, &sealed);
        assert_eq!(opened.expect("opens"), plain.as_bytes());
    }
    let gate = || async { reseal::destroy_gate(&e.pool, &e.schema, e.keys(), &space(), old).await };
    assert_eq!(
        gate().await.unwrap(),
        Gate::Undeclared(reseal::Undeclared {
            entity: "orders".into(),
            column: "plain".into(),
            count: 1
        })
    );
    e.pool
        .rows("ALTER TABLE \"orders\" DROP COLUMN \"plain\"")
        .await
        .unwrap();
    assert!(matches!(gate().await.unwrap(), Gate::Clear { .. }));
}

impl Env {
    /// Refuse the write that takes the pass row of Ordo's own values to where
    /// `when` holds, as a process does that ends right before it.
    async fn ends_before(&self, when: &str) {
        self.goes_on().await;
        for sql in [
            "CREATE OR REPLACE FUNCTION ends_here() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN RAISE EXCEPTION 'the process ends here'; END $$"
                .to_string(),
            format!(
                "CREATE TRIGGER ends_here BEFORE UPDATE ON \"$reseal\" FOR EACH ROW \
                 WHEN (NEW.\"population\" = 'own' AND {when}) EXECUTE FUNCTION ends_here()"
            ),
        ] {
            self.pool.rows(&sql).await.expect("the trigger");
        }
    }

    async fn goes_on(&self) {
        let sql = "DROP TRIGGER IF EXISTS ends_here ON \"$reseal\"";
        self.pool.rows(sql).await.expect("no trigger");
    }

    /// Step until a step fails.
    async fn step_until_it_ends(&self, chunk: usize) {
        for _ in 0..50 {
            match self.engine(self.keys(), chunk).step(now()).await {
                Ok(Step::Idle) => panic!("the pass went on to its end"),
                Ok(_) => {}
                Err(_) => return,
            }
        }
        panic!("the pass did not get there");
    }
}

/// A process that ends between a chunk's values and its progress leaves
/// neither: the values are where they were, and each is counted once in the
/// end. The values were moved and `rows_done` was short of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_chunk_and_its_progress_are_stored_together() {
    let e = env("ordo_reseal_own_kill_chunk").await;
    e.own_tables().await;
    let old = e.keys().current_epoch(&space()).unwrap();
    for name in ["a", "b", "c"] {
        e.put_secret(name, &kept(e.keys(), &space(), name, name))
            .await;
    }
    let new = reseal::enqueue_rotation(&e.pool, e.keys(), &space(), "test", now())
        .await
        .unwrap();
    e.ends_before("NEW.\"cursor\" IS NOT NULL").await;
    e.step_until_it_ends(2).await;
    assert_eq!(e.remaining(old).await.own, 3);
    let pass = e.own_pass().await;
    assert_eq!((pass.rows_done, pass.cursor), (0, None));

    e.goes_on().await;
    let steps = e.drain(e.keys(), 2).await;
    assert!(steps.contains(&Step::Completed { from_epoch: old }));
    let pass = e.own_pass().await;
    assert_eq!((pass.state, pass.rows_done), (PassState::Done, 3));
    assert_eq!(e.secret("c").await, (Some(new), "c".into()));
}

/// A process that ends between the last chunk and what the count says of it
/// leaves the pass open, never `done` over a value nothing opens.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_is_not_done_before_the_count_is_stored() {
    let e = env("ordo_reseal_own_kill_close").await;
    e.own_tables().await;
    let old = e.keys().current_epoch(&space()).unwrap();
    e.put_secret("a", &[old, 0xff, 0xff]).await;
    reseal::enqueue_rotation(&e.pool, e.keys(), &space(), "test", now())
        .await
        .unwrap();
    e.ends_before("NEW.\"state\" = 'blocked'").await;
    e.step_until_it_ends(8).await;
    assert_eq!(e.own_pass().await.state, PassState::Running);

    e.goes_on().await;
    let steps = e.drain(e.keys(), 8).await;
    assert!(!steps.contains(&Step::Completed { from_epoch: old }));
    assert_eq!(e.own_pass().await.state, PassState::Blocked);
}

/// A second server that holds a chunk while the first finishes the pass
/// changes nothing after it: the pass stays done, is counted once, and
/// completes once. It was opened again, and completed twice.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_is_behind_does_not_open_a_finished_pass() {
    let e = env("ordo_reseal_own_behind").await;
    e.own_tables().await;
    let old = e.keys().current_epoch(&space()).unwrap();
    e.put_secret("mail", &kept(e.keys(), &space(), "mail", "value"))
        .await;
    let new = reseal::enqueue_rotation(&e.pool, e.keys(), &space(), "test", now())
        .await
        .unwrap();

    let behind = Interposed::new(e.fixture.keys.clone());
    let first = Arc::new(Mutex::new(Vec::new()));
    let (pool, keys, schema) = (e.pool.clone(), e.fixture.keys.clone(), e.schema.clone());
    let (took, here) = (first.clone(), tokio::runtime::Handle::current());
    *behind.on_seal.lock().unwrap() = Some((
        "$secrets".into(),
        Box::new(move || {
            let whole = async {
                let engine = Reseal {
                    pool: &pool,
                    tenant: None,
                    keys: keys.as_ref(),
                    schema: &schema,
                    space: &space(),
                    chunk: 8,
                    stores: None,
                };
                for _ in 0..50 {
                    let step = engine.step(now()).await.expect("a step");
                    let idle = step == Step::Idle;
                    took.lock().unwrap().push(step);
                    if idle {
                        return;
                    }
                }
                panic!("the first server did not finish");
            };
            tokio::task::block_in_place(|| here.block_on(whole));
        }),
    ));
    let second = e.drain(&behind, 8).await;
    let first = first.lock().unwrap().clone();
    let done = Step::Completed { from_epoch: old };
    assert!(first.contains(&done), "{first:?}");
    assert!(!second.contains(&done), "{second:?}");
    let pass = e.own_pass().await;
    assert_eq!((pass.state, pass.rows_done), (PassState::Done, 1));
    assert_eq!(e.secret("mail").await, (Some(new), "value".into()));
}

/// The passes of an erased space go with it. They stayed open for good. A
/// server that does not know a space yet drops nothing: its keys are there.
#[tokio::test(flavor = "multi_thread")]
async fn the_passes_of_an_erased_space_are_closed() {
    let e = env("ordo_reseal_erased").await;
    e.own_tables().await;
    reseal::enqueue_rotation(&e.pool, e.keys(), &space(), "test", now())
        .await
        .unwrap();
    e.pool
        .rows(&format!(
            "INSERT INTO \"$keycustody\" (\"space\", \"kind\", \"epoch\", \"wrapped\") \
             VALUES ('{}', 'smk', 0, '\\x00'::bytea)",
            space().0
        ))
        .await
        .expect("a key");
    e.keys().destroy_space(&space()).expect("no key here");
    assert_eq!(e.drain(e.keys(), 8).await, [Step::Idle]);
    assert!(reseal::any_unfinished(&e.pool).await.unwrap());

    e.pool.rows("DELETE FROM \"$keycustody\"").await.unwrap();
    assert_eq!(e.drain(e.keys(), 8).await, [Step::Idle]);
    assert!(!reseal::any_unfinished(&e.pool).await.unwrap());
}

// ── a tenant with a database of its own ──────────────────────────────────

/// A tenant as production keeps one: the keys and the directory in the control
/// database, the rows in its own.
struct TenantEnv {
    control: Pool,
    /// The market fixture, seeded.
    own: Env,
}

async fn tenant_env(name: &str) -> TenantEnv {
    use ordo_exec::spacedb;
    let own = env(&format!("ordo_reseal_{name}_tenant")).await;
    let db = format!("ordo_reseal_{name}_control");
    let admin = Pg {
        db: "postgres".into(),
        ..Pg::default()
    };
    let _ = admin.exec(&format!("CREATE DATABASE {db}"));
    let to = own.pool.config();
    let control = Pool::connect(PoolConfig { db, ..to.clone() })
        .await
        .expect("control");
    control.ensure_platform_tables().await.expect("tables");
    reseal::ensure_tables(&control).await.expect("$reseal");
    ordo_exec::keystore::ensure_tables(&control)
        .await
        .expect("custody");
    control.rows("DELETE FROM \"$reseal\"").await.unwrap();
    for table in ["$secrets", "$spacedb"] {
        let sql = format!("DROP TABLE IF EXISTS \"{table}\"");
        control.rows(&sql).await.unwrap();
    }
    for table in ["$keyfence", "$keycustody"] {
        let sql = format!("DROP TABLE IF EXISTS \"{table}\"");
        own.pool.rows(&sql).await.unwrap();
    }
    spacedb::ensure_table(&control).await.expect("$spacedb");
    let to = spacedb::DbAttachment {
        host: to.host,
        port: to.port,
        user: to.user,
        db: to.db,
        credential: "$deployment".into(),
        custody: spacedb::DbCustody::PlatformManaged,
        attached_at: 1,
        attached_by: "user:ada".into(),
    };
    spacedb::attach(&control, &space(), &to)
        .await
        .expect("attached");
    TenantEnv { control, own }
}

impl TenantEnv {
    fn at(&self) -> reseal::Databases<'_> {
        reseal::Databases {
            control: &self.control,
            tenant: Some(&self.own.pool),
        }
    }

    fn engine<'a>(&'a self, keys: &'a dyn KeyProvider, chunk: usize) -> Reseal<'a> {
        Reseal {
            pool: &self.control,
            tenant: Some(&self.own.pool),
            ..self.own.engine(keys, chunk)
        }
    }

    async fn rotate(&self) -> Epoch {
        reseal::enqueue_rotation(&self.control, self.own.keys(), &space(), "test", now())
            .await
            .expect("rotates")
    }

    async fn drain(&self, keys: &dyn KeyProvider, chunk: usize) -> Vec<Step> {
        let mut steps = Vec::new();
        while steps.last() != Some(&Step::Idle) {
            assert!(steps.len() < 1_000, "{steps:?}");
            steps.push(self.engine(keys, chunk).step(now()).await.expect("a step"));
        }
        steps
    }

    async fn left(&self, epoch: Epoch) -> reseal::Remaining {
        let e = &self.own;
        reseal::remaining(self.at(), &e.schema, e.keys(), &space(), epoch)
            .await
            .expect("counted")
    }

    async fn destroy(&self, epoch: Epoch, raised: Option<Fence>) -> Result<Gate, ResealError> {
        let e = &self.own;
        reseal::destroy(self.at(), &e.schema, e.keys(), &space(), epoch, raised).await
    }

    async fn raise(&self, epoch: Epoch) -> Fence {
        keystore::raise_fence(&self.own.pool, &space(), epoch)
            .await
            .expect("the fence")
    }

    async fn clear(&self) -> Option<(Fence, Fence)> {
        keystore::clear_fence(&self.control, &self.own.pool, &space())
            .await
            .expect("asked")
    }

    /// Whether the tenant's database takes a value sealed under `epoch`.
    async fn takes(&self, epoch: Epoch) -> bool {
        let tx = self.own.pool.begin().await.unwrap();
        let stands = keystore::key_stands(&tx, &space(), epoch).await;
        tx.rollback().await.unwrap();
        match stands {
            Ok(()) => true,
            Err(ordo_exec::PoolError::Serialization(why)) => {
                assert!(why.contains("ordo keys clear-fence"), "{why}");
                false
            }
            Err(e) => panic!("{e}"),
        }
    }

    async fn pass(&self, population: Population) -> reseal::PassRow {
        let rows = reseal::passes(self.at(), &space()).await.expect("passes");
        let mut of = rows.into_iter().filter(|r| r.population == population);
        of.next().expect("a pass")
    }
}

/// What is under an epoch is counted in the tenant's own database, by version
/// too: a sealed column its version does not declare is there beside those it
/// does. The count over the control database alone is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenants_own_database_is_counted_by_epoch_and_version() {
    let t = tenant_env("counted").await;
    let e = &t.own;
    e.write(r#"setMemo($order: "ord_1", $memo: "one")"#).await;
    let old = e.keys().current_epoch(&space()).unwrap();
    let sealed = e
        .keys()
        .seal_at(&e.lease(), "orders", "gone", Anchor::Row("ord_1"), b"x")
        .unwrap();
    for sql in [
        "ALTER TABLE \"orders\" ADD COLUMN \"gone\" bytea".to_string(),
        format!(
            "UPDATE \"orders\" SET \"gone\" = '\\x{}'::bytea WHERE \"id\" = 'ord_1'",
            ordo_crypto::hex(&sealed)
        ),
    ] {
        e.pool.rows(&sql).await.expect("another version's column");
    }
    let new = t.rotate().await;
    e.write(r#"setMemo($order: "ord_2", $memo: "two")"#).await;

    let (before, after) = (t.left(old).await, t.left(new).await);
    assert!(before.columns > 0 && before.payloads > 0, "{before:?}");
    assert_eq!(after.columns, 1, "{after:?}");
    let other = |epoch| reseal::undeclared(t.at(), &e.schema, &e.space, epoch);
    assert_eq!(other(old).await.unwrap().len(), 1);
    assert!(other(new).await.unwrap().is_empty());
    let away = reseal::countable(&t.control, &space()).await;
    assert!(
        matches!(away, Err(ResealError::RowsElsewhere { .. })),
        "{away:?}"
    );
    // Nor is another database believed to be the tenant's.
    let wrong = reseal::Databases {
        control: &t.control,
        tenant: Some(&t.control),
    };
    let wrong = reseal::countable(wrong, &space()).await;
    assert!(
        matches!(wrong, Err(ResealError::RowsElsewhere { .. })),
        "{wrong:?}"
    );
}

/// The whole of it over 2 databases: the pass ends in the middle of a chunk and
/// goes on, each value once. A row is still found by its sealed key. The epoch
/// is refused without the fence, and then destroyed, after which a write that
/// was sealed under it is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenants_values_move_and_resume_and_the_old_epoch_goes() {
    let t = tenant_env("moves").await;
    let e = &t.own;
    for (order, memo) in [("ord_1", "one"), ("ord_2", "two")] {
        e.write(&format!(r#"setMemo($order: "{order}", $memo: "{memo}")"#))
            .await;
    }
    let old = e.keys().current_epoch(&space()).unwrap();
    e.write(r#"addCustomer($name: "Zed", $email: "Zed@Example.com")"#)
        .await;
    let digests = e.digests().await;
    let email = "SELECT encode(\"email\", 'hex') FROM \"customers\" WHERE \"name\" = 'Zed'";
    let sealed = e.one(email).await.expect("a sealed key");
    let new = t.rotate().await;
    let count = t.left(old).await;
    assert!(count.columns > 2 && count.payloads > 1, "{count:?}");

    // The process ends before a chunk of columns commits.
    reseal::ensure_tables(&e.pool).await.expect("$reseal");
    for sql in [
        "CREATE OR REPLACE FUNCTION ends_here() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'the process ends here'; END $$",
        "DROP TRIGGER IF EXISTS ends_here ON \"$reseal\"",
        "CREATE TRIGGER ends_here BEFORE UPDATE ON \"$reseal\" FOR EACH ROW \
         WHEN (NEW.\"population\" = 'columns' AND NEW.\"rows_done\" > 1) \
         EXECUTE FUNCTION ends_here()",
    ] {
        e.pool.rows(sql).await.expect("the trigger");
    }
    let mut steps = 0;
    while t.engine(e.keys(), 1).step(now()).await.is_ok() {
        steps += 1;
        assert!(steps < 500, "the pass did not get there");
    }
    assert_eq!(t.pass(Population::Columns).await.rows_done, 1);
    assert_eq!(t.left(old).await.columns, count.columns - 1);
    e.pool
        .rows("DROP TRIGGER ends_here ON \"$reseal\"")
        .await
        .unwrap();
    let steps = t.drain(e.keys(), 1).await;
    let done = |s: &&Step| matches!(s, Step::Completed { .. });
    assert_eq!(steps.iter().filter(done).count(), 1, "{steps:?}");
    assert_eq!(t.left(old).await.total(), 0);
    let pass = t.pass(Population::Columns).await;
    assert_eq!(
        (pass.state, pass.rows_done),
        (PassState::Done, count.columns)
    );
    assert!(!reseal::any_unfinished(&t.control).await.unwrap());

    // The envelope changed and the digest it is found by did not.
    assert_eq!(e.memo_of("ord_1").await.as_deref(), Some("one"));
    assert_eq!(e.digests().await, digests);
    assert_ne!(e.one(email).await.expect("a sealed key"), sealed);
    let customers = digests.len();
    e.write(r#"upsertCustomer($name: "Zed II", $email: "zed@example.com")"#)
        .await;
    assert_eq!(e.digests().await.len(), customers, "found by its key");
    assert_eq!(e.one(email).await, None, "and it is the same row");

    assert!(matches!(
        t.destroy(old, None).await,
        Err(ResealError::NotFenced { .. })
    ));
    let raised = t.raise(old).await;
    let gone = t.destroy(old, Some(raised)).await.expect("an answer");
    assert!(matches!(gone, Gate::Clear { .. }), "{gone:?}");
    assert!(!t.takes(old).await && t.takes(new).await);
    has_keys(&t.control, &[new]).await;
    // Killed before it let go of the fence: only the hold is cleared.
    let sp = space();
    let holds = || keystore::holds_on_fence(&e.pool, &sp);
    assert_eq!(holds().await.unwrap(), 1);
    let (before, after) = t.clear().await.expect("it was held");
    assert_eq!((before.lowest, after.lowest), (2, 2), "its key is gone");
    assert_eq!(holds().await.unwrap(), 0);
    assert_eq!(t.clear().await, None);
    e.write(r#"setMemo($order: "ord_1", $memo: "after")"#).await;
    assert_eq!(e.memo_of("ord_1").await.as_deref(), Some("after"));
}

/// A destruction that did not happen, or a control database restored to before
/// it, leaves a fence over a key that is there: it is lowered to that key and no
/// further. A destruction that raised its fence before that destroys nothing,
/// also when another raised it again: a write that began between was not waited
/// for.
#[tokio::test(flavor = "multi_thread")]
async fn a_fence_is_lowered_to_the_keys_there_are_and_stops_a_destruction() {
    let t = tenant_env("fence").await;
    let keys = t.own.keys();
    has_keys(&t.control, &[1]).await;
    assert_eq!(t.clear().await, None, "no fence was ever raised");
    let old = keys.current_epoch(&space()).unwrap();
    assert_eq!(old, 1);
    // The control database is as it was before the rotation.
    let first = t.raise(old).await;
    assert!(!t.takes(old).await);
    let (before, after) = t.clear().await.expect("lowered");
    assert_eq!((before, after.lowest), (first, 1));
    assert!(t.takes(old).await);

    let new = t.rotate().await;
    t.drain(keys, 8).await;
    has_keys(&t.control, &[old, new]).await;
    t.raise(old).await;
    for raised in [None, Some(first)] {
        let stopped = t.destroy(old, raised).await;
        assert!(
            matches!(stopped, Err(ResealError::NotFenced { .. })),
            "{raised:?}: {stopped:?}"
        );
    }
    assert_eq!(keys_of(&t.control).await, [old, new]);

    // Epoch 2 was destroyed and 1 was not: what is under 2 may still come.
    has_keys(&t.control, &[1, 3]).await;
    t.raise(3).await;
    let (_, after) = t.clear().await.expect("lowered");
    assert_eq!(after.lowest, 3);
}

/// **The count is one moment of each database.** A write that begins after the
/// waits seals nothing under the old epoch, and still copies the value it
/// replaces into its image, as it is. Here it commits while the gate counts:
/// after the images were counted, before the row it took the value from was.
/// Counted one statement at a time, both were 0 and the key went.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_that_moves_an_old_value_during_the_count_does_not_hide_it() {
    for (name, call) in [
        (
            "between_update",
            r#"setMemo($order: "ord_1", $memo: "new")"#,
        ),
        ("between_delete", r#"dropOrder($order: "ord_1")"#),
    ] {
        let mut t = tenant_env(name).await;
        let deletes = format!(
            "{}\nop dropOrder($order: id) =\n  del orders(id == $order)\n",
            include_str!("../../ordo-conformance/fixtures/market.ordo")
        );
        let mut fixture = Fixture::from_source(&deletes, "").expect("compiles");
        fixture.keys = t.own.fixture.keys.clone();
        t.own.fixture = Arc::new(fixture);
        let e = &t.own;
        e.write(r#"setMemo($order: "ord_1", $memo: "old")"#).await;
        let old = e.keys().current_epoch(&space()).unwrap();
        let sealed = ordo_crypto::hex(&e.memo_envelope("ord_1").await);
        t.rotate().await;
        t.drain(e.keys(), 8).await;
        assert_eq!(t.left(old).await.total(), 0);
        let raised = t.raise(old).await;
        // What a write that was under way at the rotation leaves.
        e.pool
            .rows(&format!(
                "UPDATE \"orders\" SET \"memo\" = '\\x{sealed}'::bytea WHERE \"id\" = 'ord_1'"
            ))
            .await
            .unwrap();

        // The gate counts the images, then `customers`, then `orders`.
        let holder = e.pool.begin().await.unwrap();
        holder
            .rows("LOCK TABLE \"customers\" IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        let between = async {
            let waits = "SELECT count(*) FROM pg_locks WHERE NOT granted \
                         AND relation = '\"customers\"'::regclass";
            while e.one_as_text(waits).await == "0" {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            e.write(call).await;
            holder.rollback().await.unwrap();
        };
        let (gate, ()) = tokio::time::timeout(Duration::from_secs(60), async {
            tokio::join!(t.destroy(old, Some(raised)), between)
        })
        .await
        .expect("both end");
        assert!(
            matches!(gate, Ok(Gate::Refused { count: 1, .. })),
            "{name}: {gate:?}"
        );
        assert_eq!(t.left(old).await.payloads, 1, "{name}: the image has it");
    }
}

/// An answer that does not open is passed over: the others move, the count
/// keeps the epoch and the pass says that it is blocked.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_answer_moves_and_one_that_does_not_open_blocks() {
    use ordo_exec::replay_cache::PgReplayCache;
    let t = tenant_env("answers").await;
    let e = &t.own;
    PgReplayCache::new(e.pool.clone(), e.fixture.keys.clone())
        .ensure_table()
        .await
        .unwrap();
    e.pool.rows("DELETE FROM \"$idempotency\"").await.unwrap();
    let old = e.keys().current_epoch(&space()).unwrap();
    // `z` is damaged. A page of 1 has to go on after each of them.
    // The separator of an anchor's parts may be in any of them.
    let answers = [
        ("a\u{1f}da", "a", "1"),
        ("ada", "a", "1"),
        ("ada", "a", "2"),
        ("ada", "o\u{1f}p", "k\u{1f}"),
        ("ada", "z", "1"),
        ("ada", "zz", "it's"),
    ];
    for (principal, op, key) in answers {
        let anchor = format!("{principal}\u{1f}{op}\u{1f}{key}");
        let mut sealed = e
            .keys()
            .seal_at(
                &e.lease(),
                "$idempotency",
                "response",
                Anchor::Key(&anchor),
                b"ok",
            )
            .unwrap();
        if op == "z" {
            *sealed.last_mut().unwrap() ^= 1;
        }
        let key = key.replace('\'', "''");
        e.pool
            .rows(&format!(
                "INSERT INTO \"$idempotency\" (\"$space\", \"principal\", \"op\", \"key\", \
                   \"fingerprint\", \"state\", \"response\", \"reserved_at\") VALUES \
                 ('conformance', '{principal}', '{op}', '{key}', 'f', 'done', '\\x{}'::bytea, now())",
                ordo_crypto::hex(&sealed)
            ))
            .await
            .unwrap();
    }
    t.rotate().await;
    assert_eq!(t.left(old).await.answers, 6);
    let shut = || async {
        let shut = reseal::shut_answers(&e.pool, e.keys(), &space(), old, 1).await;
        let shut = shut.unwrap();
        (shut.count, shut.expired)
    };
    assert_eq!(shut().await, (1, 0));
    t.drain(e.keys(), 1).await;
    assert_eq!(t.left(old).await.answers, 1, "the damaged one");
    let pass = t.pass(Population::Answers).await;
    assert_eq!((pass.state, pass.rows_done), (PassState::Blocked, 5));
    // The damaged one is a creating op's: its key stays when its answer goes.
    let ago = "UPDATE \"$idempotency\" SET \"stored_at\" = now() - interval '25 hours', \
               \"permanent\" = \"op\" = 'z'";
    e.pool.rows(ago).await.unwrap();
    assert_eq!(shut().await, (1, 1));
    let raised = t.raise(old).await;
    let gate = t.destroy(old, Some(raised)).await;
    assert!(
        matches!(
            gate,
            Ok(Gate::Refused {
                population: Population::Answers,
                count: 1
            })
        ),
        "{gate:?}"
    );
    // It is past the window, so the sweep takes it, and nothing keeps the epoch.
    let day = std::time::Duration::from_secs(86_400);
    let swept = ordo_exec::replay_cache::forget_expired(&e.pool, day, 1_000).await;
    assert_eq!(swept.unwrap(), 6);
    let kept = e.pool.rows("SELECT \"op\" FROM \"$idempotency\"").await;
    assert_eq!(kept.unwrap(), [[Some("z".to_string())]]);
    assert_eq!(shut().await, (0, 0));
    assert_eq!(t.left(old).await.total(), 0);
    let gate = t.destroy(old, Some(raised)).await;
    assert!(matches!(gate, Ok(Gate::Clear { .. })), "{gate:?}");
}

/// An answer is sealed inside the transaction that stores it, so a destruction
/// that waits for the open transactions waits for it. Sealed before that, it
/// was stored under a key that was gone.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_is_sealed_inside_the_transaction_that_stores_it() {
    use ordo_api::idempotency::{
        KeyBinding, ReplayCache, ReplayClaim, ReplayKey, RequestFingerprint, ReservedBy,
        StoredResponse,
    };
    use ordo_exec::replay_cache::PgReplayCache;
    let t = tenant_env("answer_tx").await;
    let e = &t.own;
    let keys = Arc::new(Interposed::new(e.fixture.keys.clone()));
    let cache = PgReplayCache::new(e.pool.clone(), keys.clone());
    cache.ensure_table().await.unwrap();
    e.pool.rows("DELETE FROM \"$idempotency\"").await.unwrap();
    let key = ReplayKey {
        space: "conformance".into(),
        principal: "ada".into(),
        op: "placeOrder".into(),
        key: "k".into(),
    };
    let of = RequestFingerprint([1; 32]);
    let reserved = cache
        .claim(&key, &of, KeyBinding::UntilExpiry, &ReservedBy("me".into()))
        .await;
    assert_eq!(reserved, ReplayClaim::Reserved);
    let ours = reseal::open_transactions(&e.pool).await.unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let (pool, runtime) = (e.pool.clone(), tokio::runtime::Handle::current());
    *keys.on_seal.lock().unwrap() = Some((
        "$idempotency".into(),
        Box::new(move || {
            let open =
                tokio::task::block_in_place(|| runtime.block_on(reseal::open_transactions(&pool)));
            tx.send(open.unwrap()).unwrap();
        }),
    ));
    let answer = StoredResponse {
        status: 201,
        body: serde_json::json!({"id": "ord_1"}),
    };
    cache
        .put(
            key.clone(),
            of,
            answer.clone(),
            KeyBinding::UntilExpiry,
            &ReservedBy("me".into()),
        )
        .await;
    let open = rx.try_recv().expect("it was sealed");
    assert_eq!(open.difference(&ours).count(), 1, "{open:?}");

    // It keeps its epoch, moves, and is then given again as it was.
    let old = e.keys().current_epoch(&space()).unwrap();
    t.rotate().await;
    assert_eq!(t.left(old).await.answers, 1);
    t.drain(e.keys(), 8).await;
    assert_eq!(t.left(old).await.answers, 0);
    let again = cache
        .claim(&key, &of, KeyBinding::UntilExpiry, &ReservedBy("me".into()))
        .await;
    assert_eq!(again, ReplayClaim::Hit(answer));
}

/// An answer of an earlier Ordo is sealed at the text of its key, and its row
/// has the hash. No pass moves it, it is not counted as one that no key opens,
/// the client is still answered from it after the rotation, and it keeps the
/// epoch until the window is over.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_sealed_at_the_text_of_its_key_waits_for_the_window() {
    use ordo_api::idempotency::{
        KeyBinding, ReplayCache, ReplayClaim, ReplayKey, RequestFingerprint, ReservedBy,
        StoredResponse,
    };
    use ordo_exec::replay_cache::PgReplayCache;
    let t = tenant_env("answer_at_text").await;
    let e = &t.own;
    let boot = || PgReplayCache::new(e.pool.clone(), e.fixture.keys.clone());
    boot().ensure_table().await.unwrap();
    e.pool.rows("DELETE FROM \"$idempotency\"").await.unwrap();
    let key = ReplayKey {
        space: "conformance".into(),
        principal: "ada".into(),
        op: "placeOrder".into(),
        key: "k".into(),
    };
    let of = RequestFingerprint([1; 32]);
    let at = Anchor::Key("ada\u{1f}placeOrder\u{1f}k");
    let sealed = e
        .keys()
        .seal_at(&e.lease(), "$idempotency", "response", at, b"\"ok\"")
        .unwrap();
    e.rows(&format!(
        "INSERT INTO \"$idempotency\" (\"$space\", \"principal\", \"op\", \"key\", \
           \"fingerprint\", \"state\", \"status\", \"response\", \"reserved_at\", \"stored_at\", \
           \"permanent\") \
         VALUES ('conformance', 'ada', 'placeOrder', 'k', '{}', 'done', 200, '\\x{}', now(), \
           now(), true)",
        of.hex(),
        ordo_crypto::hex(&sealed)
    ))
    .await;
    let cache = boot();
    cache.ensure_table().await.unwrap();

    let old = e.keys().current_epoch(&space()).unwrap();
    t.rotate().await;
    t.drain(e.keys(), 8).await;
    assert_eq!(t.left(old).await.answers, 1);
    let pass = t.pass(Population::Answers).await;
    assert_eq!((pass.state, pass.rows_done), (PassState::Blocked, 0));
    let stays = || async {
        reseal::shut_answers(&e.pool, e.keys(), &space(), old, 1)
            .await
            .unwrap()
    };
    let one = reseal::ShutAnswers {
        at_text: 1,
        ..Default::default()
    };
    assert_eq!(stays().await, one);
    let me = ReservedBy("me".into());
    let claim = || cache.claim(&key, &of, KeyBinding::Permanent, &me);
    let answer = StoredResponse {
        status: 200,
        body: serde_json::json!("ok"),
    };
    assert_eq!(claim().await, ReplayClaim::Hit(answer));
    let raised = t.raise(old).await;
    let gate = t.destroy(old, Some(raised)).await;
    assert!(
        matches!(
            gate,
            Ok(Gate::Refused {
                population: Population::Answers,
                count: 1
            })
        ),
        "{gate:?}"
    );

    e.rows("UPDATE \"$idempotency\" SET \"stored_at\" = now() - interval '25 hours'")
        .await;
    let day = std::time::Duration::from_secs(86_400);
    let swept = ordo_exec::replay_cache::forget_expired(&e.pool, day, 10).await;
    assert_eq!(swept.unwrap(), 1);
    assert_eq!(stays().await, Default::default());
    assert_eq!(claim().await, ReplayClaim::Applied, "its key stays");
    let gate = t.destroy(old, Some(raised)).await;
    assert!(matches!(gate, Ok(Gate::Clear { .. })), "{gate:?}");
}

/// A pass that was part way through the answers when their keys were hashed
/// begins again: its place was the text of a key, which is not kept and is in no
/// order with the hashes. None is missed, and no pass that is over keeps one.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_over_the_answers_begins_again_when_their_keys_are_hashed() {
    use ordo_exec::replay_cache::PgReplayCache;
    let t = tenant_env("answer_cursor").await;
    let e = &t.own;
    let boot = || PgReplayCache::new(e.pool.clone(), e.fixture.keys.clone());
    boot().ensure_table().await.unwrap();
    e.rows("DELETE FROM \"$idempotency\"").await;
    let old = e.keys().current_epoch(&space()).unwrap();
    // Sealed at the hash, and their place is before the one of the text below.
    for key in ["a", "b"] {
        let hash = ordo_exec::stored_key::stored_key(key).text;
        let anchor = format!("ada\u{1f}op\u{1f}{hash}");
        let at = Anchor::Key(&anchor);
        let sealed = e
            .keys()
            .seal_at(&e.lease(), "$idempotency", "response", at, b"1")
            .unwrap();
        e.rows(&format!(
            "INSERT INTO \"$idempotency\" (\"$space\", \"principal\", \"op\", \"key\", \
               \"fingerprint\", \"state\", \"response\", \"reserved_at\", \"key_version\", \
               \"sealed_version\") \
             VALUES ('conformance', 'ada', 'op', '{hash}', 'f', 'done', '\\x{}', now(), 1, 1)",
            ordo_crypto::hex(&sealed)
        ))
        .await;
    }
    t.rotate().await;
    t.engine(e.keys(), 1).step(now()).await.expect("it is told");
    let place = "UPDATE \"$reseal\" SET \"cursor\" = '[\"ada\",\"op\",\"zz-text\"]', \
                   \"state\" = 'running' WHERE \"population\" = 'answers' RETURNING 1";
    assert_eq!(e.rows(place).await.len(), 1);
    boot().ensure_table().await.unwrap();
    let pass = t.pass(Population::Answers).await;
    assert_eq!((pass.state, pass.cursor), (PassState::Running, None));
    t.drain(e.keys(), 1).await;
    assert_eq!(t.left(old).await.answers, 0);
    let pass = t.pass(Population::Answers).await;
    assert_eq!((pass.state, pass.rows_done), (PassState::Done, 2));

    e.rows(place).await;
    e.rows("UPDATE \"$reseal\" SET \"state\" = 'done'").await;
    boot().ensure_table().await.unwrap();
    assert_eq!(t.pass(Population::Answers).await.cursor, None);
}

/// 2 destructions of one epoch at a time. The one that is refused leaves the
/// fence the other still waits under, which then goes through. The last one to
/// let go lowers it, and one whose fence was cleared under it lowers nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_destruction_leaves_the_fence_another_waits_under() {
    let t = tenant_env("two_fences").await;
    let old = t.own.keys().current_epoch(&space()).unwrap();
    let new = t.rotate().await;
    t.drain(t.own.keys(), 8).await;
    has_keys(&t.control, &[old, new]).await;
    let release = |raised| {
        let t = &t;
        async move {
            keystore::release_fence(&t.control, &t.own.pool, &space(), raised)
                .await
                .expect("asked")
        }
    };
    let (first, second) = (t.raise(old).await, t.raise(old).await);
    assert!(!release(first).await);
    assert!(!t.takes(old).await, "the second still waits under it");
    assert!(release(second).await);
    assert!(t.takes(old).await);

    let stale = t.raise(old).await;
    t.clear().await.expect("cleared");
    let fresh = t.raise(old).await;
    assert!(!release(stale).await);
    assert!(!t.takes(old).await);
    let gone = t.destroy(old, Some(fresh)).await;
    assert!(matches!(gone, Ok(Gate::Clear { .. })), "{gone:?}");
}

/// A role that may not read the fence stores nothing, and is told what to grant.
#[tokio::test(flavor = "multi_thread")]
async fn a_role_that_may_not_read_the_fence_is_told_why() {
    let t = tenant_env("fence_role").await;
    t.raise(1).await;
    let tx = t.own.pool.begin().await.unwrap();
    // A role every cluster has. It reaches the schema and has no right to the
    // table.
    for sql in [
        "GRANT USAGE ON SCHEMA public TO pg_read_all_stats",
        "SET LOCAL ROLE pg_read_all_stats",
    ] {
        tx.rows(sql).await.unwrap();
    }
    let refused = keystore::key_stands(&tx, &space(), 2).await;
    tx.rollback().await.unwrap();
    let why = refused.expect_err("nothing is stored").to_string();
    for needle in ["`$keyfence`", "another role", "Grant"] {
        assert!(why.contains(needle), "{needle}: {why}");
    }
}

/// The version a database is at is recorded after its change, so a sealed value
/// may be in a column that version calls plain bytes. It is counted, keeps the
/// epoch and is moved. The 16 random bytes that belong in such a column are
/// not, whatever they begin with.
#[tokio::test(flavor = "multi_thread")]
async fn a_sealed_value_in_a_column_called_plain_is_counted_and_moved() {
    use ordo_schema::FieldTy;
    use ordo_syntax::ScalarTy;
    let t = tenant_env("plain").await;
    let e = &t.own;
    let old = e.keys().current_epoch(&space()).unwrap();
    e.pool.rows("DELETE FROM \"$sealedpayload\"").await.unwrap();
    let mut before = ordo_schema::build(
        &ordo_syntax::parse_program(include_str!("../../ordo-conformance/fixtures/market.ordo"))
            .expect("parses"),
    )
    .expect("builds");
    let orders = before.entities.iter_mut().find(|e| e.name == "orders");
    let memo = orders.unwrap().fields.iter_mut().find(|f| f.name == "memo");
    let memo = memo.unwrap();
    (memo.sealed, memo.inline, memo.ty) = (false, true, FieldTy::Scalar(ScalarTy::Blob));
    assert_eq!(ordo_schema::ddl::column_ty(memo), "bytea");
    let handle = format!("{old:02x}{}", "ab".repeat(15));
    for sql in [
        "UPDATE \"orders\" SET \"memo\" = ''::bytea".to_string(),
        format!("UPDATE \"orders\" SET \"memo\" = '\\x{handle}'::bytea WHERE \"id\" = 'ord_2'"),
    ] {
        e.pool.rows(&sql).await.expect("a handle");
    }
    let of_memo = || async {
        let all = reseal::undeclared(t.at(), &before, &space(), old).await;
        let mut all = all.expect("counted");
        all.retain(|u| u.column == "memo");
        all.iter().map(|u| u.count).sum::<i64>()
    };
    assert_eq!(of_memo().await, 0);
    let sealed = e
        .keys()
        .seal_at(&e.lease(), "orders", "memo", Anchor::Row("ord_1"), b"")
        .unwrap();
    assert_eq!(sealed.len(), ordo_crypto::MIN_ENVELOPE);
    let hex = ordo_crypto::hex(&sealed);
    let sql = format!("UPDATE \"orders\" SET \"memo\" = '\\x{hex}'::bytea WHERE \"id\" = 'ord_1'");
    e.pool.rows(&sql).await.expect("sealed meanwhile");
    assert_eq!(of_memo().await, 1);

    t.rotate().await;
    let gate = reseal::destroy_gate(t.at(), &before, e.keys(), &space(), old).await;
    assert!(!matches!(gate, Ok(Gate::Clear { .. })), "{gate:?}");
    let mut steps = Vec::new();
    while steps.last() != Some(&Step::Idle) {
        assert!(steps.len() < 100, "{steps:?}");
        let engine = Reseal {
            schema: &before,
            ..t.engine(e.keys(), 8)
        };
        steps.push(engine.step(now()).await.expect("a step"));
    }
    assert_eq!(of_memo().await, 0);
    assert_eq!(e.memo_of("ord_1").await.as_deref(), Some(""));
}

/// Put a row in `$keycustody` for each of `epochs` and for no other. The
/// provider of these tests keeps its own.
async fn has_keys(control: &Pool, epochs: &[Epoch]) {
    let rows = epochs.iter().map(|e| format!("('dek', {e})"));
    let rows: Vec<String> = rows.chain(["('smk', 0)".to_string()]).collect();
    for sql in [
        "DELETE FROM \"$keycustody\"".to_string(),
        format!(
            "INSERT INTO \"$keycustody\" (\"space\", \"kind\", \"epoch\", \"wrapped\") \
             SELECT 'conformance', k, e, ''::bytea FROM (VALUES {}) v (k, e)",
            rows.join(", ")
        ),
    ] {
        control.rows(&sql).await.expect("keys");
    }
}

/// The epochs `$keycustody` has of the space.
async fn keys_of(control: &Pool) -> Vec<Epoch> {
    keystore::epochs(control, &space()).await.expect("epochs")
}

/// A value set in the tenant's database while the pass holds the old one stays
/// as it was set.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_set_during_a_tenants_pass_is_not_overwritten() {
    let t = tenant_env("race").await;
    let e = &t.own;
    e.write(r#"setMemo($order: "ord_1", $memo: "stale")"#).await;
    let old = e.keys().current_epoch(&space()).unwrap();
    t.rotate().await;
    let keys = Interposed::new(e.fixture.keys.clone());
    let (pg, inner) = (e.pg.clone(), e.fixture.keys.clone());
    *keys.on_seal.lock().unwrap() = Some((
        "columns".into(),
        Box::new(move || {
            let lease = inner.release(&space(), Purpose::Write, "set").unwrap();
            let fresh = inner
                .seal_at(&lease, "orders", "memo", Anchor::Row("ord_1"), b"fresh")
                .unwrap();
            pg.exec(&format!(
                "UPDATE \"orders\" SET \"memo\" = '\\x{}'::bytea WHERE \"id\" = 'ord_1'",
                ordo_crypto::hex(&fresh)
            ))
            .expect("set again");
        }),
    ));
    let steps = t.drain(&keys, 1_000).await;
    assert!(steps.iter().any(|s| matches!(s, Step::Completed { .. })));
    assert!(keys.on_seal.lock().unwrap().is_none(), "it was set again");
    assert_eq!(e.memo_of("ord_1").await.as_deref(), Some("fresh"));
    assert!(t.pass(Population::Columns).await.rows_skipped > 0);
    assert_eq!(t.left(old).await.total(), 0);
}

/// 2 replicas that step one pass at the same time move each value once, and one
/// of them says that it completed.
#[tokio::test(flavor = "multi_thread")]
async fn two_replicas_move_each_of_a_tenants_values_once() {
    let t = tenant_env("replicas").await;
    let e = &t.own;
    for (order, memo) in [("ord_1", "one"), ("ord_2", "two")] {
        e.write(&format!(r#"setMemo($order: "{order}", $memo: "{memo}")"#))
            .await;
    }
    let old = e.keys().current_epoch(&space()).unwrap();
    t.rotate().await;
    let count = t.left(old).await;
    let (a, b) = tokio::join!(t.drain(e.keys(), 1), t.drain(e.keys(), 1));
    let done = Step::Completed { from_epoch: old };
    let completed = a.iter().chain(&b).filter(|s| **s == done).count();
    assert_eq!(completed, 1, "{a:?}\n{b:?}");
    assert_eq!(t.left(old).await.total(), 0);
    for (population, n) in [
        (Population::Columns, count.columns),
        (Population::Payloads, count.payloads),
    ] {
        let pass = t.pass(population).await;
        assert_eq!((pass.state, pass.rows_done), (PassState::Done, n));
    }
    assert_eq!(e.memo_of("ord_2").await.as_deref(), Some("two"));
}

/// The version a tenant's database is at gives the schema its columns are read
/// by. One that records none, or one that is not stored, cannot be counted: an
/// empty database at the same address would count 0.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenants_database_with_no_known_version_is_not_counted() {
    let t = tenant_env("unversioned").await;
    let programs = reseal::Programs::default();
    let of = || programs.of(&t.control, &t.own.pool);
    let unknown = of().await;
    assert!(
        matches!(unknown, Err(ResealError::ProgramUnknown { .. })),
        "{unknown:?}"
    );
    for sql in [
        "DROP TABLE IF EXISTS \"$migrations\"",
        "CREATE TABLE \"$migrations\" (\"seq\" bigint, \"to_version\" text, \"phase\" text)",
        "INSERT INTO \"$migrations\" VALUES (1, 'v_away', 'done')",
    ] {
        t.own.pool.rows(sql).await.expect("a version");
    }
    let unknown = of().await;
    t.own
        .pool
        .rows("DROP TABLE \"$migrations\"")
        .await
        .expect("as it was");
    let said = unknown.expect_err("it is not stored").to_string();
    assert!(said.contains("v_away"), "{said}");
}

/// A tripwire, and no proof: it reads the source for calls that seal, and a new
/// one fails here until it says what keeps its key from being destroyed under
/// it. What the writers store is counted in
/// `what_each_writer_seals_keeps_its_epoch` of `ordo-host/tests/reseal.rs`.
#[test]
fn a_new_place_that_seals_has_to_be_listed() {
    enum By {
        /// One of the populations of the space's own rows, in the database
        /// they are in.
        Pass,
        /// A table of Ordo's own, and the population that says its database:
        /// `Connections` is the one with the space's rows, `Own` the control
        /// database. Read from the pool the writer is given, not from what a
        /// comment says.
        Kept(&'static str, Population),
        Nothing(#[allow(dead_code)] &'static str),
    }
    use By::*;
    let known: [(&str, usize, By); 14] = [
        ("ordo-blob/src/pipeline.rs", 4, Pass),
        // 2 that seal, and 1 call of the function around the first.
        ("ordo-evolution/src/backfill.rs", 3, Pass),
        ("ordo-exec/src/overlay.rs", 1, Pass),
        ("ordo-exec/src/reseal.rs", 2, Pass),
        ("ordo-exec/src/undo.rs", 1, Pass),
        ("ordo-write/src/write.rs", 2, Pass),
        // The clone ops' `ApplyOps::pool`, which the door wires with the boot's
        // pool, that of the control database.
        (
            "ordo-evolution/src/clones.rs",
            1,
            Kept("$clone_key", Population::Own),
        ),
        // `rehearse` hands it the pool of the stored plans, the same one.
        (
            "ordo-evolution/src/rehearsals.rs",
            1,
            Kept("$rehearsal_key", Population::Own),
        ),
        // `SecretStore::pg`, over the boot's pool.
        (
            "ordo-host/src/secrets.rs",
            1,
            Kept("$secrets", Population::Own),
        ),
        // `SecurityKeyStore::pg`, over the boot's pool.
        (
            "ordo-host/src/security_key.rs",
            1,
            Kept("$securitykey", Population::Own),
        ),
        // `PgSecondFactorStore::open_on`, over the boot's sign-in pool.
        (
            "ordo-signin/src/second_factors.rs",
            1,
            Kept("$secondfactor", Population::Own),
        ),
        // `TenantConnections::pool`: the tenant's own (`MemberOps::pool_of`).
        (
            "ordo-signin/src/tenant_providers.rs",
            1,
            Kept("$tenantconnection", Population::Connections),
        ),
        ("ordo-exec/src/replay_cache.rs", 1, Pass),
        (
            "ordo-metrics/src/metrics.rs",
            2,
            Nothing("it hands the call on to the provider it counts for"),
        ),
    ];
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found = std::collections::BTreeMap::new();
    let mut folders: Vec<_> = std::fs::read_dir(&crates)
        .expect("crates")
        .map(|e| e.expect("an entry").path().join("src"))
        // The provider itself.
        .filter(|p| p.is_dir() && !p.ends_with("ordo-crypto/src"))
        .collect();
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).expect("a folder") {
            let path = entry.expect("an entry").path();
            if path.is_dir() {
                folders.push(path);
                continue;
            }
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).expect("source");
            let code = text
                .split("\n#[cfg(test)]\nmod ")
                .next()
                .unwrap_or_default();
            let seals = code
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .map(|l| l.matches(".seal_at(").count() + l.matches(".seal_chunk(").count())
                .sum::<usize>();
            if seals > 0 {
                let name = path.strip_prefix(&crates).expect("under crates");
                found.insert(name.to_string_lossy().into_owned(), seals);
            }
        }
    }
    let want: std::collections::BTreeMap<String, usize> =
        known.iter().map(|k| (k.0.to_string(), k.1)).collect();
    assert_eq!(
        found, want,
        "a place that seals is new or gone. Say here what counts its values before their key \
         is destroyed, and add the table to `KEPT` in reseal.rs if it is one of Ordo's own"
    );
    let mut listed: Vec<(&str, Population)> = known
        .iter()
        .filter_map(|k| match k.2 {
            Kept(table, population) => Some((table, population)),
            _ => None,
        })
        .collect();
    let mut kept = reseal::kept_tables();
    listed.sort_unstable();
    kept.sort_unstable();
    assert_eq!(listed, kept);
}
