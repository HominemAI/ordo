//! The identity service, the door's check and the signed-in console the
//! console's tests share.
//!
//! The identity service is a fake issuer: an Ed25519 signer and a JWKS
//! route on a real socket, as `ordo-host/tests/identity_tokens.rs` has it.
//! [`Gate`] is the door's real check over that issuer's keys
//! (`ordo_host::IdentityAccess`), in front of whatever stand-in a suite
//! puts behind it. [`H`] is a console that calls the door as a person, with
//! their own token.

#![allow(dead_code)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use ed25519_dalek::SigningKey;
use ordo_api::{AccessChecker, AccessDecision};
use ordo_console::config::{
    DATABASE_URL_ENV, DATA_DIR_ENV, DOOR_SPACE_ENV, DOOR_URL_ENV, MODE_ENV, ORIGIN_ENV,
    PAGE_DIR_ENV,
};
use ordo_console::identity::{ISSUER_ENV, URL_ENV};
use ordo_console::{BootOptions, Clock, Console, ConsoleConfig};
use ordo_exec::PoolConfig;
use ordo_host::identity_keys::{IdentityKeyStore, IdentityKeys, IdentitySettings};
use ordo_identity::deployment_token::{self, DeploymentClaims, Kind, ROLE_ADMIN};
use ordo_identity::software_authenticator::DEFAULT_ORIGIN;
use ordo_identity::{AccessEngine, TokenKey};
use serde_json::{json, Value};
use tower::ServiceExt;

pub const START: u64 = 1_800_000_000;
pub const ISS: &str = "https://console.example.com:8082";
/// The person [`claims`] and [`H`] sign in.
pub const ADA: &str = "p_ada";
const SECRET: &[u8] = b"console-identity-test-secret";

// ════════════════════════════ the identity service ═══════════════════════

#[derive(Clone)]
pub struct Issuer {
    pub published: Arc<Mutex<Value>>,
    pub hits: Arc<AtomicUsize>,
    pub url: String,
    /// Every management call it took: method, path, bearer, body.
    pub calls: Calls,
    /// Answer `presence_required` to the next write, as the service does
    /// to a person whose touch is stale there.
    pub stale: Arc<std::sync::atomic::AtomicBool>,
    /// Send an `ETag` with the keys and answer 304 to it. Off, it is a
    /// service from before the console checked.
    pub tagged: Arc<std::sync::atomic::AtomicBool>,
}

/// The management calls the fake service took: method, path, bearer, body.
pub type Calls = Arc<Mutex<Vec<(String, String, String, Value)>>>;

/// What the fake service answers a management call.
fn service_answer(method: &str, path: &str, stale: bool) -> (StatusCode, Value) {
    if method == "POST" && stale {
        return (
            StatusCode::FORBIDDEN,
            json!({"error": "presence_required", "message": "touch your passkey"}),
        );
    }
    match (method, path) {
        ("GET", "/people") => (
            StatusCode::OK,
            json!({"people": [{"id": "p_ada", "displayName": "Ada", "role": "admin",
                "createdAt": START, "endedAt": null}]}),
        ),
        ("GET", "/invites") => (StatusCode::OK, json!({"invites": []})),
        ("GET", "/machine-keys") => (StatusCode::OK, json!({"machineKeys": []})),
        ("GET", p) if p.starts_with("/audit") => (
            StatusCode::OK,
            json!({"entries": [{"seq": 2, "action": "invite.issued"}],
                "verified": {"ok": true, "rows": 2, "checkpoints": 0}}),
        ),
        ("POST", "/invites") => (
            StatusCode::OK,
            json!({"id": "i_1", "link": "https://id.example.com/join#s3cret", "expiresAt": START + 60}),
        ),
        ("POST", "/people/p_last/end") => (
            StatusCode::CONFLICT,
            json!({"error": "last_admin", "message": "that is the last admin"}),
        ),
        ("POST", p) if p.starts_with("/people/") => (StatusCode::OK, json!({"ended": "p_eli"})),
        ("POST", "/machine-keys") => (
            StatusCode::OK,
            json!({"id": "m_1", "secret": "ordo-mk-v1:m_1:abc"}),
        ),
        ("POST", "/machine-keys/m_1/end") => {
            (StatusCode::OK, json!({"ended": "m_1", "sessions": 0}))
        }
        _ => (
            StatusCode::NOT_FOUND,
            json!({"error": "not_found", "message": path}),
        ),
    }
}

impl Issuer {
    pub async fn start(keys: &[&SigningKey]) -> Issuer {
        let published = Arc::new(Mutex::new(Value::Null));
        let hits = Arc::new(AtomicUsize::new(0));
        let tagged = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (p, h, t) = (published.clone(), hits.clone(), tagged.clone());
        let calls: Calls = Arc::default();
        let stale = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (log, st) = (calls.clone(), stale.clone());
        let app = Router::new()
            .route(
                "/.well-known/jwks.json",
                get(move |asked: HeaderMap| {
                    let (p, h, t) = (p.clone(), h.clone(), t.clone());
                    async move {
                        let set = p.lock().unwrap().to_string();
                        let tag = format!(
                            "\"{}\"",
                            ordo_identity::webauthn::b64url_encode(set.as_bytes())
                        );
                        let tagged = t.load(Ordering::SeqCst);
                        if tagged && header(&asked, "if-none-match") == tag {
                            return StatusCode::NOT_MODIFIED.into_response();
                        }
                        h.fetch_add(1, Ordering::SeqCst);
                        if tagged {
                            return ([("etag", tag)], set).into_response();
                        }
                        set.into_response()
                    }
                }),
            )
            .fallback(move |req: Request<Body>| {
                let (log, st) = (log.clone(), st.clone());
                async move {
                    let method = req.method().to_string();
                    let path = req
                        .uri()
                        .path_and_query()
                        .map(|p| p.to_string())
                        .unwrap_or_default();
                    let bearer = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let bytes = axum::body::to_bytes(req.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                    log.lock()
                        .unwrap()
                        .push((method.clone(), path.clone(), bearer, body));
                    let (s, v) = service_answer(&method, &path, st.swap(false, Ordering::SeqCst));
                    (s, Json(v))
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let i = Issuer {
            published,
            hits,
            url,
            calls,
            stale,
            tagged,
        };
        i.publish(keys);
        i
    }

    pub fn publish(&self, keys: &[&SigningKey]) {
        let keys: Vec<Value> = keys
            .iter()
            .map(|k| deployment_token::public_jwk(&kid(k), &k.verifying_key()))
            .collect();
        *self.published.lock().unwrap() = json!({ "keys": keys });
    }

    /// Answers with the whole key set.
    pub fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

pub fn kid(k: &SigningKey) -> String {
    deployment_token::key_id(&k.verifying_key())
}

pub fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

pub fn claims(kind: Kind, touched_at: Option<u64>) -> DeploymentClaims {
    let sub = match kind {
        Kind::Person => ADA,
        Kind::Machine => "m_ci",
        Kind::Breakglass => "breakglass:root",
    };
    DeploymentClaims {
        iss: ISS.into(),
        aud: deployment_token::audience("main"),
        sub: sub.into(),
        kind,
        role: ROLE_ADMIN.into(),
        client: "console".into(),
        sid: "s_1".into(),
        touched_at,
        grants: if kind == Kind::Machine {
            vec![ordo_identity::deployment_token::GRANT_DEPLOYMENT.into()]
        } else {
            Vec::new()
        },
        iat: START,
        exp: START + 600,
        jti: "j_1".into(),
    }
}

pub fn sign(c: &DeploymentClaims, k: &SigningKey) -> String {
    deployment_token::sign(c, &kid(k), k)
}

// ═════════════════════════════ the door's check ══════════════════════════

/// The door's check on the issuer's tokens, with a clock of its own.
pub struct Gate {
    pub keys: Arc<IdentityKeys>,
    pub clock: Arc<AtomicU64>,
}

impl Gate {
    pub async fn new(issuer: &Issuer) -> Gate {
        let clock = Arc::new(AtomicU64::new(START));
        let read = clock.clone();
        let keys = Arc::new(IdentityKeys::new(
            IdentitySettings {
                url: ordo_host::identity_keys::service_url(&issuer.url, false).unwrap(),
                issuer: ISS.into(),
                audience: deployment_token::audience("main"),
            },
            IdentityKeyStore::memory(),
            Arc::new(move || read.load(Ordering::SeqCst)),
        ));
        keys.boot().await.expect("door keys");
        Gate { keys, clock }
    }

    /// Whether `op` may run in `space` for the bearer in `headers`: who
    /// called, or the door's refusal. `home` is the deployment's own space.
    #[allow(clippy::result_large_err)]
    pub async fn admit(
        &self,
        engine: AccessEngine,
        home: &str,
        headers: &HeaderMap,
        space: &str,
        op: &str,
    ) -> Result<String, Response> {
        let bearer = bearer(headers);
        self.keys.prepare(&bearer).await;
        let read = self.clock.clone();
        let access = ordo_host::IdentityAccess::new(
            engine,
            TokenKey::from_secret(SECRET),
            Box::new(move || read.load(Ordering::SeqCst)),
            Arc::new(ordo_host::metrics::Metrics::new()),
        )
        .with_console_home(home)
        .with_identity_keys(self.keys.clone());
        match access.check(&bearer, space, op) {
            AccessDecision::Allow { principal, .. } => Ok(principal),
            AccessDecision::Deny => {
                let code = if access.presence_required(&bearer, space, op) {
                    "presence_required"
                } else {
                    "access_denied"
                };
                Err(door_error(StatusCode::FORBIDDEN, code, code))
            }
        }
    }
}

pub fn bearer(headers: &HeaderMap) -> String {
    header(headers, "authorization")
        .strip_prefix("Bearer ")
        .unwrap_or_default()
        .to_string()
}

pub fn header(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

pub fn door_error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({"error": {"code": code, "message": message}})),
    )
        .into_response()
}

/// Serve a stand-in door on a real socket; its address.
pub async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    url
}

// ═════════════════════════════ the console ═══════════════════════════════

pub fn url_for(db: &str) -> String {
    let c = PoolConfig::from_env();
    let mut url = format!(
        "host={} port={} user={} dbname={db}",
        c.host, c.port, c.user
    );
    if let Some(p) = &c.password {
        url.push_str(&format!(" password={}", p.reveal()));
    }
    url
}

/// An empty console database and data directory for one test.
pub async fn place(suite: &str, name: &str) -> (String, PathBuf) {
    let db = format!("ordo_console_{suite}_{name}");
    let c = PoolConfig::from_env();
    ordo_exec::drop_database(&c, &db).await.expect("drop");
    ordo_exec::create_database(&c, &db).await.expect("create");
    let dir = std::env::temp_dir().join(format!(
        "ordo-console-{suite}-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    (db, dir)
}

/// The settings of a console on the identity service, in door-only mode.
pub fn vars(
    db: &str,
    dir: &std::path::Path,
    door_url: &str,
    home: &str,
    issuer: &Issuer,
) -> HashMap<String, String> {
    HashMap::from([
        (DATABASE_URL_ENV.to_string(), url_for(db)),
        (ORIGIN_ENV.to_string(), DEFAULT_ORIGIN.to_string()),
        (DATA_DIR_ENV.to_string(), dir.display().to_string()),
        (
            PAGE_DIR_ENV.to_string(),
            dir.join("page").display().to_string(),
        ),
        (MODE_ENV.to_string(), "door-only".to_string()),
        (DOOR_URL_ENV.to_string(), door_url.to_string()),
        (DOOR_SPACE_ENV.to_string(), home.to_string()),
        (URL_ENV.to_string(), issuer.url.clone()),
        (ISSUER_ENV.to_string(), ISS.to_string()),
    ])
}

/// Boot a console with `vars`, its clock stopped at [`START`].
pub async fn console(vars: &HashMap<String, String>) -> Console {
    let cfg = ConsoleConfig::from_vars(&|k| vars.get(k).cloned()).expect("config");
    Console::boot(
        cfg,
        BootOptions {
            clock: Clock::manual(START),
        },
    )
    .await
    .expect("boot")
}

pub struct Answer {
    pub status: StatusCode,
    pub body: Value,
}

/// A console with a person signed in at the identity service, whose last
/// touch is too old for a write until [`H::touch`].
pub struct H<D> {
    pub console: Console,
    pub router: Router,
    pub door: Arc<D>,
    key: SigningKey,
    /// The token every call carries; empty when signed out.
    bearer: Mutex<String>,
}

impl<D> H<D> {
    pub fn new(console: Console, door: Arc<D>, key: SigningKey) -> H<D> {
        let bearer = sign(&claims(Kind::Person, Some(START - 400)), &key);
        H {
            router: console.router(),
            console,
            door,
            key,
            bearer: Mutex::new(bearer),
        }
    }

    /// The person touches their passkey at the identity service: the page
    /// gets a token that says so.
    pub fn touch(&self) {
        *self.bearer.lock().unwrap() = sign(&claims(Kind::Person, Some(START)), &self.key);
    }

    /// The token the next call carries.
    pub fn bearer(&self) -> String {
        self.bearer.lock().unwrap().clone()
    }

    pub fn sign_out(&self) {
        self.bearer.lock().unwrap().clear();
    }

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

    fn request(&self, method: &str, path: &str) -> axum::http::request::Builder {
        let req = Request::builder()
            .method(method)
            .uri(format!("/d/main/api/{path}"));
        let bearer = self.bearer.lock().unwrap();
        if bearer.is_empty() {
            req
        } else {
            req.header("authorization", format!("Bearer {bearer}"))
        }
    }

    pub async fn post(&self, path: &str, body: Value) -> Answer {
        let req = self
            .request("POST", path)
            .header("origin", DEFAULT_ORIGIN)
            .header("content-type", "application/json");
        self.send(req.body(Body::from(body.to_string())).unwrap())
            .await
    }

    pub async fn get(&self, path: &str) -> Answer {
        self.send(self.request("GET", path).body(Body::empty()).unwrap())
            .await
    }

    /// Every audit row as (action, outcome), oldest first.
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
