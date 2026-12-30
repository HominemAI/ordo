//! Whole hosts while `ordo evolve --run` converts amounts (board task
//! `direct-evolve-run-leaves-old-writes-unfenced`).
//!
//! Two hosts serve one deployment through their real doors, each with its
//! own pin map and its own listeners, and a third process runs the step.
//! `tests/stored_plans.rs` has the same at the executor, step by step.
//!
//! A regression is 29.99 stored as 2999 beside amounts at 4 places, or
//! answered as 2999.00 or 0.2999, or a host that does not boot between the
//! run and the activation.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use ordo_api::BoundParams;
use ordo_conformance::{Fixture, Pg};
use ordo_exec::route::SinglePool;
use ordo_exec::{Pool, PoolConfig};
use ordo_host::runtime::{self, CustodyChoice, RuntimeConfig};
use ordo_host::schema_apply::Program;
use ordo_host::{apply_op, deploy_ops, tenants};
use serde_json::{json, Value};
use tower::util::ServiceExt;

const SECRET: [u8; 32] = [29u8; 32];
const HOME: &str = "shop_home";
const ADA: &str = "ada";
/// Between 2 calls of one loop. A call refused with no wait never yields, so
/// without it the loops hold every thread and the hosts load nothing.
const PAUSE: Duration = Duration::from_millis(5);

fn shop(version: &str, places: u8) -> String {
    format!(
        "domain shop @ {version}\n\nentity invoice {{\n  label: text\n  total: money({places})\n}}\n\n\
         op bills =\n  invoice[label, total]\n  sort label\n  take 5000\n\n\
         op add($label: text, $total: money({places})) =\n  \
         set invoice {{ label: $label, total: $total }}\n"
    )
}

fn pg_cfg(db: &str) -> PoolConfig {
    PoolConfig {
        db: db.to_string(),
        size: 8,
        ..PoolConfig::from_env()
    }
}

fn config(db: &str, replica: &str) -> RuntimeConfig {
    RuntimeConfig {
        blob_routing: ordo_host::runtime::BlobRouting::Single,
        pg: pg_cfg(db),
        addr: std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap(),
        shutdown_grace: Duration::from_secs(1),
        space: ordo_crypto::SpaceId(HOME.into()),
        tightened: Vec::new(),
        custody: CustodyChoice::Test,
        token_secret: SECRET,
        page_key: ordo_api::PageKey::from_secret(&[28u8; 32]),
        checkpoint: None,
        security_checkpoint: false,
        apex_domain: None,
        cors: None,
        blob: None,
        exit_bundles: None,
        import_bundles: None,
        replica: replica.into(),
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

struct Host {
    app: axum::Router,
    serving: tokio::task::JoinHandle<()>,
}

impl Drop for Host {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

async fn boot(db: &str, replica: &str) -> Arc<Host> {
    let rt = runtime::assemble(config(db, replica))
        .await
        .unwrap_or_else(|e| panic!("{replica} did not boot: {e}"));
    let _ = rt
        .keys
        .create_space(&ordo_crypto::SpaceId(HOME.to_string()));
    let app = runtime::door(&rt);
    let serving = tokio::spawn(async move {
        let _ = runtime::serve(rt).await;
    });
    Arc::new(Host { app, serving })
}

impl Host {
    async fn call(&self, method: &str, op: &str, body: Value) -> (u16, Value) {
        use ordo_identity::principal::{PrincipalId, Timestamp};
        let token = ordo_identity::mint(
            &ordo_identity::TokenKey::from_secret(&SECRET),
            &ordo_identity::TokenSpec {
                principal: PrincipalId(ADA.into()),
                expires: Timestamp(u64::MAX / 2),
                client: None,
                user_presence_at: None,
                capability: None,
                delegation: None,
                session: None,
            },
        );
        let req = Request::builder()
            .method(method)
            .uri(format!("/op/{op}"))
            .header("x-ordo-space", HOME)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(match body {
                Value::Null => Body::empty(),
                b => Body::from(b.to_string()),
            })
            .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status().as_u16();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 22)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn add(&self, label: &str) -> (u16, Value) {
        self.call("POST", "add", json!({ "label": label, "total": "29.99" }))
            .await
    }

    /// Every amount this host answers, each read as a number. `None` while
    /// it answers none.
    async fn totals(&self) -> Option<Vec<f64>> {
        let (status, body) = self.call("GET", "bills", Value::Null).await;
        if status != 200 {
            assert_eq!(status, 503, "a read waits or is answered: {body}");
            return None;
        }
        Some(
            body["rows"]
                .as_array()
                .expect("rows")
                .iter()
                .map(|r| match &r["total"] {
                    Value::String(s) => s.parse().expect("an amount"),
                    other => other.as_f64().expect("an amount"),
                })
                .collect(),
        )
    }

    /// Adds `label` as soon as this host serves the space again.
    async fn adds_soon(&self, label: &str) {
        let mut last = (0, Value::Null);
        for _ in 0..300 {
            last = self.add(label).await;
            if last.0 == 200 {
                return;
            }
            assert_eq!(last.0, 503, "a write waits or lands: {}", last.1);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("`{label}` never landed: {last:?}");
    }
}

fn all_29_99(totals: &[f64]) -> bool {
    !totals.is_empty() && totals.iter().all(|t| (t - 29.99).abs() < 1e-9)
}

/// The deployment at 1.0.0 with 1.1.0 stored, and its own space's owner.
async fn deployment(stem: &str, at: impl Fn(&str, u8) -> String) -> (Pg, Pool) {
    let pg = Pg::scoped(stem);
    let pool = Pool::connect(pg_cfg(&pg.db)).await.expect("pool");
    tenants::ensure_table(&pool).await.expect("$spaces");
    let first = Program::compile(&at("1.0.0", 2)).expect("compiles");
    let pools = SinglePool::new(pool.clone());
    apply_op::run_program(&pool, &pools, &first, vec![], "dev:ada", "t", true)
        .await
        .expect("applies");
    let next = Program::compile(&at("1.1.0", 4)).expect("compiles");
    ordo_exec::registry::store(
        &pool,
        &ordo_exec::registry::Artifact {
            version: next.version.clone(),
            artifact: ordo_plan::artifact::to_bytes(&next.doc),
            source: next.source.clone(),
            ddl: next.ddl.clone(),
            applied_at: ordo_commandlog::Timestamp(0),
            actor: "dev:ada".into(),
        },
    )
    .await
    .expect("stores");
    let keys = Fixture::from_source("", "").expect("empty").keys.clone();
    ordo_host::provision::provision_space(
        &pool,
        keys.as_ref(),
        HOME,
        &ordo_host::provision::FoundingOwner {
            member_id: ADA,
            principal: ADA,
            display_name: ADA,
        },
    )
    .await
    .expect("provisions");
    (pg, pool)
}

/// The direct run, by a process of its own.
async fn rescale(pool: &Pool, from: &str, to: &str) {
    let pools = Arc::new(SinglePool::new(pool.clone()));
    let ops = apply_op::DeploymentOps::recording(pool.clone(), pools, HOME, None);
    let step = json!({
        "from": from, "to": to, "run": true, "places": "invoice.total=rescale",
    });
    let bound = BoundParams(step.as_object().unwrap().clone());
    deploy_ops::execute(&ops, None, deploy_ops::EVOLVE, HOME, &bound, "dev:ada")
        .await
        .expect("the step runs");
}

fn stored(pg: &Pg) -> String {
    pg.query("SELECT string_agg(DISTINCT total::text, ' ') FROM invoice")
        .expect("read")[0][0]
        .clone()
        .unwrap_or_default()
}

/// **2 hosts serve while a third process converts the amounts**, and a host
/// that boots before the activation serves too. Every amount stored is
/// 29.99 at 4 places, and every answer on the way is 29.99.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_hosts_across_a_direct_rescale_and_one_booted_after_it() {
    let (pg, pool) = deployment("ordo_rescale_hosts", shop).await;

    let (a, b) = (boot(&pg.db, "a").await, boot(&pg.db, "b").await);
    a.adds_soon("a before").await;
    b.adds_soon("b before").await;

    // Both hosts write and read all the way through.
    let done = Arc::new(AtomicBool::new(false));
    let mut busy = Vec::new();
    for (n, host) in [a.clone(), b.clone()].into_iter().enumerate() {
        let (writes, stop) = (host.clone(), done.clone());
        busy.push(tokio::spawn(async move {
            let mut landed = 0;
            for i in 0.. {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let (status, body) = writes.add(&format!("w{n} {i}")).await;
                assert!(status == 200 || status == 503, "{status}: {body}");
                landed += usize::from(status == 200);
                tokio::time::sleep(PAUSE).await;
            }
            landed
        }));
        let stop = done.clone();
        busy.push(tokio::spawn(async move {
            let mut answered = 0;
            while !stop.load(Ordering::Relaxed) {
                if let Some(t) = host.totals().await {
                    assert!(all_29_99(&t), "host {n} answered {t:?}");
                    answered += 1;
                }
                tokio::time::sleep(PAUSE).await;
            }
            answered
        }));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    rescale(&pool, "1.0.0", "1.1.0").await;
    a.adds_soon("a after").await;
    b.adds_soon("b after").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    done.store(true, Ordering::Relaxed);
    for t in busy {
        assert!(t.await.expect("no wrong answer") > 0, "it was served");
    }
    assert_eq!(stored(&pg), "299900", "29.99 at 4 places, every one");

    // 1.0.0 is still active. A host that boots now serves the own space on
    // the version its amounts are at.
    let c = boot(&pg.db, "c").await;
    c.adds_soon("c").await;
    for host in [&a, &b, &c] {
        let t = host.totals().await.expect("answered");
        assert!(all_29_99(&t), "{t:?}");
    }
    assert_eq!(stored(&pg), "299900");
}

/// [`shop`], with 2 lists ordered by an amount neither answers.
fn listed(version: &str, places: u8) -> String {
    format!(
        "{}\nop up =\n  invoice[label]\n  sort total\n\n\
         op down =\n  invoice[label]\n  sort -total\n",
        shop(version, places)
    )
}

/// **Page 2 over a rescale is refused, never answered from the old place**
/// (third review of PR 295). The page token holds the last amount as it was
/// stored, 2999, and the amounts are 299900 now, so one list repeats rows
/// and the other leaves them out. Asked of a node that heard of the move,
/// and, on the way back, of one that has not and reads the pin again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_second_page_over_a_rescale_starts_the_list_again() {
    let (pg, pool) = deployment("ordo_rescale_pages", listed).await;
    // Never served, so it hears of no pin by the stream.
    let rt = runtime::assemble(config(&pg.db, "deaf"))
        .await
        .unwrap_or_else(|e| panic!("did not boot: {e}"));
    let _ = rt
        .keys
        .create_space(&ordo_crypto::SpaceId(HOME.to_string()));
    let next = ordo_host::deploy::verify_embedded_pinned(
        Fixture::from_source(&listed("1.1.0", 4), "").expect("compiles"),
        &pool,
        &pg_cfg(&pg.db),
        rt.keys.clone(),
        ordo_crypto::SpaceId(HOME.into()),
        "1.1.0",
    )
    .await
    .expect("1.1.0 loads beside 1.0.0");
    rt.deployment.install(next);
    let host = Host {
        app: runtime::door(&rt),
        serving: tokio::spawn(async {}),
    };
    for i in 0..60 {
        let row = json!({ "label": format!("r{i:02}"), "total": format!("{}.00", i + 1) });
        let (status, body) = host.call("POST", "add", row).await;
        assert_eq!(status, 200, "{body}");
    }
    let old = second_pages(&host).await;
    rescale(&pool, "1.0.0", "1.1.0").await;
    // As the pin stream tells it.
    rt.deployment.note_pin(HOME, "1.1.0", 1, 0);
    for page in &old {
        let (status, body) = host.call("GET", page, Value::Null).await;
        assert_eq!(body["error"]["code"], "version_skew", "{status} {body}");
    }

    // Back again, and this node is told nothing.
    let old = second_pages(&host).await;
    rescale(&pool, "1.1.0", "1.0.0").await;
    let (status, body) = host.call("GET", &old[0], Value::Null).await;
    assert_eq!(body["error"]["code"], "server_busy", "{status} {body}");
    for page in &old {
        let (status, body) = host.call("GET", page, Value::Null).await;
        assert_eq!(body["error"]["code"], "version_skew", "{status} {body}");
    }
    second_pages(&host).await;
}

/// The call for page 2 of each list, page 1 answered now.
async fn second_pages(host: &Host) -> Vec<String> {
    let mut out = Vec::new();
    for op in ["up", "down"] {
        let (status, body) = host.call("GET", op, Value::Null).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["rows"].as_array().map(Vec::len), Some(50));
        let page = body["next"].as_str().expect("a second page");
        out.push(format!("{op}?$page={page}"));
    }
    out
}
