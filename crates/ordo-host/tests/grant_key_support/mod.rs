//! The harness of the API key suites (`grant_keys.rs`, `peer_keys.rs`): a
//! deployment serving 3 grants, its own space and one tenant, the key ops,
//! the tenant's grantee list, and the door that proves a key.

#![allow(dead_code)]

#[path = "../authz_support/identity.rs"]
pub mod identity;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ordo_api::{router, ApiState, MemoryBus, MemoryReplayCache, PageKey};
use ordo_conformance::{Fixture, Pg, RunOnPsql, FIXTURE, SEED};
use ordo_host::grant_keys::{GrantKeyOps, GrantKeys, KeySettings, ISSUE, KEYS};
use ordo_host::grantee_grants as cg;
use ordo_host::grants::PgGrantRegistry;
use ordo_host::pause::PausePolicy;
use ordo_host::peer_door::PeerDoor;
use ordo_host::platform_ops::{self, PlatformExecutor, PlatformOps};
use ordo_host::presence::PresencePolicy;
use ordo_host::runtime::SwappableAccess;
use ordo_host::tenants;
use ordo_host::FixtureExecutor;
use ordo_identity::principal::{PrincipalId, Timestamp as IStamp};
use ordo_identity::{TokenKey, TokenSpec};
use ordo_secevent::Recorder;
use serde_json::Value;
use tower::util::ServiceExt;

pub const NOW: u64 = 1_000_000;
pub const DAY: u64 = 86_400;
pub const SECRET: [u8; 32] = *b"grant-keys-test-token-secret--32";
/// The deployment owner, signed in through the identity service.
pub const OWNER: &str = identity::PERSON;
/// An app owner of the deployment's own space: no deployment person.
pub const APP_OWNER: &str = "app_owner";
/// A manager of the deployment's own space: not the owner.
pub const MANAGER: &str = "dep_manager";
pub const HOME: &str = "home";
/// The conformance tenant's owner, and a manager there.
pub const TENANT_OWNER: &str = "mem_o";
pub const TENANT_MANAGER: &str = "mem_1";

pub const GRANTS: &str = r#"
entity journal {
  title: text
}

op addEntry($title: text) =
  set journal { title: $title }

grant billing as itself {
  std.journal.list
  addEntry
}

grant viewer {
  std.journal.list
}

grant everything as itself {
  *
}
"#;

pub const SETTINGS: KeySettings = KeySettings {
    default_days: 90,
    max_per_grant: 3,
    ops_max_lines: 100,
    ops_max_bytes: 8_192,
};

static ISSUER: LazyLock<identity::Issuer> = LazyLock::new(identity::Issuer::start);

/// The settings of a test's doors, by name. Read as the door reads each.
pub type Vars = Arc<Mutex<HashMap<&'static str, String>>>;

pub struct Harness {
    pub state: ApiState,
    pub pool: ordo_exec::Pool,
    pub stream: Arc<Recorder>,
    /// The conformance tenant's id.
    pub tenant: String,
    pub access: Arc<SwappableAccess>,
    /// The door that proves keys, over `pool`, with no identity service.
    pub peer: Arc<PeerDoor>,
    /// The clock of the key ops and of `peer`, at [`NOW`] to begin with.
    pub clock: Arc<AtomicU64>,
    /// The settings `peer` reads: none to begin with.
    pub vars: Vars,
    /// The version each space is pinned to, for a harness serving 2: none to
    /// begin with, so the active version serves all.
    pub pins: Pins,
}

/// A space's version, by its id.
pub type Pins = Arc<Mutex<HashMap<String, String>>>;

/// A door that proves keys, as each replica holds one.
pub fn peer_door(pool: &ordo_exec::Pool, clock: &Arc<AtomicU64>, vars: &Vars) -> Arc<PeerDoor> {
    let (clock, vars) = (clock.clone(), vars.clone());
    Arc::new(PeerDoor::new(
        None::<Arc<ordo_host::identity_keys::IdentityKeys>>,
        None,
        Some(pool.clone()),
        Arc::new(move |k: &str| vars.lock().unwrap().get(k).cloned()),
        Arc::new(move || clock.load(Ordering::SeqCst)),
    ))
}

pub async fn harness(db: &str) -> Harness {
    harness_with(db, PresencePolicy::standard(), SETTINGS).await
}

pub async fn harness_with(db: &str, policy: PresencePolicy, settings: KeySettings) -> Harness {
    harness_asking(db, policy, settings, &[]).await
}

/// [`harness_with`], whose engine asks a reauth for `asks` too, as it is
/// told for a platform op `ORDO_STEP_UP_REQUIRED_OPS` names.
pub async fn harness_asking(
    db: &str,
    policy: PresencePolicy,
    settings: KeySettings,
    asks: &[&str],
) -> Harness {
    harness_serving(db, policy, settings, asks, "", None).await
}

/// [`harness_asking`], with `more` added to the program, and `older` added
/// to a version 0.9.0 served beside it for a space [`Harness::pins`] pins.
pub async fn harness_serving(
    db: &str,
    policy: PresencePolicy,
    settings: KeySettings,
    asks: &[&str],
    more: &str,
    older: Option<&str>,
) -> Harness {
    let compiled = |more: &str| {
        Arc::new(
            Fixture::from_source(&format!("{FIXTURE}\n{GRANTS}\n{more}"), SEED)
                .expect("the program compiles"),
        )
    };
    let f = compiled(more);
    let pg = Pg::named(db);
    f.reset(&pg).expect("seeded");
    // The deployment's own space holds keys, as a provisioned one does.
    f.keys
        .create_space(&ordo_crypto::SpaceId(HOME.into()))
        .expect("the own space's keys");
    let pool = ordo_exec::Pool::connect(ordo_exec::PoolConfig {
        db: db.to_string(),
        size: 3,
        ..ordo_exec::PoolConfig::from_env()
    })
    .await
    .expect("pool");
    pool.ensure_platform_tables()
        .await
        .expect("platform tables");
    tenants::ensure_table(&pool).await.expect("registry");
    let tenant = ordo_conformance::fixture_space().0;
    tenants::reserve(&pool, &tenant, "Conformance", "mem_o", NOW, None)
        .await
        .expect("reserved");
    assert!(tenants::activate(&pool, &tenant, NOW)
        .await
        .expect("active"));

    // Version 1.0.0 serving with its grants, as an apply leaves it.
    let ops: Vec<String> = ordo_host::build_specs(&f)
        .into_iter()
        .map(|s| s.name)
        .collect();
    let grants: Vec<cg::Expanded> = f
        .schema
        .grants
        .iter()
        .map(|g| cg::expand(g, &ops).expect("expands").grant)
        .collect();
    cg::store(&pool, "1.0.0", &grants).await.expect("stored");
    ordo_exec::registry::ensure_tables(&pool)
        .await
        .expect("registry");
    pool.rows(
        "INSERT INTO \"$artifacts\" (\"version\", \"artifact\", \"source\", \"ddl\", \
         \"applied_at\", \"actor\") VALUES ('1.0.0', '{}', '', '', 0, 'test'); \
         INSERT INTO \"$activations\" (\"version\", \"at\", \"actor\") \
         VALUES ('1.0.0', 0, 'test')",
    )
    .await
    .expect("serving");

    let registry = Arc::new(PgGrantRegistry::new(pool.clone()));
    registry.ensure_table().await.expect("platform table");
    let mut rows = pool.rows(ordo_host::MEMBERS_SQL).await.expect("members");
    for (who, role) in [(APP_OWNER, "owner"), (MANAGER, "manager")] {
        rows.push(vec![
            Some(HOME.into()),
            Some(who.into()),
            Some(role.into()),
            Some("active".into()),
            Some(who.into()),
        ]);
    }
    let served = ordo_host::Served {
        active: older.map(|_| "1.0.0".to_string()),
        others: older
            .map(|o| ("0.9.0".to_string(), compiled(o)))
            .into_iter()
            .collect(),
    };
    let mut engine = ordo_host::engine_from_directory_served(
        &f,
        &served,
        &rows,
        &Default::default(),
        &policy,
        &PausePolicy::deployment_only(),
        &ordo_host::delegable::DelegablePolicy::closed(),
        &ordo_host::access_template::AccessTemplate::none(),
    )
    .expect("engine");
    for op in asks {
        engine.require_step_up(op);
    }
    let pins = Pins::default();
    if older.is_some() {
        let pins = pins.clone();
        engine.set_tenant_versions(Arc::new(move |s| {
            let pinned = pins.lock().unwrap().get(&s.0).cloned();
            Some(pinned.unwrap_or_else(|| "1.0.0".into()))
        }));
    }
    let engine = Arc::new(engine);
    let access = Arc::new(SwappableAccess::new(ordo_host::IdentityAccess::sharing(
        engine.clone(),
        TokenKey::from_secret(&SECRET),
        Box::new(ordo_host::runtime::now_secs),
        Arc::new(ordo_host::metrics::Metrics::new()),
    )));
    access.wire_console_home(HOME);
    let identity = ISSUER.keys();
    identity.boot().await.expect("the identity service's keys");
    access.wire_identity_keys(identity);
    let clock = Arc::new(AtomicU64::new(NOW));
    let vars = Vars::default();
    let peer = peer_door(&pool, &clock, &vars);
    access.wire_peer(peer.clone());
    let deployment = platform_ops::pinned_with_platform_ops(
        "grant-keys-test",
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
    .expect("the program compiles no platform-op name");
    let spaces = ordo_host::spaces::Spaces::new(deployment.clone());
    let stream = access.recorder.clone();
    let keys = GrantKeys::new(pool.clone(), settings)
        .with_stream(stream.clone())
        .with_held(peer.grant_keys());
    keys.ensure_table().await.expect("$grantkeys");
    keys.ensure_table().await.expect("made once");
    // The tenant's list of who it let in, as the runtime wires it.
    let grantees = ordo_host::space_grantees::SpaceGrantees::new(pool.clone())
        .with_stream(stream.clone())
        .with_let_in(peer.let_in());
    grantees.ensure_table().await.expect("$spacegrantees");
    // As a replica reads what it holds at boot.
    peer.reload_held().await;
    let peer_ops = ordo_host::peer_ops::PeerOps::new(pool.clone(), HOME, Arc::new(|| NOW));
    let _ = peer_ops.door.set(peer.clone());
    let ops_clock = clock.clone();
    let ops = Arc::new(
        PlatformOps::new(engine, registry, Arc::new(|| NOW))
            .with_grant_keys(Arc::new(GrantKeyOps {
                keys,
                home: HOME.into(),
                now: Arc::new(move || ops_clock.load(Ordering::SeqCst)),
            }))
            .with_space_grantees(Arc::new(grantees))
            .with_peer(peer_ops),
    );
    let state = ApiState {
        registry: deployment.handle(),
        executor: Arc::new(PlatformExecutor::new(
            Arc::new(FixtureExecutor {
                spaces,
                pg: pg.clone(),
                page_size: 50,
            }),
            ops,
        )),
        access: access.clone(),
        quota: Arc::new(ordo_api::NoQuota),
        bus: Arc::new(MemoryBus::new()),
        replay: Arc::new(MemoryReplayCache::new()),
        attest: Arc::new(ordo_api::attest::NoAttestation),
        page_key: PageKey::from_secret(b"grant-keys-test"),
        sync: Default::default(),
        live_streams: Default::default(),
        refine_limits: Default::default(),
        public: Default::default(),
    };
    Harness {
        state,
        pool,
        stream,
        tenant,
        access,
        peer,
        clock,
        vars,
        pins,
    }
}

/// The tenant's owner lets the key named `name` in, or turns it off, as a
/// signed-in person with no reauth.
pub async fn lets_in(h: &Harness, name: &str, on: bool) {
    let row = serde_json::json!({
        "grantee": name,
        "from": ordo_host::grant_keys::CALLING_SPACE,
        "on": on,
    });
    let op = ordo_host::space_grantees::SET_GRANTEE;
    let (s, v) = write(h, &h.tenant, TENANT_OWNER, false, op, row).await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

/// `version` serving with `grants`, as an apply leaves it.
pub async fn serve(h: &Harness, version: &str, grants: &[cg::Expanded]) {
    cg::store(&h.pool, version, grants).await.expect("stored");
    h.pool
        .rows(&format!(
            "INSERT INTO \"$artifacts\" (\"version\", \"artifact\", \"source\", \"ddl\", \
             \"applied_at\", \"actor\") VALUES ('{version}', '{{}}', '', '', 0, 'test'); \
             INSERT INTO \"$activations\" (\"version\", \"at\", \"actor\") \
             VALUES ('{version}', 0, 'test')"
        ))
        .await
        .expect("serving");
}

/// A signed-in person's token; `touched` when they gave a reauth just now.
/// The door names a missing reauth (`presence_required`) to a session only.
pub fn token(principal: &str, touched: bool) -> String {
    if principal == OWNER {
        return if touched {
            ISSUER.person_fresh()
        } else {
            ISSUER.person_stale()
        };
    }
    ordo_identity::mint(
        &TokenKey::from_secret(&SECRET),
        &TokenSpec {
            principal: PrincipalId(principal.into()),
            expires: IStamp(9_000_000_000),
            client: None,
            user_presence_at: touched.then(|| IStamp(ordo_host::runtime::now_secs())),
            capability: None,
            delegation: None,
            session: Some(ordo_identity::SessionClaim::starting_at(IStamp(
                ordo_host::runtime::now_secs(),
            ))),
        },
    )
}

pub async fn send(h: &Harness, req: Request<Body>) -> (StatusCode, Value) {
    let resp = router(h.state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 22)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The write `op` as `who` in `space`, with a reauth just made when
/// `reauth`.
pub async fn write(
    h: &Harness,
    space: &str,
    who: &str,
    reauth: bool,
    op: &str,
    body: Value,
) -> (StatusCode, Value) {
    send(
        h,
        Request::post(format!("/op/{op}"))
            .header("x-ordo-space", space)
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {}", token(who, reauth)))
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
}

/// The deployment owner issues a key, with a reauth.
pub async fn issue(h: &Harness, body: Value) -> (StatusCode, Value) {
    write(h, HOME, OWNER, true, ISSUE, body).await
}

pub async fn issued(h: &Harness, body: Value) -> Value {
    let (s, v) = issue(h, body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v["rows"][0].clone()
}

/// The refusal of an issue, with nothing stored.
pub async fn refused(h: &Harness, body: Value) -> String {
    let before = listed(h).await.len();
    let (s, v) = issue(h, body).await;
    assert!(s.is_client_error(), "{s} {v}");
    assert_eq!(listed(h).await.len(), before, "{v}");
    v["error"]["message"].as_str().unwrap_or_default().into()
}

pub async fn list_as(h: &Harness, space: &str, who: &str) -> (StatusCode, Value) {
    send(
        h,
        Request::get(format!("/op/{KEYS}"))
            .header("x-ordo-space", space)
            .header("authorization", format!("Bearer {}", token(who, false)))
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

pub async fn listed(h: &Harness) -> Vec<Value> {
    let (s, v) = list_as(h, HOME, OWNER).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v["rows"].as_array().unwrap().clone()
}

pub fn records(h: &Harness) -> String {
    format!(
        "{:?}",
        h.stream
            .drain_all(ordo_commandlog::Timestamp(NOW + 10_000_000_000))
    )
}
