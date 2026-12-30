//! Increment 3 of `plan-versions.md`, session 1: each tenant is served the
//! version it is pinned to (§1.3, §1.4, asks 16 and 17).
//!
//! - One door, one node, 2 tenants on 2 versions: each is served its own,
//!   with no refusal, and the op's shape is its own version's.
//! - A write under a stale pin is refused by the pin fence in the tenant's
//!   database; the door reads the pin again and the caller sees nothing.
//! - A tenant pinned to a version the node has not loaded, or whose
//!   database is not that version's shape, is closed with a plain answer,
//!   and the deployment owner's reason names the fix.
//! - The pin stream: a pin moved by `Versions::pin` reaches a node by its
//!   stream, which loads the version and drops it when no pin names it.
//! - Which moves wait for a maintenance window: none yet. An activation and
//!   a pin move a tenant at once; a tenant on a revoked version stays.
//!
//! A regression looks like a tenant answered from the active version's
//! schema, a write landing under a pin another node already moved past, or
//! a version loaded because a request asked for it.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request};
use ordo_api::{router, ApiState, MemoryBus, MemoryReplayCache, PageKey};
use ordo_conformance::{Fixture, Pg, RunOnPsql, FIXTURE, SEED};
use ordo_exec::route::SinglePool;
use ordo_exec::{Pool, PoolConfig};
use ordo_host::deploy::{self, Deployment, PinMap, Swapped};
use ordo_host::schema_apply::Program;
use ordo_host::spaces::Spaces;
use ordo_host::tenants;
use ordo_host::versions::{VersionRefusal, Versions};
use ordo_identity::principal::{PrincipalId, Timestamp as IStamp};
use ordo_identity::{TokenKey, TokenSpec};
use serde_json::{json, Value};
use tower::util::ServiceExt;

const NOW: u64 = 1_000_000;
const SECRET: &[u8] = b"host-versions-serving-secret";
const HERE: &str = ordo_host::DEFAULT_SPACE;
const TWIN: &str = "spc_twin";
const OWNER: &str = "mem_o";
const TWIN_OWNER: &str = "mem_twin";

/// Version 1 of a notes entity. `jot` is declared the same way in v1 and
/// v2; only v2's writes a body, so a row says which version wrote it.
const NOTES_V1: &str = "
entity memos (key: memo) {
  owner -> members
  title:  text
  access read   owner == $caller
  access write  owner == $caller
}

op jot($owner: text, $title: text) =
  set memos { owner: $owner, title: $title }
";

/// Version 2: an optional field added. Additive, so one database serves
/// both.
const NOTES_V2: &str = "
entity memos (key: memo) {
  owner -> members
  title:  text
  body:   text?
  access read   owner == $caller
  access write  owner == $caller
}

op jot($owner: text, $title: text) =
  set memos { owner: $owner, title: $title, body: \"from v2\" }
";

/// Version 3: an entity the database has no table for.
const NOTES_V3: &str = "
entity memos (key: memo) {
  owner -> members
  title:  text
  body:   text?
  access read   owner == $caller
  access write  owner == $caller
}

entity tags {
  name: text
}
";

struct Harness {
    app: axum::Router,
    pool: Pool,
    deployment: Arc<Deployment>,
    spaces: Arc<Spaces>,
}

fn cfg(db: &str) -> PoolConfig {
    PoolConfig {
        db: db.to_string(),
        ..PoolConfig::from_env()
    }
}

/// One node: the active version is v2, and v1 is served beside it. The
/// database is v2's shape. `TWIN` is provisioned like `HERE`.
async fn harness(db: &str) -> Harness {
    let f2 = Arc::new(Fixture::from_source(&format!("{FIXTURE}\n{NOTES_V2}"), SEED).expect("v2"));
    let pg = Pg::named(db);
    f2.reset(&pg).expect("seeded");
    let pool = Pool::connect(cfg(db)).await.expect("pool");
    let deployment = Deployment::pinned(
        "v2",
        f2.clone(),
        ordo_exec::Executor {
            pool: pool.clone(),
            schema: f2.schema.clone(),
            registry: f2.registry.clone(),
            keys: f2.keys.clone(),
            space: ordo_conformance::fixture_space(),
        },
    );
    let f1 = Fixture::from_source(&format!("{FIXTURE}\n{NOTES_V1}"), SEED).expect("v1");
    let v1 = deploy::verify_embedded_pinned(
        f1,
        &pool,
        &cfg(db),
        f2.keys.clone(),
        ordo_conformance::fixture_space(),
        "v1",
    )
    .await
    .expect("v1 gates beside v2, its database checked per tenant");
    assert!(matches!(deployment.install(v1), Swapped::Installed { .. }));

    ordo_host::provision::provision_space(
        &pool,
        f2.keys.as_ref(),
        TWIN,
        &ordo_host::provision::FoundingOwner {
            member_id: TWIN_OWNER,
            principal: TWIN_OWNER,
            display_name: "The Twin's owner",
        },
    )
    .await
    .expect("the twin provisions");
    let engine = ordo_host::deployment_engine(&f2, &pg).expect("engine");
    let access = Arc::new(ordo_host::IdentityAccess {
        engine: Arc::new(engine),
        key: TokenKey::from_secret(SECRET),
        now: Box::new(|| NOW),
        stream: Arc::new(ordo_secevent::Recorder::default()),
        metrics: Arc::new(ordo_host::metrics::Metrics::new()),
        delegations: None,
        revocations: None,
        shares: None,
        names: None,
        second_step: Default::default(),
        console_home: Default::default(),
        deployment: Default::default(),
        clones: Default::default(),
        peer: Default::default(),
        custody: Default::default(),
    });
    let spaces = Spaces::routed(
        deployment.clone(),
        Arc::new(SinglePool::new(pool.clone())),
        ordo_exec::witness::Witness::new(pool.clone()),
    );
    let state = ApiState {
        registry: deployment.handle(),
        executor: Arc::new(ordo_host::FixtureExecutor {
            spaces: spaces.clone(),
            pg: pg.clone(),
            page_size: 50,
        }),
        access,
        quota: Arc::new(ordo_api::NoQuota),
        bus: Arc::new(MemoryBus::new()),
        replay: Arc::new(MemoryReplayCache::new()),
        attest: Arc::new(ordo_api::attest::NoAttestation),
        page_key: PageKey::from_secret(b"host-versions-serving"),
        sync: Default::default(),
        live_streams: Default::default(),
        refine_limits: Default::default(),
        public: Default::default(),
    };
    Harness {
        app: router(state),
        pool,
        deployment,
        spaces,
    }
}

fn token(principal: &str) -> String {
    ordo_identity::mint(
        &TokenKey::from_secret(SECRET),
        &TokenSpec {
            principal: PrincipalId(principal.into()),
            expires: IStamp(NOW + 3_600),
            client: None,
            user_presence_at: None,
            capability: None,
            delegation: None,
            session: None,
        },
    )
}

async fn call(
    h: &Harness,
    method: Method,
    op: &str,
    space: &str,
    who: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(format!("/op/{op}"))
        .header("authorization", format!("Bearer {}", token(who)))
        .header("x-ordo-space", space);
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let resp = h
        .app
        .clone()
        .oneshot(req.body(body).unwrap())
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 22)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn create(h: &Harness, space: &str, who: &str, fields: Value) -> (u16, Value) {
    call(
        h,
        Method::POST,
        "std.memos.create",
        space,
        who,
        Some(fields),
    )
    .await
}

async fn list(h: &Harness, space: &str, who: &str) -> Vec<Value> {
    let (st, body) = call(h, Method::GET, "std.memos.list", space, who, None).await;
    assert_eq!(st, 200, "{space} reads its notes: {body}");
    body["rows"].as_array().cloned().unwrap_or_default()
}

/// **The done-when** (§4 row 3): one door, 2 tenants on 2 versions, and
/// neither is refused. Each is answered in its own version's shape.
#[tokio::test(flavor = "multi_thread")]
async fn two_tenants_on_two_versions_are_each_served_their_own() {
    let h = harness("ordo_vserve_two").await;
    h.deployment.note_pin(HERE, "v2", 1, 0);
    h.deployment.note_pin(TWIN, "v1", 1, 0);

    let (st, body) = create(
        &h,
        HERE,
        OWNER,
        json!({"owner": OWNER, "title": "here", "body": "v2 has it"}),
    )
    .await;
    assert_eq!(st, 200, "v2's tenant writes a body: {body}");
    let (st, body) = create(
        &h,
        TWIN,
        TWIN_OWNER,
        json!({"owner": TWIN_OWNER, "title": "twin"}),
    )
    .await;
    assert_eq!(st, 200, "v1's tenant writes, no refusal: {body}");

    let here = list(&h, HERE, OWNER).await;
    assert_eq!(here.len(), 1);
    assert_eq!(here[0]["body"], "v2 has it", "{here:?}");
    let twin = list(&h, TWIN, TWIN_OWNER).await;
    assert_eq!(twin.len(), 1);
    assert_eq!(twin[0]["title"], "twin");
    assert!(
        twin[0].get("body").is_none(),
        "the v1 tenant is answered in v1's shape, which has no body: {twin:?}"
    );

    // The op is the tenant's version's: v1's create takes no body.
    let (st, body) = create(
        &h,
        TWIN,
        TWIN_OWNER,
        json!({"owner": TWIN_OWNER, "title": "t", "body": "x"}),
    )
    .await;
    assert_eq!(st, 400, "v1's create has no `body`: {body}");
}

/// **The pin fence** (§1.3, ask 16): another node already wrote this
/// tenant under a newer pin, to another version. This node's write is
/// refused in the tenant's own database, the door reads the pin again and
/// writes once more **under the new version**, and the caller sees one
/// success.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_under_a_stale_pin_is_fenced_and_retried_on_the_new_pin() {
    let h = harness("ordo_vserve_fence").await;
    tenants::ensure_table(&h.pool).await.expect("$spaces");
    assert!(tenants::reserve(&h.pool, TWIN, TWIN, "dev:ada", 10, None)
        .await
        .expect("reserved"));
    tenants::activate(&h.pool, TWIN, 11).await.expect("active");
    let control = |version: &str, epoch: i64| {
        format!(
            "UPDATE \"$spaces\" SET \"version\" = '{version}', \"pin_epoch\" = {epoch} \
             WHERE \"$space\" = '{TWIN}'"
        )
    };
    let fence = |epoch: i64| {
        format!(
            "INSERT INTO \"$pin_fence\" (\"space\", \"epoch\") VALUES ('{TWIN}', {epoch}) \
             ON CONFLICT (\"space\") DO UPDATE SET \"epoch\" = EXCLUDED.\"epoch\""
        )
    };
    h.pool
        .rows(&control("v2", 7))
        .await
        .expect("the control database says v2 at epoch 7");
    h.pool
        .rows(&fence(7))
        .await
        .expect("another node wrote under epoch 7");
    // This node still holds v1 at epoch 3.
    h.deployment.note_pin(TWIN, "v1", 3, 0);

    let (st, body) = call(
        &h,
        Method::POST,
        "jot",
        TWIN,
        TWIN_OWNER,
        Some(json!({"owner": TWIN_OWNER, "title": "t"})),
    )
    .await;
    assert_eq!(st, 200, "the caller sees nothing of the stale pin: {body}");
    assert_eq!(
        h.deployment.pin_of(TWIN),
        Some(("v2".to_string(), 7)),
        "the door read the pin again"
    );
    let rows = list(&h, TWIN, TWIN_OWNER).await;
    assert_eq!(rows.len(), 1, "written once: {rows:?}");
    assert_eq!(
        rows[0]["body"], "from v2",
        "the retry ran v2's op, not v1's: {rows:?}"
    );

    // **The retry passes the door again** when the new version declares
    // the op differently: v1's create has no `body`, v2's does. The door
    // bound and checked v1's, so nothing is written and the caller retries.
    h.pool.rows(&control("v2", 9)).await.expect("v2 at 9");
    h.pool.rows(&fence(9)).await.expect("fence at 9");
    h.deployment.note_pin(TWIN, "v1", 8, 0);
    let (st, body) = create(
        &h,
        TWIN,
        TWIN_OWNER,
        json!({"owner": TWIN_OWNER, "title": "u"}),
    )
    .await;
    assert_eq!(st, 503, "{body}");
    assert_eq!(body["error"]["code"], "server_busy", "{body}");
    assert_eq!(list(&h, TWIN, TWIN_OWNER).await.len(), 1, "nothing written");
    assert_eq!(h.deployment.pin_of(TWIN), Some(("v2".to_string(), 9)));
    let (st, body) = create(
        &h,
        TWIN,
        TWIN_OWNER,
        json!({"owner": TWIN_OWNER, "title": "u", "body": "b"}),
    )
    .await;
    assert_eq!(st, 200, "the caller's retry lands under v2: {body}");

    // A node ahead of the fence raises it, in the write's transaction.
    h.deployment.note_pin(TWIN, "v2", 11, 0);
    let (st, body) = create(
        &h,
        TWIN,
        TWIN_OWNER,
        json!({"owner": TWIN_OWNER, "title": "w"}),
    )
    .await;
    assert_eq!(st, 200, "{body}");
    let fence = h
        .pool
        .rows(&format!(
            "SELECT \"epoch\" FROM \"$pin_fence\" WHERE \"space\" = '{TWIN}'"
        ))
        .await
        .expect("fence");
    assert_eq!(fence[0][0].as_deref(), Some("11"));
}

/// **An activation this node has not swapped to yet** (review,
/// 2026-11-05). The registry's active version moved every pin, and this
/// node is still compiling it. A tenant is served the version it was
/// pinned to before, under that pin's epoch, so once a node that has
/// swapped writes under the new epoch, this node's writes are fenced.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_still_loading_an_activation_serves_the_old_pin_under_its_old_epoch() {
    let h = harness("ordo_vserve_following").await;
    // TWIN was on v1 (beside the active v2); the activation names v9,
    // which this node has not loaded.
    h.deployment.note_pin(TWIN, "v1", 3, 0);
    h.deployment.follow(Some("v9".into()));
    h.deployment.note_pin(TWIN, "v9", 4, 0);
    let (loaded, epoch) = h.deployment.for_space(TWIN).expect("served");
    assert_eq!(
        (loaded.version.as_str(), epoch),
        ("v1", Some(3)),
        "the version and epoch it held before, not the active v2 under the new epoch"
    );
    assert!(
        h.deployment.retain_pinned().is_empty(),
        "v1 stays loaded while its tenant waits for the swap"
    );
    // A tenant this node held no earlier pin for waits for the swap.
    h.deployment.note_pin(HERE, "v9", 4, 0);
    assert!(h.deployment.for_space(HERE).is_err());

    let (st, body) = create(
        &h,
        TWIN,
        TWIN_OWNER,
        json!({"owner": TWIN_OWNER, "title": "before"}),
    )
    .await;
    assert_eq!(st, 200, "no node wrote under the new epoch yet: {body}");

    // A node that swapped writes under epoch 4: old code no longer writes.
    h.pool
        .rows(&format!(
            "UPDATE \"$pin_fence\" SET \"epoch\" = 4 WHERE \"space\" = '{TWIN}'"
        ))
        .await
        .expect("fence raised");
    let (st, body) = create(
        &h,
        TWIN,
        TWIN_OWNER,
        json!({"owner": TWIN_OWNER, "title": "after"}),
    )
    .await;
    assert_eq!(st, 503, "{body}");
    assert_eq!(body["error"]["code"], "server_busy", "{body}");
    assert_eq!(list(&h, TWIN, TWIN_OWNER).await.len(), 1, "nothing written");
}

/// **A whole read racing the stream** (review, 2026-11-05): the reconcile
/// tick reads every pin while the nudge's tail takes a newer move and
/// loads its version. The whole read lands last and must not move that
/// pin back, move the read position back, or drop the version.
#[tokio::test(flavor = "multi_thread")]
async fn a_whole_read_racing_the_stream_never_moves_a_pin_back() {
    let (pool, c) = registry_db("ordo_vserve_race").await;
    tenant(&pool, "spc_a").await;
    apply(&pool, V010).await;
    apply(&pool, V020).await;
    let (d, stream) = node(&pool, &c).await;
    stream.reload().await.expect("boot read");

    // The tick begins: it takes the pins, then reads the database.
    let before = d.pins();
    let (rows, seq) = Versions::on(&pool).all_pins().await.expect("whole read");
    // The nudge lands meanwhile.
    let moved = Versions::on(&pool)
        .pin("spc_a", "#1", "deployment-owner:ada", 50)
        .await
        .expect("pinned");
    let tail = stream.tail().await.expect("tail");
    assert_eq!(tail.loaded, vec!["0.1.0".to_string()], "{tail:?}");
    let read_to = d.pins().seq;
    assert!(read_to > seq);

    // The tick takes its read last.
    let mut read = PinMap {
        seq,
        ..PinMap::default()
    };
    for (space, version, epoch) in rows {
        read.by_space.insert(space, (version, epoch));
    }
    d.replace_pins(read, &before);
    assert_eq!(
        d.pin_of("spc_a"),
        Some(("0.1.0".to_string(), moved.epoch)),
        "the newer pin stands"
    );
    assert_eq!(d.pins().seq, read_to, "the read position never moves back");
    assert!(d.retain_pinned().is_empty(), "0.1.0 stays loaded");
    assert_eq!(d.for_space("spc_a").expect("served").0.version, "0.1.0");
}

/// **The own space's first pin, made by another node** (a direct run of a
/// step that converts amounts): this node never read it. The write is
/// refused in the database, the door reads the own space's pin and writes
/// once more, and the caller sees one success.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_with_no_own_pin_reads_it_when_a_write_is_fenced() {
    let h = harness("ordo_vserve_own_fence").await;
    for sql in [
        "CREATE TABLE \"$own_pin\" (\"space\" text PRIMARY KEY, \"version\" text NOT NULL, \
         \"epoch\" bigint NOT NULL)"
            .to_string(),
        format!("INSERT INTO \"$own_pin\" VALUES ('{HERE}', 'v2', 1)"),
        format!("INSERT INTO \"$pin_fence\" (\"space\", \"epoch\") VALUES ('{HERE}', 1)"),
    ] {
        h.pool.rows(&sql).await.expect("another node's pin");
    }
    assert_eq!(h.deployment.for_space(HERE).expect("served").1, None);
    let (st, body) = create(&h, HERE, OWNER, json!({"owner": OWNER, "title": "here"})).await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(h.deployment.pin_of(HERE), Some(("v2".to_string(), 1)));
    assert_eq!(list(&h, HERE, OWNER).await.len(), 1, "written once");
}

/// **While a step raised the fence and the pin has not moved**, a node reads
/// the pin again once for that fence and not on every refusal. A pin the
/// stream brings is used at once, and a newer fence is asked about again.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_reads_the_pin_again_once_per_fence() {
    let h = harness("ordo_vserve_fence_once").await;
    let sql = |s: String| {
        let pool = h.pool.clone();
        async move { pool.rows(&s).await.expect("another node's act") }
    };
    sql(
        "CREATE TABLE \"$own_pin\" (\"space\" text PRIMARY KEY, \"version\" text NOT NULL, \
         \"epoch\" bigint NOT NULL)"
            .into(),
    )
    .await;
    sql(format!(
        "INSERT INTO \"$pin_fence\" (\"space\", \"epoch\") VALUES ('{HERE}', 1)"
    ))
    .await;
    let add = || create(&h, HERE, OWNER, json!({"owner": OWNER, "title": "here"}));
    let (st, body) = add().await;
    assert_eq!(st, 503, "{body}");
    // Not read again: the pin this node could read now is not taken.
    sql(format!(
        "INSERT INTO \"$own_pin\" VALUES ('{HERE}', 'v2', 1)"
    ))
    .await;
    let (st, body) = add().await;
    assert_eq!(st, 503, "{body}");
    assert_eq!(h.deployment.pin_of(HERE), None);
    // The pin stream brings it.
    h.deployment.note_pin(HERE, "v2", 1, 0);
    let (st, body) = add().await;
    assert_eq!(st, 200, "{body}");
    // The next move is asked about again.
    sql("UPDATE \"$own_pin\" SET \"epoch\" = 2".into()).await;
    sql("UPDATE \"$pin_fence\" SET \"epoch\" = 2".into()).await;
    let (st, body) = add().await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(h.deployment.pin_of(HERE), Some(("v2".to_string(), 2)));
}

/// The fence at the executor: a write under an older epoch is refused as
/// `PinMoved`, typed, retryable, and writes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn the_fence_refuses_an_older_epoch_with_a_typed_error() {
    let h = harness("ordo_vserve_fence_typed").await;
    h.pool
        .rows(&format!(
            "INSERT INTO \"$pin_fence\" (\"space\", \"epoch\") VALUES ('{TWIN}', 5)"
        ))
        .await
        .expect("fence");
    let bound = h.spaces.resolve(TWIN).await.expect("resolves");
    let stale = bound
        .view
        .exec
        .pool
        .for_space(&ordo_crypto::SpaceId(TWIN.into()))
        .with_pin_epoch(4);
    let exec = ordo_exec::Executor {
        pool: stale,
        ..clone_exec(&bound.view.exec)
    };
    let f = bound.view.fixture.clone();
    let err = exec
        .platform_write(bound.log.clone(), move |db, log| {
            f.run_write_on(
                db,
                log,
                &format!("std.memos.create($owner: \"{TWIN_OWNER}\", $title: \"x\")"),
                Some(TWIN_OWNER),
            )
        })
        .await
        .expect_err("refused");
    let pe = err.pool_error().expect("a pool error");
    assert!(
        matches!(
            pe,
            ordo_exec::PoolError::PinMoved {
                held: Some(4),
                fence: 5,
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(pe.class(), ordo_exec::FaultClass::Retryable);
    assert!(err.to_string().contains("pin_moved"), "{err}");
}

fn clone_exec(e: &ordo_exec::Executor) -> ordo_exec::Executor {
    ordo_exec::Executor {
        pool: e.pool.clone(),
        schema: e.schema.clone(),
        registry: e.registry.clone(),
        keys: e.keys.clone(),
        space: e.space.clone(),
    }
}

/// A tenant pinned to a version this node has not loaded is closed for a
/// moment, with no version named to the caller. No request loads it.
#[tokio::test(flavor = "multi_thread")]
async fn a_pin_to_a_version_not_loaded_closes_the_tenant_and_loads_nothing() {
    let h = harness("ordo_vserve_unserved").await;
    h.deployment.note_pin(TWIN, "v9", 1, 0);
    let (st, body) = call(&h, Method::GET, "std.memos.list", TWIN, TWIN_OWNER, None).await;
    assert_eq!(st, 503, "{body}");
    assert_eq!(body["error"]["code"], "space_unavailable", "{body}");
    assert!(
        !body.to_string().contains("v9"),
        "the caller learns no version: {body}"
    );
    assert!(
        h.deployment.loaded("v9").is_none(),
        "a request never loads a version"
    );
    // The other tenant is served on.
    assert_eq!(list(&h, HERE, OWNER).await.len(), 0);
}

/// **The shape fingerprint** (§1.4 step 6): a tenant pinned to a version
/// its database does not hold the shape of is closed, and the reason the
/// deployment owner reads names what is missing and the fix.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_not_in_its_versions_shape_is_closed_naming_the_fix() {
    let h = harness("ordo_vserve_unfit").await;
    let f3 = Fixture::from_source(&format!("{FIXTURE}\n{NOTES_V3}"), SEED).expect("v3");
    let keys = h.deployment.current().fixture.keys.clone();
    let v3 = deploy::verify_embedded_pinned(
        f3,
        &h.pool,
        &cfg("ordo_vserve_unfit"),
        keys,
        ordo_conformance::fixture_space(),
        "v3",
    )
    .await
    .expect("v3 gates in its shadow");
    h.deployment.install(v3);
    h.deployment.note_pin(TWIN, "v3", 1, 0);
    let (st, body) = call(&h, Method::GET, "std.memos.list", TWIN, TWIN_OWNER, None).await;
    assert_eq!(st, 503, "{body}");
    assert!(
        !body.to_string().contains("tags"),
        "plain to the caller: {body}"
    );
    let why = h
        .spaces
        .quarantined()
        .into_iter()
        .find(|(s, _)| s == TWIN)
        .map(|(_, w)| w)
        .expect("held, with a reason");
    assert!(why.contains("`v3`") && why.contains("tags"), "{why}");
    assert!(
        why.contains("ordo versions pin"),
        "the reason names the fix: {why}"
    );
}

/// **A restored tenant is served the restored shape with no restart**
/// (audit fix, 2026-11-30). The twin is pinned to v3 while its database
/// holds `tags`, so this node caches its fit. Its database is restored to
/// one without `tags`, and the pin follows the data to v1, a new epoch: it
/// is served on v1. Pinned to v3 again, a new epoch, it is closed naming
/// `tags`, as if the node had never seen it fit.
///
/// A regression looks like the twin served on v3 after the restore: the
/// node kept the fit it learned before, with no table for `tags`.
#[tokio::test(flavor = "multi_thread")]
async fn a_restored_tenant_is_served_the_restored_shape_with_no_restart() {
    let db = "ordo_vserve_restored";
    let h = harness(db).await;
    let f3 = Fixture::from_source(&format!("{FIXTURE}\n{NOTES_V3}"), SEED).expect("v3");
    let tags = ordo_schema::ddl::create_table(f3.schema.native("tags").expect("tags"))
        .expect("the tags table");
    let keys = h.deployment.current().fixture.keys.clone();
    let v3 = deploy::verify_embedded_pinned(
        f3,
        &h.pool,
        &cfg(db),
        keys,
        ordo_conformance::fixture_space(),
        "v3",
    )
    .await
    .expect("v3 gates in its shadow");
    h.deployment.install(v3);
    let pg = Pg::named(db);
    pg.exec(&tags).expect("the twin's database holds tags");
    h.deployment.note_pin(TWIN, "v3", 1, 0);
    assert_eq!(list(&h, TWIN, TWIN_OWNER).await.len(), 0, "served on v3");

    // The restore: the database no longer holds `tags`, and the pin
    // follows the data to v1 under a new epoch, as `restore_pin` moves it
    // and the pin stream brings it here.
    pg.exec("DROP TABLE tags").expect("restored without tags");
    h.deployment.note_pin(TWIN, "v1", 2, 0);
    assert_eq!(list(&h, TWIN, TWIN_OWNER).await.len(), 0, "served on v1");

    // Pinned to v3 again: the fit is asked again, and refused by name.
    h.deployment.note_pin(TWIN, "v3", 3, 0);
    let (st, body) = call(&h, Method::GET, "std.memos.list", TWIN, TWIN_OWNER, None).await;
    assert_eq!(st, 503, "the node kept a fit the restore took: {body}");
    let why = h
        .spaces
        .quarantined()
        .into_iter()
        .find(|(s, _)| s == TWIN)
        .map(|(_, w)| w)
        .expect("held, with a reason");
    assert!(why.contains("`v3`") && why.contains("tags"), "{why}");
}

// ── the pin stream, over a real registry ─────────────────────────────────

const V010: &str = "domain tasks @ 0.1.0

entity task {
  title: text
  done:  bool
}

op openTasks unbounded =
  task[title, done]
";

const V020: &str = "domain tasks @ 0.2.0

entity task {
  title: text
  done:  bool
  due:   int?
}

op openTasks unbounded =
  task[title, done]
";

const V030: &str = "domain tasks @ 0.3.0

entity task {
  title: text
  done:  bool
  due:   int?
  note:  text?
}

op openTasks unbounded =
  task[title, done]
";

async fn registry_db(stem: &str) -> (Pool, PoolConfig) {
    let pg = Pg::scoped(stem);
    let c = PoolConfig {
        db: pg.db.clone(),
        size: 4,
        ..PoolConfig::from_env()
    };
    let pool = Pool::connect(c.clone()).await.expect("a pool");
    tenants::ensure_table(&pool).await.expect("$spaces");
    (pool, c)
}

async fn apply(pool: &Pool, source: &str) {
    let program = Program::compile(source).expect("compiles");
    run_all_at_once(
        pool,
        &SinglePool::new(pool.clone()),
        &program,
        vec![],
        "dev:ada",
        "t",
        true,
    )
    .await
    .expect("applies");
}

async fn tenant(pool: &Pool, id: &str) {
    assert!(tenants::reserve(pool, id, id, "dev:ada", 10, None)
        .await
        .expect("reserved"));
    tenants::activate(pool, id, 11).await.expect("active");
}

/// A node over the registry, booted on the active version.
async fn node(
    pool: &Pool,
    c: &PoolConfig,
) -> (Arc<Deployment>, Arc<ordo_host::pin_stream::PinStream>) {
    let keys = Fixture::from_source("", "").expect("empty").keys.clone();
    let space = ordo_conformance::fixture_space();
    let active = deploy::load_active(pool, c, keys.clone(), space.clone())
        .await
        .expect("loads");
    let d = Deployment::boot(active);
    let s = ordo_host::pin_stream::PinStream::new(d.clone(), pool.clone(), c.clone(), keys, space);
    // These tests watch a version drop the moment no pin names it, so
    // `versions.min_residency` is 0 here (its default keeps it 10 minutes).
    Versions::on(pool)
        .set_setting(
            ordo_host::versions::VersionSetting::MinResidency,
            Some("0"),
            "dev:ada",
            "tests drop a version at once",
            12,
        )
        .await
        .expect("min_residency 0");
    (d, s)
}

/// **The pin stream** (ask 17): a pin moved on one tenant reaches the node
/// by the stream, the node loads that version beside the active one, and
/// drops it once an activation moves every pin off it.
#[tokio::test(flavor = "multi_thread")]
async fn a_pin_reaches_a_node_by_the_stream_and_loads_its_version() {
    let (pool, c) = registry_db("ordo_vserve_stream").await;
    tenant(&pool, "spc_a").await;
    tenant(&pool, "spc_b").await;
    apply(&pool, V010).await;
    apply(&pool, V020).await;
    let (d, stream) = node(&pool, &c).await;
    let boot = stream.reload().await.expect("whole read");
    assert!(
        boot.loaded.is_empty(),
        "every tenant is on the active version: {boot:?}"
    );
    assert_eq!(d.pin_of("spc_a").map(|p| p.0), Some("0.2.0".into()));

    let moved = Versions::on(&pool)
        .pin("spc_a", "#1", "deployment-owner:ada", 50)
        .await
        .expect("pinned");
    assert_eq!(
        (moved.from.as_deref(), moved.to.as_str()),
        (Some("0.2.0"), "0.1.0")
    );
    let read = stream.tail().await.expect("tail");
    assert_eq!(read.moved, vec!["spc_a".to_string()]);
    assert_eq!(read.loaded, vec!["0.1.0".to_string()], "{read:?}");
    let (loaded, epoch) = d.for_space("spc_a").expect("served");
    assert_eq!(loaded.version, "0.1.0");
    assert_eq!(Some(epoch.unwrap()), Some(moved.epoch));
    assert_eq!(d.for_space("spc_b").expect("served").0.version, "0.2.0");
    let last = Versions::on(&pool)
        .pin_history("spc_a")
        .await
        .expect("history");
    assert_eq!(last.last().map(|c| c.cause.as_str()), Some("pin"));
    assert!(
        stream.tail().await.expect("again").moved.is_empty(),
        "read once"
    );

    // An activation moves every pin. Until this node swaps to it, spc_a is
    // served 0.1.0, the version it held before; once it has, the node
    // drops the version no pin names.
    apply(&pool, V030).await;
    let read = stream.reload().await.expect("whole read");
    assert!(read.dropped.is_empty(), "{read:?}");
    assert_eq!(d.for_space("spc_a").expect("served").0.version, "0.1.0");
    let keys = Fixture::from_source("", "").expect("empty").keys.clone();
    let v3 = deploy::load_active(&pool, &c, keys, ordo_conformance::fixture_space())
        .await
        .expect("loads");
    assert!(matches!(d.swap(v3), Swapped::Installed { .. }));
    assert!(d.loaded("0.1.0").is_none(), "dropped once the swap lands");
    assert!(d.loaded("0.2.0").is_none(), "{:?}", d.served_versions());
    assert_eq!(d.for_space("spc_a").expect("served").0.version, "0.3.0");
}

/// **`versions.new_tenant` reaches every node by the stream** (stored in
/// Ordo since 2026-11-05): a change nudges the pin channel, the next read
/// takes it, loads the version it names and keeps it while it is named.
/// Nodes read one value, so none can disagree.
#[tokio::test(flavor = "multi_thread")]
async fn the_new_tenant_setting_reaches_a_node_by_the_stream() {
    let (pool, c) = registry_db("ordo_vserve_new_tenant").await;
    tenant(&pool, "spc_a").await;
    apply(&pool, V010).await;
    apply(&pool, V020).await;
    let (d, stream) = node(&pool, &c).await;
    let (d2, stream2) = node(&pool, &c).await;
    assert_eq!(stream.reload().await.expect("boot").new_tenant, None);
    assert_eq!(d.new_tenant(), None);

    Versions::on(&pool)
        .set_setting(
            ordo_host::versions::VersionSetting::NewTenant,
            Some("#1"),
            "deployment-owner:ada",
            "beta",
            60,
        )
        .await
        .expect("set");
    for (d, stream) in [(&d, &stream), (&d2, &stream2)] {
        let read = stream.tail().await.expect("tail");
        assert_eq!(read.new_tenant, Some(Some("0.1.0".to_string())), "{read:?}");
        assert_eq!(read.loaded, vec!["0.1.0".to_string()], "{read:?}");
        assert_eq!(d.new_tenant().as_deref(), Some("0.1.0"));
        assert!(d.loaded("0.1.0").is_some(), "kept loaded for new tenants");
    }
    assert_eq!(
        stream.reload().await.expect("again").new_tenant,
        None,
        "read once"
    );

    Versions::on(&pool)
        .set_setting(
            ordo_host::versions::VersionSetting::NewTenant,
            None,
            "deployment-owner:ada",
            "ga",
            61,
        )
        .await
        .expect("cleared");
    let read = stream.tail().await.expect("tail");
    assert_eq!(read.new_tenant, Some(None), "{read:?}");
    assert_eq!(read.dropped, vec!["0.1.0".to_string()], "{read:?}");
    assert_eq!(d.new_tenant(), None);
}

/// The move's refusals: a revoked version, and a tenant there is none of.
#[tokio::test(flavor = "multi_thread")]
async fn a_pin_to_a_revoked_version_or_no_tenant_is_refused() {
    let (pool, _) = registry_db("ordo_vserve_refuse").await;
    tenant(&pool, "spc_a").await;
    apply(&pool, V010).await;
    apply(&pool, V020).await;
    let v = Versions::on(&pool);
    v.revoke("0.1.0", "a flaw", None, "deployment-owner:ada", 40)
        .await
        .expect("revoked");
    let e = v
        .pin("spc_a", "0.1.0", "deployment-owner:ada", 50)
        .await
        .expect_err("refused");
    assert!(matches!(e, VersionRefusal::Revoked { .. }), "{e}");
    assert!(e.to_string().contains("ordo versions unrevoke"), "{e}");
    let e = v
        .pin("spc_none", "0.2.0", "deployment-owner:ada", 50)
        .await
        .expect_err("refused");
    assert!(matches!(e, VersionRefusal::NoTenant { .. }), "{e}");
    assert!(e.to_string().contains("ordo fleet --host"), "{e}");
}

/// **Which moves wait for a maintenance window** (audit 2026-11-05): only
/// a move off a revoked version. A window set for every tenant, in the
/// future, holds nothing back: an activation and a pin move the tenant at
/// once. A tenant left on a version revoked while it was not active stays
/// there until its window or a demand (`versions_moves.rs`).
#[tokio::test(flavor = "multi_thread")]
async fn no_move_waits_for_a_window_yet_and_a_revoked_versions_tenant_stays() {
    let (pool, _) = registry_db("ordo_vserve_windows").await;
    tenant(&pool, "spc_a").await;
    tenant(&pool, "spc_b").await;
    apply(&pool, V010).await;
    ordo_host::windows::Windows::on(&pool)
        .set(
            &ordo_host::windows::WindowSpec {
                id: None,
                target: ordo_host::windows::Target::All,
                schedule: ordo_host::windows::Schedule::Range {
                    start: 4_000_000_000,
                    end: 4_000_003_600,
                },
                message: "later".into(),
            },
            "deployment-owner:ada",
            1_000,
        )
        .await
        .expect("a window, far ahead");
    apply(&pool, V020).await;
    let v = Versions::on(&pool);
    let on = |p: Option<ordo_host::versions::Pin>| p.and_then(|p| p.version);
    assert_eq!(
        on(v.pin_of("spc_a").await.unwrap()),
        Some("0.2.0".into()),
        "an activation moves at once"
    );
    v.pin("spc_b", "0.1.0", "deployment-owner:ada", 60)
        .await
        .expect("pinned");
    assert_eq!(
        on(v.pin_of("spc_b").await.unwrap()),
        Some("0.1.0".into()),
        "a pin moves at once"
    );
    v.revoke("0.1.0", "a flaw", None, "deployment-owner:ada", 70)
        .await
        .expect("revoked");
    assert_eq!(
        on(v.pin_of("spc_b").await.unwrap()),
        Some("0.1.0".into()),
        "a tenant on a revoked version stays until its move lands (session 2)"
    );
}

/// Store one version setting, as `ordo versions set` does.
async fn set_version_setting(
    pool: &Pool,
    setting: ordo_host::versions::VersionSetting,
    value: &str,
) {
    Versions::on(pool)
        .set_setting(setting, Some(value), "dev:ada", "the test", 90)
        .await
        .expect("set");
}

/// A node with a status, so a refused load is said with why.
fn stream_of(
    d: &Arc<Deployment>,
    pool: &Pool,
    c: &PoolConfig,
) -> Arc<ordo_host::pin_stream::PinStream> {
    let keys = Fixture::from_source("", "").expect("empty").keys.clone();
    let status = ordo_host::node_status::NodeStatus::new(
        pool.clone(),
        "max-loaded-node".into(),
        std::time::Duration::from_secs(5),
    );
    ordo_host::pin_stream::PinStream::with_status(
        d.clone(),
        pool.clone(),
        c.clone(),
        keys,
        ordo_conformance::fixture_space(),
        status,
    )
}

/// **`versions.max_loaded` at 1, with nothing idle to push out**
/// (owner, 2026-11-25): the node holds only the active version, so the
/// next load is refused, naming the setting and the command, and the
/// tenant pinned to it stays closed.
#[tokio::test(flavor = "multi_thread")]
async fn a_load_past_max_loaded_with_none_idle_is_refused_naming_the_setting() {
    use ordo_host::versions::VersionSetting;
    let (pool, c) = registry_db("ordo_vserve_max_loaded").await;
    tenant(&pool, "spc_a").await;
    apply(&pool, V010).await;
    apply(&pool, V020).await;
    let (d, _) = node(&pool, &c).await;
    let stream = stream_of(&d, &pool, &c);
    set_version_setting(&pool, VersionSetting::MaxLoaded, "1").await;
    Versions::on(&pool)
        .pin("spc_a", "0.1.0", "deployment-owner:ada", 50)
        .await
        .expect("pinned");
    let read = stream.tail().await.expect("tail");
    assert!(read.loaded.is_empty(), "{read:?}");
    let (version, why) = read.refused.first().expect("refused");
    assert_eq!(version, "0.1.0");
    assert!(
        why.contains("versions.max_loaded")
            && why.contains("ordo versions set max-loaded")
            && why.contains("none beside the active one is idle"),
        "{why}"
    );
    assert!(d.for_space("spc_a").is_err(), "closed, not served another");
}

/// **`versions.at_capacity`** (owner, 2026-11-25): at `versions.max_loaded`
/// 2, a third version pushes out the least used idle one by default. The
/// tenant on the version pushed out is closed on this node until a
/// signed-in request wakes it; nothing loads it again by itself. With
/// `refuse`, the third is refused instead, naming both settings, and the
/// loaded one stays.
#[tokio::test(flavor = "multi_thread")]
async fn at_max_loaded_the_least_used_idle_version_is_pushed_out_unless_set_to_refuse() {
    use ordo_host::versions::VersionSetting;
    let (pool, c) = registry_db("ordo_vserve_at_capacity").await;
    for t in ["spc_a", "spc_b", "spc_c"] {
        tenant(&pool, t).await;
    }
    apply(&pool, V010).await;
    apply(&pool, V020).await;
    apply(&pool, V030).await;
    let (d, _) = node(&pool, &c).await;
    let stream = stream_of(&d, &pool, &c);
    set_version_setting(&pool, VersionSetting::MaxLoaded, "2").await;
    let v = Versions::on(&pool);
    v.pin("spc_a", "0.1.0", "deployment-owner:ada", 50)
        .await
        .expect("pinned");
    let read = stream.tail().await.expect("tail");
    assert_eq!(read.loaded, vec!["0.1.0".to_string()], "{read:?}");

    // The default, `evict-idle`: 0.1.0 makes room for 0.2.0.
    v.pin("spc_b", "0.2.0", "deployment-owner:ada", 51)
        .await
        .expect("pinned");
    let read = stream.tail().await.expect("tail");
    assert_eq!(read.loaded, vec!["0.2.0".to_string()], "{read:?}");
    assert_eq!(
        read.pushed_out,
        vec![("0.1.0".to_string(), "0.2.0".to_string())],
        "{read:?}"
    );
    assert!(d.loaded("0.1.0").is_none());
    assert_eq!(d.evicted(), vec!["0.1.0".to_string()]);
    assert!(d.for_space("spc_b").is_ok(), "0.2.0 serves its tenant");
    assert!(
        ordo_host::pin_stream::log_lines(&read)
            .iter()
            .any(|l| l.contains("to make room for 0.2.0") && l.contains("versions.max_loaded")),
        "{read:?}"
    );
    // Not loaded again by a read with no request behind it.
    let read = stream.tail().await.expect("tail");
    assert!(read.loaded.is_empty(), "{read:?}");

    // `refuse`: a request wakes 0.1.0, and its load is refused rather
    // than pushing 0.2.0 out.
    set_version_setting(&pool, VersionSetting::AtCapacity, "refuse").await;
    assert!(d.wake("0.1.0"));
    let read = stream.tail().await.expect("tail");
    assert!(
        read.loaded.is_empty() && read.pushed_out.is_empty(),
        "{read:?}"
    );
    let (version, why) = read.refused.first().expect("refused");
    assert_eq!(version, "0.1.0");
    assert!(
        why.contains("versions.max_loaded")
            && why.contains("versions.at_capacity")
            && why.contains("ordo versions set at-capacity evict-idle"),
        "{why}"
    );
    assert!(d.loaded("0.2.0").is_some(), "the loaded one stays");
}

/// **The residency settings refuse a bad value by name**, and the node
/// takes a good one with the pins: `versions.memory_budget` bounds the
/// per-space views a node keeps, and `versions.max_concurrent_loads`
/// reaches the node's guards.
#[tokio::test(flavor = "multi_thread")]
async fn the_residency_settings_refuse_a_bad_value_and_the_node_takes_a_good_one() {
    use ordo_host::versions::VersionSetting;
    let (pool, c) = registry_db("ordo_vserve_residency_settings").await;
    apply(&pool, V010).await;
    let (d, stream) = node(&pool, &c).await;
    for (setting, bad, command) in [
        (
            VersionSetting::MaxLoaded,
            "0",
            "ordo versions set max-loaded",
        ),
        (
            VersionSetting::MaxLoaded,
            "lots",
            "ordo versions set max-loaded",
        ),
        (
            VersionSetting::MemoryBudget,
            "1KB",
            "ordo versions set memory-budget",
        ),
        (
            VersionSetting::MaxConcurrentLoads,
            "99",
            "ordo versions set max-concurrent-loads",
        ),
        (
            VersionSetting::AtCapacity,
            "maybe",
            "ordo versions set at-capacity",
        ),
        (
            VersionSetting::WakeWait,
            "1h",
            "ordo versions set wake-wait",
        ),
    ] {
        let e = Versions::on(&pool)
            .set_setting(setting, Some(bad), "dev:ada", "t", 91)
            .await
            .expect_err("refused");
        assert!(matches!(e, VersionRefusal::Guard { .. }), "{e:?}");
        let text = e.to_string();
        assert!(
            text.contains(setting.name()) && text.contains(command),
            "{text}"
        );
    }

    // Six views on the active version, under the default budget: kept.
    let live = d.current();
    for n in 0..6 {
        let _ = live.in_space(&format!("spc_{n}"), pool.clone());
    }
    stream.tail().await.expect("tail");
    assert_eq!(live.view_count(), 6, "512MB keeps them");
    // 1MB is 4 views of 256KB: the 2 least recently used go.
    set_version_setting(&pool, VersionSetting::MemoryBudget, "1MB").await;
    set_version_setting(&pool, VersionSetting::MaxConcurrentLoads, "3").await;
    stream.tail().await.expect("tail");
    assert_eq!(live.view_count(), 4, "versions.memory_budget 1MB keeps 4");
    assert_eq!(d.guards().max_loads, 3);
    assert_eq!(d.guards().memory_budget, 1024 * 1024);
}

/// `apply_op::run_program` with `rollout.strategy` set to `all` first. With
/// it unset, a deployment that is not dev rolls an apply out a batch at a
/// time (ruled 2026-11-25); these tests apply and expect every tenant on
/// the new version at once.
async fn run_all_at_once(
    pool: &ordo_exec::Pool,
    pools: &dyn ordo_exec::route::PoolResolver,
    program: &ordo_host::schema_apply::Program,
    notes: Vec<String>,
    actor: &str,
    op: &str,
    activate: bool,
) -> Result<ordo_host::apply_op::Report, ordo_host::apply_op::ApplyRefused> {
    ordo_host::rollouts::Rollouts::on(pool)
        .set_setting(
            "rollout.strategy",
            Some("all"),
            "test",
            "every tenant at once",
            0,
        )
        .await
        .expect("rollout.strategy all");
    ordo_host::apply_op::run_program(pool, pools, program, notes, actor, op, activate).await
}
