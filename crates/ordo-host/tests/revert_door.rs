//! `std.deployment.revertGroup` and `std.deployment.planRevert`, what `ordo
//! revert` calls, through the real door against real Postgres (owner,
//! 2026-12-29: the deployment owner runs a revert through the door, recorded
//! under their own name):
//!
//! - the deployment owner alone reverts, by the door's own checks;
//! - the tenant's write guards are asked about the member named in `$as`,
//!   and the log and the security stream name the caller;
//! - a sealed value comes back, because the server holds the keys;
//! - a paused tenant, one whose data is being changed, and a node with an
//!   old pin write nothing.
//!
//! What the command prints is `ordo-cli/tests/operator.rs`.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ordo_api::{router, ApiState, MemoryBus, MemoryReplayCache, PageKey};
use ordo_commandlog::{Actor, CorrelationId, SpaceId, Timestamp};
use ordo_conformance::{Fixture, Pg, RunOnPsql};
use ordo_exec::undo;
use ordo_host::command_log_ops::{CommandLogOps, PLAN_REVERT, REVERT_ACT, REVERT_GROUP};
use ordo_host::grants::PgGrantRegistry;
use ordo_host::pause::PausePolicy;
use ordo_host::pause_state::PauseRecord;
use ordo_host::platform_ops::{self, PlatformExecutor, PlatformOps};
use ordo_host::presence::PresencePolicy;
use ordo_host::spaces::Spaces;
use ordo_host::{tenants, FixtureExecutor};
use ordo_identity::principal::{GrantId, PrincipalId, SpaceId as ISpace, Timestamp as IStamp};
use ordo_identity::{AccessEngine, CapabilityGrant, TokenKey, TokenSpec};
use ordo_secevent::Recorder;
use serde_json::{json, Value};
use tower::util::ServiceExt;

const NOW: u64 = 1_000_000;
const SECRET: &[u8] = b"revert-door-test-secret";
const HOME: &str = "home";
/// The deployment owner: an owner of the deployment's own space, and no
/// member of the tenant.
const DEPLOYMENT_OWNER: &str = "dep_owner";
const MANAGER: &str = "dep_manager";
/// The conformance seed's owner of the tenant.
const TENANT_OWNER: &str = "mem_o";
/// Members of the tenant: this one may write `task_1`, the other may not.
const WRITER: &str = "mem_1";
const READER: &str = "mem_2";

struct Harness {
    state: ApiState,
    engine: Arc<AccessEngine>,
    spaces: Arc<Spaces>,
    pool: ordo_exec::Pool,
    stream: Arc<Recorder>,
    tenant: String,
}

async fn harness(db: &str) -> Harness {
    let f = Arc::new(Fixture::load().expect("fixture"));
    let pg = Pg::named(db);
    f.reset(&pg).expect("seeded");
    let pool = ordo_exec::Pool::connect(ordo_exec::PoolConfig {
        db: db.to_string(),
        size: 3,
        ..ordo_exec::PoolConfig::from_env()
    })
    .await
    .expect("pool");
    pool.ensure_platform_tables().await.expect("tables");
    // A run before this one left its log.
    pool.rows("DELETE FROM \"$commandlog\"").await.unwrap();
    pool.rows("DELETE FROM \"$renames\"").await.unwrap();
    pool.rows("DELETE FROM \"$pin_fence\"").await.unwrap();
    tenants::ensure_table(&pool).await.expect("registry");
    let tenant = ordo_conformance::fixture_space().0;
    tenants::reserve(&pool, &tenant, "Conformance", TENANT_OWNER, NOW, None)
        .await
        .expect("reserved");

    let grants = Arc::new(PgGrantRegistry::new(pool.clone()));
    grants.ensure_table().await.expect("grants");
    let mut rows = pool.rows(ordo_host::MEMBERS_SQL).await.expect("members");
    for (who, role) in [(DEPLOYMENT_OWNER, "owner"), (MANAGER, "manager")] {
        rows.push(
            [HOME, who, role, "active", who]
                .map(|v| Some(v.to_string()))
                .to_vec(),
        );
    }
    let engine = Arc::new(
        ordo_host::engine_from_members_with(
            &f,
            &rows,
            &PresencePolicy::standard(),
            &PausePolicy::deployment_only(),
        )
        .expect("engine"),
    );
    let deployment = platform_ops::pinned_with_platform_ops(
        "revert-door-test",
        f.clone(),
        ordo_exec::Executor {
            pool: pool.clone(),
            schema: f.schema.clone(),
            registry: f.registry.clone(),
            keys: f.keys.clone(),
            space: ordo_conformance::fixture_space(),
        },
        platform_ops::specs(),
    )
    .expect("the fixture compiles no platform-op name");
    let spaces = Spaces::new(deployment.clone());
    let stream = Arc::new(Recorder::default());
    let logs = CommandLogOps {
        control: pool.clone(),
        pools: spaces.pools().clone(),
        home: HOME.into(),
        served: Arc::new(|_: &str| None),
        spaces: spaces.clone(),
        pipeline: None,
        verifier: None,
        stream: Some(stream.clone()),
        now: Arc::new(|| NOW),
    };
    let ops =
        PlatformOps::new(engine.clone(), grants, Arc::new(|| NOW)).with_command_log(Arc::new(logs));
    let state = ApiState {
        registry: deployment.handle(),
        executor: Arc::new(PlatformExecutor::new(
            Arc::new(FixtureExecutor {
                spaces: spaces.clone(),
                pg: pg.clone(),
                page_size: 50,
            }),
            Arc::new(ops),
        )),
        access: Arc::new(ordo_host::IdentityAccess::sharing(
            engine.clone(),
            TokenKey::from_secret(SECRET),
            Box::new(|| NOW),
            Arc::new(ordo_host::metrics::Metrics::new()),
        )),
        quota: Arc::new(ordo_api::NoQuota),
        bus: Arc::new(MemoryBus::new()),
        replay: Arc::new(MemoryReplayCache::new()),
        attest: Arc::new(ordo_api::attest::NoAttestation),
        page_key: PageKey::from_secret(b"revert-door-test"),
        sync: Default::default(),
        live_streams: Default::default(),
        refine_limits: Default::default(),
        public: Default::default(),
    };
    Harness {
        state,
        engine,
        spaces,
        pool,
        stream,
        tenant,
    }
}

fn token(principal: &str, capability: Option<CapabilityGrant>) -> String {
    ordo_identity::mint(
        &TokenKey::from_secret(SECRET),
        &TokenSpec {
            principal: PrincipalId(principal.into()),
            expires: IStamp(NOW + 3_600),
            client: None,
            user_presence_at: Some(IStamp(NOW)),
            capability,
            delegation: None,
            session: None,
        },
    )
}

impl Harness {
    async fn send(&self, bearer: &str, space: &str, op: &str, mut body: Value) -> (u16, Value) {
        body["$space"] = json!(space);
        let req = Request::post(format!("/op/{op}"))
            .header("x-ordo-space", space)
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {bearer}"))
            .body(Body::from(body.to_string()))
            .unwrap();
        self.answer(req).await
    }

    async fn answer(&self, req: Request<Body>) -> (u16, Value) {
        let resp = router(self.state.clone()).oneshot(req).await.unwrap();
        let status = resp.status().as_u16();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 22)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// `std.deployment.planRevert` as the deployment owner.
    async fn plan(&self, group: &str) -> (u16, Value) {
        let req = Request::get(format!(
            "/op/{PLAN_REVERT}?tenant={}&group={group}",
            self.tenant
        ))
        .header("x-ordo-space", HOME)
        .header(
            "authorization",
            format!("Bearer {}", token(DEPLOYMENT_OWNER, None)),
        )
        .body(Body::empty())
        .unwrap();
        self.answer(req).await
    }

    /// `std.deployment.revertGroup` as the deployment owner.
    async fn revert(&self, group: &str, guards_as: Option<&str>) -> (u16, Value) {
        let mut body = json!({ "tenant": self.tenant, "group": group });
        if let Some(member) = guards_as {
            body["as"] = json!(member);
        }
        self.send(&token(DEPLOYMENT_OWNER, None), HOME, REVERT_GROUP, body)
            .await
    }

    /// One write by a member of the tenant, and the group it logged.
    async fn write(&self, op: &str, body: Value) -> String {
        let (status, body) = self
            .send(&token(WRITER, None), &self.tenant, op, body)
            .await;
        assert_eq!(status, 200, "{op}: {body}");
        self.one("SELECT \"correlation\" FROM \"$commandlog\" ORDER BY \"idx\" DESC LIMIT 1")
            .await
    }

    async fn one(&self, sql: &str) -> String {
        self.pool.rows(sql).await.unwrap()[0][0].clone().unwrap()
    }

    async fn title(&self) -> String {
        self.one("SELECT \"title\" FROM \"tasks\" WHERE \"id\" = 'task_1'")
            .await
    }

    async fn entries(&self) -> String {
        self.one("SELECT count(*) FROM \"$commandlog\"").await
    }

    fn records(&self) -> String {
        format!("{:?}", self.stream.drain_all(Timestamp(NOW + 10)))
    }
}

fn code(v: &Value) -> &str {
    v["error"]["code"].as_str().unwrap_or("")
}

fn message(v: &Value) -> &str {
    v["error"]["message"].as_str().unwrap_or("")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_deployment_owner_reverts_and_the_records_name_them() {
    let h = harness("ordo_rvd_owner").await;
    let before = h.title().await;
    let group = h
        .write("renameTask", json!({"task": "task_1", "title": "wrong"}))
        .await;

    // The plan shows what would move and writes nothing.
    let (status, body) = h.plan(&group).await;
    assert_eq!(status, 200, "{body}");
    let row = &body["rows"][0];
    assert_eq!(row["changes"][0]["row"], "task_1", "{row}");
    let title = json!({
        "field": "title",
        "before": "\"wrong\"",
        "after": format!("{before:?}"),
    });
    let moved = |row: &Value| {
        row["changes"][0]["fields"]
            .as_array()
            .unwrap()
            .contains(&title)
    };
    assert!(moved(row), "{row}");
    assert_eq!(h.title().await, "wrong");

    // The tenant's write guards are asked: about the caller when nobody is
    // named, who is no member, and about the member who is.
    let (status, body) = h.revert(&group, None).await;
    assert_ne!(status, 200, "{body}");
    assert_eq!(code(&body), "tenant_refused", "{body}");
    assert!(message(&body).contains("access_guard"), "{body}");
    assert!(message(&body).contains("`$as`"), "names the fix: {body}");
    let (_, body) = h.revert(&group, Some(READER)).await;
    assert!(message(&body).contains("access_guard"), "{body}");
    assert_eq!(h.title().await, "wrong");
    assert_eq!(h.entries().await, "1", "a refused revert logs nothing");
    let refused = h.records();
    assert!(refused.contains("result=refused"), "{refused}");

    let (status, body) = h.revert(&group, Some(WRITER)).await;
    assert_eq!(status, 200, "{body}");
    let row = &body["rows"][0];
    assert_eq!(row["entry"], 1, "{row}");
    assert_eq!(row["by"], DEPLOYMENT_OWNER);
    assert_eq!(row["as"], WRITER);
    assert!(moved(row), "{row}");
    assert_eq!(h.title().await, before);

    // Both records name the person who did it.
    let log =
        ordo_exec::commandlog::PgStore::new(h.pool.clone(), tokio::runtime::Handle::current());
    let revert = CorrelationId(row["revert"].as_str().unwrap().to_string());
    let place = log
        .try_place_of(&SpaceId(h.tenant.clone()), &revert)
        .await
        .expect("read")
        .expect("logged");
    assert_eq!(place.actor, Some(Actor::User(DEPLOYMENT_OWNER.into())));
    let text = h.records();
    for part in [
        REVERT_ACT.to_string(),
        DEPLOYMENT_OWNER.to_string(),
        format!(
            "space={} group={group} as={WRITER} entry=1 result=reverted",
            h.tenant
        ),
    ] {
        assert!(text.contains(&part), "{part}: {text}");
    }

    // Once. And a group that is not there is not found.
    let (_, body) = h.revert(&group, Some(WRITER)).await;
    assert!(message(&body).contains("already_reverted"), "{body}");
    let (status, body) = h.revert("cg_nothing", Some(WRITER)).await;
    assert_eq!((status, code(&body)), (404, "not_found"), "{body}");
}

/// The door's own checks refuse everybody else, and nothing is written.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_else_reverts() {
    let h = harness("ordo_rvd_who").await;
    let group = h
        .write("renameTask", json!({"task": "task_1", "title": "wrong"}))
        .await;
    let ask = json!({ "tenant": h.tenant, "group": group, "as": WRITER });

    // A manager of the deployment's space, a tenant's owner and a tenant's
    // member, asking where the op answers.
    for who in [MANAGER, TENANT_OWNER, WRITER] {
        let (status, body) = h
            .send(&token(who, None), HOME, REVERT_GROUP, ask.clone())
            .await;
        assert_eq!((status, code(&body)), (403, "access_denied"), "{who}");
    }
    // The tenant's owner, in the tenant: the op is not there.
    let (status, body) = h
        .send(
            &token(TENANT_OWNER, None),
            &h.tenant,
            REVERT_GROUP,
            ask.clone(),
        )
        .await;
    assert_eq!((status, code(&body)), (404, "not_found"), "{body}");
    // The tenant's member, in the tenant.
    let (status, body) = h
        .send(&token(WRITER, None), &h.tenant, REVERT_GROUP, ask.clone())
        .await;
    assert_eq!((status, code(&body)), (403, "access_denied"), "{body}");
    // An app's token for the deployment owner, which names the op.
    let grant = h
        .engine
        .grant_for(
            GrantId("gr_revert".into()),
            &ISpace(HOME.into()),
            BTreeSet::from([REVERT_GROUP.to_string()]),
            IStamp(NOW + 3_600),
        )
        .expect("the op is deployed");
    let (status, body) = h
        .send(
            &token(DEPLOYMENT_OWNER, Some(grant)),
            HOME,
            REVERT_GROUP,
            ask,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN.as_u16(), "{body}");

    assert_eq!(h.title().await, "wrong");
    assert_eq!(h.entries().await, "1");
}

/// `ordo revert` refused an entity with a sealed field while it opened the
/// database itself, for want of keys.
#[tokio::test(flavor = "multi_thread")]
async fn a_sealed_value_comes_back_and_is_never_shown() {
    let h = harness("ordo_rvd_sealed").await;
    h.write("setMemo", json!({"order": "ord_1", "memo": "first words"}))
        .await;
    let group = h
        .write("setMemo", json!({"order": "ord_1", "memo": "second words"}))
        .await;
    let (status, body) = h.revert(&group, Some(WRITER)).await;
    assert_eq!(status, 200, "{body}");
    let text = body.to_string();
    assert!(text.contains("(sealed)"), "{text}");
    assert!(!text.contains("words"), "{text}");
    let (status, body) = h
        .send(
            &token(WRITER, None),
            &h.tenant,
            "setMemo",
            json!({"order": "ord_1", "memo": "x"}),
        )
        .await;
    assert_eq!(status, 200, "the row still writes: {body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_that_must_stand_still_is_not_reverted() {
    let h = harness("ordo_rvd_still").await;
    let group = h
        .write("renameTask", json!({"task": "task_1", "title": "wrong"}))
        .await;

    // Paused: the plan still shows, the revert is refused.
    h.spaces.hold_paused(PauseRecord {
        space: h.tenant.clone(),
        at: NOW,
        by: "deployment".into(),
        note: String::new(),
    });
    let (_, body) = h.revert(&group, Some(WRITER)).await;
    assert_eq!(code(&body), "space_paused", "{body}");
    assert_eq!(h.plan(&group).await.0, 200);
    h.spaces.lift_paused(&h.tenant);

    // Its data is being changed for another version.
    h.pool
        .rows(
            "INSERT INTO \"$renames\" (\"entity\", \"from\", \"field\", \"column\", \
             \"version\") VALUES ('tasks', 'name', 'title', 'title', 'next')",
        )
        .await
        .expect("a rename in progress");
    let (_, body) = h.revert(&group, Some(WRITER)).await;
    assert!(message(&body).contains("unrevertable_mid_change"), "{body}");
    h.pool.rows("DELETE FROM \"$renames\"").await.unwrap();

    // Another node wrote under a newer pin than this one holds.
    let at = h.spaces.resolve(&h.tenant).await.expect("served");
    let old = ordo_exec::Executor {
        pool: h.pool.for_space(&at.view.exec.space).with_pin_epoch(1),
        schema: at.view.exec.schema.clone(),
        registry: at.view.exec.registry.clone(),
        keys: at.view.exec.keys.clone(),
        space: at.view.exec.space.clone(),
    };
    h.pool
        .rows(&format!(
            "INSERT INTO \"$pin_fence\" (\"space\", \"epoch\") VALUES ('{}', 2)",
            h.tenant
        ))
        .await
        .unwrap();
    let who = undo::Reverter {
        by: DEPLOYMENT_OWNER,
        guards_as: WRITER,
    };
    let e = undo::revert_served(
        &old,
        None,
        None,
        &CorrelationId(group.clone()),
        who,
        Timestamp(NOW),
    )
    .await
    .expect_err("an old pin");
    assert!(
        matches!(
            &e,
            undo::RevertFailure::Store(ordo_exec::PoolError::PinMoved { .. })
        ),
        "{e}"
    );

    assert_eq!(h.title().await, "wrong");
    assert_eq!(h.entries().await, "1");
}
