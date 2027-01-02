//! `std.deployment.revertGroup` and `std.deployment.planRevert`, what `ordo
//! revert` calls, through the real door against real Postgres (owner,
//! 2026-12-29: the deployment owner runs a revert through the door, recorded
//! under their own name):
//!
//! - a deployment person and a machine key granted `deployment` alone
//!   revert, by the door's own checks, through the tokens production takes
//!   (`with_console_home`): no app token does, whoever holds it;
//! - a person reauths first, for the plan too, which shows a tenant's values;
//! - the tenant's write guards are asked about the member named in `$as`, who
//!   must be one now. The log names both, the security streams the caller,
//!   and the tenant's record commits with the revert;
//! - a sealed value comes back, because the server holds the keys;
//! - a group that changed Ordo's own entities is refused;
//! - a paused tenant, one whose data is being changed, and a node with an
//!   old pin write nothing, and show no plan.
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
use ordo_host::command_log_ops::{
    CommandLogOps, PLAN_REVERT, PLAN_REVERT_ACT, REVERT_ACT, REVERT_GROUP,
};
use ordo_host::grants::PgGrantRegistry;
use ordo_host::identity_keys::{IdentityKeyStore, IdentityKeys, IdentitySettings};
use ordo_host::pause::PausePolicy;
use ordo_host::pause_state::PauseRecord;
use ordo_host::platform_ops::{self, PlatformExecutor, PlatformOps};
use ordo_host::presence::PresencePolicy;
use ordo_host::spaces::Spaces;
use ordo_host::{tenants, FixtureExecutor};
use ordo_identity::deployment_token::{self, DeploymentClaims, Kind};
use ordo_identity::principal::{GrantId, PrincipalId, SpaceId as ISpace, Timestamp as IStamp};
use ordo_identity::{AccessEngine, CapabilityGrant, TokenKey, TokenSpec};
use ordo_secevent::{Recorder, Scope};
use serde_json::{json, Value};
use tower::util::ServiceExt;

const NOW: u64 = 1_000_000;
const SECRET: &[u8] = b"revert-door-test-secret";
const HOME: &str = "home";
/// The deployment owner, signed in through the identity service.
const PERSON: &str = "p_ada";
const MACHINE: &str = "m_ci";
/// App sessions: an owner and a manager of the deployment's own space.
const APP_OWNER: &str = "dep_owner";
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
    pool.rows("DELETE FROM \"$secevents\"").await.unwrap();
    pool.rows("DELETE FROM \"$seals\"").await.unwrap();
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
    for (who, role) in [(APP_OWNER, "owner"), (MANAGER, "manager")] {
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
        log_keys: Default::default(),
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
        access: Arc::new(
            ordo_host::IdentityAccess::sharing(
                engine.clone(),
                TokenKey::from_secret(SECRET),
                Box::new(|| NOW),
                Arc::new(ordo_host::metrics::Metrics::new()),
            )
            .with_console_home(HOME)
            .with_identity_keys(identity_keys().await),
        ),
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

fn signing_key() -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[7; 32])
}

const ISSUER: &str = "https://id.example.com";

/// The identity service's keys as a door holds them from its store, with
/// the service itself out of reach.
async fn identity_keys() -> Arc<IdentityKeys> {
    let url = ordo_host::identity_keys::service_url("http://127.0.0.1:9", false).unwrap();
    let key = signing_key().verifying_key();
    let jwks =
        json!({"keys": [deployment_token::public_jwk(&deployment_token::key_id(&key), &key)]});
    let store = IdentityKeyStore::memory();
    store
        .save(&url.display(), &jwks.to_string(), NOW)
        .await
        .expect("stored");
    let settings = IdentitySettings {
        url,
        issuer: ISSUER.into(),
        audience: deployment_token::audience("main"),
    };
    let keys = Arc::new(IdentityKeys::new(settings, store, Arc::new(|| NOW)));
    let _ = keys.boot().await;
    assert_eq!(keys.held_keys(), 1, "read from the store");
    keys
}

/// The token of a deployment person who reauthed at `touched_at`.
fn person(touched_at: Option<u64>) -> String {
    deployment_bearer(Kind::Person, PERSON, touched_at, &[])
}

fn machine(grants: &[&str]) -> String {
    deployment_bearer(Kind::Machine, MACHINE, None, grants)
}

fn deployment_bearer(kind: Kind, sub: &str, touched_at: Option<u64>, grants: &[&str]) -> String {
    let key = signing_key();
    deployment_token::sign(
        &DeploymentClaims {
            iss: ISSUER.into(),
            aud: deployment_token::audience("main"),
            sub: sub.into(),
            kind,
            role: deployment_token::ROLE_ADMIN.into(),
            client: "cli".into(),
            sid: "s_1".into(),
            touched_at,
            grants: grants.iter().map(|g| g.to_string()).collect(),
            iat: NOW,
            exp: NOW + 600,
            jti: "j_1".into(),
        },
        &deployment_token::key_id(&key.verifying_key()),
        &key,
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

    /// `op` on `group`, with `bearer`, at home.
    async fn ask(&self, bearer: &str, op: &str, group: &str, member: &str) -> (u16, Value) {
        let mut body = json!({ "tenant": self.tenant, "group": group });
        if !member.is_empty() {
            body["as"] = json!(member);
        }
        self.send(bearer, HOME, op, body).await
    }

    /// The deployment owner's plan, for `member` (`""` for nobody).
    async fn plan(&self, group: &str, member: &str) -> (u16, Value) {
        self.ask(&person(Some(NOW)), PLAN_REVERT, group, member)
            .await
    }

    async fn revert(&self, group: &str, member: &str) -> (u16, Value) {
        self.ask(&person(Some(NOW)), REVERT_GROUP, group, member)
            .await
    }

    /// Both are refused, with `code` and `word`, and nothing is written.
    async fn both_refused(&self, group: &str, member: &str, code_is: &str, word: &str) {
        let before = (self.title().await, self.entries().await);
        for op in [PLAN_REVERT, REVERT_GROUP] {
            let (_, body) = self.ask(&person(Some(NOW)), op, group, member).await;
            assert_eq!(code(&body), code_is, "{op} as `{member}`: {body}");
            assert!(message(&body).contains(word), "{op} as `{member}`: {body}");
        }
        assert_eq!((self.title().await, self.entries().await), before);
        let text = self.records();
        for act in [PLAN_REVERT_ACT, REVERT_ACT] {
            assert!(text.contains(act), "{act} is on record: {text}");
        }
        assert!(text.contains(&format!("group={group}")), "{text}");
        assert!(text.contains("result=refused"), "{text}");
    }

    /// `task_1`, renamed by a member who may.
    async fn rename(&self, title: &str) -> String {
        self.write("renameTask", json!({"task": "task_1", "title": title}))
            .await
    }

    /// The tenant's own security stream, as stored.
    async fn stored(&self) -> String {
        let store = ordo_exec::secevent::PgSecurityStore::new(
            self.pool.clone(),
            tokio::runtime::Handle::current(),
        );
        let scope = Scope::Space(SpaceId(self.tenant.clone()));
        let entries = store.try_entries(&scope, 0, 1_000).await.expect("stream");
        format!("{entries:?}")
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
    let group = h.rename("wrong").await;

    // The tenant's write guards are asked: about the caller when nobody is
    // named, who is no member, and about the member who is. The plan is
    // refused where the revert is.
    h.both_refused(&group, "", "tenant_refused", "access_guard")
        .await;
    let (_, body) = h.revert(&group, "").await;
    assert!(message(&body).contains("`$as`"), "names the fix: {body}");
    h.both_refused(&group, READER, "tenant_refused", "access_guard")
        .await;

    // The plan shows what would move, writes nothing, and is on record as
    // having shown it, in the tenant's stream before the answer.
    let (status, body) = h.plan(&group, WRITER).await;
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
    assert_eq!(h.entries().await, "1", "a plan logs nothing");
    let shown = format!(
        "space={} group={group} as={WRITER} values=shown result=planned",
        h.tenant
    );
    for text in [h.stored().await, h.records()] {
        for part in [PLAN_REVERT_ACT, PERSON, &shown] {
            assert!(text.contains(part), "{part}: {text}");
        }
    }

    let (status, body) = h.revert(&group, WRITER).await;
    assert_eq!(status, 200, "{body}");
    let row = &body["rows"][0];
    assert_eq!(row["entry"], 1, "{row}");
    assert_eq!(row["by"], PERSON);
    assert_eq!(row["as"], WRITER);
    assert!(moved(row), "{row}");
    assert_eq!(h.title().await, before);

    // The tenant's own log names both, and the streams the caller.
    let log =
        ordo_exec::commandlog::PgStore::new(h.pool.clone(), tokio::runtime::Handle::current());
    let revert = CorrelationId(row["revert"].as_str().unwrap().to_string());
    let place = log
        .try_place_of(&SpaceId(h.tenant.clone()), &revert)
        .await
        .expect("read")
        .expect("logged");
    assert_eq!(
        place.actor,
        Some(Actor::AgentOnBehalfOf {
            agent: PERSON.into(),
            user: WRITER.into(),
        })
    );
    let done = format!(
        "space={} group={group} as={WRITER} entry=1 values=shown result=reverted",
        h.tenant
    );
    for text in [h.stored().await, h.records()] {
        for part in [REVERT_ACT, PERSON, &done] {
            assert!(text.contains(part), "{part}: {text}");
        }
    }

    // Once. And a group that is not there is not found.
    h.both_refused(&group, WRITER, "tenant_refused", "already_reverted")
        .await;
    h.both_refused("cg_nothing", WRITER, "not_found", "").await;

    // A revert is a group like any other, so it is undone the same way.
    let (status, body) = h.revert(&revert.0, WRITER).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(h.title().await, "wrong");
}

/// The security record and the revert are 1 transaction: with nowhere to
/// write the record, nothing is undone and no plan is shown.
#[tokio::test(flavor = "multi_thread")]
async fn without_its_record_nothing_is_undone_or_shown() {
    let h = harness("ordo_rvd_record").await;
    let group = h.rename("wrong").await;
    h.pool
        .rows("ALTER TABLE \"$secevents\" RENAME TO \"$secevents_away\"")
        .await
        .unwrap();
    let plan = h.plan(&group, WRITER).await;
    let revert = h.revert(&group, WRITER).await;
    h.pool
        .rows("ALTER TABLE \"$secevents_away\" RENAME TO \"$secevents\"")
        .await
        .unwrap();
    for (status, body) in [plan, revert] {
        assert_ne!(status, 200, "{body}");
        assert!(!body.to_string().contains("draft spec"), "{body}");
    }
    assert_eq!(h.title().await, "wrong");
    assert_eq!(h.entries().await, "1");
}

/// A person reauths first, for the plan as for the revert. A machine key is
/// never asked, here as for every deployment op, and needs its grant.
#[tokio::test(flavor = "multi_thread")]
async fn a_person_reauths_and_a_machine_key_needs_its_grant() {
    let h = harness("ordo_rvd_reauth").await;
    let group = h.rename("wrong").await;
    for op in [PLAN_REVERT, REVERT_GROUP] {
        for stale in [None, Some(NOW - 3_600)] {
            let (status, body) = h.ask(&person(stale), op, &group, WRITER).await;
            assert_eq!(
                (status, code(&body)),
                (403, "presence_required"),
                "{op}: {body}"
            );
        }
        for grants in [&[][..], &[deployment_token::GRANT_IMPORT]] {
            let (status, body) = h.ask(&machine(grants), op, &group, WRITER).await;
            assert_eq!((status, code(&body)), (403, "access_denied"), "{op}");
        }
        assert_eq!(h.title().await, "wrong");
    }
    let granted = machine(&[deployment_token::GRANT_DEPLOYMENT]);
    for op in [PLAN_REVERT, REVERT_GROUP] {
        let (status, body) = h.ask(&granted, op, &group, WRITER).await;
        assert_eq!(status, 200, "{op}: {body}");
        assert_eq!(body["rows"][0]["by"], MACHINE);
    }
    assert_ne!(h.title().await, "wrong");
}

/// The door's own checks refuse everybody else, and nothing is written.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_else_reverts() {
    let h = harness("ordo_rvd_who").await;
    let group = h.rename("wrong").await;
    for op in [PLAN_REVERT, REVERT_GROUP] {
        // App sessions, asking where the op answers: an owner of the
        // deployment's own space too (`closed_to_app_tokens`).
        for who in [APP_OWNER, MANAGER, TENANT_OWNER, WRITER] {
            let (status, body) = h.ask(&token(who, None), op, &group, WRITER).await;
            assert_eq!((status, code(&body)), (403, "access_denied"), "{op} {who}");
        }
        // In the tenant: its owner, its member, and a deployment person.
        let ask = json!({ "tenant": h.tenant, "group": group, "as": WRITER });
        for bearer in [
            token(TENANT_OWNER, None),
            token(WRITER, None),
            person(Some(NOW)),
        ] {
            let (status, body) = h.send(&bearer, &h.tenant, op, ask.clone()).await;
            assert!(status == 403 || status == 404, "{op}: {status} {body}");
            assert_eq!(body["rows"], Value::Null, "{body}");
        }
        // An app's token, granted the op by an owner of the own space.
        let grant = h
            .engine
            .grant_for(
                GrantId("gr_revert".into()),
                &ISpace(HOME.into()),
                BTreeSet::from([op.to_string()]),
                IStamp(NOW + 3_600),
            )
            .expect("the op is deployed");
        let (status, body) = h
            .ask(&token(APP_OWNER, Some(grant)), op, &group, WRITER)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN.as_u16(), "{op}: {body}");
    }
    assert_eq!(h.title().await, "wrong");
    assert_eq!(h.entries().await, "1");
}

/// `$as` names a person who is a member of that tenant now.
#[tokio::test(flavor = "multi_thread")]
async fn the_member_named_must_be_one_now() {
    let h = harness("ordo_rvd_as").await;
    let group = h.rename("wrong").await;
    let seat = |space: &str, id: &str, kind: &str| {
        format!(
            "INSERT INTO \"members\" (\"$space\", \"id\", \"principal\", \"displayName\", \
             \"kind\", \"memberCount\", \"role\", \"status\", \"joined\") VALUES \
             ('{space}', '{id}', '{id}', '{id}', '{kind}', 1, 'owner', 'active', CURRENT_DATE)"
        )
    };
    for sql in [
        seat("spc_other", "mem_elsewhere", "principal"),
        seat(&h.tenant, "grp_1", "group"),
    ] {
        h.pool.rows(&sql).await.expect("a seat");
    }
    for nobody in ["mem_bogus", "mem_elsewhere", "grp_1", "system-owner"] {
        h.both_refused(&group, nobody, "tenant_refused", "not_a_member")
            .await;
    }
    for status in ["suspended", "left"] {
        h.pool
            .rows(&format!(
                "UPDATE \"members\" SET \"status\" = '{status}' WHERE \"id\" = '{WRITER}'"
            ))
            .await
            .unwrap();
        h.both_refused(&group, WRITER, "tenant_refused", "not_a_member")
            .await;
    }
}

/// Two at the same moment: 1 lands, and the other changes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn two_reverts_at_once_undo_it_once() {
    let h = harness("ordo_rvd_twice").await;
    let before = h.title().await;
    let group = h.rename("wrong").await;
    let (a, b) = tokio::join!(h.revert(&group, WRITER), h.revert(&group, WRITER));
    let done = [&a, &b].iter().filter(|(s, _)| *s == 200).count();
    assert_eq!(done, 1, "{a:?} {b:?}");
    assert_eq!(h.title().await, before);
    assert_eq!(h.entries().await, "2");
}

/// `ordo revert` refused an entity with a sealed field while it opened the
/// database itself, for want of keys.
#[tokio::test(flavor = "multi_thread")]
async fn a_sealed_value_comes_back_and_is_never_shown() {
    let h = harness("ordo_rvd_sealed").await;
    let memo = |text: &str| json!({"order": "ord_1", "memo": text});
    h.write("setMemo", memo("first words")).await;
    let group = h.write("setMemo", memo("second words")).await;
    for op in [PLAN_REVERT, REVERT_GROUP] {
        let (status, body) = h.ask(&person(Some(NOW)), op, &group, WRITER).await;
        assert_eq!(status, 200, "{op}: {body}");
        let text = body.to_string();
        assert!(text.contains("(sealed)"), "{text}");
        assert!(!text.contains("words"), "{text}");
    }
    // Opened by the app's own read.
    let req = Request::get("/op/memoDigest")
        .header("x-ordo-space", &h.tenant)
        .header("authorization", format!("Bearer {}", token(WRITER, None)))
        .body(Body::empty())
        .unwrap();
    let (status, body) = h.answer(req).await;
    assert_eq!(status, 200, "{body}");
    let text = body.to_string();
    assert!(text.contains("first words"), "{text}");
    assert!(!text.contains("second words"), "{text}");
}

/// A finished reindex keeps the old blind index for a rollback. That is no
/// change in progress, and the revert keeps it current, as a write does.
#[tokio::test(flavor = "multi_thread")]
async fn a_kept_index_does_not_stop_a_revert_and_stays_current() {
    let h = harness("ordo_rvd_kept").await;
    h.write(
        "addCustomer",
        json!({"name": "Dee", "email": "Dee@example.com"}),
    )
    .await;
    let id = h
        .one("SELECT \"id\" FROM \"customers\" WHERE \"name\" = 'Dee'")
        .await;
    h.pool
        .rows(
            "ALTER TABLE \"customers\" ADD COLUMN IF NOT EXISTS \"email$bidx$prev\" bytea; \
             INSERT INTO \"$seals\" (\"entity\", \"field\", \"kind\", \"source\", \
             \"target\", \"version\", \"normalize\") VALUES ('customers', 'email', 'kept', \
             'email', 'email$bidx$prev', 'next', 'lower')",
        )
        .await
        .expect("a finished reindex");
    let same = format!(
        "SELECT (\"email$bidx$prev\" = \"email$bidx\")::text FROM \"customers\" \
         WHERE \"id\" = '{id}'"
    );
    let index = format!("SELECT \"email$bidx\"::text FROM \"customers\" WHERE \"id\" = '{id}'");
    let first = h.one(&index).await;
    let group = h
        .write(
            "upsertCustomer",
            json!({"name": "Dee", "email": "dee@example.com", "tier": "pro"}),
        )
        .await;
    assert_eq!(h.one(&same).await, "true", "a write keeps it");
    h.pool
        .rows("UPDATE \"customers\" SET \"email$bidx$prev\" = NULL")
        .await
        .unwrap();
    let (status, body) = h.revert(&group, WRITER).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(h.one(&index).await, first);
    assert_eq!(h.one(&same).await, "true", "a revert keeps it");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_that_must_stand_still_is_not_reverted() {
    let h = harness("ordo_rvd_still").await;
    let group = h.rename("wrong").await;

    h.spaces.hold_paused(PauseRecord {
        space: h.tenant.clone(),
        at: NOW,
        by: "deployment".into(),
        note: String::new(),
    });
    h.both_refused(&group, WRITER, "space_paused", "").await;
    h.spaces.lift_paused(&h.tenant);

    // A tenant that is not there is on the deployment's record.
    let ask = json!({ "tenant": "spc_nowhere", "group": group });
    let (status, body) = h.send(&person(Some(NOW)), HOME, REVERT_GROUP, ask).await;
    assert_eq!((status, code(&body)), (404, "not_found"), "{body}");
    let text = h.records();
    assert!(text.contains("space=spc_nowhere"), "{text}");

    // Its data is being changed for another version.
    h.pool
        .rows(
            "INSERT INTO \"$renames\" (\"entity\", \"from\", \"field\", \"column\", \
             \"version\") VALUES ('tasks', 'name', 'title', 'title', 'next')",
        )
        .await
        .expect("a rename in progress");
    h.both_refused(&group, WRITER, "tenant_refused", "unrevertable_mid_change")
        .await;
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
        by: PERSON,
        for_member: Some(WRITER),
    };
    let e = undo::plan_revert_served(&old, None, &CorrelationId(group), who, Timestamp(NOW))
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

/// The entry a changed signing key writes is the log's own record. Undoing it
/// would leave the log saying the change never happened, so it is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_change_entry_is_not_reverted() {
    use ordo_commandlog::Ed25519Signer;
    let h = harness("ordo_rvd_key_change").await;
    h.rename("signed").await;
    let tenant = SpaceId(h.tenant.clone());
    let witness = ordo_exec::witness::Witness::new(h.pool.clone());
    let old = Ed25519Signer::from_seed("rvd-old", &[1u8; 32]);
    let new = Ed25519Signer::from_seed("rvd-new", &[2u8; 32]).with_earlier(vec![old.verifier()]);
    for signer in [&old, &new] {
        undo::sign_checkpoint(&h.pool, &tenant, signer, Timestamp(NOW), &witness)
            .await
            .expect("signed");
    }
    let group = h
        .one(
            "SELECT \"correlation\" FROM \"$commandlog\" \
             WHERE \"actor\" = 'system:checkpoint'",
        )
        .await;
    h.both_refused(&group, WRITER, "tenant_refused", "unknown_entity")
        .await;
}
