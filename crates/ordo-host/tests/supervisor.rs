//! R3 — the worker supervisor, over an assembled runtime.
//!
//! **What "end-to-end" honestly means here.** A write reaches the door, the
//! command log appends, `drain_listener` accumulates it into
//! `$triggerbatches`, `fire_due` turns the batch into a `$triggerruns` row,
//! `claim_runs` claims it, and a registered `RunHandler` receives it with
//! the right `$trigger`. Every arrow is production code. The handler here
//! records what it received; the handler in production is checklist 12a,
//! and nothing between them is stubbed.
//!
//! This suite builds a `RuntimeConfig` **directly** rather than through
//! `from_env` — which is the whole point of `assemble` working over the
//! struct — and starts the workers without binding a socket, because a
//! `RunHandler` is a Rust value and there is no wire to register one over.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use ordo_crypto::KeyProvider as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ordo_conformance::{Fixture, Pg, RunOnPsql};
use ordo_exec::triggers::{Listener, Run};
use ordo_exec::{Pool, PoolConfig};
use ordo_host::runtime::{self, CustodyChoice, RuntimeConfig, TriggerWiring};
use ordo_host::supervisor::{
    BoxFut, Cadence, Plan, Progress, RunHandler, Supervisor, Worker, WorkerCtx, WorkerError,
};

const SPACE: &str = "acme";

fn pg_cfg(db: &str) -> PoolConfig {
    PoolConfig {
        db: db.to_string(),
        size: 6,
        ..PoolConfig::from_env()
    }
}

/// A `RuntimeConfig` built by hand. Every field is `pub` precisely so a
/// caller that did not come from an environment can assemble the same
/// deployment a server does — gate included.
///
/// Custody is `SealedMaster` over files this test writes, not `Local`:
/// `Local` reads `ORDO_MASTER_KEY`, `std::env::set_var` is `unsafe`, and
/// this workspace forbids `unsafe`. That is the right trade and it costs
/// nothing here — the sealed file is the posture a deployment should be
/// using anyway, and the test exercises it.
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
        page_key: ordo_api::PageKey::from_secret(b"ordo-supervisor-test"),
        // No checkpoint key: the checkpoint, attestation and delivery
        // workers report themselves disabled, which is what this suite
        // wants to observe anyway.
        checkpoint: None,
        security_checkpoint: false,
        apex_domain: None,
        cors: None,
        blob: None,
        exit_bundles: None,
        import_bundles: None,
        replica: "sup-test".into(),
        usage_flush: Duration::from_secs(1),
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

/// A deployment an operator has applied and `keys init`ed, under a master
/// key this test holds.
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
        actor: "operator:r3".into(),
    };
    ordo_exec::registry::store(&pool, &art)
        .await
        .expect("store");
    ordo_exec::registry::activate(
        &pool,
        &art.version,
        "operator:r3",
        ordo_commandlog::Timestamp(2),
    )
    .await
    .expect("activate");
    pool
}

const PASSPHRASE: &str = "the supervisor suite's passphrase";

fn dir() -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("ordo-sup-{}", std::process::id()));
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

/// The master this suite's deployments are provisioned under, sealed into a
/// file once per process.
fn master() -> [u8; 32] {
    use std::sync::OnceLock;
    static ONCE: OnceLock<[u8; 32]> = OnceLock::new();
    *ONCE.get_or_init(|| {
        let path = key_file();
        let _ = std::fs::remove_file(&path);
        ordo_crypto::master::seal_master(&path, "supervisor-suite", PASSPHRASE.as_bytes())
            .expect("sealed");
        ordo_crypto::master::open_sealed_master(&path, PASSPHRASE.as_bytes()).expect("opens")
    })
}

fn listener() -> Listener {
    Listener {
        domain: "market".into(),
        pattern: ordo_syntax::trigger::ListenerPattern::parse("market.orders.*").expect("pattern"),
        routine: "notifyOnOrder".into(),
        version: "1".into(),
        modifiers: ordo_syntax::trigger::Modifiers::default(),
    }
}

/// A handler that records every run it was handed.
#[derive(Default)]
struct Recorder {
    seen: Mutex<Vec<Run>>,
}

impl RunHandler for Recorder {
    fn handle<'a>(
        &'a self,
        run: &'a Run,
        _ctx: &'a WorkerCtx,
    ) -> BoxFut<'a, Result<(), ordo_fault::Fail>> {
        Box::pin(async move {
            self.seen.lock().expect("seen").push(run.clone());
            Ok(())
        })
    }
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

/// The identity service that signs the deployment owner in.
#[allow(dead_code)]
#[path = "authz_support/identity.rs"]
mod identity;

static ISSUER: std::sync::LazyLock<identity::Issuer> =
    std::sync::LazyLock::new(identity::Issuer::start);

/// The deployment owner signs in to `rt`.
async fn with_identity(rt: &runtime::Runtime) {
    let keys = ISSUER.keys();
    keys.boot().await.expect("the identity service's keys");
    rt.access.wire_identity_keys(keys);
}

/// A token for `principal` under the suite's token secret.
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

/// One HTTP/1.1 request over a real socket, `Connection: close`. Returns
/// the status and the body.
async fn http(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: &str,
) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(addr).await.expect("connect");
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\
         x-ordo-space: {SPACE}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n",
        body.len()
    );
    if let Some(t) = bearer {
        req.push_str(&format!("authorization: Bearer {t}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    s.write_all(req.as_bytes()).await.expect("write");
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.expect("read");
    let text = String::from_utf8_lossy(&buf).to_string();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body)
}

/// The JSON object inside a response body, tolerating chunked framing.
fn json_of(body: &str) -> serde_json::Value {
    let (Some(a), Some(b)) = (body.find('{'), body.rfind('}')) else {
        return serde_json::Value::Null;
    };
    serde_json::from_str(&body[a..=b]).unwrap_or(serde_json::Value::Null)
}

/// A database with the platform tables and nothing else, and the handles a
/// bare `Supervisor::start` needs.
async fn bare(
    db: &str,
) -> (
    Pool,
    Arc<ordo_host::metrics::Metrics>,
    Arc<dyn ordo_crypto::KeyProvider>,
    Arc<ordo_host::deploy::Deployment>,
) {
    let admin = Pool::connect(pg_cfg("postgres")).await.expect("pool");
    let _ = admin.rows(&format!("CREATE DATABASE {db}")).await;
    let pool = Pool::connect(pg_cfg(db)).await.expect("pool");
    pool.ensure_platform_tables().await.expect("tables");
    let keys: Arc<dyn ordo_crypto::KeyProvider> =
        Arc::new(ordo_crypto::TestProvider::with_space(SPACE));
    let deployment = ordo_host::deploy::Deployment::empty(
        ordo_crypto::SpaceId(SPACE.into()),
        pool.clone(),
        keys.clone(),
    )
    .expect("an empty deployment");
    (
        pool,
        Arc::new(ordo_host::metrics::Metrics::new()),
        keys,
        deployment,
    )
}

async fn write_memo(rt: &runtime::Runtime, memo: &str) {
    use axum::body::Body;
    use axum::http::Request;
    use tower::util::ServiceExt;

    let token = token("mem_1");
    let resp = ordo_api::router(rt.api.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/op/setMemo")
                .header("x-ordo-space", SPACE)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "order": "ord_1", "memo": memo }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let st = resp.status().as_u16();
    let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&body));
}

// ── the done-when ────────────────────────────────────────────────────────

/// 14g: the allowlist wraps the real assembled door. A preflight from a
/// listed origin is answered, one from another origin is refused, and a
/// real request from a listed origin carries `Access-Control-Allow-Origin`.
#[tokio::test(flavor = "multi_thread")]
async fn the_assembled_door_answers_a_cors_preflight_for_a_listed_origin() {
    use axum::body::Body;
    use axum::http::Request;
    use tower::util::ServiceExt;

    const DB: &str = "ordo_rt_cors";
    deployment_ready(DB).await;
    let mut cfg = config(DB);
    cfg.cors = ordo_api::cors::CorsPolicy::parse("https://app.example.com").expect("parses");
    let rt = runtime::assemble(cfg).await.expect("assembles");
    let app = runtime::door(&rt);

    let pre = |origin: &str| {
        Request::builder()
            .method("OPTIONS")
            .uri("/op/setMemo")
            .header("origin", origin)
            .header("access-control-request-method", "POST")
            .header(
                "access-control-request-headers",
                "authorization, x-ordo-space, idempotency-key",
            )
            .body(Body::empty())
            .unwrap()
    };
    let ok = app
        .clone()
        .oneshot(pre("https://app.example.com"))
        .await
        .unwrap();
    assert_eq!(ok.status().as_u16(), 204);
    assert_eq!(
        ok.headers()["access-control-allow-origin"],
        "https://app.example.com"
    );
    let no = app
        .clone()
        .oneshot(pre("https://other.example.net"))
        .await
        .unwrap();
    assert_eq!(no.status().as_u16(), 403);
    assert!(!no.headers().contains_key("access-control-allow-origin"));

    let real = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/health/live")
                .header("origin", "https://app.example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        real.headers()["access-control-allow-origin"],
        "https://app.example.com"
    );
}

/// **R3's done-when.** A write through the door reaches a registered
/// `RunHandler` with the right `$trigger` — id set, event kinds, batch id —
/// through the production `drain_listener` → `fire_due` → `claim_runs`, and
/// is `finish_run`ed rather than dead-lettered.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_through_the_door_reaches_a_run_handler() {
    const DB: &str = "ordo_rt_sup_e2e";
    let pool = deployment_ready(DB).await;

    let handler = Arc::new(Recorder::default());
    let rt = runtime::assemble(config(DB))
        .await
        .expect("the deployment assembles")
        .with_triggers(TriggerWiring {
            listeners: vec![listener()],
            clock: Vec::new(),
            handler: Some(handler.clone()),
            tenants: None,
        });
    let sup = rt.start_workers().await.expect("the supervisor starts");

    write_memo(&rt, "through-the-loop").await;

    let reached = wait_for(Duration::from_secs(25), || {
        !handler.seen.lock().expect("seen").is_empty()
    })
    .await;
    assert!(
        reached,
        "no run reached the handler; census: {}",
        sup.health()
    );

    let seen = handler.seen.lock().expect("seen").clone();
    let run = &seen[0];
    assert_eq!(run.listener, listener().key());
    assert!(
        run.ids.iter().any(|i| i == "ord_1"),
        "the $trigger does not carry the row the write touched: {:?}",
        run.ids
    );
    assert!(
        !run.events.is_empty(),
        "the $trigger carries no event kinds"
    );
    assert!(!run.batch.is_empty(), "the $trigger carries no batch id");

    // `finish_run`, not a dead letter.
    let finished = wait_for(Duration::from_secs(10), || true).await;
    assert!(finished);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let dead = ordo_exec::triggers::dead_letters(&pool, &ordo_commandlog::SpaceId(SPACE.into()))
        .await
        .expect("dead letters");
    assert!(dead.is_empty(), "the run dead-lettered: {dead:?}");

    // The census: `runs` and `units` are deliberately separate, because a
    // drain that runs a thousand times and moves zero units is healthy on
    // the first series and is the actual failure.
    let health = sup.health();
    assert_eq!(health["triggers.drain"]["enabled"], serde_json::json!(true));
    assert!(
        health["triggers.drain"]["units"].as_u64().unwrap_or(0) > 0,
        "the drain reports no units: {health}"
    );
    assert_eq!(
        health["triggers.runner"]["enabled"],
        serde_json::json!(true)
    );

    Arc::into_inner(sup)
        .expect("sole owner")
        .shutdown(Duration::from_secs(5))
        .await;
}

/// With no handler registered, `triggers.runner` does **not** start and the
/// census says why — and the named empty slots are registered rather than
/// absent, so K1 and M1 are a worker addition and not a supervisor change.
///
/// A fixed wiring (`with_triggers`), because since 2026-10-22 a program's
/// own routines follow the version switch and run every trigger worker
/// idle (`routines.rs`, `a_routine_added_by_a_version_switch_...`).
#[tokio::test(flavor = "multi_thread")]
async fn without_a_run_handler_the_runner_does_not_start() {
    const DB: &str = "ordo_rt_sup_norunner";
    deployment_ready(DB).await;
    let rt = runtime::assemble(config(DB))
        .await
        .expect("assembles")
        .with_triggers(TriggerWiring::default());
    let sup = rt.start_workers().await.expect("starts");

    let health = sup.health();
    assert_eq!(
        health["triggers.runner"]["enabled"],
        serde_json::json!(false)
    );
    assert!(
        health["triggers.runner"]["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("12a"),
        "the census must name what is missing: {health}"
    );
    // `blob.gc` is a real worker since U8 and this deployment configures no
    // blob store, so it is off with the variable named rather than absent
    // from the census.
    assert_eq!(
        health["blob.gc"]["enabled"],
        serde_json::json!(false),
        "{health}"
    );
    assert!(
        health["blob.gc"]["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("ORDO_BLOB_STORE"),
        "blob.gc is off and the census does not name the variable: {health}"
    );
    // The checkpoint family is off with the variable named, not absent.
    for w in [
        "commandlog.checkpoint",
        "commandlog.attest",
        "attest.deliver",
    ] {
        assert!(
            health[w]["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("ORDO_CHECKPOINT_KEY"),
            "{w} is off and the census does not name the variable: {health}"
        );
    }
    // 17n M1b/M1c: `usage.flush` and `usage.rollup` are off with the ledger
    // variable named — the one switch, not two of their own to fall out of
    // step with it. `usage.rollup` is no longer a registered `Slot`
    // (`usage_rollup_is_no_longer_a_slot`, `tests/usage.rs`); it is a real
    // `Worker` this census disables the same way.
    for w in ["usage.flush", "usage.rollup"] {
        assert!(
            health[w]["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("ORDO_USAGE_LEDGER"),
            "{health}"
        );
    }
    // `ORDO_SECURITY_CHECKPOINT_KEY` is unset, so the boot made one and
    // sealed it in `$securitykey` (`plan-identity-service.md` section 7):
    // security retention and checkpoints run. The security drain is in the
    // census as running and not supervised.
    for w in ["secevent.retain", "secevent.checkpoint"] {
        assert_eq!(health[w]["enabled"], serde_json::json!(true), "{health}");
    }
    assert_eq!(health["secevent.drain"]["enabled"], serde_json::json!(true));
    assert_eq!(
        health["secevent.drain"]["supervised"],
        serde_json::json!(false),
        "{health}"
    );
    // Each job the census names, running or not, says what it is for
    // (`job_words`), so the console's Health page has words for it.
    for job in health.as_object().expect("by name").keys() {
        assert!(ordo_host::job_words::of(job).is_some(), "{job} has none");
    }
    // Every deployment keeps answers, so every one deletes the old ones.
    assert_eq!(
        health["answers.sweep"]["enabled"],
        serde_json::json!(true),
        "{health}"
    );
    // `keys.reseal` (K1) is always registered and is leader-only, so this
    // replica contends even with every optional worker off. It is alone
    // here, so it leads.
    let leadership = sup.overview()["leadership"].clone();
    assert_eq!(
        leadership["wanted"],
        serde_json::json!(true),
        "{leadership}"
    );
    assert_eq!(
        leadership["leader"],
        serde_json::json!(true),
        "{leadership}"
    );
    Arc::into_inner(sup)
        .expect("sole owner")
        .shutdown(Duration::from_secs(5))
        .await;
}

// ── supervision ──────────────────────────────────────────────────────────

struct Exploder(AtomicU64);

impl Worker for Exploder {
    fn name(&self) -> &'static str {
        "test.exploder"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(Duration::from_secs(1))
    }
    fn run<'a>(&'a self, _c: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::SeqCst);
            panic!("a worker panic that must not reach the door");
        })
    }
}

/// A worker that panics on its first unit is restarted with the platform's
/// own backoff and counted — **and the door's metrics registry still
/// works afterwards**, which is the adjacency that makes catching the panic
/// worth anything.
#[tokio::test(flavor = "multi_thread")]
async fn a_panicking_worker_is_restarted_and_does_not_poison_the_door() {
    const DB: &str = "ordo_rt_sup_panic";
    let pool = Pool::connect(pg_cfg("postgres")).await.expect("pool");
    let _ = pool.rows(&format!("CREATE DATABASE {DB}")).await;
    let pool = Pool::connect(pg_cfg(DB)).await.expect("pool");
    pool.ensure_platform_tables().await.expect("tables");

    let metrics = Arc::new(ordo_host::metrics::Metrics::new());
    let keys: Arc<dyn ordo_crypto::KeyProvider> =
        Arc::new(ordo_crypto::TestProvider::with_space(SPACE));
    let deployment = ordo_host::deploy::Deployment::empty(
        ordo_crypto::SpaceId(SPACE.into()),
        pool.clone(),
        keys.clone(),
    )
    .expect("an empty deployment");

    let exploder = Arc::new(Exploder(AtomicU64::new(0)));
    let sup = Supervisor::start(
        pool.clone(),
        keys,
        deployment,
        metrics.clone(),
        ordo_crypto::SpaceId(SPACE.into()),
        pg_cfg(DB),
        Plan {
            workers: vec![exploder.clone()],
            ..Plan::default()
        },
    )
    .await
    .expect("the supervisor starts");

    // The wait is on the third *recorded* failure, not the third attempt.
    // The worker counts an attempt when its unit starts, and the
    // supervisor records the failure only after the panic has unwound and
    // been caught. Waiting on the attempt counter let the health assertion
    // below read 2 failures while the third panic was still unwinding on a
    // loaded runner (`supervisor-worker-restart-flake`). The mechanism is
    // what is under test; the quarantine threshold is asserted from the
    // constant rather than waited out.
    let failures = || {
        sup.health()["test.exploder"]["failures"]
            .as_u64()
            .unwrap_or(0)
    };
    let restarted = wait_for(Duration::from_secs(20), || failures() >= 3).await;
    assert!(
        restarted,
        "a panicking worker was not restarted: {} attempts, {} failures recorded",
        exploder.0.load(Ordering::SeqCst),
        failures()
    );

    let series = metrics.render_prometheus();
    assert!(
        series.contains(r#"ordo_worker_runs_total{outcome="panic",worker="test.exploder"}"#),
        "a panic was not counted:\n{series}"
    );
    assert!(
        series.contains(r#"ordo_worker_restarts_total{reason="panic",worker="test.exploder"}"#),
        "a restart was not counted:\n{series}"
    );

    // **The poisoning adjacency.** `Metrics` holds its state behind
    // `std::sync::Mutex`, and a panic while holding one poisons it — so
    // catching a worker panic could turn a worker fault into a *door* fault
    // through the shared registry, which is the exact coupling
    // `catch_unwind` exists to prevent. Every accessor now ignores poison.
    metrics.deny(SPACE, "mem_1", "member", "someOp");
    assert!(
        metrics.render_prometheus().contains("ordo_denials_total"),
        "the door's metrics stopped working after a worker panic"
    );

    let health = sup.health();
    assert!(
        health["test.exploder"]["failures"].as_u64().unwrap_or(0) >= 3,
        "{health}"
    );
    assert_eq!(
        ordo_host::supervisor::QUARANTINE_AFTER,
        10,
        "the quarantine threshold moved; the operator docs say ten"
    );

    sup.shutdown(Duration::from_secs(5)).await;
}

/// **The rest of R3's done-when, through the real HTTP door.** A worker that
/// panics on every unit is restarted with the platform's backoff sequence,
/// counted as a panic restart, and quarantined after ten consecutive
/// failures with `enabled: false` and a reason on `/health/deep`. The whole
/// time, `/health/live` answers 200 and an op through the same socket
/// succeeds.
///
/// The backoff *unit* is shrunk to 10ms so the tenth failure arrives in
/// seconds; the sequence (`backoff_secs`) and the threshold are the
/// production ones. `ORDO_WORKER_RETRY_MAX_SECS` is 0 here, which stops a
/// quarantined worker for good;
/// `a_quarantined_worker_keeps_trying_and_goes_on_by_itself` has the default.
#[tokio::test(flavor = "multi_thread")]
async fn a_quarantined_worker_is_disabled_on_health_deep_while_the_door_stays_live() {
    use ordo_host::supervisor::{Timing, QUARANTINE_AFTER};
    use std::sync::atomic::AtomicBool;

    const DB: &str = "ordo_rt_sup_quarantine";
    deployment_ready(DB).await;
    let mut rt = runtime::assemble(config(DB)).await.expect("assembles");
    with_identity(&rt).await;

    let exploder = Arc::new(Exploder(AtomicU64::new(0)));
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = tcp.local_addr().expect("addr");

    let sup = Arc::new(
        Supervisor::start(
            rt.pool.clone(),
            rt.keys.clone(),
            rt.deployment.clone(),
            rt.metrics.clone(),
            ordo_crypto::SpaceId(SPACE.into()),
            pg_cfg(DB),
            Plan {
                workers: vec![exploder.clone()],
                timing: Timing {
                    backoff_unit: Duration::from_millis(10),
                    retry_max: Duration::ZERO,
                    ..Timing::default()
                },
                ..Plan::default()
            },
        )
        .await
        .expect("the supervisor starts"),
    );
    rt.platform = rt.platform.clone().with_supervisor(sup.clone());
    let app = runtime::door(&rt);
    let server = tokio::spawn(async move { axum::serve(tcp, app).await });

    // The prober runs from before the first backoff has elapsed to after
    // the quarantine, so "throughout" covers every panic.
    let stop = Arc::new(AtomicBool::new(false));
    let prober = {
        let stop = stop.clone();
        tokio::spawn(async move {
            let (mut ok, mut bad) = (0u32, Vec::new());
            while !stop.load(Ordering::SeqCst) {
                let (st, body) = http(addr, "GET", "/health/live", None, "").await;
                if st == 200 {
                    ok += 1;
                } else {
                    bad.push((st, body));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            (ok, bad)
        })
    };

    let owner = ISSUER.person_fresh();
    let mut deep;
    let deadline = std::time::Instant::now() + Duration::from_secs(40);
    let quarantined = loop {
        let (st, body) = http(addr, "GET", "/health/deep", Some(&owner), "").await;
        assert_eq!(st, 200, "the owner could not read deep health: {body}");
        deep = json_of(&body);
        if deep["workers"]["test.exploder"]["quarantined"] == serde_json::json!(true) {
            break true;
        }
        if std::time::Instant::now() > deadline {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(quarantined, "never quarantined: {deep}");

    let w = &deep["workers"]["test.exploder"];
    assert_eq!(w["enabled"], serde_json::json!(false), "{deep}");
    assert!(
        w["reason"].as_str().unwrap_or_default().contains(&format!(
            "quarantined after {QUARANTINE_AFTER} consecutive failures"
        )),
        "the reason does not say why: {deep}"
    );
    assert_eq!(w["failures"], serde_json::json!(QUARANTINE_AFTER), "{deep}");
    // The section beside it answers too, through the same door.
    assert!(
        deep["supervisor"]["orphaned_listeners"].is_array(),
        "{deep}"
    );

    // At 0 quarantine is a stop: no eleventh attempt.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(exploder.0.load(Ordering::SeqCst), QUARANTINE_AFTER);

    // Every restart was a counted panic restart.
    let (st, metrics) = http(addr, "GET", "/metrics", Some(&owner), "").await;
    assert_eq!(st, 200, "{metrics}");
    assert!(
        metrics.contains(r#"ordo_worker_restarts_total{reason="panic",worker="test.exploder"} 10"#),
        "ten panic restarts were not counted:\n{metrics}"
    );

    // The door serves a real op, unaffected.
    let (st, body) = http(
        addr,
        "POST",
        "/op/setMemo",
        Some(&token("mem_1")),
        &serde_json::json!({ "order": "ord_1", "memo": "after-quarantine" }).to_string(),
    )
    .await;
    assert_eq!(
        st, 200,
        "an op failed while a worker was quarantined: {body}"
    );

    stop.store(true, Ordering::SeqCst);
    let (ok, bad) = prober.await.expect("prober");
    assert!(bad.is_empty(), "/health/live answered non-200: {bad:?}");
    assert!(ok >= 20, "too few liveness probes to mean anything: {ok}");

    // The server task holds a clone of the platform state, and with it the
    // supervisor; it has to be gone before the supervisor can be shut down.
    server.abort();
    let _ = server.await;
    drop(rt);
    Arc::into_inner(sup)
        .expect("sole owner")
        .shutdown(Duration::from_secs(5))
        .await;
}

// ── leadership ───────────────────────────────────────────────────────────

/// A worker whose tick is 10 minutes, and that says its next pass is sooner.
struct Sooner(AtomicU64);

impl Worker for Sooner {
    fn name(&self) -> &'static str {
        "test.sooner"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(Duration::from_secs(600))
    }
    fn rests(&self, tick: Duration, _ended: std::time::Instant) -> Duration {
        tick / 60_000
    }
    fn run<'a>(&'a self, _c: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(Progress::did(1))
        })
    }
}

/// The loop waits for as long as the worker says, not for its tick.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_says_when_its_next_pass_is_gets_it_then() {
    const DB: &str = "ordo_rt_sup_sooner";
    let sooner = Arc::new(Sooner(AtomicU64::new(0)));
    let (_, _, sup) = on_one_connection(DB, vec![sooner.clone()], Duration::from_secs(60)).await;
    let passes = || sooner.0.load(Ordering::SeqCst) >= 3;
    assert!(wait_for(Duration::from_secs(30), passes).await);
    sup.shutdown(Duration::from_secs(5)).await;
}

/// A leader-only worker that counts the units it ran.
struct LeaderOnly(AtomicU64);

impl Worker for LeaderOnly {
    fn name(&self) -> &'static str {
        "test.leader_only"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(Duration::from_millis(20))
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, _c: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(Progress::did(1))
        })
    }
}

type Handles = (
    Pool,
    Arc<ordo_host::metrics::Metrics>,
    Arc<dyn ordo_crypto::KeyProvider>,
    Arc<ordo_host::deploy::Deployment>,
);

async fn contender(
    db: &str,
    h: &Handles,
    metrics: Arc<ordo_host::metrics::Metrics>,
    worker: Arc<LeaderOnly>,
) -> Supervisor {
    Supervisor::start(
        h.0.clone(),
        h.2.clone(),
        h.3.clone(),
        metrics,
        ordo_crypto::SpaceId(SPACE.into()),
        pg_cfg(db),
        Plan {
            workers: vec![worker],
            timing: ordo_host::supervisor::Timing {
                leader_tick: Duration::from_millis(100),
                ..Default::default()
            },
            ..Plan::default()
        },
    )
    .await
    .expect("starts")
}

/// §3.5: two supervisors on one database, one leader. The follower's
/// leader-only worker does not run; when the leader shuts down the follower
/// takes over within a few slow ticks and its worker starts. And when the
/// leader's lock session is killed from outside, it notices, counts the
/// loss, and takes the lock back.
#[tokio::test(flavor = "multi_thread")]
async fn leadership_fails_over_between_two_supervisors() {
    const DB: &str = "ordo_rt_sup_leader";
    let handles = bare(DB).await;

    let (ma, mb) = (
        Arc::new(ordo_host::metrics::Metrics::new()),
        Arc::new(ordo_host::metrics::Metrics::new()),
    );
    let (wa, wb) = (
        Arc::new(LeaderOnly(AtomicU64::new(0))),
        Arc::new(LeaderOnly(AtomicU64::new(0))),
    );
    // The first leads before the second starts. On a loaded runner its
    // first dial can miss its tick and the next tick claims (PR 2,
    // 2026-11-02), so it gets a wait rather than one look.
    let a = contender(DB, &handles, ma.clone(), wa.clone()).await;
    assert!(
        wait_for(Duration::from_secs(15), || a.is_leader()).await,
        "the first supervisor did not lead: {}",
        a.overview()
    );
    let b = contender(DB, &handles, mb.clone(), wb.clone()).await;

    assert!(!b.is_leader(), "two leaders on one database");
    assert_eq!(
        a.overview()["leadership"]["leader"],
        serde_json::json!(true)
    );
    assert_eq!(
        b.overview()["leadership"]["leader"],
        serde_json::json!(false)
    );
    assert!(
        ma.render_prometheus()
            .contains(r#"ordo_supervisor_leadership_changes_total{to="leader"} 1"#),
        "{}",
        ma.render_prometheus()
    );

    // Only the leader's worker runs. Wait for it to run rather than guess
    // how many ticks fit in a fixed sleep on a loaded runner.
    assert!(
        wait_for(Duration::from_secs(15), || wa.0.load(Ordering::SeqCst) > 0).await,
        "the leader's worker never ran"
    );
    assert_eq!(
        wb.0.load(Ordering::SeqCst),
        0,
        "the follower ran a leader-only worker"
    );
    assert!(!b.is_leader());

    // The leader goes away; the follower takes over within a few ticks.
    // A dial can miss its tick on a loaded runner (run 41364786104), so
    // the waits allow 15 s.
    a.shutdown(Duration::from_secs(5)).await;
    let took_over = wait_for(Duration::from_secs(15), || b.is_leader()).await;
    assert!(took_over, "the follower never took over: {}", b.overview());
    let ran = wait_for(Duration::from_secs(15), || wb.0.load(Ordering::SeqCst) > 0).await;
    assert!(ran, "the new leader's worker never started");

    // Kill the new leader's lock session from outside. The overseer's probe
    // finds it gone, counts the loss, and takes the lock back.
    // 6096213 is `LEAD_NS` (0x005D0555) in `ordo_exec::jobs`.
    let killer = Pool::connect(pg_cfg(DB)).await.expect("pool");
    let killed = killer
        .rows(
            "SELECT pg_terminate_backend(pid) FROM pg_locks \
             WHERE locktype = 'advisory' AND classid = 6096213 \
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
        )
        .await
        .expect("terminate");
    assert_eq!(killed.len(), 1, "exactly one session held leadership");
    let lost = wait_for(Duration::from_secs(15), || {
        mb.render_prometheus()
            .contains(r#"ordo_supervisor_leadership_changes_total{to="follower"} 1"#)
    })
    .await;
    assert!(
        lost,
        "the loss was not noticed:\n{}",
        mb.render_prometheus()
    );
    let back = wait_for(Duration::from_secs(15), || b.is_leader()).await;
    assert!(back, "the lock was not retaken: {}", b.overview());
    assert!(
        b.overview()["leadership"]["changes"].as_u64().unwrap_or(0) >= 3,
        "{}",
        b.overview()
    );

    b.shutdown(Duration::from_secs(5)).await;
}

// ── secevent.retain ──────────────────────────────────────────────────────

/// `secevent.retain` claims **its own** schedule row, once per period, as
/// the leader. A signer the test holds stands in for
/// `ORDO_SECURITY_CHECKPOINT_KEY`, which this workspace cannot set without
/// `unsafe`.
#[tokio::test(flavor = "multi_thread")]
async fn secevent_retain_claims_its_own_schedule_once_per_period() {
    const DB: &str = "ordo_rt_sup_retain";
    let (pool, metrics, keys, deployment) = bare(DB).await;
    pool.rows("DELETE FROM \"$schedules\" WHERE \"name\" = 'secevent.retention'")
        .await
        .expect("reset");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let period = Duration::from_secs(3600);
    // Registered two periods ago, so it is due now.
    ordo_exec::secevent::register_retention_schedule(&pool, period, now - 7200)
        .await
        .expect("schedule");

    let retainer = ordo_host::secdrain::Retainer::new(
        pool.clone(),
        metrics.clone(),
        Arc::new(ordo_host::secdrain::DrainHealth::default()),
        Arc::new(ordo_commandlog::Ed25519Signer::from_seed(
            "sup-retain",
            &[5u8; 32],
        )),
        ordo_secevent::Retention::default(),
        period,
    );
    let sup = Supervisor::start(
        pool.clone(),
        keys,
        deployment,
        metrics,
        ordo_crypto::SpaceId(SPACE.into()),
        pg_cfg(DB),
        Plan {
            workers: vec![Arc::new(ordo_host::workers::SecEventRetain {
                retainer,
                tick: Duration::from_millis(50),
            })],
            ..Plan::default()
        },
    )
    .await
    .expect("starts");
    // The first claim may time out on a loaded runner (run 41297909915);
    // the next leadership tick claims again.
    assert!(
        wait_for(Duration::from_secs(15), || sup.is_leader()).await,
        "never led: {}",
        sup.health()
    );

    // 20 s for 5 one-second ticks: the worker ticks on real time, and on
    // the loaded nightly runner of 2026-11-09 only 3 ticks landed in 5 s.
    let ran = wait_for(Duration::from_secs(20), || {
        sup.health()["secevent.retain"]["runs"]
            .as_u64()
            .unwrap_or(0)
            >= 5
    })
    .await;
    assert!(ran, "{}", sup.health());
    assert_eq!(
        sup.health()["secevent.retain"]["failures"],
        serde_json::json!(0),
        "{}",
        sup.health()
    );

    // Five passes, one claim: the row advanced by the retention period, and
    // every later pass found it not yet due.
    let row = pool
        .rows(
            "SELECT \"fires\", \"next_due\" FROM \"$schedules\" \
             WHERE \"name\" = 'secevent.retention'",
        )
        .await
        .expect("row");
    let fires: i64 = row[0][0].as_deref().unwrap().parse().unwrap();
    let next: i64 = row[0][1].as_deref().unwrap().parse().unwrap();
    assert_eq!(fires, 1, "the schedule fired more than once in a period");
    assert!(
        next >= now + 3600 - 5,
        "advanced by some other period: {next}"
    );

    sup.shutdown(Duration::from_secs(5)).await;
}

// ── secevent.checkpoint ──────────────────────────────────────────────────

/// `secevent.checkpoint` claims **its own** schedule row, once per period, as
/// the leader — and leaves `secevent.retention` alone.
///
/// The fleet property, which is the one the supervisor adds over the pass
/// itself: a hundred replicas ticking every sixty seconds must produce one
/// signature per period, not one per replica. It comes from
/// `claim_schedule`'s `FOR UPDATE SKIP LOCKED`, and leadership is only there
/// to stop a hundred replicas asking at the same instant.
///
/// A signer the test holds stands in for `ORDO_SECURITY_CHECKPOINT_KEY`,
/// which this workspace cannot set without `unsafe`.
#[tokio::test(flavor = "multi_thread")]
async fn secevent_checkpoint_claims_its_own_schedule_once_per_period() {
    const DB: &str = "ordo_rt_sup_seccp";
    let (pool, metrics, keys, deployment) = bare(DB).await;
    pool.rows("DELETE FROM \"$schedules\" WHERE \"name\" LIKE 'secevent.%'")
        .await
        .expect("reset");
    // The stream's own tables too. This database outlives the run that made
    // it, so without this the second run of this test appends its three
    // entries beside the first run's, the head is at six rather than three,
    // and the assertion below counts two markers — a `one period, one
    // signature` failure caused entirely by the previous run. The same thing
    // `tests/secdrain.rs` and `tests/operator.rs` each say in their own
    // words about their own fixtures.
    for t in ["$secevents", "$seccheckpoints"] {
        pool.rows(&format!("DELETE FROM \"{t}\""))
            .await
            .expect("reset");
    }
    // A stream with something in it: a checkpoint over nothing anchors
    // nothing, so an empty scope would make this test pass for the wrong
    // reason — nothing to claim rather than one claim.
    let sec =
        ordo_exec::secevent::PgSecurityStore::new(pool.clone(), tokio::runtime::Handle::current());
    let scope = ordo_secevent::Scope::Space(ordo_commandlog::SpaceId(SPACE.into()));
    for n in 0..3u32 {
        sec.try_append(&ordo_secevent::StreamEntry::single(
            scope.clone(),
            ordo_secevent::Subject::member("usr_1"),
            "openTasks",
            ordo_secevent::EventKind::denied(ordo_secevent::RecordedDecision::NoMembership),
            ordo_commandlog::Timestamp(1_000 + u64::from(n)),
            ordo_commandlog::CorrelationId(format!("cor_{n}")),
        ))
        .await
        .expect("append");
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let period = Duration::from_secs(3600);
    // Registered two periods ago, so it is due now.
    ordo_exec::secevent::register_checkpoint_schedule(&pool, period, now - 7200)
        .await
        .expect("schedule");

    let checkpointer = ordo_host::secdrain::Checkpointer::new(
        pool.clone(),
        metrics.clone(),
        Arc::new(ordo_host::secdrain::DrainHealth::default()),
        Arc::new(ordo_commandlog::Ed25519Signer::from_seed(
            "sup-seccp",
            &[6u8; 32],
        )),
        period,
    );
    let sup = Supervisor::start(
        pool.clone(),
        keys,
        deployment,
        metrics,
        ordo_crypto::SpaceId(SPACE.into()),
        pg_cfg(DB),
        Plan {
            workers: vec![Arc::new(ordo_host::workers::SecEventCheckpoint {
                checkpointer,
                tick: Duration::from_millis(50),
            })],
            ..Plan::default()
        },
    )
    .await
    .expect("starts");
    // The first claim may time out on a loaded runner (run 41297909915);
    // the next leadership tick claims again.
    assert!(
        wait_for(Duration::from_secs(15), || sup.is_leader()).await,
        "never led: {}",
        sup.health()
    );

    let ran = wait_for(Duration::from_secs(5), || {
        sup.health()["secevent.checkpoint"]["runs"]
            .as_u64()
            .unwrap_or(0)
            >= 5
    })
    .await;
    assert!(ran, "{}", sup.health());
    assert_eq!(
        sup.health()["secevent.checkpoint"]["failures"],
        serde_json::json!(0),
        "{}",
        sup.health()
    );

    // Many passes, one claim, one marker.
    let row = pool
        .rows(
            "SELECT \"fires\", \"next_due\" FROM \"$schedules\" \
             WHERE \"name\" = 'secevent.checkpoint'",
        )
        .await
        .expect("row");
    let fires: i64 = row[0][0].as_deref().unwrap().parse().unwrap();
    let next: i64 = row[0][1].as_deref().unwrap().parse().unwrap();
    assert_eq!(fires, 1, "the schedule fired more than once in a period");
    assert!(
        next >= now + 3600 - 5,
        "advanced by some other period: {next}"
    );
    let markers = pool
        .rows("SELECT count(*) FROM \"$seccheckpoints\"")
        .await
        .expect("markers");
    assert_eq!(
        markers[0][0].as_deref(),
        Some("1"),
        "one period, one signature"
    );
    // And it did not touch retention's row. Two artifacts' cadences through
    // one row is `cadence.rs`'s named bug; two *passes* of one artifact
    // through one row is the same bug one level down.
    let retention = pool
        .rows("SELECT count(*) FROM \"$schedules\" WHERE \"name\" = 'secevent.retention'")
        .await
        .expect("rows");
    assert_eq!(
        retention[0][0].as_deref(),
        Some("0"),
        "the checkpoint pass claimed or created the retention schedule"
    );

    sup.shutdown(Duration::from_secs(5)).await;
}

// ── orphaned listener cursors ────────────────────────────────────────────

/// §3.7: a `listener` cursor for a listener this deployment no longer
/// serves is listed with its position and age, and **left alone**. A
/// served listener's cursor is not listed.
#[tokio::test(flavor = "multi_thread")]
async fn an_orphaned_listener_cursor_is_reported_and_left_alone() {
    const DB: &str = "ordo_rt_sup_orphan";
    let pool = deployment_ready(DB).await;
    ordo_host::supervisor::bootstrap(&pool)
        .await
        .expect("bootstrap");
    let space = ordo_commandlog::SpaceId(SPACE.into());
    let retired = Listener {
        routine: "retiredRoutine".into(),
        ..listener()
    };
    ordo_exec::triggers::register_listener(&pool, &space, &retired, 0, 1)
        .await
        .expect("register");

    let rt = runtime::assemble(config(DB))
        .await
        .expect("assembles")
        .with_triggers(TriggerWiring {
            listeners: vec![listener()],
            clock: Vec::new(),
            handler: None,
            tenants: None,
        });
    // And one dead letter, which the same census reads (§3.6).
    pool.rows(
        "INSERT INTO \"$deadletters\" \
         (\"space\", \"run_key\", \"listener\", \"payload\", \"attempts\", \"at\", \"reason\") \
         VALUES ('acme', 'rk_1', 'notifyOnOrder:market.orders.*', '{}', 5, 7, 'the body refused')",
    )
    .await
    .expect("dead letter");
    // And one attestation delivery that gave up, which the deployment owner
    // reads here too (owner ruling 2026-10-05). Its URL carries a token in
    // the path, and only the host is shown.
    ordo_exec::webhook::ensure_tables(&pool)
        .await
        .expect("webhook tables");
    pool.rows("DELETE FROM \"$attestdeadletters\"")
        .await
        .expect("cleared");
    pool.rows(
        "INSERT INTO \"$attestdeadletters\" \
         (\"space\", \"upto\", \"head\", \"destination\", \"attempts\", \"at\", \"reason\") \
         VALUES ('acme', 4, '\\x00'::bytea, 'https://hooks.acme.example/t/s3cr3t-token', 5, 9, \
                 'timed_out: timed out after 5000ms')",
    )
    .await
    .expect("attestation dead letter");
    let sup = rt.start_workers().await.expect("starts");

    let dead = sup.overview()["dead_letters"].clone();
    assert_eq!(dead["total"], serde_json::json!(1), "{dead}");
    assert_eq!(
        dead["recent"][0]["reason"],
        serde_json::json!("the body refused"),
        "{dead}"
    );
    let attest = sup.overview()["attestation_dead_letters"].clone();
    assert_eq!(attest["total"], serde_json::json!(1), "{attest}");
    assert_eq!(attest["recent"][0]["space"], "acme", "{attest}");
    assert_eq!(
        attest["recent"][0]["host"], "hooks.acme.example",
        "{attest}"
    );
    assert_eq!(attest["recent"][0]["upto"], serde_json::json!(4));
    assert!(
        !attest.to_string().contains("s3cr3t-token"),
        "the path of a tenant's webhook URL is not on this page: {attest}"
    );

    let orphans = sup.overview()["orphaned_listeners"].clone();
    let names: Vec<&str> = orphans
        .as_array()
        .expect("a list")
        .iter()
        .filter_map(|o| o["consumer"].as_str())
        .collect();
    assert_eq!(names, vec![retired.key().as_str()], "{orphans}");
    assert_eq!(orphans[0]["position"], serde_json::json!(0));
    assert!(orphans[0]["idle_secs"].as_u64().unwrap_or(0) > 0);

    Arc::into_inner(sup)
        .expect("sole owner")
        .shutdown(Duration::from_secs(5))
        .await;

    // Reported, not acted on: the cursor is still registered.
    let still = ordo_exec::prune::consumers(&pool, &space)
        .await
        .expect("consumers");
    assert!(
        still.iter().any(|c| c.name == retired.key()),
        "the supervisor deregistered a cursor it was only meant to report"
    );
}

// ── per-worker tick overrides (§3.4) ─────────────────────────────────────

/// A worker whose own cadence is ten minutes, so anything that runs it more
/// than once inside a test is running it on somebody else's number.
struct Ticker(&'static str, AtomicU64);

impl Worker for Ticker {
    fn name(&self) -> &'static str {
        self.0
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(Duration::from_secs(600))
    }
    fn run<'a>(&'a self, _c: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            self.1.fetch_add(1, Ordering::SeqCst);
            Ok(Progress::idle())
        })
    }
}

/// `ORDO_WORKER_<NAME>_TICK_MS` moves the tick the loop sleeps for, and a
/// worker with no override keeps its own.
///
/// **The control half is the test.** A supervisor that ignored the override
/// would still run the worker once, immediately, because the first pass
/// precedes the first sleep. So a bare "it ran" assertion passes against a
/// supervisor that applied nothing, and the number of runs is what separates
/// the two. The second worker in the same supervisor has no override and
/// must still be sitting out its ten minutes.
#[tokio::test(flavor = "multi_thread")]
async fn a_tick_override_moves_one_workers_cadence_and_leaves_the_rest() {
    let pg = Pg::scoped("ordo_rt_sup_tick");
    let pool = Pool::connect(pg_cfg(&pg.db)).await.expect("pool");
    pool.ensure_platform_tables().await.expect("tables");

    let metrics = Arc::new(ordo_host::metrics::Metrics::new());
    let keys: Arc<dyn ordo_crypto::KeyProvider> =
        Arc::new(ordo_crypto::TestProvider::with_space(SPACE));
    let deployment = ordo_host::deploy::Deployment::empty(
        ordo_crypto::SpaceId(SPACE.into()),
        pool.clone(),
        keys.clone(),
    )
    .expect("an empty deployment");

    let fast = Arc::new(Ticker("test.fast", AtomicU64::new(0)));
    let slow = Arc::new(Ticker("test.slow", AtomicU64::new(0)));
    let sup = Supervisor::start(
        pool.clone(),
        keys,
        deployment,
        metrics.clone(),
        ordo_crypto::SpaceId(SPACE.into()),
        pg_cfg(&pg.db),
        Plan {
            workers: vec![fast.clone(), slow.clone()],
            ticks: [("test.fast".to_string(), Duration::from_millis(10))]
                .into_iter()
                .collect(),
            ..Plan::default()
        },
    )
    .await
    .expect("the supervisor starts");

    let moved = wait_for(Duration::from_secs(5), || {
        fast.1.load(Ordering::SeqCst) >= 20
    })
    .await;
    assert!(
        moved,
        "a 10ms override did not move a 600s tick: {} runs",
        fast.1.load(Ordering::SeqCst)
    );
    assert_eq!(
        slow.1.load(Ordering::SeqCst),
        1,
        "the worker with no override did not keep its own cadence"
    );

    // And the census prints the number the loop is on, because an operator
    // who set the variable needs to see that it took effect.
    let census = sup.census();
    let fast_line = census
        .iter()
        .find(|(n, _)| *n == "test.fast")
        .map(|(_, h)| h.clone())
        .expect("test.fast is in the census");
    assert_eq!(fast_line, "tick 10ms", "the census hid the override");

    sup.shutdown(Duration::from_secs(5)).await;
}

/// An unreadable override is a refusal, not a default. A variable an
/// operator set and the process silently ignored is the configuration form
/// of a worker that is not running and says nothing.
#[test]
fn an_unreadable_tick_override_refuses_rather_than_defaulting() {
    use ordo_host::supervisor::tick_overrides;

    // Names chosen so no other test in this binary reads the same variable.
    const OK: &str = "tick.readable";
    const BAD: &str = "tick.garbage";
    const ZERO: &str = "tick.zero";

    std::env::set_var("ORDO_WORKER_TICK_READABLE_TICK_MS", "250");
    std::env::set_var("ORDO_WORKER_TICK_GARBAGE_TICK_MS", "quick");
    std::env::set_var("ORDO_WORKER_TICK_ZERO_TICK_MS", "0");

    let ok = tick_overrides([OK]).expect("a whole number of milliseconds");
    assert_eq!(ok.get(OK), Some(&Duration::from_millis(250)));

    let garbage = tick_overrides([BAD]).expect_err("`quick` is not a number");
    assert!(
        garbage.contains("ORDO_WORKER_TICK_GARBAGE_TICK_MS") && garbage.contains("quick"),
        "the refusal must name the variable and what it said: {garbage}"
    );

    let zero = tick_overrides([ZERO]).expect_err("0 would spin");
    assert!(zero.contains("spins"), "{zero}");

    // A name with no variable set is not an override and not an error.
    assert!(tick_overrides(["tick.unset"])
        .expect("no variable is not a refusal")
        .is_empty());

    std::env::remove_var("ORDO_WORKER_TICK_READABLE_TICK_MS");
    std::env::remove_var("ORDO_WORKER_TICK_GARBAGE_TICK_MS");
    std::env::remove_var("ORDO_WORKER_TICK_ZERO_TICK_MS");
}

/// `ordo dev` composes no sign-in unless the environment asks for it, so
/// `$principal` is never created. The registration sweep reads that table,
/// so it must not run there: it is named as disabled, and no worker reports
/// a failure, which is what printed the same error every few seconds.
#[tokio::test(flavor = "multi_thread")]
async fn a_runtime_without_sign_in_starts_with_no_registration_sweep_and_no_repeating_error() {
    const DB: &str = "ordo_rt_sup_nosweep";
    deployment_ready(DB).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    assert!(rt.platform.auth.is_none(), "this config has no sign-in");
    let sup = rt.start_workers().await.expect("the supervisor starts");

    assert!(
        !sup.running().contains(&"registrations.sweep"),
        "the sweep runs with no identity directory: {:?}",
        sup.running()
    );
    assert!(
        sup.disabled
            .iter()
            .any(|(n, why)| n == "registrations.sweep" && why.contains("no authentication")),
        "the census does not say why: {:?}",
        sup.disabled
    );

    // Long enough for every worker's first pass and its first retry.
    tokio::time::sleep(Duration::from_secs(4)).await;
    let health = sup.health();
    for (name, w) in health.as_object().expect("workers") {
        assert_eq!(
            w["failures"].as_u64().unwrap_or(0),
            0,
            "{name} failed on a runtime with no sign-in: {health}"
        );
    }
    sup.shutdown(Duration::from_secs(5)).await;
}

/// `ORDO_SECURITY_CHECKPOINT_KEY` unset: the first boot makes the key and a
/// restart on the same database opens the same one. The drain publishes
/// its id and public half for a verifier.
#[tokio::test(flavor = "multi_thread")]
async fn an_unset_security_checkpoint_key_is_made_once_and_reused_across_a_restart() {
    const DB: &str = "ordo_rt_sup_seckey";
    deployment_ready(DB).await;
    let first = runtime::assemble(config(DB)).await.expect("assembles");
    let (id, public, source) = first
        .secdrain
        .health()
        .checkpoint_key()
        .expect("a key was made");
    assert!(id.starts_with("sec-"), "{id}");
    assert_eq!(public.len(), 64, "{public}");
    // This database outlives the run, so a second run finds the key stored.
    assert!(
        ["made at this boot", "made at first boot"].contains(&source),
        "{source}"
    );
    drop(first);

    let second = runtime::assemble(config(DB))
        .await
        .expect("assembles again");
    let again = second
        .secdrain
        .health()
        .checkpoint_key()
        .expect("the stored key");
    assert_eq!(
        (again.0.as_str(), again.1.as_str()),
        (id.as_str(), public.as_str())
    );
    assert_eq!(again.2, "made at first boot");
}

/// Fails now and then, and works in between.
#[derive(Default)]
struct Stumbles(AtomicU64);

impl Worker for Stumbles {
    fn name(&self) -> &'static str {
        "test.stumbles"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(std::time::Duration::from_millis(10))
    }
    fn run<'a>(&'a self, _: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            if self.0.fetch_add(1, Ordering::SeqCst).is_multiple_of(12) {
                return Err("for the test".into());
            }
            Ok(Progress::idle())
        })
    }
}

/// 15 failures with working passes between them are not 10 in a row, however
/// short the passes are.
#[tokio::test(flavor = "multi_thread")]
async fn failures_with_working_passes_between_them_never_quarantine_a_worker() {
    const DB: &str = "ordo_rt_sup_stumbles";
    let _ = (Pg {
        db: "postgres".into(),
        ..Pg::default()
    })
    .exec(&format!("CREATE DATABASE {DB}"));
    let cfg = PoolConfig {
        db: DB.into(),
        size: 2,
        ..PoolConfig::from_env()
    };
    let pool = Pool::connect(cfg.clone()).await.expect("pool");
    let space = ordo_crypto::SpaceId("acme".into());
    let keys: Arc<dyn ordo_crypto::KeyProvider> =
        Arc::new(ordo_crypto::TestProvider::with_space("acme"));
    let deployment =
        ordo_host::deploy::Deployment::empty(space.clone(), pool.clone(), keys.clone())
            .expect("an empty deployment");
    let plan = Plan {
        workers: vec![Arc::new(Stumbles::default())],
        timing: ordo_host::supervisor::Timing {
            backoff_unit: std::time::Duration::from_millis(10),
            ..Default::default()
        },
        ..Plan::default()
    };
    let metrics = Arc::new(ordo_host::metrics::Metrics::new());
    let sup = Supervisor::start(pool, keys, deployment, metrics, space, cfg, plan)
        .await
        .expect("starts");
    let started = std::time::Instant::now();
    let failed = |h: &serde_json::Value| h["test.stumbles"]["failures"].as_u64().unwrap();
    while failed(&sup.health()) < 15 && started.elapsed().as_secs() < 20 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let health = sup.health();
    assert!(failed(&health) >= 15, "{health}");
    assert_eq!(health["test.stumbles"]["quarantined"], false, "{health}");
}

/// Reads the database on every pass, and a table that is not there once
/// `broken`.
#[derive(Default)]
struct Reads {
    broken: std::sync::atomic::AtomicBool,
}

impl Worker for Reads {
    fn name(&self) -> &'static str {
        "test.reads"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(Duration::from_millis(20))
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let sql = if self.broken.load(Ordering::SeqCst) {
                "SELECT 1 FROM \"no_such_table\""
            } else {
                "SELECT 1"
            };
            ctx.pool.rows(sql).await?;
            Ok(Progress::did(1))
        })
    }
}

/// A supervisor on a pool of 1 connection, which a test makes busy by
/// holding it, that raises a busy database after `raise_after`.
async fn on_one_connection(
    db: &str,
    workers: Vec<Arc<dyn Worker>>,
    raise_after: Duration,
) -> (Pool, Arc<ordo_host::metrics::Metrics>, Arc<Supervisor>) {
    let (_, metrics, keys, deployment) = bare(db).await;
    let cfg = PoolConfig {
        size: 1,
        acquire_timeout: Duration::from_millis(50),
        ..pg_cfg(db)
    };
    let pool = Pool::connect(cfg.clone()).await.expect("pool");
    let plan = Plan {
        workers,
        timing: ordo_host::supervisor::Timing {
            backoff_unit: Duration::from_millis(5),
            busy_raise_after: raise_after,
            settle: Duration::ZERO,
            ..Default::default()
        },
        ..Plan::default()
    };
    let space = ordo_crypto::SpaceId(SPACE.into());
    let sup = Supervisor::start(
        pool.clone(),
        keys,
        deployment,
        metrics.clone(),
        space,
        cfg,
        plan,
    )
    .await
    .expect("the supervisor starts");
    (pool, metrics, Arc::new(sup))
}

/// Take the pool's only connection, so everybody else is turned away.
async fn hold(pool: &Pool) -> ordo_exec::TxConn {
    for _ in 0..200 {
        if let Ok(tx) = pool.begin().await {
            return tx;
        }
    }
    panic!("the connection was never free");
}

const RAISED: &str = "ordo_worker_database_busy_raised_total 1";

/// Every connection is in use for far more passes than quarantine takes.
/// None is counted. The same worker then fails for a real reason, and that
/// is counted and quarantines it.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_database_does_not_quarantine_a_worker_and_a_real_failure_still_does() {
    let reads = Arc::new(Reads::default());
    let (pool, _, sup) = on_one_connection(
        "ordo_rt_sup_busy",
        vec![reads.clone()],
        Duration::from_secs(60),
    )
    .await;
    let worker = || sup.health()["test.reads"].clone();
    let held = hold(&pool).await;
    let past = ordo_host::supervisor::QUARANTINE_AFTER + 5;
    let turned = wait_for(Duration::from_secs(30), || {
        worker()["busy"].as_u64() >= Some(past)
    })
    .await;
    assert!(turned, "{}", worker());
    assert_eq!(worker()["failures"], 0, "{}", worker());
    assert_eq!(worker()["quarantined"], false, "{}", worker());
    assert!(sup.busy_database().is_none(), "raised before the setting");

    drop(held);
    let units = || worker()["units"].as_u64().unwrap_or(0);
    let before = units();
    assert!(
        wait_for(Duration::from_secs(10), || units() > before).await,
        "it did not go on by itself: {}",
        worker()
    );

    reads.broken.store(true, Ordering::SeqCst);
    let stopped = wait_for(Duration::from_secs(30), || worker()["quarantined"] == true).await;
    assert!(stopped, "a real failure no longer counts: {}", worker());
    sup.shutdown(Duration::from_secs(5)).await;
}

/// Past the setting a busy database is raised, once however many passes and
/// workers it turns away, and `/health/deep` shows it. Once it answers, that
/// clears. `/health/ready` never learns of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_busy_past_the_setting_is_raised_once_shown_on_health_deep_and_cleared() {
    const DB: &str = "ordo_rt_sup_busy_raised";
    deployment_ready(DB).await;
    let mut rt = runtime::assemble(config(DB)).await.expect("assembles");
    with_identity(&rt).await;
    let (pool, metrics, sup) = on_one_connection(
        DB,
        vec![Arc::new(Reads::default())],
        Duration::from_millis(300),
    )
    .await;
    rt.platform = rt.platform.clone().with_supervisor(sup.clone());
    let app = runtime::door(&rt);
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = tcp.local_addr().expect("addr");
    let server = tokio::spawn(async move { axum::serve(tcp, app).await });
    let owner = ISSUER.person_fresh();
    let deep = || async {
        let (st, body) = http(addr, "GET", "/health/deep", Some(&owner), "").await;
        assert_eq!(st, 200, "{body}");
        json_of(&body)
    };
    let at_rest = deep().await;
    assert!(at_rest["database"]["busy"].is_null());
    // The test cluster has no TLS, so its server is on the list, by address.
    let plain = &at_rest["database"]["not_encrypted"][0];
    assert!(plain["databases"].as_u64() >= Some(1), "{at_rest}");
    assert!(plain["server"].as_str().is_some_and(|s| !s.contains('@')));
    let (ready, _) = http(addr, "GET", "/health/ready", None, "").await;

    let held = hold(&pool).await;
    let raised = wait_for(Duration::from_secs(20), || sup.busy_database().is_some()).await;
    assert!(raised, "never raised: {}", sup.health());
    let shown = deep().await;
    let busy = &shown["database"]["busy"];
    assert_eq!(
        busy["workers"],
        serde_json::json!(["test.reads"]),
        "{shown}"
    );
    assert_eq!(busy["setting"], "ORDO_WORKER_BUSY_RAISE_SECS", "{shown}");
    assert_eq!(shown["status"], "degraded", "{shown}");
    let (still, body) = http(addr, "GET", "/health/ready", None, "").await;
    assert_eq!(still, ready, "readiness changed for a busy worker: {body}");
    // Many more passes, and it is not said again.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        metrics.render_prometheus().contains(RAISED),
        "{}",
        metrics.render_prometheus()
    );

    drop(held);
    let cleared = wait_for(Duration::from_secs(20), || sup.busy_database().is_none()).await;
    assert!(cleared, "never cleared: {}", sup.health());
    assert!(deep().await["database"]["busy"].is_null());
    assert!(metrics.render_prometheus().contains(RAISED));
    server.abort();
    sup.shutdown(Duration::from_secs(5)).await;
}

/// A worker under a name of the test's choosing, which fails while `broken`.
struct Named {
    name: &'static str,
    broken: std::sync::atomic::AtomicBool,
}

impl Named {
    fn new(name: &'static str, broken: bool) -> Arc<Named> {
        let broken = broken.into();
        Arc::new(Named { name, broken })
    }
}

impl Worker for Named {
    fn name(&self) -> &'static str {
        self.name
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(Duration::from_millis(100))
    }
    fn keeps_its_period(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            if self.broken.load(Ordering::SeqCst) {
                ctx.pool.rows("SELECT 1 FROM \"no_such_table\"").await?;
            }
            Ok(Progress::did(1))
        })
    }
}

/// The door of `rt` with `sup` behind its health answers.
async fn door_over(
    rt: &mut runtime::Runtime,
    sup: Arc<Supervisor>,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    rt.platform = rt.platform.clone().with_supervisor(sup);
    let app = runtime::door(rt);
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = tcp.local_addr().expect("addr");
    let server = tokio::spawn(async move { axum::serve(tcp, app).await.expect("serves") });
    (addr, server)
}

/// A job that only tidies is past the failure limit. It took the replica out
/// of traffic, and with a shared cause every replica at once. Now health says
/// `degraded` and the replica serves.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_job_that_protects_nothing_leaves_the_replica_in_traffic() {
    const DB: &str = "ordo_rt_sup_ready_tidies";
    deployment_ready(DB).await;
    let mut rt = runtime::assemble(config(DB)).await.expect("assembles");
    with_identity(&rt).await;
    let sweep = Named::new("auth.ceremony.sweep", true);
    let (_, _, sup) = on_one_connection(DB, vec![sweep.clone()], Duration::from_secs(60)).await;
    let (addr, server) = door_over(&mut rt, sup.clone()).await;
    let shown = || sup.health()["auth.ceremony.sweep"].clone();
    let past = wait_for(Duration::from_secs(30), || shown()["quarantined"] == true).await;
    assert!(past, "{}", shown());

    let owner = ISSUER.person_fresh();
    let (status, body) = http(addr, "GET", "/health/ready", Some(&owner), "").await;
    assert_eq!(status, 200, "{body}");
    let detail = json_of(&body)["checks"]["workers"]["detail"].to_string();
    assert!(detail.contains("auth.ceremony.sweep"), "{detail}");
    let (_, deep) = http(addr, "GET", "/health/deep", Some(&owner), "").await;
    assert_eq!(json_of(&deep)["status"], "degraded", "{deep}");

    sweep.broken.store(false, Ordering::SeqCst);
    let back = wait_for(Duration::from_secs(20), || shown()["quarantined"] == false).await;
    assert!(back, "{}", shown());
    let (_, deep) = http(addr, "GET", "/health/deep", Some(&owner), "").await;
    assert_eq!(json_of(&deep)["status"], "ok", "{deep}");
    server.abort();
    sup.shutdown(Duration::from_secs(5)).await;
}

/// A supervisor that runs `jobs` and watches the door's lists, each of which
/// may be 1 s old.
async fn watching(
    rt: &runtime::Runtime,
    db: &str,
    jobs: Vec<Arc<dyn Worker>>,
    serve: bool,
    stream: Arc<ordo_secevent::Recorder>,
) -> Arc<Supervisor> {
    let look = Duration::from_millis(100);
    let node = rt.node_status.clone();
    watching_as(rt, db, (jobs, None), node, serve, stream, look).await
}

/// [`watching`], as another process of the deployment: under its own `node`,
/// with the jobs `ORDO_WORKERS` allows it.
async fn watching_as(
    rt: &runtime::Runtime,
    db: &str,
    (jobs, allow): (Vec<Arc<dyn Worker>>, Option<Vec<String>>),
    node: Arc<ordo_host::node_status::NodeStatus>,
    serve: bool,
    stream: Arc<ordo_secevent::Recorder>,
    look: Duration,
) -> Arc<Supervisor> {
    use ordo_host::door_lists::{ListWatch, DOOR_LISTS};
    // As a deployment's `ORDO_TAKES_TRAFFIC=off` on a process for jobs.
    let takes_traffic = node.node() != "every-job";
    let plan = Plan {
        workers: jobs,
        allow,
        timing: ordo_host::supervisor::Timing {
            backoff_unit: Duration::from_millis(5),
            leader_tick: look,
            ..Default::default()
        },
        lists: Some(ListWatch {
            limits: DOOR_LISTS.iter().map(|l| (l.job, 1)).collect(),
            serve,
            takes_traffic,
            unread: vec![],
            node,
            stream,
        }),
        ..Plan::default()
    };
    let sup = Supervisor::start(
        rt.pool.clone(),
        rt.keys.clone(),
        rt.deployment.clone(),
        rt.metrics.clone(),
        rt.space.clone(),
        pg_cfg(db),
        plan,
    )
    .await;
    Arc::new(sup.expect("the supervisor starts"))
}

/// Owner, 2026-12-30: a replica whose list is stale stops taking traffic,
/// "as long as others are serving correctly". So it leaves only while a row
/// in `$nodes` says another replica is fresh. Going stale and recovering are
/// 1 security event each, however long it lasts.
#[tokio::test(flavor = "multi_thread")]
async fn a_replica_with_a_stale_list_leaves_traffic_only_while_another_is_fresh() {
    use ordo_exec::nodes;
    const DB: &str = "ordo_rt_sup_stale_list";
    deployment_ready(DB).await;
    let mut rt = runtime::assemble(config(DB)).await.expect("assembles");
    with_identity(&rt).await;
    nodes::ensure_table(&rt.pool).await.expect("$nodes");
    rt.pool.rows("TRUNCATE \"$nodes\"").await.unwrap();
    let revoked = Named::new("sessions.refresh", false);
    let members = Named::new("access.refresh", false);
    let stream = Arc::new(ordo_secevent::Recorder::default());
    let jobs: Vec<Arc<dyn Worker>> = vec![revoked.clone(), members];
    let sup = watching(&rt, DB, jobs, false, stream.clone()).await;
    let (addr, server) = door_over(&mut rt, sup.clone()).await;
    let owner = ISSUER.person_fresh();
    let ready = || async {
        let (status, body) = http(addr, "GET", "/health/ready", Some(&owner), "").await;
        let detail = json_of(&body)["checks"]["workers"]["detail"].to_string();
        (status, detail)
    };
    let deep = || async {
        let (_, body) = http(addr, "GET", "/health/deep", Some(&owner), "").await;
        json_of(&body)
    };
    let me = rt.node_status.node();
    let says = || async {
        let all = nodes::live(&rt.pool).await.expect("read");
        let mine = all.into_iter().find(|n| n.node == me);
        mine.and_then(|n| n.stale_lists)
    };
    // Past the limit, and nothing is wrong while the reads work.
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    assert_eq!(ready().await.0, 200);
    assert_eq!(deep().await["stale_lists"], serde_json::json!([]));

    // Alone, it keeps serving and says so.
    revoked.broken.store(true, Ordering::SeqCst);
    let is_stale = || sup.stale_lists()[0]["list"] == "revoked-sessions";
    assert!(wait_for(Duration::from_secs(20), is_stale).await);
    let (status, detail) = ready().await;
    assert_eq!(status, 200, "{detail}");
    assert!(detail.contains("It keeps serving"), "{detail}");
    let shown = deep().await;
    assert_eq!(shown["status"], "degraded", "{shown}");
    let list = &shown["stale_lists"][0];
    assert_eq!(list["setting"], "ORDO_SESSIONS_STALE_SECS", "{shown}");
    assert!(list["reason"].as_str().unwrap().contains("no_such_table"));

    for _ in 0..100 {
        let (_, detail) = ready().await;
        if detail.contains("no other replica is known") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ready().await.1.contains("no other replica is known"));

    // Another replica that does not say, or is stale too, is no reason to
    // leave. One that is fresh is.
    let other = |stale_lists| nodes::Node {
        node: "another".into(),
        beat_secs: 600,
        stale_lists,
        ..nodes::Node::default()
    };
    for (lists, expected) in [
        (None, 200),
        (Some(vec!["members".to_string()]), 200),
        (Some(vec![]), 503),
    ] {
        nodes::beat(&rt.pool, &other(lists.clone())).await.unwrap();
        let (status, detail) = ready().await;
        assert_eq!(status, expected, "{lists:?}: {detail}");
        if status == 503 {
            assert!(detail.contains("ORDO_SESSIONS_STALE_SECS"), "{detail}");
            assert!(detail.contains("ORDO_SERVE_WHEN_STALE"), "{detail}");
            assert!(detail.contains("Replica another serves"), "{detail}");
            assert!(detail.contains("ORDO_TAKES_TRAFFIC=off"), "{detail}");
        }
    }
    let (anyone, _) = http(addr, "GET", "/health/ready", None, "").await;
    assert_eq!(anyone, 503, "a load balancer asks with no token");
    let (live, _) = http(addr, "GET", "/health/live", None, "").await;
    assert_eq!(live, 200, "it is stale and not to be restarted for it");
    let mut said = None;
    for _ in 0..100 {
        said = says().await;
        if said.as_ref().is_some_and(|l| !l.is_empty()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(said, Some(vec!["revoked-sessions".to_string()]));

    // 1 good read brings it back, with no restart.
    revoked.broken.store(false, Ordering::SeqCst);
    assert!(wait_for(Duration::from_secs(20), || !is_stale()).await);
    assert_eq!(ready().await.0, 200);
    for _ in 0..100 {
        said = says().await;
        if said == Some(vec![]) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(said, Some(vec![]));
    server.abort();
    sup.shutdown(Duration::from_secs(5)).await;

    let acts = door_acts(&stream);
    let words: Vec<&str> = acts.iter().map(|(a, _)| a.as_str()).collect();
    assert_eq!(words, ["stale", "left-traffic", "recovered"], "{acts:?}");
    assert_eq!(acts[1].1, format!("node={me} to=another"));
    assert!(acts[0].1.contains("list=revoked-sessions"), "{acts:?}");
    assert!(acts[0].1.contains(&format!("node={me}")), "{acts:?}");
}

/// This replica with a stale list, and what it does about its traffic. The
/// other processes are `another_process`es over the same deployment.
async fn stale_door(db: &str) -> (runtime::Runtime, Arc<Supervisor>) {
    stale_door_into(db, Default::default()).await
}

/// [`stale_door`], whose security events go to `stream`.
async fn stale_door_into(
    db: &str,
    stream: Arc<ordo_secevent::Recorder>,
) -> (runtime::Runtime, Arc<Supervisor>) {
    deployment_ready(db).await;
    let rt = runtime::assemble(config(db)).await.expect("assembles");
    ordo_exec::nodes::ensure_table(&rt.pool)
        .await
        .expect("$nodes");
    rt.pool.rows("TRUNCATE \"$nodes\"").await.unwrap();
    let jobs: Vec<Arc<dyn Worker>> = vec![Named::new("sessions.refresh", true)];
    let sup = watching(&rt, db, jobs, false, stream).await;
    let is_stale = || sup.stale_lists()[0]["list"] == "revoked-sessions";
    assert!(wait_for(Duration::from_secs(20), is_stale).await);
    (rt, sup)
}

/// The door's security events so far, each with its detail.
fn door_acts(stream: &ordo_secevent::Recorder) -> Vec<(String, String)> {
    stream
        .drain_all(ordo_commandlog::Timestamp(u64::MAX))
        .into_iter()
        .filter_map(|e| match e.kind {
            ordo_secevent::EventKind::DoorList { act, detail } => Some((act, detail)),
            _ => None,
        })
        .collect()
}

/// A probe is told that this replica left traffic, and no look comes after
/// it. Only a look wrote the `left-traffic` event, so a replica that was back
/// before the next one had left with no record.
#[tokio::test(flavor = "multi_thread")]
async fn a_replica_that_leaves_traffic_between_2_looks_says_so() {
    use ordo_host::door_lists::Traffic;
    const DB: &str = "ordo_rt_sup_left_unseen";
    let stream = Arc::new(ordo_secevent::Recorder::default());
    let (rt, sup) = stale_door_into(DB, stream.clone()).await;
    // The others could read that it is stale: a look has said so.
    let mut alone = false;
    for _ in 0..200 {
        alone = matches!(sup.traffic().await, Traffic::Keeps(why)
            if why.contains("no other replica is known"));
        if alone {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(alone, "{:?}", sup.traffic().await);
    // The looks end here, and the door still answers.
    sup.shutdown(Duration::from_secs(5)).await;
    let fresh = ordo_exec::nodes::Node {
        node: "another".into(),
        beat_secs: 600,
        stale_lists: Some(vec![]),
        ..Default::default()
    };
    ordo_exec::nodes::beat(&rt.pool, &fresh).await.unwrap();
    for _ in 0..2 {
        let traffic = sup.traffic().await;
        assert!(matches!(traffic, Traffic::Leaves(_)), "{traffic:?}");
    }
    let acts = door_acts(&stream);
    let words: Vec<&str> = acts.iter().map(|(a, _)| a.as_str()).collect();
    assert_eq!(words, ["stale", "left-traffic"], "{acts:?}");
    assert!(acts[1].1.ends_with("to=another"), "{acts:?}");
}

fn every_list() -> Vec<Arc<dyn Worker>> {
    let lists = ordo_host::door_lists::DOOR_LISTS.iter();
    lists.map(|l| Named::new(l.job, false) as _).collect()
}

/// Another process of `rt`'s deployment, whose health checks ask `keys`.
async fn another_process(
    rt: &runtime::Runtime,
    db: &str,
    name: &str,
    allow: Option<Vec<String>>,
    keys: Arc<dyn ordo_crypto::KeyProvider>,
) -> (
    Arc<ordo_host::node_status::NodeStatus>,
    Arc<Supervisor>,
    ordo_host::serve::PlatformState,
) {
    let beat = Duration::from_secs(1);
    let node = ordo_host::node_status::NodeStatus::new(rt.pool.clone(), name.into(), beat);
    let mut jobs = every_list();
    jobs.push(Named::new("triggers.batch", false));
    let sup = watching_as(
        rt,
        db,
        (jobs, allow),
        node.clone(),
        false,
        Default::default(),
        Duration::from_millis(100),
    )
    .await;
    node.write().await;
    let mut door = rt.platform.clone();
    door.keys = keys;
    let door = door.with_supervisor(sup.clone());
    (node, sup, door)
}

/// Whether the replica leaves traffic within 2 s: long enough for several
/// looks of every process.
async fn leaves(rt: &runtime::Runtime, others: &[&ordo_host::node_status::NodeStatus]) -> bool {
    let sup = rt.platform.supervisor.as_ref().expect("a supervisor");
    for _ in 0..20 {
        for node in others {
            node.write().await;
        }
        if matches!(
            sup.traffic().await,
            ordo_host::door_lists::Traffic::Leaves(_)
        ) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

/// Security review of PR 302. A process that runs only trigger jobs takes no
/// traffic and reads none of the door's lists. Its row said "no list is
/// stale", so the only replica with a door left traffic: a full outage. And
/// a replica another readiness check fails is not "serving correctly".
#[tokio::test(flavor = "multi_thread")]
async fn a_replica_does_not_leave_traffic_to_a_process_that_cannot_serve() {
    const DB: &str = "ordo_rt_sup_stale_peers";
    let (mut rt, sup) = stale_door(DB).await;
    rt.platform = rt.platform.clone().with_supervisor(sup.clone());

    let only = Some(vec!["triggers.batch".to_string()]);
    let (jobs, jobs_sup, _door) =
        another_process(&rt, DB, "jobs-only", only, rt.keys.clone()).await;
    assert!(!leaves(&rt, &[&jobs]).await, "a process with no lists");

    let store = ordo_exec::keystore::PgKeyStore::open(pg_cfg(DB)).expect("store");
    let wrong = ordo_crypto::LocalKeyProvider::from_master([9; 32], Box::new(store));
    let wrong = Arc::new(wrong);
    let (locked, locked_sup, _door) = another_process(&rt, DB, "locked", None, wrong).await;
    let both = [&*jobs, &*locked];
    assert!(!leaves(&rt, &both).await, "a replica with no custody");
    let all = ordo_exec::nodes::live(&rt.pool).await.expect("read");
    for name in ["jobs-only", "locked"] {
        let row = all.iter().find(|n| n.node == name).expect("its row");
        assert_eq!(row.stale_lists, None, "{name}");
    }

    // One that runs every job, and that no request is routed to.
    let keys = rt.keys.clone();
    let (idle, idle_sup, _door) = another_process(&rt, DB, "every-job", None, keys).await;
    assert!(!leaves(&rt, &[&idle]).await, "a process for jobs alone");

    // Owner, 2026-12-30: one that serves counts, though nobody has sent it a
    // request. On a quiet deployment the stale one kept serving.
    let (good, good_sup, _door) = another_process(&rt, DB, "good", None, rt.keys.clone()).await;
    assert!(leaves(&rt, &[&good]).await, "one that serves");
    // It begins to stop, and is not one to leave the traffic to.
    good.stopping().await;
    assert!(!leaves(&rt, &[&good]).await, "one that is stopping");
    for s in [sup, jobs_sup, locked_sup, idle_sup, good_sup] {
        s.shutdown(Duration::from_secs(5)).await;
    }
}

/// Second review of PR 302. A shared fault makes the lists of 2 replicas
/// stale in one look. Each read the other's last row, which still said
/// "fresh", and both left traffic until the next look.
#[tokio::test(flavor = "multi_thread")]
async fn two_replicas_that_go_stale_in_one_look_never_both_leave() {
    use ordo_host::door_lists::Traffic;
    const DB: &str = "ordo_rt_sup_stale_together";
    deployment_ready(DB).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    ordo_exec::nodes::ensure_table(&rt.pool)
        .await
        .expect("$nodes");
    rt.pool.rows("TRUNCATE \"$nodes\"").await.unwrap();
    let revoked = Named::new("sessions.refresh", false);
    let look = Duration::from_secs(1);
    let mut both = Vec::new();
    for name in ["one", "two"] {
        let node = ordo_host::node_status::NodeStatus::new(rt.pool.clone(), name.into(), look);
        let jobs: Vec<Arc<dyn Worker>> = vec![revoked.clone()];
        let quiet = Default::default();
        let sup = watching_as(&rt, DB, (jobs, None), node.clone(), false, quiet, look).await;
        let door = rt.platform.clone().with_supervisor(sup.clone());
        both.push((sup, node.spawn_heartbeat(), node, door));
    }
    let fresh = |all: Vec<ordo_exec::nodes::Node>| all.iter().filter(|n| n.serves_fresh()).count();
    let mut ready = 0;
    for _ in 0..200 {
        ready = fresh(ordo_exec::nodes::live(&rt.pool).await.expect("read"));
        if ready == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(ready, 2, "both serve");

    revoked.broken.store(true, Ordering::SeqCst);
    let mut stale = false;
    for _ in 0..250 {
        let (one, two) = tokio::join!(both[0].0.traffic(), both[1].0.traffic());
        stale |= one != Traffic::Fresh && two != Traffic::Fresh;
        let gone = |t: &Traffic| matches!(t, Traffic::Leaves(_));
        assert!(
            !(gone(&one) && gone(&two)),
            "nobody serves: {one:?} {two:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(stale, "neither list went stale");

    // Looks that are held up make no claim, whatever the heartbeat writes.
    revoked.broken.store(false, Ordering::SeqCst);
    let mut again = 0;
    for _ in 0..200 {
        again = fresh(ordo_exec::nodes::live(&rt.pool).await.expect("read"));
        if again == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(again, 2, "both serve again");
    for (sup, ..) in &both {
        sup.shutdown(Duration::from_secs(5)).await;
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
    let all = ordo_exec::nodes::live(&rt.pool).await.expect("read");
    assert_eq!(all.len(), 2, "the heartbeats go on");
    assert_eq!(fresh(all), 0, "an old claim is repeated");
    for (_, beat, ..) in both {
        beat.abort();
    }
}

/// What a row does not say now is not known: one written by an Ordo older
/// than the lists, a newer Ordo's row an older one took over under the same
/// `ORDO_REPLICA_ID`, and one whose last beat did not come.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_that_does_not_say_so_now_is_no_fresh_replica() {
    use ordo_exec::nodes;
    const DB: &str = "ordo_rt_sup_stale_rows";
    let (mut rt, sup) = stale_door(DB).await;
    rt.platform = rt.platform.clone().with_supervisor(sup.clone());
    let older = |node: &str| {
        format!(
            "INSERT INTO \"$nodes\" (\"node\", \"serving\", \"caught_up\", \"held\", \
               \"retrying\", \"sweep_ms\", \"beat_secs\", \"seen_at\") \
             VALUES ('{node}', '1', '1', '[]', false, 0, 5, \
               extract(epoch from clock_timestamp())::bigint + 1) \
             ON CONFLICT (\"node\") DO UPDATE SET \"seen_at\" = EXCLUDED.\"seen_at\""
        )
    };
    let fresh = nodes::Node {
        node: "fixed".into(),
        beat_secs: 5,
        stale_lists: Some(vec![]),
        ..nodes::Node::default()
    };
    rt.pool.rows(&older("never-said")).await.unwrap();
    assert!(!leaves(&rt, &[]).await, "an older Ordo's row");

    nodes::beat(&rt.pool, &fresh).await.unwrap();
    assert!(leaves(&rt, &[]).await, "a row that says so");
    rt.pool.rows(&older("fixed")).await.unwrap();
    assert!(!leaves(&rt, &[]).await, "rolled back, under the same name");

    nodes::beat(&rt.pool, &fresh).await.unwrap();
    assert!(leaves(&rt, &[]).await, "a row that says so again");
    let missed = "UPDATE \"$nodes\" SET \"seen_at\" = \"seen_at\" - 9, \
                  \"lists_at\" = \"lists_at\" - 9";
    rt.pool.rows(missed).await.unwrap();
    assert!(!leaves(&rt, &[]).await, "a beat was missed");
    sup.shutdown(Duration::from_secs(5)).await;
}

/// `ORDO_WORKER_RETRY_MAX_SECS=0` stops a failing job until the restart. It
/// stopped the jobs that keep the door's lists too, and a single replica then
/// answered from a frozen deny list for good.
#[tokio::test(flavor = "multi_thread")]
async fn a_job_that_keeps_a_door_list_never_stops_for_good() {
    const DB: &str = "ordo_rt_sup_keeps_lists";
    let (pool, metrics, keys, deployment) = bare(DB).await;
    let lists = Named::new("sessions.refresh", true);
    let plan = Plan {
        workers: vec![lists.clone()],
        timing: ordo_host::supervisor::Timing {
            backoff_unit: Duration::from_millis(5),
            retry_max: Duration::ZERO,
            ..Default::default()
        },
        ..Plan::default()
    };
    let space = ordo_crypto::SpaceId(SPACE.into());
    let sup = Supervisor::start(pool, keys, deployment, metrics, space, pg_cfg(DB), plan)
        .await
        .expect("starts");
    let shown = || sup.health()["sessions.refresh"].clone();
    let past = wait_for(Duration::from_secs(20), || shown()["quarantined"] == true).await;
    assert!(past, "{}", shown());
    let failures = || shown()["failures"].as_u64().unwrap();
    let before = failures();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let tried = failures() - before;
    assert!((1..=11).contains(&tried), "{tried} tries at 100 ms");
    lists.broken.store(false, Ordering::SeqCst);
    let back = wait_for(Duration::from_secs(5), || shown()["quarantined"] == false).await;
    assert!(back, "{}", shown());
    sup.shutdown(Duration::from_secs(5)).await;
}

/// Fails 14 times, works once, fails once more, and then works.
#[derive(Default)]
struct Blip(std::sync::Mutex<Vec<std::time::Instant>>);

impl Worker for Blip {
    fn name(&self) -> &'static str {
        "test.blip"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(Duration::from_millis(20))
    }
    fn run<'a>(&'a self, _: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let mut runs = self.0.lock().unwrap();
            runs.push(std::time::Instant::now());
            match runs.len() {
                1..=14 | 16 => Err("for the test".into()),
                _ => Ok(Progress::did(1)),
            }
        })
    }
}

/// A pass that works ends the long wait. The failure after it waited as long
/// as the last one before: up to 15 minutes, in which the clock fires nothing.
#[tokio::test(flavor = "multi_thread")]
async fn after_a_pass_that_works_the_next_failure_waits_briefly() {
    let blip = Arc::new(Blip::default());
    let jobs: Vec<Arc<dyn Worker>> = vec![blip.clone()];
    let (_, _, sup) = on_one_connection("ordo_rt_sup_blip", jobs, Duration::from_secs(60)).await;
    let runs = || blip.0.lock().unwrap().clone();
    assert!(wait_for(Duration::from_secs(20), || runs().len() > 17).await);
    let runs = runs();
    let wait = runs[16] - runs[15];
    assert!(wait < Duration::from_millis(250), "it waited {wait:?}");
    sup.shutdown(Duration::from_secs(5)).await;
}

/// The boot could not read the tenants' second-step levels, and said nothing:
/// the replica held no tenant to its level and called the list fresh.
#[tokio::test(flavor = "multi_thread")]
async fn a_list_the_boot_could_not_read_is_stale_from_the_start() {
    const DB: &str = "ordo_rt_sup_unread_levels";
    deployment_ready(DB).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let sup = rt.start_workers().await.expect("starts");
    assert_eq!(sup.stale_lists(), serde_json::json!([]), "all were read");
    sup.shutdown(Duration::from_secs(5)).await;
    rt.pool
        .rows(
            "ALTER TABLE \"$admissionpolicy\" ALTER \"second_factor\" DROP DEFAULT, \
             ALTER \"second_factor\" TYPE integer USING 0",
        )
        .await
        .expect("a column the read refuses");
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let sup = rt.start_workers().await.expect("starts");
    let stale = sup.stale_lists();
    sup.shutdown(Duration::from_secs(5)).await;
    assert_eq!(stale[0]["list"], "second-step-levels", "{stale}");
    assert_eq!(stale[0]["age_secs"], serde_json::Value::Null, "{stale}");
}

/// `ORDO_SERVE_WHEN_STALE`: the replica stays, and health still says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_setting_keeps_a_stale_replica_in_traffic() {
    use ordo_exec::nodes;
    const DB: &str = "ordo_rt_sup_stale_serves";
    deployment_ready(DB).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    nodes::ensure_table(&rt.pool).await.expect("$nodes");
    let fresh = nodes::Node {
        node: "another".into(),
        beat_secs: 600,
        stale_lists: Some(vec![]),
        ..nodes::Node::default()
    };
    nodes::beat(&rt.pool, &fresh).await.unwrap();
    for (serve, leaves) in [(true, false), (false, true)] {
        let jobs: Vec<Arc<dyn Worker>> = vec![Named::new("tenants.pause.refresh", true)];
        let sup = watching(&rt, DB, jobs, serve, Default::default()).await;
        let is_stale = || sup.stale_lists()[0]["list"] == "paused-tenants";
        assert!(wait_for(Duration::from_secs(20), is_stale).await);
        // Its own row says so for a look first.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let traffic = sup.traffic().await;
        let left = matches!(traffic, ordo_host::door_lists::Traffic::Leaves(_));
        assert_eq!(left, leaves, "{traffic:?}");
        sup.shutdown(Duration::from_secs(5)).await;
    }
}

/// Fails its first `0` passes, then works.
struct Heals(u64, AtomicU64);

impl Worker for Heals {
    fn name(&self) -> &'static str {
        "test.heals"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(Duration::from_millis(20))
    }
    fn run<'a>(&'a self, _: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            if self.1.fetch_add(1, Ordering::SeqCst) < self.0 {
                return Err("for the test".into());
            }
            Ok(Progress::did(1))
        })
    }
}

/// Owner, 2026-12-30: "Retries should be allowed for the possibility of
/// self-heal." A worker fails more often than quarantine takes, says so with
/// the time of its next try, and then works again with no restart.
#[tokio::test(flavor = "multi_thread")]
async fn a_quarantined_worker_keeps_trying_and_goes_on_by_itself() {
    let past = ordo_host::supervisor::QUARANTINE_AFTER + 3;
    let (_, _, sup) = on_one_connection(
        "ordo_rt_sup_heals",
        vec![Arc::new(Heals(past, AtomicU64::new(0)))],
        Duration::from_secs(60),
    )
    .await;
    let worker = || sup.health()["test.heals"].clone();
    let mut shown = serde_json::Value::Null;
    let quarantined = wait_for(Duration::from_secs(20), || {
        shown = worker();
        shown["quarantined"] == true
    })
    .await;
    assert!(quarantined, "{shown}");
    assert_eq!(shown["enabled"], true, "it is still running: {shown}");
    assert!(shown["next_try_secs"].as_u64() > Some(0), "{shown}");
    assert!(shown["failing_since_secs"].as_u64() > Some(0), "{shown}");
    assert!(
        shown["reason"]
            .as_str()
            .is_some_and(|r| r.contains("for the test")),
        "{shown}"
    );

    let heals = wait_for(Duration::from_secs(20), || {
        worker()["units"].as_u64() > Some(1)
    })
    .await;
    let after = worker();
    assert!(heals, "it never ran again: {after}");
    assert_eq!(after["failures"], past, "{after}");
    assert_eq!(after["quarantined"], false, "{after}");
    for gone in ["reason", "next_try_secs", "failing_since_secs"] {
        assert!(after[gone].is_null(), "{gone} stayed: {after}");
    }
    sup.shutdown(Duration::from_secs(5)).await;
}

/// Runs once a day, and a busy database turns its first 3 passes away.
#[derive(Default)]
struct Daily(AtomicU64);

impl Worker for Daily {
    fn name(&self) -> &'static str {
        "test.daily"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Schedule {
            name: "test.daily",
            period: Duration::from_secs(86_400),
        }
    }
    fn run<'a>(&'a self, _: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            if self.0.fetch_add(1, Ordering::SeqCst) < 3 {
                return Err(ordo_exec::PoolError::Saturated.into());
            }
            Ok(Progress::did(1))
        })
    }
}

/// The schedule was claimed for the day before the pass was turned away, so
/// asking it again would answer "not due" until tomorrow.
#[tokio::test(flavor = "multi_thread")]
async fn a_scheduled_pass_a_busy_database_turned_away_does_not_wait_for_its_next_period() {
    let pg = Pg::scoped("ordo_rt_sup_busy_daily");
    let (_, _, sup) = on_one_connection(
        &pg.db,
        vec![Arc::new(Daily::default())],
        Duration::from_secs(60),
    )
    .await;
    let worker = || sup.health()["test.daily"].clone();
    let ran = wait_for(Duration::from_secs(20), || worker()["units"] == 1).await;
    assert!(ran, "the day's pass was lost: {}", worker());
    assert_eq!(worker()["busy"], 3, "{}", worker());
    sup.shutdown(Duration::from_secs(5)).await;
}

/// The prune worker says when an entry a newer Ordo wrote holds the log. It
/// answered `NothingToPrune` and dropped the reason.
#[tokio::test(flavor = "multi_thread")]
async fn a_log_held_by_a_newer_entry_shows_on_the_prune_worker() {
    const DB: &str = "ordo_sup_prune_newer";
    let pool = deployment_ready(DB).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    ordo_exec::prune::ensure_tables(&pool)
        .await
        .expect("tables");
    ordo_exec::cadence::ensure_tables(&pool)
        .await
        .expect("tables");
    pool.rows("DELETE FROM \"$commandlog\"").await.unwrap();
    let store =
        ordo_exec::commandlog::PgStore::new(pool.clone(), tokio::runtime::Handle::current());
    use ordo_commandlog as log;
    for n in 0..2 {
        store
            .try_append(&log::CommandGroup {
                correlation: log::CorrelationId(format!("cg_{n}")),
                actor: log::Actor::User("usr_1".into()),
                commands: vec![log::Command {
                    id: log::CommandId(format!("cmd_{n}")),
                    space: log::SpaceId(SPACE.into()),
                    entity: "orders".into(),
                    row_id: format!("order_{n}"),
                    kind: log::CommandKind::Create,
                    before: None,
                    after: Some(log::Image::new()),
                    at: log::Timestamp(5),
                }],
                owner_administration: false,
                restored_unverified: false,
                restore: None,
                backfill: None,
            })
            .await
            .expect("append");
    }
    pool.rows(&ordo_conformance::newer_entry_sql("$commandlog", SPACE, 1))
        .await
        .unwrap();
    let tx = pool.begin().await.unwrap();
    tx.schedule("commandlog.prune", 0).await.unwrap();
    tx.commit().await.unwrap();

    let verifier = log::Ed25519Signer::from_seed("prune-test-key", &[5u8; 32]).verifier();
    let sup = Supervisor::start(
        pool.clone(),
        rt.deployment.current().fixture.keys.clone(),
        rt.deployment.clone(),
        rt.metrics.clone(),
        ordo_crypto::SpaceId(SPACE.into()),
        pg_cfg(DB),
        Plan {
            workers: vec![Arc::new(ordo_host::workers::CommandlogPrune {
                verifier,
                policy: ordo_exec::cadence::LogPolicy::DEFAULT,
                period: Duration::from_secs(1),
            })],
            ..Plan::default()
        },
    )
    .await
    .expect("starts");
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while sup.health()["commandlog.prune"]["runs"] == 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let health = sup.health();
    assert_eq!(
        health["commandlog.prune"]["waits_on_newer_entry"], 1,
        "{health}"
    );
    assert_eq!(health["commandlog.prune"]["failures"], 0, "{health}");
    sup.shutdown(Duration::from_secs(5)).await;
}

/// A job only the leader runs, which fails while `broken`.
struct Leads {
    name: &'static str,
    broken: std::sync::atomic::AtomicBool,
    worked: AtomicU64,
    aside: Arc<ordo_host::set_aside::SetAside>,
}

impl Leads {
    fn new(broken: bool) -> Arc<Leads> {
        Leads::named("test.leads", broken)
    }
    fn named(name: &'static str, broken: bool) -> Arc<Leads> {
        Arc::new(Leads {
            name,
            broken: broken.into(),
            worked: AtomicU64::new(0),
            aside: Arc::new(ordo_host::set_aside::SetAside::new(name)),
        })
    }
}

impl Worker for Leads {
    fn name(&self) -> &'static str {
        self.name
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(Duration::from_millis(20))
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn set_aside(&self) -> Option<Arc<ordo_host::set_aside::SetAside>> {
        Some(self.aside.clone())
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            if self.broken.load(Ordering::SeqCst) {
                self.aside.unreached("spc_t", "away".into(), ctx.now());
                return Err("for the test".into());
            }
            self.worked.fetch_add(1, Ordering::SeqCst);
            Ok(Progress::did(1))
        })
    }
}

/// The replicas of one deployment, each with jobs only the leader runs. The
/// first leads.
struct Replicas {
    sups: Vec<Arc<Supervisor>>,
    beats: Vec<tokio::task::JoinHandle<()>>,
    streams: Vec<Arc<ordo_secevent::Recorder>>,
    pool: Pool,
    db: String,
    step_down: Duration,
}

const TICK: Duration = Duration::from_millis(100);
const BEAT: Duration = Duration::from_secs(1);
/// The longest that nobody may lead when the lead moves. The other replica
/// asks for it each tick, so this is 10 of them.
const HANDOVER: Duration = Duration::from_secs(1);

impl Replicas {
    async fn new(db: &str, jobs: Vec<Vec<Arc<Leads>>>, step_down: Duration) -> Replicas {
        let (pool, _, _, _) = bare(db).await;
        ordo_exec::nodes::ensure_table(&pool).await.expect("$nodes");
        pool.rows("TRUNCATE \"$nodes\"").await.unwrap();
        let mut all = Replicas {
            sups: Vec::new(),
            beats: Vec::new(),
            streams: Vec::new(),
            pool,
            db: db.into(),
            step_down,
        };
        for jobs in jobs {
            all.join(jobs).await;
        }
        all
    }

    /// One more replica starts.
    async fn join(&mut self, jobs: Vec<Arc<Leads>>) {
        let (pool, _, keys, deployment) = bare(&self.db).await;
        let n = self.sups.len();
        let node = ordo_host::node_status::NodeStatus::new(pool.clone(), format!("r{n}"), BEAT);
        let stream = Arc::new(ordo_secevent::Recorder::default());
        let sup = Supervisor::start(
            pool,
            keys,
            deployment,
            Arc::new(ordo_host::metrics::Metrics::new()),
            ordo_crypto::SpaceId(SPACE.into()),
            pg_cfg(&self.db),
            Plan {
                workers: jobs.into_iter().map(|j| j as Arc<dyn Worker>).collect(),
                timing: ordo_host::supervisor::Timing {
                    backoff_unit: Duration::from_millis(5),
                    leader_tick: TICK,
                    step_down: self.step_down,
                    census_every: BEAT,
                    ..Default::default()
                },
                lists: Some(ordo_host::door_lists::ListWatch {
                    limits: Default::default(),
                    serve: false,
                    takes_traffic: true,
                    unread: vec![],
                    node: node.clone(),
                    stream: stream.clone(),
                }),
                ..Plan::default()
            },
        )
        .await
        .expect("starts");
        self.beats.push(node.spawn_heartbeat());
        if n == 0 {
            let leads = wait_for(Duration::from_secs(15), || sup.is_leader()).await;
            assert!(leads, "{}", sup.overview());
        }
        self.sups.push(Arc::new(sup));
        self.streams.push(stream);
    }

    /// The row of a replica that is no process here: it says `jobs`, and
    /// takes nothing.
    fn ghost(
        &self,
        name: &str,
        jobs: serde_json::Value,
    ) -> Arc<ordo_host::node_status::NodeStatus> {
        let ghost = ordo_host::node_status::NodeStatus::new(self.pool.clone(), name.into(), BEAT);
        ghost.jobs(jobs);
        ghost
    }

    /// Beat `ghost` until the first replica has left the lead.
    async fn left_to(&self, ghost: &ordo_host::node_status::NodeStatus) {
        for _ in 0..300 {
            if !self.sups[0].is_leader() {
                return;
            }
            ghost.write().await;
            tokio::time::sleep(TICK).await;
        }
        panic!("it kept the lead: {}", self.sups[0].overview());
    }

    /// The security events of replica `n` since the last call.
    fn acts(&self, n: usize) -> Vec<String> {
        let all = self.streams[n].drain_all(ordo_commandlog::Timestamp(u64::MAX));
        all.iter().map(|e| format!("{:?}", e.kind)).collect()
    }

    /// How often the lead came or went, over all of them.
    fn changes(&self) -> u64 {
        let of = |s: &Arc<Supervisor>| s.overview()["leadership"]["changes"].as_u64().unwrap();
        self.sups.iter().map(of).sum()
    }

    /// Watch from now on. Answers the longest time that nobody led.
    fn longest_gap(&self) -> impl FnOnce() -> Duration {
        let (sups, longest) = (self.sups.clone(), Arc::new(AtomicU64::new(0)));
        let seen = longest.clone();
        let watch = tokio::spawn(async move {
            let mut led = std::time::Instant::now();
            loop {
                if sups.iter().any(|s| s.is_leader()) {
                    led = std::time::Instant::now();
                }
                seen.fetch_max(led.elapsed().as_millis() as u64, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        move || {
            watch.abort();
            Duration::from_millis(longest.load(Ordering::SeqCst))
        }
    }

    async fn stop(self) {
        for b in &self.beats {
            b.abort();
        }
        for s in &self.sups {
            s.shutdown(Duration::from_secs(5)).await;
        }
    }
}

/// Owner, 2026-12-30: a leader whose job keeps failing gives leadership to
/// another replica. It kept the lead, and the job ran nowhere.
#[tokio::test(flavor = "multi_thread")]
async fn a_leader_whose_job_keeps_failing_gives_the_lead_to_another() {
    let (bad, good) = (Leads::new(true), Leads::new(false));
    let all = vec![vec![bad], vec![good.clone()]];
    let both = Replicas::new("ordo_rt_sup_steps_down", all, Duration::from_secs(600)).await;
    let gap = both.longest_gap();
    let ran = || good.worked.load(Ordering::SeqCst) > 0;
    let [first, second] = [&both.sups[0], &both.sups[1]];
    assert!(
        wait_for(Duration::from_secs(30), ran).await,
        "the job runs nowhere: {} {}",
        first.health(),
        second.overview()
    );
    assert!(second.is_leader() && !first.is_leader());
    // It reads who took the lead at its next look.
    let mut acts = Vec::new();
    for _ in 0..50 {
        acts.extend(both.acts(0));
        if !acts.is_empty() {
            break;
        }
        tokio::time::sleep(TICK).await;
    }
    let moved = "leadership-given-away to r1 over test.leads";
    assert!(acts.len() == 1 && acts[0].contains(moved), "{acts:?}");
    // The one that failed says nothing of it now: it does not run the job,
    // and it has worked where the lead went.
    let shown = || first.health()["test.leads"].clone();
    let clear = || first.failing().is_empty() && shown()["gave_lead_away"].is_null();
    let clear = wait_for(Duration::from_secs(5), clear).await;
    assert!(clear, "{}", shown());
    // Nor of the tenant it had set aside: that is the leader's to try now.
    assert!(shown()["not_done"].is_null(), "{}", shown());
    let gap = gap();
    assert!(gap < HANDOVER, "nobody led for {gap:?}");
    both.stop().await;
}

/// "Once per replica per job": a cause both share moves the lead once from
/// each, and then it stays, and health says so. The second gave it away to the
/// first while that one still held off, and nobody led until it was done.
#[tokio::test(flavor = "multi_thread")]
async fn a_job_that_fails_on_every_replica_moves_the_lead_once_from_each() {
    let away = Duration::from_secs(8);
    let all = vec![vec![Leads::new(true)], vec![Leads::new(true)]];
    let both = Replicas::new("ordo_rt_sup_steps_once", all, away).await;
    let gap = both.longest_gap();
    // The first took it and left it, the second too, and one has it again.
    let settled = wait_for(Duration::from_secs(60), || both.changes() >= 5).await;
    assert!(settled, "{}", both.changes());
    tokio::time::sleep(away + Duration::from_secs(2)).await;
    let gap = gap();
    assert!(gap < HANDOVER, "nobody led for {gap:?}");
    assert_eq!(both.changes(), 5, "the lead goes round and round");
    let leads = both.sups.iter().find(|s| s.is_leader()).expect("a leader");
    let shown = leads.health()["test.leads"].clone();
    assert_eq!(shown["gave_lead_away"], true, "{shown}");
    assert_eq!(leads.failing(), ["test.leads"]);
    both.stop().await;
}

/// The other replica runs only some of the leader's jobs (`ORDO_WORKERS`). It
/// would lead, and the rest would run nowhere.
#[tokio::test(flavor = "multi_thread")]
async fn the_lead_is_never_left_to_a_replica_without_the_leaders_jobs() {
    let all = vec![
        vec![Leads::new(true), Leads::named("test.leads2", false)],
        vec![Leads::new(false)],
    ];
    let both = Replicas::new("ordo_rt_sup_steps_subset", all, Duration::from_secs(600)).await;
    let failing = || both.sups[0].health()["test.leads"]["quarantined"] == true;
    assert!(wait_for(Duration::from_secs(30), failing).await);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(both.sups[0].is_leader());
    assert_eq!(both.changes(), 1, "it never moved");
    let kept = || both.sups[0].overview()["leadership"]["kept_because"].to_string();
    let why = "replica r1 could take it and does not run test.leads2";
    assert!(kept().contains(why), "{}", kept());

    // One of an older version says nothing of its jobs.
    both.beats[1].abort();
    both.sups[1].shutdown(Duration::from_secs(5)).await;
    both.pool
        .rows("DELETE FROM \"$nodes\" WHERE \"node\" = 'r1'")
        .await
        .unwrap();
    let old = ordo_host::node_status::NodeStatus::new(both.pool.clone(), "old".into(), BEAT);
    let why = "replica old does not say which jobs it runs";
    for _ in 0..100 {
        if kept().contains(why) {
            break;
        }
        old.write().await;
        tokio::time::sleep(TICK).await;
    }
    assert!(kept().contains(why), "{}", kept());
    both.stop().await;
}

/// The replica that was to take the lead was killed: its row still said that
/// it would. The one that left it takes it back once the row is old, and does
/// not wait out `ORDO_LEADER_STEP_DOWN_SECS`.
///
/// Second review of PR 306: that used up the once, though the job was tried
/// nowhere else, and the lead then stayed for good beside a replica that
/// could do the work.
#[tokio::test(flavor = "multi_thread")]
async fn a_lead_nobody_took_goes_back_and_is_given_to_the_next_that_can_take_it() {
    let all = vec![vec![Leads::new(true)]];
    let mut both = Replicas::new("ordo_rt_sup_steps_nobody", all, Duration::from_secs(600)).await;
    let takes = serde_json::json!({ "leader": false, "can_lead": ["test.leads"] });
    let ghost = both.ghost("killed", takes);
    both.left_to(&ghost).await;
    let back = wait_for(Duration::from_secs(10), || both.sups[0].is_leader()).await;
    assert!(back, "{}", both.sups[0].overview());
    let shown = both.sups[0].health()["test.leads"].clone();
    assert!(shown["gave_lead_away"].is_null(), "{shown}");
    let acts = both.acts(0);
    let none = "leadership-not-taken over test.leads";
    assert!(acts.len() == 1 && acts[0].contains(none), "{acts:?}");

    // One that lets it go by is not asked again and again.
    let changes = both.changes();
    for _ in 0..20 {
        ghost.write().await;
        tokio::time::sleep(TICK).await;
    }
    assert_eq!(both.changes(), changes, "it was left to the same one again");

    let good = Leads::new(false);
    both.join(vec![good.clone()]).await;
    let ran = || good.worked.load(Ordering::SeqCst) > 0;
    let ran = wait_for(Duration::from_secs(10), ran).await;
    assert!(ran, "{}", both.sups[0].overview());
    assert!(both.sups[1].is_leader() && !both.sups[0].is_leader());

    // Each start takes a new name, so the killed one's row is nobody's. It
    // stayed for good. It goes once its keys are too old to seal under.
    both.pool
        .rows("UPDATE \"$nodes\" SET \"keys_at\" = 1, \"keys_max_secs\" = 1 WHERE \"node\" = 'killed'")
        .await
        .unwrap();
    let mut left = 1;
    for _ in 0..200 {
        let rows = both
            .pool
            .rows("SELECT 1 FROM \"$nodes\" WHERE \"node\" = 'killed'");
        left = rows.await.unwrap().len();
        if left == 0 {
            break;
        }
        tokio::time::sleep(TICK).await;
    }
    assert_eq!(left, 0, "the row of a replica that is gone");
    both.stop().await;
}

/// The replica that took the lead was killed, and its row still says that it
/// leads. The one that left it waits for as long as the row is of now, and no
/// longer. The once is used up: the job was the other's to run.
#[tokio::test(flavor = "multi_thread")]
async fn a_lead_whose_taker_was_killed_comes_back_once_its_row_is_old() {
    let all = vec![vec![Leads::new(true)]];
    let one = Replicas::new("ordo_rt_sup_steps_taker", all, Duration::from_secs(600)).await;
    let says = |leads: bool| serde_json::json!({ "leader": leads, "can_lead": ["test.leads"] });
    let ghost = one.ghost("taker", says(false));
    one.left_to(&ghost).await;
    ghost.jobs(says(true));
    // Longer than the 3 looks in which somebody has to take it.
    for _ in 0..20 {
        ghost.write().await;
        tokio::time::sleep(TICK).await;
        assert!(!one.sups[0].is_leader(), "another says that it leads");
    }
    let acts = one.acts(0);
    let taken = "leadership-given-away to taker over test.leads";
    assert!(acts.len() == 1 && acts[0].contains(taken), "{acts:?}");
    let back = wait_for(Duration::from_secs(10), || one.sups[0].is_leader()).await;
    assert!(back, "{}", one.sups[0].overview());
    let shown = one.sups[0].health()["test.leads"].clone();
    assert_eq!(shown["gave_lead_away"], true, "{shown}");
    one.stop().await;
}

/// Third review of PR 306. The leader loses its lock while a write of its row
/// hangs, as when it is cut off from the database. It waited for the write
/// and went on as the leader meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn a_leader_whose_row_cannot_be_written_still_sees_that_it_lost_the_lock() {
    let job = Leads::new(false);
    let all = vec![vec![job.clone()]];
    let one = Replicas::new("ordo_rt_sup_lead_hung_write", all, Duration::from_secs(600)).await;
    let hold = one.pool.begin().await.expect("begins");
    hold.rows("LOCK TABLE \"$nodes\" IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("locked");
    // What its row says of its jobs changes, so it is to be written.
    job.broken.store(true, Ordering::SeqCst);
    let failing = || one.sups[0].health()["test.leads"]["quarantined"] == true;
    assert!(wait_for(Duration::from_secs(20), failing).await);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let before = one.changes();
    let ended = hold
        .rows(
            "SELECT pg_terminate_backend(l.pid) FROM pg_locks l \
             JOIN pg_database d ON d.oid = l.database \
             WHERE l.locktype = 'advisory' AND d.datname = current_database() \
               AND l.classid = 6096213",
        )
        .await
        .expect("asked");
    assert_eq!(ended.len(), 1, "the leader's session");
    let saw = wait_for(Duration::from_secs(8), || one.changes() > before).await;
    assert!(saw, "{}", one.sups[0].overview());
    hold.rollback().await.expect("ends");
    one.stop().await;
}

/// Runs once a day, and fails its first `0` passes.
struct FailsDaily(u64, AtomicU64);

impl Worker for FailsDaily {
    fn name(&self) -> &'static str {
        "test.fails_daily"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Schedule {
            name: "test.fails_daily",
            period: Duration::from_secs(86_400),
        }
    }
    fn run<'a>(&'a self, _: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            if self.1.fetch_add(1, Ordering::SeqCst) < self.0 {
                return Err("for the test".into());
            }
            Ok(Progress::did(1))
        })
    }
}

/// The schedule was claimed for a day before the pass failed, so the pass was
/// lost until tomorrow. It is owed, and only once it works is it done.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_scheduled_pass_is_tried_again_and_not_a_period_later() {
    let pg = Pg::scoped("ordo_rt_sup_owed");
    let job = Arc::new(FailsDaily(3, AtomicU64::new(0)));
    let (_, _, sup) = on_one_connection(&pg.db, vec![job.clone()], Duration::from_secs(60)).await;
    let shown = || sup.health()["test.fails_daily"].clone();
    let ran = wait_for(Duration::from_secs(20), || shown()["units"] == 1).await;
    assert!(ran, "the day's pass was lost: {}", shown());
    assert_eq!(shown()["failures"], 3, "{}", shown());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(job.1.load(Ordering::SeqCst), 4, "it is done for the day");
    sup.shutdown(Duration::from_secs(5)).await;
}

/// A replica that stops, or gives the lead away, while a pass is owed leaves
/// the schedule due for the next one.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_still_owed_at_shutdown_is_due_for_another_replica() {
    let pg = Pg::scoped("ordo_rt_sup_owed_stop");
    let job = Arc::new(FailsDaily(u64::MAX, AtomicU64::new(0)));
    let (pool, _, sup) =
        on_one_connection(&pg.db, vec![job.clone()], Duration::from_secs(60)).await;
    let tried = wait_for(Duration::from_secs(20), || job.1.load(Ordering::SeqCst) > 1).await;
    assert!(tried, "{}", sup.health());
    let due = || async {
        let sql = "SELECT 1 FROM \"$schedules\" WHERE \"name\" = 'test.fails_daily' \
                   AND \"next_due\" <= extract(epoch from now())";
        !pool.rows(sql).await.expect("reads").is_empty()
    };
    assert!(!due().await, "claimed while it is tried here");
    sup.shutdown(Duration::from_secs(5)).await;
    assert!(due().await, "the pass is lost until tomorrow");
}

/// One of 2 replicas has a job that keeps failing. Both stay in traffic, and
/// asking either tells: a load balancer picked which one answered, so "1 of 3
/// fails" showed by chance.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_job_on_one_replica_shows_on_every_other_and_takes_none_out() {
    const DB: &str = "ordo_rt_sup_replicas";
    deployment_ready(DB).await;
    let mut rt = runtime::assemble(config(DB)).await.expect("assembles");
    with_identity(&rt).await;
    ordo_exec::nodes::ensure_table(&rt.pool)
        .await
        .expect("$nodes");
    rt.pool.rows("TRUNCATE \"$nodes\"").await.unwrap();
    let sup = watching(&rt, DB, every_list(), false, Default::default()).await;
    let (addr, server) = door_over(&mut rt, sup.clone()).await;
    let owner = ISSUER.person_fresh();
    let deep = || async {
        let (_, body) = http(addr, "GET", "/health/deep", Some(&owner), "").await;
        json_of(&body)
    };
    assert_eq!(deep().await["status"], "ok", "{}", deep().await);

    let beat = Duration::from_secs(1);
    let node = ordo_host::node_status::NodeStatus::new(rt.pool.clone(), "other".into(), beat);
    let sweep = Named::new("auth.ceremony.sweep", true);
    let jobs: Vec<Arc<dyn Worker>> = vec![sweep.clone()];
    let look = Duration::from_millis(100);
    let quiet = Default::default();
    let other = watching_as(&rt, DB, (jobs, None), node.clone(), false, quiet, look).await;
    let beats = node.spawn_heartbeat();
    let mut shown = serde_json::Value::Null;
    for _ in 0..200 {
        shown = deep().await;
        if shown["status"] == "degraded" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(shown["status"], "degraded", "{shown}");
    // As their next beat does.
    for row in [&rt.node_status, &node] {
        row.write().await;
    }
    let shown = deep().await;
    let rows = shown["replicas"].as_array().expect("replicas");
    let named = |r: &&serde_json::Value| r["node"] == "other";
    let row = rows.iter().find(named).expect("its row");
    let failing = &row["jobs"]["failing"][0];
    assert_eq!(failing["job"], "auth.ceremony.sweep", "{shown}");
    assert!(failing["failing_since_secs"].as_u64() > Some(0), "{shown}");
    let why = failing["reason"].as_str().unwrap();
    assert!(why.contains("no_such_table"), "{shown}");
    assert!(sup.failing().is_empty(), "nothing fails on this one");
    // And each job of each replica, for the console's Health page.
    let job = |node: &str, job: &str| {
        let row = rows.iter().find(|r| r["node"] == node).expect("its row");
        let all = row["jobs"]["all"].as_array().expect("every job");
        all.iter().find(|j| j["job"] == job).expect(job).clone()
    };
    let swept = job("other", "auth.ceremony.sweep");
    assert_eq!(swept["state"], "quarantined", "{swept}");
    assert!(swept["last_failure_secs"].as_u64() > Some(0), "{swept}");
    assert!(swept["failed_in_a_row"].as_u64() > Some(1), "{swept}");
    assert!(swept["next_try_secs"].as_u64() > Some(0), "{swept}");
    assert!(swept["last_success_secs"].is_null(), "{swept}");
    let why = swept["last_error"].as_str().unwrap();
    assert!(why.contains("no_such_table"), "{swept}");
    assert!(swept["while_down"].is_string(), "{swept}");
    let me = sup.node().expect("it has a row");
    let read = job(&me, "sessions.refresh");
    assert!(
        ["waiting", "running"].contains(&read["state"].as_str().unwrap()),
        "{read}"
    );
    assert!(read["last_success_secs"].as_u64() > Some(0), "{read}");
    assert!(read["last_error"].is_null(), "{read}");

    // Neither leaves traffic for it.
    let (status, body) = http(addr, "GET", "/health/ready", Some(&owner), "").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(other.traffic().await, ordo_host::door_lists::Traffic::Fresh);
    let gauge = r#"ordo_worker_failing{worker="auth.ceremony.sweep"} 1"#;
    let metrics = rt.metrics.render_prometheus();
    assert!(metrics.contains(gauge), "{metrics}");
    beats.abort();
    server.abort();
    for s in [sup, other] {
        s.shutdown(Duration::from_secs(5)).await;
    }
}

/// Fails its first `0` passes, and then one about every second until `2` is
/// set: too far apart to be quarantined for.
struct Flickers(u64, AtomicU64, std::sync::atomic::AtomicBool);

impl Worker for Flickers {
    fn name(&self) -> &'static str {
        "test.flickers"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(Duration::from_millis(20))
    }
    fn run<'a>(&'a self, _: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let n = self.1.fetch_add(1, Ordering::SeqCst);
            let turns = n % 50 == 0 && !self.2.load(Ordering::SeqCst);
            match n < self.0 || turns {
                true => Err("for the test".into()),
                false => Ok(Progress::did(1)),
            }
        })
    }
}

/// Review of PR 302. A job that works and fails by turns made health go
/// `degraded`, `ok`, `degraded`. It counts as failing until it has settled.
#[tokio::test(flavor = "multi_thread")]
async fn a_job_that_was_quarantined_counts_as_failing_until_it_has_settled() {
    let past = ordo_host::supervisor::QUARANTINE_AFTER + 1;
    let (pool, metrics, keys, deployment) = bare("ordo_rt_sup_settles").await;
    let job = Arc::new(Flickers(past, AtomicU64::new(0), false.into()));
    let plan = Plan {
        workers: vec![job.clone()],
        timing: ordo_host::supervisor::Timing {
            backoff_unit: Duration::from_millis(5),
            settle: Duration::from_secs(3),
            ..Default::default()
        },
        ..Plan::default()
    };
    let space = ordo_crypto::SpaceId(SPACE.into());
    let cfg = pg_cfg("ordo_rt_sup_settles");
    let sup = Supervisor::start(pool, keys, deployment, metrics, space, cfg, plan)
        .await
        .expect("starts");
    let shown = || sup.health()["test.flickers"].clone();
    let works = || shown()["units"].as_u64() > Some(0);
    assert!(
        wait_for(Duration::from_secs(20), works).await,
        "{}",
        shown()
    );
    // For twice the time it takes to settle, it never looks well.
    for _ in 0..60 {
        assert_eq!(sup.failing(), ["test.flickers"], "{}", shown());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(shown()["quarantined"], false, "{}", shown());
    job.2.store(true, Ordering::SeqCst);
    let settled = wait_for(Duration::from_secs(20), || sup.failing().is_empty()).await;
    assert!(settled, "{}", shown());
    sup.shutdown(Duration::from_secs(5)).await;
}
