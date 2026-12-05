//! A stand-in deployment for the console's version-screen tests
//! (`rollouts.rs`, `builds.rs`).
//!
//! The door's check stays the real one (`ordo_host::IdentityAccess`, with
//! its home space). The ops behind the check are [`Ops`]: it records each
//! call with its params, answers a canned row, or refuses with a
//! door code and message a test sets. The real ops are covered in
//! `ordo-host`'s own tests.

#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, post};
use axum::{Json, Router};
use ordo_api::{AccessChecker, AccessDecision, BoundParams};
use ordo_console::config::{
    DATABASE_URL_ENV, DATA_DIR_ENV, DOOR_SPACE_ENV, DOOR_URL_ENV, MODE_ENV, ORIGIN_ENV,
    PAGE_DIR_ENV,
};
use ordo_console::{BootOptions, Clock, Console, ConsoleConfig};
use ordo_exec::PoolConfig;
use ordo_host::auth::AuthState;
use ordo_host::console_keys::{ConsoleKeyOps, ConsoleKeyStore, ConsoleKeys, ADD, LIST, REVOKE};
use ordo_identity::directory::{Directory, Provisioning};
use ordo_identity::software_authenticator::{TestAuthenticator, TestKey, DEFAULT_ORIGIN};
use ordo_identity::webauthn::b64url_encode;
use ordo_identity::{
    AccessEngine, AccessProfile, Argon2idHasher, CompleteRequest, MemorySessionRevocations,
    PasskeyProvider, PrincipalId, ProviderRegistry, RelyingParty, Role, SpaceId, TokenKey,
};
use serde_json::{json, Value};
use tower::ServiceExt;

pub const START: u64 = 1_800_000_000;
pub const HOME: &str = "home";
const SECRET: &[u8] = b"console-tenants-test-secret";

// ════════════════════════════ the deployment ═════════════════════════════

pub struct Door {
    keys: ConsoleKeyOps,
    pub ops: Ops,
    revocations: Arc<MemorySessionRevocations>,
    pub owner: Mutex<Option<PrincipalId>>,
    pub clock: Arc<AtomicU64>,
    pub auth_router: Router,
}

impl Door {
    fn access(&self) -> ordo_host::IdentityAccess {
        let space = SpaceId(HOME.into());
        let mut engine = AccessEngine::new();
        engine.set_profile(
            &space,
            Ops::home_profile(
                AccessProfile::new()
                    .allow(Role::Owner, ADD)
                    .allow(Role::Owner, LIST)
                    .allow(Role::Owner, REVOKE),
            ),
        );
        let owner = self.owner.lock().unwrap().clone();
        if let Some(o) = &owner {
            engine.set_membership(&space, o, Role::Owner);
        }
        engine.require_step_up(ADD);
        engine.require_step_up(REVOKE);
        Ops::grant(&mut engine);
        let at = self.clock.load(Ordering::SeqCst);
        ordo_host::IdentityAccess::new(
            engine,
            TokenKey::from_secret(SECRET),
            Box::new(move || at),
            Arc::new(ordo_host::metrics::Metrics::new()),
        )
        .with_revocations(self.revocations.clone())
        .with_console_home(HOME)
    }
}

fn door_error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({"error": {"code": code, "message": message}})),
    )
        .into_response()
}

/// `/op/{name}`: the door's check, then the console key ops or the tenant
/// ops.
async fn op(
    State(d): State<Arc<Door>>,
    method: axum::http::Method,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    // The real door serves a delete op on DELETE only (`method_mismatch`).
    // A stand-in that took any method hid a console that posted it.
    let _ = &method;
    let header = |k: &str| {
        headers
            .get(k)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string()
    };
    let bearer = header("authorization")
        .strip_prefix("Bearer ")
        .unwrap_or_default()
        .to_string();
    let space = header("x-ordo-space");
    let principal = match d.access().check(&bearer, &space, &name) {
        AccessDecision::Allow { principal, .. } => principal,
        _ => return door_error(StatusCode::FORBIDDEN, "access_denied", "not permitted"),
    };
    let params: serde_json::Map<String, Value> = if body.is_empty() {
        query.into_iter().map(|(k, v)| (k, json!(v))).collect()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    if [ADD, LIST, REVOKE].contains(&name.as_str()) {
        return match d
            .keys
            .execute(&name, &space, &BoundParams(params), &principal)
            .await
        {
            Ok(r) => Json(json!({"rows": r.rows})).into_response(),
            Err(e) => door_error(StatusCode::CONFLICT, e.code.as_str(), &e.message),
        };
    }
    match d.ops.execute(&name, &space, &params) {
        Ok(rows) => Json(json!({"rows": rows})).into_response(),
        Err((code, message)) => door_error(StatusCode::CONFLICT, &code, &message),
    }
}

/// `/auth/complete`: the deployment's own, plus the claim's admission.
async fn complete(State(d): State<Arc<Door>>, Json(body): Json<Value>) -> Response {
    let res = d
        .auth_router
        .clone()
        .oneshot(
            Request::post("/auth/complete")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let mut answer: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if status == StatusCode::OK && body.get("space").is_some() {
        let token = answer["token"].as_str().unwrap_or_default();
        let at = d.clock.load(Ordering::SeqCst);
        let who = ordo_identity::verify(
            &TokenKey::from_secret(SECRET),
            token,
            ordo_identity::Timestamp(at),
        )
        .unwrap()
        .principal;
        let owner = d.owner.lock().unwrap();
        let outcome = if owner.as_ref() == Some(&who) {
            "already-member"
        } else {
            "refused"
        };
        answer["admission"] = json!({"space": HOME, "outcome": outcome});
    }
    (status, Json(answer)).into_response()
}

async fn ready(State(_d): State<Arc<Door>>) -> Response {
    Json(json!({"status": "ready", "quarantined": []})).into_response()
}

pub async fn serve_door() -> (Arc<Door>, String) {
    let rp = RelyingParty::new("example.com", &[DEFAULT_ORIGIN]).unwrap();
    let passkey = Arc::new(PasskeyProvider::with_stores(
        rp,
        Arc::new(ordo_identity::MemoryPasskeyStore::new()),
        Arc::new(ordo_identity::MemoryCeremonyStore::new()),
    ));
    let mut registry = ProviderRegistry::new();
    registry
        .register("passkey", Box::new(passkey.clone()))
        .unwrap();
    let revocations = Arc::new(MemorySessionRevocations::new());
    let recorder = Arc::new(ordo_secevent::Recorder::default());
    let mut state = AuthState::new(
        registry,
        Directory::with_store(
            Provisioning::AutoOnboard,
            Arc::new(ordo_identity::MemoryDirectoryStore::new()),
        ),
        TokenKey::from_secret(SECRET),
    )
    .with_revocations(revocations.clone())
    .with_recorder(recorder.clone())
    .with_passkey(passkey);
    let clock = Arc::new(AtomicU64::new(START));
    let read = clock.clone();
    state.now = Box::new(move || read.load(Ordering::SeqCst));
    let keys = Arc::new(ConsoleKeys::new(
        ConsoleKeyStore::memory(),
        ConsoleKeys::challenge_key_from(SECRET),
        900,
        HOME,
    ));
    state.wire_console_keys(keys.clone());
    let auth = Arc::new(state);
    let read = clock.clone();
    let door = Arc::new(Door {
        auth_router: ordo_host::auth::router(Some(auth)),
        keys: ConsoleKeyOps {
            keys,
            revocations: Some(revocations.clone()),
            now: Arc::new(move || read.load(Ordering::SeqCst)),
            stream: Some(recorder),
        },
        ops: Ops::default(),
        revocations,
        owner: Mutex::new(None),
        clock,
    });
    let app = Router::new()
        .route("/auth/complete", post(complete))
        .route("/op/{name}", any(op))
        .route("/health/ready", axum::routing::get(ready))
        .with_state(door.clone())
        .fallback_service(door.auth_router.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (door, url)
}

// ═════════════════════════════ the console ═══════════════════════════════

fn url_for(db: &str) -> String {
    let c = PoolConfig::from_env();
    let mut url = format!(
        "host={} port={} user={} dbname={db}",
        c.host, c.port, c.user
    );
    if let Some(p) = &c.password {
        url.push_str(&format!(" password={p}"));
    }
    url
}

pub struct H {
    pub console: Console,
    pub router: Router,
    pub door: Arc<Door>,
    pub cookie: String,
    owner_key: TestAuthenticator,
    deployment_key: TestAuthenticator,
}

pub struct Answer {
    pub status: StatusCode,
    pub body: Value,
}

/// A console, its owner signed in and touched, linked to the door with
/// the deployment owner's passkey.
pub async fn boot(name: &str) -> H {
    let db = format!("ordo_console_v_{name}");
    let c = PoolConfig::from_env();
    ordo_exec::drop_database(&c, &db).await.expect("drop");
    ordo_exec::create_database(&c, &db).await.expect("create");
    let dir = std::env::temp_dir().join(format!(
        "ordo-console-versions-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let (door, url) = serve_door().await;
    let vars = HashMap::from([
        (DATABASE_URL_ENV.to_string(), url_for(&db)),
        (ORIGIN_ENV.to_string(), DEFAULT_ORIGIN.to_string()),
        ("ORDO_CONSOLE_RP_ID".to_string(), "example.com".to_string()),
        (DATA_DIR_ENV.to_string(), dir.display().to_string()),
        (
            PAGE_DIR_ENV.to_string(),
            dir.join("page").display().to_string(),
        ),
        (MODE_ENV.to_string(), "door-only".to_string()),
        (DOOR_URL_ENV.to_string(), url),
        (DOOR_SPACE_ENV.to_string(), HOME.to_string()),
    ]);
    let cfg = ConsoleConfig::from_vars(&|k| vars.get(k).cloned()).expect("config");
    let console = Console::boot(
        cfg,
        BootOptions {
            clock: Clock::manual(START),
            hasher: Arc::new(Argon2idHasher::weak_for_tests()),
        },
    )
    .await
    .expect("boot");
    let mut h = H {
        router: console.router(),
        console,
        door,
        cookie: String::new(),
        owner_key: TestAuthenticator {
            key: TestKey::es256(21),
            credential_id: b"console-owner".to_vec(),
            rp_id: "example.com".into(),
            origin: DEFAULT_ORIGIN.into(),
            ..TestAuthenticator::es256()
        },
        deployment_key: TestAuthenticator {
            key: TestKey::es256(52),
            credential_id: b"deployment-52".to_vec(),
            ..TestAuthenticator::es256()
        },
    };
    let code = std::fs::read_to_string(dir.join("setup-code"))
        .unwrap()
        .trim()
        .to_string();
    let begun = h.post("setup/begin", json!({"code": code})).await;
    let ch = begun.body["publicKey"]["challenge"]
        .as_str()
        .unwrap()
        .to_string();
    let CompleteRequest::PasskeyRegistration {
        client_data_json,
        attestation_object,
        ..
    } = h.owner_key.register(&ch)
    else {
        unreachable!()
    };
    let res = h
        .router
        .clone()
        .oneshot(
            Request::post("/d/main/api/setup/finish")
                .header("origin", DEFAULT_ORIGIN)
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"code": code, "challenge": ch,
                           "clientDataJSON": b64url_encode(&client_data_json),
                           "attestationObject": b64url_encode(&attestation_object)})
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    h.cookie = res
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .unwrap()
        .to_string();

    // Link by sign-in with the owner's passkey there.
    h.touch_console().await;
    // The owner registered at the deployment and was named its owner
    // there (`ORDO_DEPLOYMENT_OWNERS`): the claim step is removed.
    let named = super::link_owner::register(
        &h.door.auth_router,
        &h.deployment_key,
        SECRET,
        h.door.clock.load(Ordering::SeqCst),
    )
    .await;
    *h.door.owner.lock().unwrap() = Some(named);
    let begun = h.post("door/link/begin", json!({"kind": "sign-in"})).await;
    assert_eq!(begun.status, StatusCode::OK, "{}", begun.body);
    let ch = begun.body["challenge"].as_str().unwrap().to_string();
    let linked = h
        .post(
            "door/link/finish",
            json!({"kind": "sign-in", "credential": super::link_owner::assertion(&h.deployment_key, &ch)}),
        )
        .await;
    assert_eq!(linked.status, StatusCode::OK, "{}", linked.body);
    h
}

impl H {
    pub async fn send(&self, req: Request<Body>) -> Answer {
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        Answer {
            status,
            body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        }
    }

    pub async fn post(&self, path: &str, body: Value) -> Answer {
        let mut req = Request::post(format!("/d/main/api/{path}"))
            .header("origin", DEFAULT_ORIGIN)
            .header("content-type", "application/json");
        if !self.cookie.is_empty() {
            req = req.header("cookie", &self.cookie);
        }
        self.send(req.body(Body::from(body.to_string())).unwrap())
            .await
    }

    pub async fn get(&self, path: &str) -> Answer {
        self.send(
            Request::get(format!("/d/main/api/{path}"))
                .header("cookie", &self.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    /// The console owner's own touch, at the console.
    pub async fn touch_console(&self) {
        let begun = self.post("stepup/begin", json!({})).await;
        let ch = begun.body["publicKey"]["challenge"]
            .as_str()
            .unwrap()
            .to_string();
        let CompleteRequest::PasskeyAssertion {
            credential_id,
            client_data_json,
            authenticator_data,
            signature,
            ..
        } = self.owner_key.assert(&ch)
        else {
            unreachable!()
        };
        let done = self
            .post(
                "stepup/finish",
                json!({"challenge": ch, "credentialId": b64url_encode(&credential_id),
                       "clientDataJSON": b64url_encode(&client_data_json),
                       "authenticatorData": b64url_encode(&authenticator_data),
                       "signature": b64url_encode(&signature)}),
            )
            .await;
        assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    }

    /// The deployment owner's touch, relayed for the console's session.
    pub async fn touch_deployment(&self) {
        let begun = self.post("door/stepup/begin", json!({})).await;
        assert_eq!(begun.status, StatusCode::OK, "{}", begun.body);
        let ch = begun.body["challenge"].as_str().unwrap().to_string();
        let CompleteRequest::PasskeyAssertion {
            challenge,
            credential_id,
            client_data_json,
            authenticator_data,
            signature,
        } = self.deployment_key.assert(&ch)
        else {
            unreachable!()
        };
        let done = self
            .post(
                "door/stepup/finish",
                json!({"session": begun.body["session"], "credential": {
                    "kind": "passkey_assertion", "challenge": challenge.0,
                    "credential_id": b64url_encode(&credential_id),
                    "client_data_json": b64url_encode(&client_data_json),
                    "authenticator_data": b64url_encode(&authenticator_data),
                    "signature": b64url_encode(&signature)}}),
            )
            .await;
        assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    }

    pub async fn audit(&self) -> Vec<(String, String)> {
        self.console
            .store()
            .pool()
            .rows("SELECT action, outcome FROM audit ORDER BY id")
            .await
            .expect("audit")
            .into_iter()
            .map(|r| {
                (
                    r[0].clone().unwrap_or_default(),
                    r[1].clone().unwrap_or_default(),
                )
            })
            .collect()
    }
}

// ═════════════════════════════ the ops ═════════════════════════════

/// The rollout ops the stand-in answers, in the home space.
pub const ROLLOUT_OPS: [&str; 8] = [
    "std.deployment.rollout.status",
    "std.deployment.rollout.start",
    "std.deployment.rollout.resume",
    "std.deployment.rollout.skip",
    "std.deployment.rollout.retry",
    "std.deployment.rollout.abort",
    "std.deployment.rollout.finish",
    "std.deployment.rollout.hold",
];
pub const SOAK_OPS: [&str; 2] = ["std.deployment.closeSoak", "std.deployment.revertSoak"];
pub const BUILD_OPS: [&str; 5] = [
    "std.deployment.tenantBuilds",
    "std.deployment.setTenantBuild",
    "std.deployment.joinTenantBuild",
    "std.deployment.leaveTenantBuild",
    "std.deployment.removeTenantBuild",
];
pub const ROLLBACK_CHECK: &str = "std.deployment.rollbackCheck";

/// Ops that ask for the deployment owner's own touch at the door. The
/// rollout controls do not (owner, 2026-11-05).
fn touch_ops() -> Vec<&'static str> {
    let mut v = vec![BUILD_OPS[1], BUILD_OPS[2], BUILD_OPS[3], BUILD_OPS[4]];
    v.extend(SOAK_OPS);
    v
}

/// Records every op the door allowed, with its params, and answers a
/// canned row or a refusal a test set.
#[derive(Default)]
pub struct Ops {
    calls: Mutex<Vec<(String, Value)>>,
    refusals: Mutex<HashMap<String, (String, String)>>,
}

impl Ops {
    pub fn home_profile(profile: AccessProfile) -> AccessProfile {
        ROLLOUT_OPS
            .iter()
            .chain(SOAK_OPS.iter())
            .chain(BUILD_OPS.iter())
            .chain([ROLLBACK_CHECK].iter())
            .fold(profile, |p, op| p.allow(Role::Owner, op))
    }

    pub fn grant(engine: &mut AccessEngine) {
        for op in touch_ops() {
            engine.require_step_up(op);
        }
    }

    /// Make calls to `op` refuse with the door's `code` and `message`.
    pub fn refuse(&self, op: &str, code: &str, message: &str) {
        self.refusals
            .lock()
            .unwrap()
            .insert(op.into(), (code.into(), message.into()));
    }

    /// The params of every call to `op`, oldest first.
    pub fn calls_to(&self, op: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(n, _)| n == op)
            .map(|(_, p)| p.clone())
            .collect()
    }

    pub fn execute(
        &self,
        name: &str,
        _space: &str,
        params: &serde_json::Map<String, Value>,
    ) -> Result<Vec<Value>, (String, String)> {
        let params = Value::Object(params.clone());
        self.calls
            .lock()
            .unwrap()
            .push((name.to_string(), params.clone()));
        if let Some((code, message)) = self.refusals.lock().unwrap().get(name) {
            return Err((code.clone(), message.clone()));
        }
        if name == BUILD_OPS[0] {
            return Ok(vec![json!({"builds": [
                {"name": "beta", "version": "v2", "tenants": ["spc_a"]}
            ]})]);
        }
        if name == ROLLOUT_OPS[0] {
            return Ok(vec![json!({"open": {"id": "rol_1", "state": "running"}})]);
        }
        // Echo the params: a test reads what reached the door.
        let mut row = params;
        row["op"] = json!(name);
        row["id"] = json!("rol_1");
        row["strategy"] = json!("canary");
        Ok(vec![row])
    }
}
