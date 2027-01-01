//! K1b and K3 — the re-seal worker under the supervisor, and the two
//! gauges.
//!
//! `ordo-exec`'s suite proves the pass. This file proves the two things
//! the pass cannot know about: that the worker fills the `keys.reseal`
//! slot and drives a rotation to completion on an assembled deployment,
//! and that a pass which stops moving is visible as such — proved against
//! a deliberately wedged provider, not a mock.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use std::sync::Arc;
use std::time::Duration;

use ordo_conformance::{Fixture, Pg, RunOnPsql};
use ordo_crypto::{Anchor, BlindValue, Epoch, KeyError, KeyLease, KeyProvider, NonceBase, Purpose};
use ordo_exec::reseal;
use ordo_exec::route::{PoolResolver, SinglePool};
use ordo_exec::{Pool, PoolConfig};
use ordo_host::metrics::{RESEAL_REMAINING, RESEAL_STUCK, SEALING_STOPPED};
use ordo_host::runtime::{self, CustodyChoice, RuntimeConfig};
use ordo_host::supervisor::{Plan, Supervisor, Timing};
use ordo_host::workers::KeysReseal;

const SPACE: &str = "acme";
const PASSPHRASE: &str = "the reseal suite's passphrase";

fn pg_cfg(db: &str) -> PoolConfig {
    PoolConfig {
        db: db.to_string(),
        size: 6,
        ..PoolConfig::from_env()
    }
}

fn config(db: &str) -> RuntimeConfig {
    RuntimeConfig {
        blob_routing: ordo_host::runtime::BlobRouting::Single,
        pg: pg_cfg(db),
        addr: "127.0.0.1:0".parse().expect("addr"),
        shutdown_grace: Duration::from_secs(5),
        space: ordo_crypto::SpaceId(SPACE.into()),
        tightened: Vec::new(),
        custody: CustodyChoice::SealedMaster {
            path: key_file(),
            passphrase: pass_file(),
        },
        token_secret: [7u8; 32],
        page_key: ordo_api::PageKey::from_secret(b"ordo-reseal-test"),
        checkpoint: None,
        security_checkpoint: false,
        apex_domain: None,
        cors: None,
        blob: None,
        exit_bundles: None,
        import_bundles: None,
        replica: "reseal-test".into(),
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
        provisioning: Default::default(),
        recovery: Default::default(),
        second_factor: Default::default(),
        mail: None,
    }
}

fn dir() -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("ordo-reseal-{}", std::process::id()));
    std::fs::create_dir_all(&d).expect("tmp");
    d
}

fn key_file() -> std::path::PathBuf {
    dir().join("master.key")
}

/// Written once per test binary. Tests run in parallel, and a rewrite
/// truncates the file before it fills it, so a second test could read it
/// empty while the first was writing.
fn pass_file() -> std::path::PathBuf {
    static ONCE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    ONCE.get_or_init(|| {
        let p = dir().join("pass");
        std::fs::write(&p, PASSPHRASE).expect("write");
        p
    })
    .clone()
}

fn master() -> [u8; 32] {
    use std::sync::OnceLock;
    static ONCE: OnceLock<[u8; 32]> = OnceLock::new();
    *ONCE.get_or_init(|| {
        let path = key_file();
        let _ = std::fs::remove_file(&path);
        ordo_crypto::master::seal_master(&path, "reseal-suite", PASSPHRASE.as_bytes())
            .expect("sealed");
        ordo_crypto::master::open_sealed_master(&path, PASSPHRASE.as_bytes()).expect("opens")
    })
}

/// A deployment an operator has applied and `keys init`ed, under a master
/// key this test holds. The shape `tests/supervisor.rs` uses.
async fn deployment_ready(db: &str) -> Pool {
    let admin = Pg {
        db: "postgres".into(),
        ..Pg::default()
    };
    let _ = admin.exec(&format!("CREATE DATABASE {db}"));
    let pg = Pg {
        db: db.to_string(),
        ..Pg::default()
    };
    let source = include_str!("../../ordo-conformance/fixtures/market.ordo");

    pg.exec("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .expect("clean");
    let plain = Fixture::from_source(source, "").expect("compiles");
    pg.exec(&plain.ddl).expect("ddl");
    pg.exec(ordo_crypto::SEALED_PAYLOAD_DDL).expect("payloads");

    let pool = Pool::connect(pg_cfg(db)).await.expect("pool");
    ordo_exec::keystore::ensure_tables(&pool)
        .await
        .expect("custody table");
    let provider = ordo_crypto::LocalKeyProvider::from_master(
        master(),
        Box::new(ordo_exec::keystore::PgKeyStore::open(pg_cfg(db)).expect("store")),
    );
    provider
        .create_space(&ordo_crypto::SpaceId(SPACE.into()))
        .expect("custody");
    let keys: Arc<dyn ordo_crypto::KeyProvider> = Arc::new(provider);

    let mut f = Fixture::load().expect("fixture");
    f.keys = keys.clone();
    let f = f.in_space(SPACE);
    f.seed_into(&pg).expect("seed");

    ordo_exec::registry::ensure_tables(&pool)
        .await
        .expect("registry");
    let doc = ordo_plan::artifact::program_artifact(&f.schema, &f.registry).expect("artifact");
    let ddl = f.ddl.clone();
    let art = ordo_exec::registry::Artifact {
        version: ordo_plan::artifact::program_version(&doc, &ddl),
        artifact: ordo_plan::artifact::to_bytes(&doc),
        source: source.to_string(),
        ddl,
        applied_at: ordo_commandlog::Timestamp(1),
        actor: "operator:k1".into(),
    };
    ordo_exec::registry::store(&pool, &art)
        .await
        .expect("store");
    ordo_exec::registry::activate(
        &pool,
        &art.version,
        "operator:k1",
        ordo_commandlog::Timestamp(2),
    )
    .await
    .expect("activate");
    pool
}

fn token(principal: &str) -> String {
    ordo_identity::mint(
        &ordo_identity::TokenKey::from_secret(&[7u8; 32]),
        &ordo_identity::TokenSpec {
            principal: ordo_identity::principal::PrincipalId(principal.into()),
            expires: ordo_identity::principal::Timestamp(u64::MAX / 2),
            client: None,
            user_presence_at: None,
            capability: None,
            delegation: None,
            session: None,
        },
    )
}

async fn call(
    rt: &runtime::Runtime,
    method: &str,
    op: &str,
    body: serde_json::Value,
) -> serde_json::Value {
    let (st, _, answer) = answer(rt, method, op, body).await;
    assert_eq!(st, 200, "{op}: {answer}");
    answer
}

/// The door's answer to `op`: its status, its `Retry-After` and its body.
async fn answer(
    rt: &runtime::Runtime,
    method: &str,
    op: &str,
    body: serde_json::Value,
) -> (u16, Option<String>, serde_json::Value) {
    answer_keyed(rt, method, op, body, None).await
}

/// [`answer`] of a request with an `Idempotency-Key`.
async fn answer_keyed(
    rt: &runtime::Runtime,
    method: &str,
    op: &str,
    body: serde_json::Value,
    key: Option<&str>,
) -> (u16, Option<String>, serde_json::Value) {
    use axum::body::Body;
    use axum::http::Request;
    use tower::util::ServiceExt;

    let token = token("mem_1");
    let mut request = Request::builder()
        .method(method)
        .uri(format!("/op/{op}"))
        .header("x-ordo-space", SPACE)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json");
    if let Some(key) = key {
        request = request.header("idempotency-key", key);
    }
    let resp = ordo_api::router(rt.api.clone())
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let st = resp.status().as_u16();
    let after = resp.headers().get("retry-after");
    let after = after.map(|v| v.to_str().unwrap().to_string());
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes);
    (st, after, body.unwrap_or(serde_json::Value::Null))
}

async fn wait_for(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + limit;
    while std::time::Instant::now() < deadline {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    done()
}

fn space() -> ordo_crypto::SpaceId {
    ordo_crypto::SpaceId(SPACE.into())
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The `orders.memo` column on a row, opened under a read release.
async fn memo(pool: &Pool, keys: &dyn KeyProvider, id: &str) -> Option<String> {
    let rows = pool
        .rows(&format!(
            "SELECT encode(\"memo\", 'hex') FROM \"orders\" WHERE \"$space\" = '{SPACE}' \
             AND \"id\" = '{id}'"
        ))
        .await
        .unwrap();
    let hex = rows.first()?.first()?.clone()?;
    let bytes = ordo_crypto::sealed::unhex(&format!("\\x{hex}"))?;
    if bytes.is_empty() {
        return None;
    }
    let lease = keys.release(&space(), Purpose::Read, "suite").ok()?;
    let plain = keys
        .open_at(&lease, "orders", "memo", Anchor::Row(id), &bytes)
        .ok()?;
    String::from_utf8(plain).ok()
}

/// The value of one gauge series in a Prometheus rendering.
fn gauge(render: &str, name: &str, labels: &str) -> Option<u64> {
    let key = match labels {
        "" => format!("{name} "),
        of => format!("{name}{{{of}}} "),
    };
    render
        .lines()
        .find_map(|l| l.strip_prefix(&key))
        .and_then(|v| v.trim().parse().ok())
}

// ── K1b ──────────────────────────────────────────────────────────────────

/// **K1b's done-when.** A rotation enqueued on an assembled deployment is
/// driven to zero by the `keys.reseal` worker under the supervisor; the
/// memos written through the door read back unchanged through the door;
/// the census reports the worker enabled with units moved; the security
/// stream holds the completion; and the two gauges read zero.
#[tokio::test(flavor = "multi_thread")]
async fn a_rotation_reseals_under_the_supervisor() {
    const DB: &str = "ordo_rt_reseal_e2e";
    let pool = deployment_ready(DB).await;
    let rt = runtime::assemble(config(DB))
        .await
        .expect("the deployment assembles");
    let sup = rt.start_workers().await.expect("the supervisor starts");

    for (id, memo) in [("ord_1", "alpha"), ("ord_2", "beta"), ("ord_1", "gamma")] {
        call(
            &rt,
            "POST",
            "setMemo",
            serde_json::json!({ "order": id, "memo": memo }),
        )
        .await;
    }
    // Read through the deployment's own custody. The fixture's sealed
    // reads (`memoDigest`, `orderMemos`) plan as unbounded-host and the
    // door refuses them by design, so the ordinary read of a sealed column
    // is the provider opening the column's bytes, which is what a bounded
    // host-class read would do per row.
    let memos_before = vec![
        memo(&pool, rt.keys.as_ref(), "ord_1").await,
        memo(&pool, rt.keys.as_ref(), "ord_2").await,
    ];
    assert_eq!(
        memos_before,
        vec![Some("gamma".into()), Some("beta".into())]
    );

    let schema = rt.deployment.current().fixture.schema.clone();
    let old: Epoch = rt.keys.current_epoch(&space()).unwrap();
    let before = reseal::remaining(&pool, &schema, rt.keys.as_ref(), &space(), old)
        .await
        .unwrap();
    assert!(before.payloads >= 4 && before.columns == 2, "{before:?}");

    let new = reseal::enqueue_rotation(&pool, rt.keys.as_ref(), &space(), "suite", now())
        .await
        .expect("rotation");
    assert_eq!(new, old + 1);

    // Wait for the pass rows to close, which comes one re-count after the
    // last row moved: the worker's own notion of finished, not the test's.
    let moved = wait_for(Duration::from_secs(30), || {
        let pool = pool.clone();
        futures::executor::block_on(async move {
            reseal::passes(&pool, &space())
                .await
                .map(|rows| {
                    rows.len() == reseal::Population::ALL.len()
                        && rows.iter().all(|r| r.state == reseal::PassState::Done)
                })
                .unwrap_or(false)
        })
    })
    .await;
    assert!(moved, "the pass did not finish; census: {}", sup.health());
    assert_eq!(
        reseal::remaining(&pool, &schema, rt.keys.as_ref(), &space(), old)
            .await
            .unwrap()
            .total(),
        0
    );

    // Through the deployment's custody, byte-identical.
    let memos_after = vec![
        memo(&pool, rt.keys.as_ref(), "ord_1").await,
        memo(&pool, rt.keys.as_ref(), "ord_2").await,
    ];
    assert_eq!(memos_after, memos_before);

    let health = sup.health();
    assert_eq!(health["keys.reseal"]["enabled"], serde_json::json!(true));
    assert!(
        health["keys.reseal"]["units"].as_u64().unwrap_or(0) >= before.total() as u64,
        "{health}"
    );
    assert_eq!(health["keys.reseal"]["failures"], serde_json::json!(0));

    // The pass rows are done and the gauges read zero.
    let rows = reseal::passes(&pool, &space()).await.unwrap();
    assert!(
        rows.iter().all(|r| r.state == reseal::PassState::Done),
        "{rows:?}"
    );
    let render = rt.metrics.render_prometheus();
    assert_eq!(
        gauge(
            &render,
            RESEAL_REMAINING,
            &format!("population=\"payloads\",space=\"{SPACE}\"")
        ),
        Some(0),
        "{render}"
    );
    assert_eq!(
        gauge(&render, RESEAL_STUCK, &format!("space=\"{SPACE}\"")),
        Some(0),
        "{render}"
    );

    // The completion was observed into the recorder the door drains, and
    // it lands in the space's own stream once the drain flushes. The
    // drain's tick is thirty seconds, so flush it the way `serve` does at
    // exit rather than wait: supervisor first, then the drain.
    assert!(
        rt.access.recorder.observed() >= 1,
        "the worker recorded nothing"
    );
    Arc::into_inner(sup)
        .expect("sole owner")
        .shutdown(Duration::from_secs(5))
        .await;
    let runtime::Runtime { secdrain, .. } = rt;
    let _ = secdrain.shutdown().await;
    let recorded = pool
        .rows(&format!(
            "SELECT count(*) FROM \"$secevents\" WHERE \"scope\" = '{SPACE}' \
             AND \"kind\" = 'custody-action' \
             AND position('reseal_completed' in encode(\"body\", 'escape')) > 0"
        ))
        .await
        .unwrap();
    assert_eq!(
        recorded[0][0].as_deref(),
        Some("1"),
        "no reseal_completed entry reached the space's stream"
    );
}

// ── K3 ───────────────────────────────────────────────────────────────────

/// A provider that refuses every `Reseal` lease and forwards everything
/// else: a pass over it reads its rows, cannot take the lease, and never
/// advances. That is the wedge, and it is what the stuck gauge is for.
/// It refuses for the space named, or for every one.
struct RefusesReseal(Arc<dyn KeyProvider>, Option<&'static str>);

impl KeyProvider for RefusesReseal {
    fn name(&self) -> &'static str {
        "RefusesReseal"
    }
    fn release(&self, s: &ordo_crypto::SpaceId, p: Purpose, c: &str) -> Result<KeyLease, KeyError> {
        if p == Purpose::Reseal && self.1.is_none_or(|only| s.0 == only) {
            return Err(KeyError::NotLeased);
        }
        self.0.release(s, p, c)
    }
    fn seal_at(
        &self,
        l: &KeyLease,
        e: &str,
        f: &str,
        a: Anchor<'_>,
        v: &[u8],
    ) -> Result<Vec<u8>, KeyError> {
        self.0.seal_at(l, e, f, a, v)
    }
    fn open_at(
        &self,
        l: &KeyLease,
        e: &str,
        f: &str,
        a: Anchor<'_>,
        v: &[u8],
    ) -> Result<Vec<u8>, KeyError> {
        self.0.open_at(l, e, f, a, v)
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
        self.0.seal_chunk(l, e, f, a, ep, b, c, last, v)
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
        self.0.open_chunk(l, e, f, a, ep, b, c, last, v)
    }
    fn blind_index(
        &self,
        s: &ordo_crypto::SpaceId,
        e: &str,
        f: &str,
        v: BlindValue<'_>,
    ) -> Result<[u8; 32], KeyError> {
        self.0.blind_index(s, e, f, v)
    }
    fn current_epoch(&self, s: &ordo_crypto::SpaceId) -> Result<Epoch, KeyError> {
        self.0.current_epoch(s)
    }
    fn rotate(&self, s: &ordo_crypto::SpaceId, r: &str) -> Result<Epoch, KeyError> {
        self.0.rotate(s, r)
    }
    fn create_space(&self, s: &ordo_crypto::SpaceId) -> Result<(), KeyError> {
        self.0.create_space(s)
    }
    fn destroy_epoch(&self, s: &ordo_crypto::SpaceId, e: Epoch) -> Result<(), KeyError> {
        self.0.destroy_epoch(s, e)
    }
    fn destroy_space(&self, s: &ordo_crypto::SpaceId) -> Result<(), KeyError> {
        self.0.destroy_space(s)
    }
}

/// **K3's done-when, the stuck half.** A pass whose cursor does not move
/// raises `ordo_reseal_stuck_seconds{space}` while
/// `ordo_reseal_rows_remaining{space,population="payloads"}` is non-zero,
/// against a worker that is genuinely wedged: its lease is refused, every
/// run fails, and the supervisor backs off between them.
#[tokio::test(flavor = "multi_thread")]
async fn a_wedged_pass_raises_the_stuck_gauge() {
    const DB: &str = "ordo_rt_reseal_stuck";
    let admin = Pool::connect(pg_cfg("postgres")).await.expect("pool");
    let _ = admin.rows(&format!("CREATE DATABASE {DB}")).await;
    let pool = Pool::connect(pg_cfg(DB)).await.expect("pool");
    pool.ensure_platform_tables().await.expect("tables");
    reseal::ensure_tables(&pool).await.expect("$reseal");
    let _ = pool.rows("DELETE FROM \"$reseal\"").await;
    let _ = pool.rows("DELETE FROM \"$sealedpayload\"").await;

    let honest: Arc<dyn KeyProvider> = Arc::new(ordo_crypto::TestProvider::with_space(SPACE));
    // One payload under epoch 1, written the way the write protocol writes
    // one: an envelope AAD-bound to its column, under a random handle.
    let lease = honest
        .release(&space(), Purpose::Write, "seed")
        .expect("lease");
    let old = honest.current_epoch(&space()).unwrap();
    let handle = honest.mint_sealed_ref(&lease, old).unwrap();
    let envelope = honest
        .seal_at(&lease, "orders", "memo", Anchor::Row("ord_1"), b"wedged")
        .unwrap();
    pool.rows(&ordo_crypto::sealed::insert_sql(
        &space(),
        &handle,
        old,
        "orders",
        "memo",
        "row:ord_1",
        "cg_seed",
        &envelope,
    ))
    .await
    .expect("seeded");

    let keys: Arc<dyn KeyProvider> = Arc::new(RefusesReseal(honest.clone(), None));
    let new = reseal::enqueue_rotation(&pool, keys.as_ref(), &space(), "suite", now())
        .await
        .unwrap();
    assert_eq!(new, old + 1);

    let metrics = Arc::new(ordo_host::metrics::Metrics::new());
    let deployment =
        ordo_host::deploy::Deployment::empty(space(), pool.clone(), keys.clone()).expect("empty");
    let pools = Arc::new(SinglePool::new(pool.clone()));
    let worker = Arc::new(KeysReseal::new(8, Duration::from_secs(1), pools));
    let sup = Supervisor::start(
        pool.clone(),
        keys,
        deployment,
        metrics.clone(),
        space(),
        pg_cfg(DB),
        Plan {
            workers: vec![worker],
            timing: Timing {
                backoff_unit: Duration::from_millis(100),
                leader_tick: Duration::from_millis(200),
                census_every: Duration::from_secs(60),
                ..Timing::default()
            },
            ..Plan::default()
        },
    )
    .await
    .expect("the supervisor starts");

    let stuck = wait_for(Duration::from_secs(20), || {
        let render = metrics.render_prometheus();
        gauge(&render, RESEAL_STUCK, &format!("space=\"{SPACE}\"")).unwrap_or(0) >= 2
    })
    .await;
    let render = metrics.render_prometheus();
    assert!(stuck, "the stuck gauge did not rise:\n{render}");
    assert_eq!(
        gauge(
            &render,
            RESEAL_REMAINING,
            &format!("population=\"payloads\",space=\"{SPACE}\"")
        ),
        Some(1),
        "{render}"
    );
    // The worker is failing, not idle: the census counts the failures and
    // the pass row counts the attempts.
    let health = sup.health();
    assert!(
        health["keys.reseal"]["failures"].as_u64().unwrap_or(0) >= 1,
        "{health}"
    );
    let rows = reseal::passes(&pool, &space()).await.unwrap();
    let payloads = rows
        .iter()
        .find(|r| r.population == reseal::Population::Payloads)
        .unwrap();
    assert!(payloads.attempts >= 1, "{payloads:?}");
    assert!(payloads.cursor.is_none(), "{payloads:?}");
    // And nothing moved: the honest provider still opens the row under
    // the old epoch.
    let row = pool
        .rows(&ordo_crypto::sealed::lookup_sql(&space(), &handle))
        .await
        .unwrap();
    let stored = ordo_crypto::sealed::payload_of(&row[0]).unwrap();
    assert_eq!(stored.epoch, old);
    assert_eq!(
        honest
            .open_at(
                &lease,
                "orders",
                "memo",
                Anchor::parse(&stored.anchor).unwrap(),
                &stored.bytes
            )
            .unwrap(),
        b"wedged"
    );

    sup.shutdown(Duration::from_secs(5)).await;
}

/// One value in each table Ordo keeps sealed for itself, stored by the code
/// that stores it in a deployment, under epoch 1.
struct OwnValues {
    pool: Pool,
    keys: Arc<dyn KeyProvider>,
    /// Of no program at all.
    schema: ordo_schema::Schema,
    system: ordo_crypto::SpaceId,
    home: ordo_crypto::SpaceId,
    /// A tenant that none of the values is of.
    clean: ordo_crypto::SpaceId,
}

async fn own_values(db: &str) -> OwnValues {
    use ordo_host::{clones, rehearsals, second_factors, secrets, security_key, tenant_providers};
    let pool = deployment_ready(db).await;
    reseal::ensure_tables(&pool).await.expect("passes");
    let store = ordo_exec::keystore::PgKeyStore::open(pg_cfg(db));
    let keys: Arc<dyn KeyProvider> = Arc::new(ordo_crypto::LocalKeyProvider::from_master(
        master(),
        Box::new(store.expect("store")),
    ));
    let schema = ordo_schema::build(&ordo_syntax::parse_program("").expect("parses"));
    let schema = schema.expect("an empty schema");
    let system = ordo_crypto::SpaceId(ordo_host::provision::SYSTEM_SPACE.into());
    let (home, clean) = (
        ordo_crypto::SpaceId(SPACE.into()),
        ordo_crypto::SpaceId("clean".into()),
    );
    for space in [&system, &home, &clean] {
        keys.create_space(space).expect("custody");
    }

    let stored = secrets::SecretStore::pg(pool.clone(), keys.clone(), SPACE);
    stored.ensure_table().await.expect("secrets");
    stored
        .set("mailKey", b"value", "dev:ada", 1)
        .await
        .expect("a secret");
    rehearsals::own_key(&pool, keys.as_ref(), SPACE, 1)
        .await
        .expect("a rehearsal key");
    clones::own_key(&pool, keys.as_ref(), SPACE, 1)
        .await
        .expect("a clone key");
    let missing = Err(ordo_commandlog::sign::SignerError::Missing(
        ordo_secevent::SECURITY_KEY_ENV.into(),
    ));
    let kept_key = security_key::SecurityKeyStore::pg(pool.clone());
    security_key::resolve(missing, &kept_key, keys.as_ref(), 1)
        .await
        .expect("a security key");
    let factors = "INSERT INTO \"$secondfactor\" \
         (\"id\", \"principal\", \"kind\", \"label\", \"secret\", \"enrolled_at\")";
    ordo_host::second_factor_store::ensure_table(&pool)
        .await
        .expect("factors");
    let sealed = second_factors::Sealer::new(keys.clone())
        .seal("f_1", b"totp")
        .expect("sealed");
    pool.rows(&format!(
        "{factors} VALUES ('f_1', 'p_ada', 'totp', 'phone', '{sealed}', 1)"
    ))
    .await
    .expect("a factor");
    let connections = tenant_providers::TenantProviderStore::new(keys.clone());
    connections.ensure(&pool, SPACE).await.expect("connections");
    let sealed = connections
        .seal(SPACE, "acme.okta", "secret")
        .expect("sealed");
    pool.rows(&format!(
        "INSERT INTO \"$tenantconnection\" (\"$space\", \"name\", \"key\", \"kind\", \
           \"settings\", \"secret\", \"updated_by\", \"updated_at\") \
         VALUES ('{SPACE}', 'okta', 'acme.okta', 'oidc', '{{}}', '{sealed}', 'dev:ada', 1)"
    ))
    .await
    .expect("a connection");
    OwnValues {
        pool,
        keys,
        schema,
        system,
        home,
        clean,
    }
}

/// An epoch that a value Ordo keeps for itself is under is not destroyed: the
/// deployment's secrets, its signing and clone keys, authenticator secrets and
/// the tenants' sign-in connections. Another space's epoch of the same number
/// does not count. All 4 populations of rows were at 0 and the epoch was
/// destroyed under them (2026-12-30).
#[tokio::test(flavor = "multi_thread")]
async fn an_epoch_that_ordos_own_values_are_under_is_kept() {
    let OwnValues {
        pool,
        keys,
        schema,
        system,
        home,
        clean,
    } = own_values("ordo_rt_reseal_kept").await;
    for space in [&system, &home, &clean] {
        assert_eq!(keys.rotate(space, "test").expect("rotates"), 2);
    }
    // Beside them, 2 rows that hold no sealed value: what a security key keeps
    // is not hex, and a lock row keeps nothing.
    pool.rows(
        "INSERT INTO \"$secondfactor\" \
         (\"id\", \"principal\", \"kind\", \"label\", \"secret\", \"enrolled_at\") VALUES \
         ('f_2', 'p_ada', 'security-key', 'key', 'AQ_not-hex', 1), \
         ('lock_p_ada', 'p_ada', 'backup-code', '', '', 1)",
    )
    .await
    .expect("rows");
    let gate = |space: ordo_crypto::SpaceId| {
        let (pool, keys, schema) = (&pool, keys.as_ref(), &schema);
        async move {
            reseal::destroy(pool, schema, keys, &space, 1, None)
                .await
                .expect("an answer")
        }
    };
    let held_by = [
        (&home, "$secrets"),
        (&home, "$rehearsal_key"),
        (&home, "$clone_key"),
        (&system, "$secondfactor"),
        (&system, "$securitykey"),
        (&home, "$tenantconnection"),
    ];
    for (space, table) in held_by {
        assert_eq!(
            gate(space.clone()).await,
            reseal::Gate::Kept { table, count: 1 }
        );
        pool.rows(&format!("DELETE FROM \"{table}\""))
            .await
            .expect("gone");
        if table == "$secrets" {
            // Beside the others' epoch 1, this space's is free.
            let free = gate(clean.clone()).await;
            assert!(matches!(free, reseal::Gate::Clear { .. }), "{free:?}");
            // One that opens under no key is nobody's for certain. It keeps
            // the epoch of every space, and not opening is no proof.
            pool.rows(
                "INSERT INTO \"$secrets\" (\"name\", \"value\", \"version\", \"set_by\", \"set_at\") \
                 VALUES ('broken', '\\x01ff'::bytea, 1, 'dev:ada', 1)",
            )
            .await
            .expect("a damaged value");
            let table = "$secrets";
            let rows = vec!["broken".to_string()];
            let unsure = reseal::Gate::Unreadable { table, rows };
            assert_eq!(gate(home.clone()).await, unsure);
            pool.rows("DELETE FROM \"$secrets\"").await.expect("gone");
        }
    }
    for space in [&system, &home] {
        let free = gate(space.clone()).await;
        assert!(matches!(free, reseal::Gate::Clear { .. }), "{free:?}");
        let left = ordo_exec::keystore::epochs(&pool, space).await;
        assert_eq!(left.expect("epochs"), [2]);
    }
}

/// **A re-seal moves what Ordo keeps for itself**, so the old epoch can go.
/// The job takes the spaces in turn: the deployment's own, the system space,
/// whose passes it never stepped before, and a tenant whose lease fails, which
/// holds up neither. Every value opens afterwards by the code that uses it,
/// with the old keys destroyed.
#[tokio::test(flavor = "multi_thread")]
async fn a_reseal_moves_ordos_own_values_and_the_old_epoch_goes() {
    use ordo_host::{clones, rehearsals, second_factors, security_key};
    const DB: &str = "ordo_rt_reseal_own_moves";
    let own = own_values(DB).await;
    let (pool, keys) = (&own.pool, &own.keys);
    let clone_key = clones::own_key(pool, keys.as_ref(), SPACE, 1).await;
    let clone_key = clone_key.expect("the clone key").public().hex();
    let rehearsal_key = rehearsals::own_key(pool, keys.as_ref(), SPACE, 1).await;
    let rehearsal_key = rehearsal_key.expect("the rehearsal key").to_bytes();
    let published = || async {
        let missing = Err(ordo_commandlog::sign::SignerError::Missing(
            ordo_secevent::SECURITY_KEY_ENV.into(),
        ));
        let store = security_key::SecurityKeyStore::pg(pool.clone());
        let key = security_key::resolve(missing, &store, keys.as_ref(), 1).await;
        key.expect("the security key").published()
    };
    let signing_key = published().await;
    for space in [&own.system, &own.home, &own.clean] {
        let new = reseal::enqueue_rotation(pool, keys.as_ref(), space, "test", now()).await;
        assert_eq!(new.expect("rotates"), 2);
    }
    let left = |space: ordo_crypto::SpaceId| async move {
        let left = reseal::own_left(pool, keys.as_ref(), &space, 1).await;
        left.expect("counted")
            .iter()
            .map(|l| (l.table, l.kept, l.unreadable.len()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        left(own.home.clone()).await,
        [
            ("$secrets", 1, 0),
            ("$rehearsal_key", 1, 0),
            ("$clone_key", 1, 0),
            ("$tenantconnection", 1, 0)
        ]
    );
    assert_eq!(
        left(own.system.clone()).await,
        [("$secondfactor", 1, 0), ("$securitykey", 1, 0)]
    );

    let refusing: Arc<dyn KeyProvider> = Arc::new(RefusesReseal(keys.clone(), Some("clean")));
    let metrics = Arc::new(ordo_host::metrics::Metrics::new());
    let sup = reseal_job(DB, pool, refusing, metrics, 1).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let mut open = 0;
        for space in [&own.system, &own.home] {
            let rows = reseal::unfinished(pool, space).await.expect("passes");
            open += rows.len();
        }
        if open == 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{open} passes are still open: {}",
            sup.health()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    sup.shutdown(Duration::from_secs(5)).await;

    for space in [&own.system, &own.home] {
        assert!(left(space.clone()).await.is_empty(), "{}", space.0);
        let gate = reseal::destroy(pool, &own.schema, keys.as_ref(), space, 1, None).await;
        let gate = gate.expect("an answer");
        assert!(matches!(gate, reseal::Gate::Clear { .. }), "{gate:?}");
    }
    // By a process that has only what is stored.
    let store = ordo_exec::keystore::PgKeyStore::open(pg_cfg(DB)).expect("store");
    let fresh: Arc<dyn KeyProvider> = Arc::new(ordo_crypto::LocalKeyProvider::from_master(
        master(),
        Box::new(store),
    ));
    let key = clones::own_key(pool, fresh.as_ref(), SPACE, 1).await;
    assert_eq!(key.expect("the clone key").public().hex(), clone_key);
    let key = rehearsals::own_key(pool, fresh.as_ref(), SPACE, 1).await;
    assert_eq!(key.expect("the rehearsal key").to_bytes(), rehearsal_key);
    assert_eq!(published().await, signing_key);
    let text = |sql: &'static str| async move {
        let rows = pool.rows(sql).await.expect("a row");
        rows[0][0].clone().expect("a value")
    };
    let factor = text("SELECT \"secret\" FROM \"$secondfactor\" WHERE \"id\" = 'f_1'").await;
    let sealer = second_factors::Sealer::new(fresh.clone());
    assert_eq!(sealer.open("f_1", &factor).expect("opens"), b"totp");
    let lease = fresh.release(&own.home, Purpose::Read, "suite");
    let lease = lease.expect("lease");
    let secret = text("SELECT encode(\"value\", 'hex') FROM \"$secrets\"").await;
    let connection = text("SELECT \"secret\" FROM \"$tenantconnection\"").await;
    for (table, field, row, sealed, plain) in [
        ("$secrets", "value", "mailKey", secret, "value"),
        (
            "$tenantconnection",
            "client_secret",
            "acme.okta",
            connection,
            "secret",
        ),
    ] {
        let sealed = ordo_crypto::sealed::unhex(&format!("\\x{sealed}")).expect("hex");
        let opened = fresh.open_at(&lease, table, field, Anchor::Row(row), &sealed);
        assert_eq!(opened.expect("opens"), plain.as_bytes(), "{table}");
    }
}

/// **What each writer stores keeps its epoch.** One value by the code that
/// stores it in a deployment, in the database that code is given: the gate
/// names it, and nothing else, until it is gone. A backfill's chunks, the
/// writes beside one and an upload are counted where those are tested
/// (`sealed_backfill`, `blob_door`).
#[tokio::test(flavor = "multi_thread")]
async fn what_each_writer_seals_keeps_its_epoch() {
    use ordo_api::idempotency::{
        KeyBinding, ReplayCache, ReplayKey, RequestFingerprint, ReservedBy, StoredResponse,
    };
    use ordo_host::second_factor_store::{Factor, PgSecondFactorStore, SecondFactorStore};
    use ordo_host::tenant_providers::TenantProviderStore;
    use ordo_host::{clones, rehearsals, second_factors, secrets, security_key};
    use reseal::{Gate, Population};
    const DB: &str = "ordo_rt_reseal_writers";
    let control = deployment_ready(DB).await;
    reseal::ensure_tables(&control).await.expect("passes");
    let store = ordo_exec::keystore::PgKeyStore::open(pg_cfg(DB)).expect("store");
    let keys: Arc<dyn KeyProvider> = Arc::new(ordo_crypto::LocalKeyProvider::from_master(
        master(),
        Box::new(store),
    ));
    let space = ordo_conformance::fixture_space();
    let system = ordo_crypto::SpaceId(ordo_host::provision::SYSTEM_SPACE.into());
    for space in [&space, &system] {
        keys.create_space(space).expect("custody");
    }
    let tenant = tenants_database(&control, &space, "ordo_rt_reseal_writers_tenant").await;
    let name = space.0.as_str();

    // In the control database.
    let kept = secrets::SecretStore::pg(control.clone(), keys.clone(), name);
    kept.ensure_table().await.expect("secrets");
    kept.set("mailKey", b"v", "dev:ada", 1)
        .await
        .expect("a secret");
    rehearsals::own_key(&control, keys.as_ref(), name, 1)
        .await
        .expect("a rehearsal key");
    clones::own_key(&control, keys.as_ref(), name, 1)
        .await
        .expect("a clone key");
    let missing = Err(ordo_commandlog::sign::SignerError::Missing(
        ordo_secevent::SECURITY_KEY_ENV.into(),
    ));
    let signing = security_key::SecurityKeyStore::pg(control.clone());
    security_key::resolve(missing, &signing, keys.as_ref(), 1)
        .await
        .expect("a security key");
    ordo_host::second_factor_store::ensure_table(&control)
        .await
        .expect("factors");
    let secret = second_factors::Sealer::new(keys.clone()).seal("f_1", b"totp");
    let factor = Factor {
        id: "f_1".into(),
        principal: "p_ada".into(),
        kind: "totp".into(),
        label: "phone".into(),
        secret: secret.expect("sealed"),
        last_counter: 0,
        failures: 0,
        disabled_at: 0,
        enrolled_at: 1,
        last_used_at: 0,
    };
    PgSecondFactorStore::open_on(control.clone())
        .expect("the store")
        .insert(&factor)
        .expect("a factor");

    // In the tenant's.
    let connections = TenantProviderStore::new(keys.clone());
    connections.ensure(&tenant, name).await.expect("the table");
    connections
        .insert(
            &tenant,
            name,
            "okta",
            ordo_host::tenant_providers::Kind::Oidc,
            &oidc(),
            "theirs",
            "dev:ada",
            1,
        )
        .await
        .expect("a connection");
    let answers = ordo_exec::replay_cache::PgReplayCache::new(tenant.clone(), keys.clone());
    answers.ensure_table().await.expect("answers");
    let key = ReplayKey {
        space: name.into(),
        principal: "ada".into(),
        op: "addCustomer".into(),
        key: "k".into(),
    };
    let of = RequestFingerprint([1; 32]);
    answers
        .claim(&key, &of, KeyBinding::UntilExpiry, &ReservedBy("me".into()))
        .await;
    let answer = StoredResponse {
        status: 201,
        body: serde_json::json!({}),
    };
    answers
        .put(
            key,
            of,
            answer,
            KeyBinding::UntilExpiry,
            &ReservedBy("me".into()),
        )
        .await;
    let market = include_str!("../../ordo-conformance/fixtures/market.ordo");
    let mut fixture = Fixture::from_source(market, "").expect("compiles");
    fixture.keys = keys.clone();
    let schema = fixture.schema.clone();
    let writes = ordo_exec::Executor {
        pool: tenant.clone(),
        schema: fixture.schema.clone(),
        registry: fixture.registry.clone(),
        keys: keys.clone(),
        space: space.clone(),
    };
    let log = ordo_conformance::WriteLog::new();
    let log = Arc::new(std::sync::Mutex::new(log));
    let call = r#"addCustomer($name: "Zed", $email: "zed@example.com")"#;
    writes
        .write_as(Arc::new(fixture), log, call.into(), "mem_1".into())
        .await
        .expect("an ordinary write");

    for space in [&space, &system] {
        assert_eq!(keys.rotate(space, "test").expect("rotates"), 2);
    }
    let gate = |of: ordo_crypto::SpaceId| {
        let at = reseal::Databases {
            control: &control,
            tenant: (of == space).then_some(&tenant),
        };
        let (keys, schema) = (keys.as_ref(), &schema);
        async move {
            reseal::destroy_gate(at, schema, keys, &of, 1)
                .await
                .expect("an answer")
        }
    };
    // The write's own: the image, and the column.
    for (population, gone) in [
        (Population::Payloads, "DELETE FROM \"$sealedpayload\""),
        (Population::Columns, "TRUNCATE \"customers\" CASCADE"),
        (Population::Answers, "DELETE FROM \"$idempotency\""),
    ] {
        let held = gate(space.clone()).await;
        assert!(
            matches!(held, Gate::Refused { population: p, count } if p == population && count > 0),
            "{population}: {held:?}"
        );
        tenant.rows(gone).await.expect("gone");
    }
    for (of, pool, table) in [
        (&space, &control, "$secrets"),
        (&space, &control, "$rehearsal_key"),
        (&space, &control, "$clone_key"),
        (&space, &tenant, "$tenantconnection"),
        (&system, &control, "$secondfactor"),
        (&system, &control, "$securitykey"),
    ] {
        assert_eq!(gate(of.clone()).await, Gate::Kept { table, count: 1 });
        pool.rows(&format!("DELETE FROM \"{table}\""))
            .await
            .expect("gone");
    }
    for of in [&space, &system] {
        let free = gate(of.clone()).await;
        assert!(matches!(free, Gate::Clear { .. }), "{free:?}");
    }
}

/// A server that cannot write its row seals until the last one it wrote says,
/// and no longer, though it reads the keys. One that never wrote a row seals
/// nothing, and one that writes it again goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_cannot_write_its_row_stops_sealing() {
    use ordo_exec::keystore::{Freshness, PgKeyStore};
    use ordo_host::node_status::NodeStatus;
    const DB: &str = "ordo_rt_reseal_row";
    let pool = deployment_ready(DB).await;
    let fresh = Freshness {
        refresh_every: Duration::from_millis(100),
        max_age: Duration::from_secs(1),
    };
    let store = PgKeyStore::open_on(pool.clone(), fresh).expect("store");
    let keys: Arc<dyn KeyProvider> = Arc::new(ordo_crypto::LocalKeyProvider::from_master(
        master(),
        Box::new(store),
    ));
    let lease = keys.release(&space(), Purpose::Write, "test");
    let lease = lease.expect("lease");
    let seals = || {
        keys.seal_at(&lease, "t", "f", Anchor::Row("r"), b"v")
            .is_ok()
    };
    assert!(seals(), "a process that is no server has no such limit");

    let refuses = |on: bool| rows_refused(&pool, on);
    ordo_exec::nodes::ensure_table(&pool).await.expect("$nodes");
    refuses(true).await;
    let server = NodeStatus::new(pool.clone(), "replica".into(), Duration::from_secs(1));
    let metrics = Arc::new(ordo_host::metrics::Metrics::new());
    server.seals_with(keys.clone(), metrics.clone());
    let stopped = || gauge(&metrics.render_prometheus(), SEALING_STOPPED, "");
    server.seal_only_with_a_row();
    assert!(!seals(), "it did not write its row yet");
    server.write().await;
    assert!(!seals(), "it has no row");
    assert_eq!(stopped(), Some(1));
    refuses(false).await;
    server.write().await;
    assert!(seals(), "it has one");
    assert_eq!(stopped(), Some(0));
    refuses(true).await;
    server.write().await;
    assert!(seals(), "the one it wrote still says so");
    tokio::time::sleep(Duration::from_millis(2_300)).await;
    server.write().await;
    assert!(!seals(), "its row is too old");
    assert_eq!(stopped(), Some(1));
    refuses(false).await;
    server.write().await;
    assert!(seals(), "it wrote it again");
    server.leave().await;
    assert!(!seals(), "it took its row away");
}

/// From now on `$nodes` takes no row, or takes them again.
async fn rows_refused(pool: &Pool, on: bool) {
    for sql in [
        "CREATE OR REPLACE FUNCTION no_row() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'no row'; END $$",
        "DROP TRIGGER IF EXISTS no_row ON \"$nodes\"",
        "CREATE TRIGGER no_row BEFORE INSERT OR UPDATE ON \"$nodes\" \
         FOR EACH ROW EXECUTE FUNCTION no_row()",
    ]
    .iter()
    .take(if on { 3 } else { 2 })
    {
        pool.rows(sql).await.expect("the trigger");
    }
}

/// The same through the door. The server reads its keys all the time and cannot
/// write its row: a write that seals is refused, can be sent again and says why,
/// one that seals nothing works, and the next row that is written ends it.
#[tokio::test(flavor = "multi_thread")]
async fn a_sealed_write_waits_for_the_row_and_no_other_write_does() {
    const DB: &str = "ordo_rt_reseal_door";
    let pool = deployment_ready(DB).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    ordo_exec::nodes::ensure_table(&pool).await.expect("$nodes");
    let memo = || {
        let body = serde_json::json!({ "order": "ord_1", "memo": "alpha" });
        answer(&rt, "POST", "setMemo", body)
    };
    let board = || {
        let body = serde_json::json!({ "name": "a board" });
        answer(&rt, "POST", "addBoard", body)
    };

    rows_refused(&pool, true).await;
    rt.node_status.seal_only_with_a_row();
    rt.node_status.write().await;
    rt.keys.read_now().expect("the keys are read");
    let (status, after, body) = memo().await;
    assert_eq!((status, after.as_deref()), (503, Some("1")), "{body}");
    let text = body.to_string();
    for needle in ["server_busy", "sent again", "`$nodes`", "deployment owner"] {
        assert!(text.contains(needle), "{needle}: {text}");
    }
    let (status, _, body) = board().await;
    assert_eq!(status, 200, "it seals nothing: {body}");
    let render = rt.metrics.render_prometheus();
    assert_eq!(gauge(&render, SEALING_STOPPED, ""), Some(1));

    rows_refused(&pool, false).await;
    rt.node_status.write().await;
    let (status, _, body) = memo().await;
    assert_eq!(status, 200, "{body}");
    let render = rt.metrics.render_prometheus();
    assert_eq!(gauge(&render, SEALING_STOPPED, ""), Some(0));
}

/// A creating key outlives its answer: the same request is answered from it,
/// then the answer goes, and then the request is told that its write was made.
/// The key with another payload is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeat_after_the_answer_is_deleted_writes_nothing_twice() {
    const DB: &str = "ordo_rt_reseal_repeat";
    let pool = deployment_ready(DB).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let add = |name: &'static str, key: &'static str| {
        let body = serde_json::json!({ "name": name });
        answer_keyed(&rt, "POST", "addBoard", body, Some(key))
    };
    let (status, _, first) = add("a board", "k").await;
    assert_eq!(status, 200, "{first}");
    let (status, _, again) = add("a board", "k").await;
    assert_eq!((status, &again), (200, &first), "given again");

    let old = "UPDATE \"$idempotency\" SET \"stored_at\" = now() - interval '2 days' \
               RETURNING 1";
    assert_eq!(pool.rows(old).await.expect("aged").len(), 1);
    let window = ordo_exec::replay_cache::WINDOW.checked_duration();
    let gone = ordo_exec::replay_cache::forget_expired(&pool, window, 10).await;
    assert_eq!(gone.expect("swept"), 1);

    let (status, _, body) = add("a board", "k").await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"], "idempotency_applied", "{body}");
    let (status, _, body) = add("another board", "k").await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"], "idempotency_mismatch", "{body}");
    let (status, _, body) = add("a board", "k2").await;
    assert_eq!(status, 200, "another key is another request: {body}");
    let made = "SELECT 1 FROM \"boards\" WHERE \"name\" = 'a board'";
    assert_eq!(pool.rows(made).await.expect("boards").len(), 2);

    // Without the cache's row the `$replay` journal says the same.
    let gone = pool.rows("DELETE FROM \"$idempotency\"").await;
    gone.expect("deleted");
    let (status, _, body) = add("a board", "k").await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"], "idempotency_applied", "{body}");
}

/// The longest key there may be, of text that does not repeat, on a write of the
/// program that creates: it is stored in `$idempotency` and in `$replay`, and a
/// second send is answered from the first and then from the second. Neither
/// index took its text.
#[tokio::test(flavor = "multi_thread")]
async fn a_creating_write_with_the_longest_key_runs_once() {
    const DB: &str = "ordo_rt_reseal_long_key";
    let pool = deployment_ready(DB).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let most = ordo_api::idempotency::KEY_MAX.default() as usize;
    let mut x = 0x9E37_79B9_7F4A_7C15_u64;
    let key: String = (0..most)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            char::from(b'!' + ((x >> 20) % 94) as u8)
        })
        .collect();
    let add = || {
        let body = serde_json::json!({ "name": "a long one" });
        answer_keyed(&rt, "POST", "addBoard", body, Some(&key))
    };
    let (status, _, first) = add().await;
    assert_eq!(status, 200, "{first}");
    let (status, _, again) = add().await;
    assert_eq!((status, &again), (200, &first), "given again");
    let gone = pool.rows("DELETE FROM \"$idempotency\" RETURNING 1").await;
    assert_eq!(gone.expect("deleted").len(), 1);
    let (status, _, body) = add().await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"], "idempotency_applied", "{body}");
    let made = "SELECT 1 FROM \"boards\" WHERE \"name\" = 'a long one'";
    assert_eq!(pool.rows(made).await.expect("boards").len(), 1);
}

/// A supervisor that runs `keys.reseal` and nothing else.
async fn reseal_job(
    db: &str,
    pool: &Pool,
    keys: Arc<dyn KeyProvider>,
    metrics: Arc<ordo_host::metrics::Metrics>,
    chunk: usize,
) -> Supervisor {
    let pools = Arc::new(SinglePool::new(pool.clone()));
    reseal_job_over(db, pool, keys, metrics, chunk, pools).await
}

/// [`reseal_job`], reaching the tenants' databases through `pools`.
async fn reseal_job_over(
    db: &str,
    pool: &Pool,
    keys: Arc<dyn KeyProvider>,
    metrics: Arc<ordo_host::metrics::Metrics>,
    chunk: usize,
    pools: Arc<dyn PoolResolver>,
) -> Supervisor {
    let deployment = ordo_host::deploy::Deployment::empty(space(), pool.clone(), keys.clone());
    Supervisor::start(
        pool.clone(),
        keys,
        deployment.expect("empty"),
        metrics,
        space(),
        pg_cfg(db),
        Plan {
            workers: vec![Arc::new(KeysReseal::new(
                chunk,
                Duration::from_millis(20),
                pools,
            ))],
            timing: Timing {
                backoff_unit: Duration::from_millis(20),
                leader_tick: Duration::from_millis(200),
                census_every: Duration::from_secs(60),
                ..Timing::default()
            },
            ..Plan::default()
        },
    )
    .await
    .expect("the supervisor starts")
}

fn oidc() -> ordo_host::tenant_providers::Settings {
    ordo_host::tenant_providers::Settings {
        kind: ordo_host::tenant_providers::Kind::Oidc,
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
    }
}

/// Say in the control database `pool` that the rows of `space` are in `db`.
async fn attach_at(pool: &Pool, space: &ordo_crypto::SpaceId, db: &str) {
    use ordo_exec::spacedb;
    spacedb::ensure_table(pool).await.expect("$spacedb");
    let to = pg_cfg(db);
    let to = spacedb::DbAttachment {
        host: to.host,
        port: to.port,
        user: to.user,
        db: db.into(),
        credential: "$deployment".into(),
        custody: spacedb::DbCustody::PlatformManaged,
        attached_at: 1,
        attached_by: "user:ada".into(),
    };
    spacedb::attach(pool, space, &to).await.expect("attached");
}

/// Give `space` the database `db` of its own, at a version the deployment
/// stores.
async fn tenants_database(pool: &Pool, space: &ordo_crypto::SpaceId, db: &str) -> Pool {
    use ordo_exec::{migrate, registry};
    let tenant = deployment_ready(db).await;
    attach_at(pool, space, db).await;
    registry::ensure_tables(pool).await.expect("$artifacts");
    let artifact = registry::Artifact {
        version: "v_theirs".into(),
        artifact: "{}".into(),
        source: include_str!("../../ordo-conformance/fixtures/market.ordo").into(),
        ddl: String::new(),
        applied_at: ordo_commandlog::Timestamp(1),
        actor: "dev:ada".into(),
    };
    registry::store(pool, &artifact).await.expect("stored");
    tenant.rows(migrate::MIGRATIONS_DDL).await.expect("table");
    tenant
        .rows(
            "INSERT INTO \"$migrations\" (\"kind\", \"to_version\", \"actor\", \"at\", \
                   \"changes\", \"ddl\", \"phase\") \
                 VALUES ('create', 'v_theirs', 'dev:ada', 1, '', '', 'applied')",
        )
        .await
        .expect("a version");
    tenant
}

/// **A tenant's sign-in connections are in the tenant's own database**, where
/// their writer puts them, and not beside the keys. Their client secrets keep
/// the old epoch, a pass moves them there, and a writer that stalled with one
/// sealed under the old key is refused. The gate looked for them in the control
/// database, found none and destroyed the key over them (review of PR 322).
#[tokio::test(flavor = "multi_thread")]
async fn a_tenants_sign_in_connections_are_moved_in_its_own_database() {
    use ordo_exec::keystore;
    use ordo_host::tenant_providers::{Kind, TenantProviderStore};
    const DB: &str = "ordo_rt_reseal_connections";
    let own = own_values(DB).await;
    let (pool, keys, space) = (&own.pool, &own.keys, &own.clean);
    let tenant = tenants_database(pool, space, "ordo_rt_reseal_connections_clean").await;
    let settings = oidc();
    let store = TenantProviderStore::new(keys.clone());
    store.ensure(&tenant, "clean").await.expect("the table");
    let row = store
        .insert(
            &tenant,
            "clean",
            "okta",
            Kind::Oidc,
            &settings,
            "theirs",
            "dev:ada",
            1,
        )
        .await
        .expect("a connection");
    let provider = || -> Arc<dyn KeyProvider> {
        let store = keystore::PgKeyStore::open(pg_cfg(DB)).expect("store");
        Arc::new(ordo_crypto::LocalKeyProvider::from_master(
            master(),
            Box::new(store),
        ))
    };
    let stalled = provider();
    assert_eq!(stalled.current_epoch(space).expect("custody"), 1);

    let new = reseal::enqueue_rotation(pool, keys.as_ref(), space, "test", now()).await;
    assert_eq!(new.expect("rotates"), 2);
    let at = reseal::Databases {
        control: pool,
        tenant: Some(&tenant),
    };
    let programs = reseal::Programs::default();
    let schema = programs.of(pool, &tenant).await.expect("the version");
    let left = || async {
        let left = reseal::remaining(at, &schema, keys.as_ref(), space, 1).await;
        left.expect("counted")
    };
    assert_eq!((left().await.connections, left().await.total()), (1, 1));
    let gate = reseal::destroy_gate(at, &schema, keys.as_ref(), space, 1).await;
    let table = "$tenantconnection";
    assert_eq!(
        gate.expect("an answer"),
        reseal::Gate::Kept { table, count: 1 }
    );
    let away = reseal::own_left(pool, keys.as_ref(), space, 1).await;
    assert!(away.expect("counted").is_empty(), "said by the caller");

    let engine = reseal::Reseal {
        pool,
        tenant: Some(&tenant),
        keys: keys.as_ref(),
        schema: &schema,
        space,
        chunk: 8,
        stores: None,
    };
    let mut steps = Vec::new();
    while steps.last() != Some(&reseal::Step::Idle) {
        assert!(steps.len() < 30, "{steps:?}");
        steps.push(engine.step(now()).await.expect("a step"));
    }
    assert!(
        steps.contains(&reseal::Step::Completed { from_epoch: 1 }),
        "{steps:?}"
    );
    assert_eq!(left().await.total(), 0);

    let raised = keystore::raise_fence(&tenant, space, 1).await;
    let raised = raised.expect("the fence");
    let late = TenantProviderStore::new(stalled.clone())
        .insert(
            &tenant,
            "clean",
            "google",
            Kind::Oidc,
            &settings,
            "late",
            "dev:ada",
            1,
        )
        .await;
    assert!(late.is_err(), "it was stored: {late:?}");
    let rows = store.rows(&tenant, "clean", None).await.expect("the rows");
    assert_eq!(rows.len(), 1);

    let gate = reseal::destroy(at, &schema, keys.as_ref(), space, 1, Some(raised)).await;
    let gate = gate.expect("an answer");
    assert!(matches!(gate, reseal::Gate::Clear { .. }), "{gate:?}");
    let fresh = provider();
    let lease = fresh.release(space, Purpose::Read, "suite").expect("lease");
    let stored = tenant
        .rows("SELECT \"secret\" FROM \"$tenantconnection\"")
        .await
        .expect("the row");
    let stored = stored[0][0].clone().expect("a secret");
    let sealed = ordo_crypto::sealed::unhex(&format!("\\x{stored}")).expect("hex");
    let anchor = Anchor::Row(&row.key);
    let opened = fresh.open_at(&lease, table, "client_secret", anchor, &sealed);
    assert_eq!(opened.expect("opens"), b"theirs");
}

/// What a tenant's own database says of its failure is not kept: the record is
/// shown to whoever may read health. The class of it is.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_tenants_database_says_is_not_in_the_record() {
    use ordo_exec::route;
    const DB: &str = "ordo_rt_reseal_said";
    const THEIRS: &str = "ordo_rt_reseal_said_clean";
    let own = own_values(DB).await;
    let (pool, keys) = (&own.pool, &own.keys);
    let tenant = tenants_database(pool, &own.clean, THEIRS).await;
    reseal::ensure_tables(&tenant).await.expect("$reseal");
    for sql in [
        "CREATE OR REPLACE FUNCTION tells() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'the row of mrs smith'; END $$",
        "DROP TRIGGER IF EXISTS tells ON \"$reseal\"",
        "CREATE TRIGGER tells BEFORE INSERT ON \"$reseal\" FOR EACH ROW \
         EXECUTE FUNCTION tells()",
    ] {
        tenant.rows(sql).await.expect("the trigger");
    }
    let new = reseal::enqueue_rotation(pool, keys.as_ref(), &own.clean, "test", now()).await;
    assert_eq!(new.expect("rotates"), 2);
    let pools = route::AttachedPools::new(
        pool.clone(),
        pool.clone(),
        pg_cfg(DB),
        Arc::new(route::Installed::new().as_configured("$deployment")),
    );
    let metrics = Arc::new(ordo_host::metrics::Metrics::new());
    let sup = reseal_job_over(DB, pool, keys.clone(), metrics, 8, Arc::new(pools)).await;
    let health = || sup.health()["keys.reseal"]["not_done"].to_string();
    let said = wait_for(Duration::from_secs(30), || health().contains("\"clean\"")).await;
    let health = health();
    sup.shutdown(Duration::from_secs(5)).await;
    assert!(said && health.contains("P0001"), "{health}");
    assert!(!health.contains("smith"), "{health}");
}

/// The job reaches each tenant's own database. One whose database is away is
/// set aside and named, with what Ordo keeps of it moved and its pass open. The
/// other's rows move, and its pass ends.
#[tokio::test(flavor = "multi_thread")]
async fn the_job_moves_a_tenants_own_rows_and_names_one_that_is_away() {
    use ordo_exec::route;
    const DB: &str = "ordo_rt_reseal_tenants";
    const THEIRS: &str = "ordo_rt_reseal_tenants_clean";
    let own = own_values(DB).await;
    let (pool, keys) = (&own.pool, &own.keys);
    let tenant = tenants_database(pool, &own.clean, THEIRS).await;
    attach_at(pool, &own.home, "ordo_rt_reseal_no_such").await;
    let lease = keys.release(&own.clean, Purpose::Write, "seed").unwrap();
    let handle = keys.mint_sealed_ref(&lease, 1).unwrap();
    let sealed = keys
        .seal_at(&lease, "orders", "memo", Anchor::Row("ord_1"), b"theirs")
        .unwrap();
    tenant
        .rows(&ordo_crypto::sealed::insert_sql(
            &own.clean,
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
    for space in [&own.clean, &own.home] {
        let new = reseal::enqueue_rotation(pool, keys.as_ref(), space, "test", now()).await;
        assert_eq!(new.expect("rotates"), 2);
    }

    let pools = route::AttachedPools::new(
        pool.clone(),
        pool.clone(),
        pg_cfg(DB),
        Arc::new(route::Installed::new().as_configured("$deployment")),
    );
    let metrics = Arc::new(ordo_host::metrics::Metrics::new());
    let sup = reseal_job_over(DB, pool, keys.clone(), metrics, 8, Arc::new(pools)).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let theirs = reseal::unfinished(pool, &own.clean).await.expect("passes");
        let kept = reseal::own_left(pool, keys.as_ref(), &own.home, 1).await;
        if theirs.is_empty() && kept.expect("counted").is_empty() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{theirs:?}: {}",
            sup.health()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let health = sup.health()["keys.reseal"].to_string();
    sup.shutdown(Duration::from_secs(5)).await;
    assert!(health.contains(&format!("\"{SPACE}\"")), "{health}");
    assert!(!health.contains("\"clean\""), "{health}");

    let row = tenant
        .rows(&ordo_crypto::sealed::lookup_sql(&own.clean, &handle))
        .await
        .unwrap();
    let stored = ordo_crypto::sealed::payload_of(&row[0]).unwrap();
    assert_eq!(stored.epoch, 2);
    let mut open = reseal::unfinished(pool, &own.home).await.expect("passes");
    open.retain(|r| r.population != reseal::Population::Own);
    assert_eq!(open.len(), reseal::Population::ALL.len() - 1, "{open:?}");
    let refused = reseal::destroy(pool, &own.schema, keys.as_ref(), &own.home, 1, None).await;
    assert!(
        matches!(refused, Err(reseal::ResealError::RowsElsewhere { .. })),
        "{refused:?}"
    );
}

/// A blocked pass is on the gauges whichever space it is of. Only the
/// deployment's own was, so a tenant's showed nowhere but in that tenant's
/// `ordo keys status`. Once the tenant is erased its pass rows go and its
/// gauges say 0, and the job has nothing open.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenants_blocked_pass_is_on_the_gauges_until_it_is_erased() {
    const DB: &str = "ordo_rt_reseal_blocked";
    let own = own_values(DB).await;
    let (pool, keys) = (&own.pool, &own.keys);
    pool.rows("UPDATE \"$tenantconnection\" SET \"$space\" = 'clean', \"secret\" = '01ffff'")
        .await
        .expect("a damaged value of the tenant");
    reseal::enqueue_rotation(pool, keys.as_ref(), &own.clean, "test", now())
        .await
        .expect("rotates");
    let metrics = Arc::new(ordo_host::metrics::Metrics::new());
    let sup = reseal_job(DB, pool, keys.clone(), metrics.clone(), 8).await;
    let of = |name: &str, labels: &str| gauge(&metrics.render_prometheus(), name, labels);
    let (stuck, left) = (
        "space=\"clean\"",
        "population=\"connections\",space=\"clean\"",
    );

    let shown = wait_for(Duration::from_secs(30), || {
        of(RESEAL_STUCK, stuck).unwrap_or(0) >= 2
    })
    .await;
    assert!(shown, "{}", metrics.render_prometheus());
    assert_eq!(of(RESEAL_REMAINING, left), Some(1));
    let blocked = reseal::OpenSpace {
        space: own.clean.clone(),
        waiting: false,
    };
    let open = reseal::open_spaces(pool).await.expect("passes");
    assert_eq!(open, [blocked]);

    keys.destroy_space(&own.clean).expect("erased");
    let gone = wait_for(Duration::from_secs(30), || {
        of(RESEAL_STUCK, stuck) == Some(0) && of(RESEAL_REMAINING, left) == Some(0)
    })
    .await;
    assert!(gone, "{}", metrics.render_prometheus());
    assert!(!reseal::any_unfinished(pool).await.expect("passes"));
    sup.shutdown(Duration::from_secs(5)).await;
}

/// A value sealed before its key was destroyed is not stored after it. The
/// server here stalled between the 2, and never heard. It is told to try
/// again, stores nothing, and the next try is under the key there is.
#[tokio::test(flavor = "multi_thread")]
async fn a_secret_sealed_under_a_destroyed_key_is_not_stored() {
    use ordo_host::secrets::{SecretError, SecretStore};
    const DB: &str = "ordo_rt_reseal_stalled";
    let pool = deployment_ready(DB).await;
    let provider = || {
        let store = ordo_exec::keystore::PgKeyStore::open(pg_cfg(DB)).expect("store");
        Arc::new(ordo_crypto::LocalKeyProvider::from_master(
            master(),
            Box::new(store),
        ))
    };
    let home = ordo_crypto::SpaceId(SPACE.into());
    let command = provider();
    command.create_space(&home).expect("custody");
    let stalled = provider();
    assert_eq!(stalled.current_epoch(&home).expect("custody"), 1);
    let secrets = SecretStore::pg(pool.clone(), stalled.clone(), SPACE);
    secrets.ensure_table().await.expect("secrets");
    pool.rows("DELETE FROM \"$secrets\"").await.expect("empty");
    command.rotate(&home, "test").expect("rotates");
    command.destroy_epoch(&home, 1).expect("destroyed");

    let late = secrets.set("mailKey", b"value", "dev:ada", 1).await;
    match late {
        Err(SecretError::Store(f)) => assert!(f.class().may_retry(), "{f:?}"),
        other => panic!("it was stored: {other:?}"),
    }
    assert!(secrets.list().await.expect("the list").is_empty());
    stalled.forget(&home);
    let kept = secrets.set("mailKey", b"value", "dev:ada", 2).await;
    assert_eq!(kept.expect("stored").version, 1);
}
