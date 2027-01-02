//! The console server (`plan-console.md` 5.1 and 5.3): health, strict
//! headers, and the calls the page makes. People sign in at the identity
//! service, and every call carries its token as a bearer.
//!
//! Every route sits under a deployment handle, `/d/<handle>/...`
//! (`plan-console.md` 11); `/` redirects to the one open source holds.
//! Every state-changing call is a POST that must carry the console's own
//! `Origin`, and every one is written to the audit log with who, what, when
//! and the outcome.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, ORIGIN, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
    X_FRAME_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::config::{ConsoleConfig, DOOR_URL_ENV, LISTEN_ENV, STEP_UP_WINDOW_SECS};
use crate::door::DoorClient;
use crate::door_as::{DeploymentDoor, DoorAs};
use crate::error::ConsoleError;
use crate::identity::IdentityClient;
use crate::page::Page;
use crate::runtime::spec::Patch;
use crate::runtime::Runtime;
use crate::sealing::ConsoleKey;
use crate::store::{RevisionRow, Store};
use ordo_identity::clock::Clock;
use ordo_identity::deployment_token::{DeploymentClaims, Kind};

/// The page's policy: nothing from anywhere but the console itself and the
/// identity service at `origin`, which the page calls for its tokens and
/// touches (`plan-identity-service.md` 5.4), and no framing.
pub fn csp_with_identity(origin: &str) -> String {
    format!(
        "default-src 'self'; connect-src 'self' {origin}; frame-ancestors 'none'; \
         base-uri 'none'; form-action 'self'"
    )
}

/// What a boot can be handed besides its settings.
pub struct BootOptions {
    pub clock: Clock,
}

impl Default for BootOptions {
    fn default() -> BootOptions {
        BootOptions {
            clock: Clock::system(),
        }
    }
}

/// The running console. Cheap to clone.
#[derive(Clone)]
pub struct Console(Arc<Inner>);

struct Inner {
    cfg: ConsoleConfig,
    store: Store,
    clock: Clock,
    page: Page,
    /// The deployment's runtime through the supervisor's socket, in
    /// supervise mode only. Door-only mode holds none, and so no way to
    /// start, stop or change the deployment.
    runtime: Option<Runtime>,
    /// The deployment's door (`crate::door_as`). `None` when no door
    /// address is known (door-only mode without `ORDO_CONSOLE_DOOR_URL`).
    door: Option<DeploymentDoor>,
    /// The one client to the identity service (`crate::identity`).
    identity: Arc<IdentityClient>,
    /// The page's Content-Security-Policy.
    csp: HeaderValue,
}

/// Who is calling and what the audit row says about it.
struct Call {
    deployment: String,
    actor: String,
    detail: String,
}

/// A successful answer: a JSON body.
struct Reply {
    body: Value,
}

impl Reply {
    fn json(body: Value) -> Reply {
        Reply { body }
    }
}

impl IntoResponse for Reply {
    fn into_response(self) -> Response {
        (StatusCode::OK, Json(self.body)).into_response()
    }
}

/// What a call needs from the person's token.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Need {
    /// Signed in.
    Signed,
    /// Signed in, with a passkey touch in the step-up window.
    Touch,
}

/// Who a call is from: a person with a token from the identity service.
struct Who {
    token: String,
    claims: DeploymentClaims,
}

impl Who {
    /// The audit's name for them.
    fn actor(&self) -> String {
        format!("{}:{}", self.claims.kind.as_str(), self.claims.sub)
    }

    /// The door, called as them with their own token.
    fn door<'a>(&self, c: &'a Console) -> Result<DoorAs<'a>, ConsoleError> {
        Ok(deployment_door(c)?.as_person(&self.token))
    }
}

/// The bearer token a call carries, if any.
fn bearer(headers: &HeaderMap) -> Option<String> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
}

/// How far a token's `touched_at` may sit ahead of the console's clock.
const TOUCH_LEEWAY_SECS: u64 = ordo_identity::deployment_token::DEFAULT_LEEWAY_SECS;

/// Was the person's last touch within the step-up window? A touch from the
/// future past the leeway is not a touch, as at the door.
fn fresh_token_touch(touched_at: Option<u64>, now: u64) -> bool {
    touched_at.is_some_and(|t| {
        t <= now.saturating_add(TOUCH_LEEWAY_SECS) && now.saturating_sub(t) <= STEP_UP_WINDOW_SECS
    })
}

fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T, ConsoleError> {
    let body = if body.iter().all(u8::is_ascii_whitespace) {
        b"{}".as_slice()
    } else {
        body
    };
    serde_json::from_slice(body).map_err(|e| ConsoleError::BadRequest(e.to_string()))
}

/// A POST that changes something: origin checked, audited.
macro_rules! action {
    ($name:ident, $action:literal, $inner:ident) => {
        async fn $name(
            State(c): State<Console>,
            Path(handle): Path<String>,
            headers: HeaderMap,
            body: Bytes,
        ) -> Response {
            let mut call = Call {
                deployment: handle,
                actor: "anonymous".into(),
                detail: String::new(),
            };
            let result = match c.admit(&call, &headers, true) {
                Ok(()) => $inner(&c, &mut call, &headers, &body).await,
                Err(e) => Err(e),
            };
            c.finish(&call, $action, result).await
        }
    };
}

/// A GET that reads.
macro_rules! read {
    ($name:ident, $inner:ident) => {
        async fn $name(
            State(c): State<Console>,
            Path(handle): Path<String>,
            headers: HeaderMap,
        ) -> Response {
            let mut call = Call {
                deployment: handle,
                actor: "anonymous".into(),
                detail: String::new(),
            };
            let result = match c.admit(&call, &headers, false) {
                Ok(()) => $inner(&c, &mut call, &headers).await,
                Err(e) => Err(e),
            };
            match result {
                Ok(r) => r.into_response(),
                Err(e) => e.into_response(),
            }
        }
    };
}

read!(session_route, session_get);
read!(runtime_route, runtime_get);
read!(revisions_route, revisions_list);
action!(apply_route, "runtime.apply", runtime_apply);
read!(door_route, door_status);
read!(door_health_route, door_health);
read!(own_health_route, own_health);
action!(rollback_route, "runtime.rollback", runtime_rollback);
action!(restart_route, "runtime.restart", runtime_restart);

// The Deploys screen (step 4), in its own file.
/// The Deployment people screen's routes (identity service, step 6).
mod admins;
/// The Tenant builds screen's routes (versions increment 16).
mod builds;
mod deploys;
pub(crate) use deploys::VERSIONS;
/// The People screen's routes (step 8).
mod people;
/// The Rollouts and Moves screens' routes (versions increments 7, 10, 11a).
mod rollouts;
/// The settings screens' route (step 6).
mod settings;
mod shares; // Shares and links, and the security log (step 9).
/// The Tenants screen's routes (step 5).
mod tenants;
mod usage; // The Usage screen (step 7).
/// The Maintenance windows screen's routes (owner, 2026-11-04).
mod windows;

impl Console {
    /// Open the database, run migrations and file the deployment.
    pub async fn boot(cfg: ConsoleConfig, opts: BootOptions) -> Result<Console, ConsoleError> {
        let now = opts.clock.now();
        let store = Store::open(&cfg.database).await?;
        store.migrate(now).await?;
        store
            .ensure_deployment(
                &cfg.deployment,
                cfg.door_url.as_deref(),
                cfg.mode.as_str(),
                now,
            )
            .await?;
        let page = Page::load(&cfg.page_dir);
        let settings = &cfg.identity;
        let identity = Arc::new(IdentityClient::new(settings.clone(), opts.clock.clone()));
        // Not fatal: the service may start after the console. Until it
        // answers, tokens are refused with `token_refused`, and the first
        // one with a key the console lacks fetches again.
        if let Err(e) = identity.refresh().await {
            eprintln!("ordo-console: the identity service's keys were not fetched at boot: {e}");
        }
        identity.spawn_refresher();
        eprintln!(
            "ordo-console: people sign in at the identity service at {}",
            settings.issuer
        );
        let csp = HeaderValue::from_str(&csp_with_identity(&settings.issuer)).map_err(|_| {
            ConsoleError::setting(
                crate::identity::ISSUER_ENV,
                format!("is `{}`, which cannot be put in a header", settings.issuer),
                format!(
                    "Set {} to an origin such as https://console.example.com:8082",
                    crate::identity::ISSUER_ENV
                ),
            )
        })?;
        // The console's sealing key, made here at first boot in either mode:
        // runtime secrets are sealed with it.
        let sealing = ConsoleKey::load_or_create(&cfg.runtime.key_file)?;
        let door = cfg.door.clone().map(|url| {
            DeploymentDoor::new(
                &cfg.door_space,
                DoorClient::new(url)
                    .with_call_timeout(cfg.door_timeout)
                    .with_max_answer(cfg.door_max_answer)
                    .with_limit_settings(
                        crate::config::DOOR_TIMEOUT_ENV,
                        crate::config::DOOR_MAX_ANSWER_ENV,
                    ),
            )
        });
        let runtime = cfg.runtime.socket.clone().map(|socket| {
            Runtime::new(
                &cfg.deployment,
                store.clone(),
                opts.clock.clone(),
                sealing.clone(),
                ordo_supervisor::SupervisorClient::new(socket),
                cfg.listen.port(),
            )
        });
        if let Some(rt) = &runtime {
            sync_until_done(rt.clone()).await;
        }
        let console = Console(Arc::new(Inner {
            page,
            cfg,
            store,
            clock: opts.clock,
            runtime,
            door,
            identity,
            csp,
        }));
        let dep = console.0.cfg.deployment.clone();
        console
            .0
            .store
            .audit(&dep, "system", "console.boot", "ok", "", now)
            .await?;
        Ok(console)
    }

    pub fn clock(&self) -> &Clock {
        &self.0.clock
    }

    pub fn store(&self) -> &Store {
        &self.0.store
    }

    pub fn config(&self) -> &ConsoleConfig {
        &self.0.cfg
    }

    /// The deployment's runtime, in supervise mode.
    pub fn runtime(&self) -> Option<&Runtime> {
        self.0.runtime.as_ref()
    }

    /// Nothing to stop: the supervisor runs the deployment, and stops it
    /// itself. Kept so a caller that ends a console reads the same.
    pub async fn shutdown(&self) {}

    /// The routes.
    pub fn router(&self) -> Router {
        Router::new()
            .route("/health/live", get(live))
            .route("/health/ready", get(ready))
            .route("/", get(root))
            .route("/assets/{*path}", get(asset))
            .route("/d/{handle}", get(to_page))
            .route("/d/{handle}/", get(page))
            .route("/d/{handle}/{*rest}", get(page_deep))
            .route("/d/{handle}/api/status", get(status))
            .route("/d/{handle}/api/session", get(session_route))
            .route("/d/{handle}/api/runtime", get(runtime_route))
            .route("/d/{handle}/api/runtime/revisions", get(revisions_route))
            .route("/d/{handle}/api/runtime/apply", post(apply_route))
            .route("/d/{handle}/api/runtime/rollback", post(rollback_route))
            .route("/d/{handle}/api/runtime/restart", post(restart_route))
            .route("/d/{handle}/api/door", get(door_route))
            .route("/d/{handle}/api/door/health", get(door_health_route))
            .route("/d/{handle}/api/health", get(own_health_route))
            .merge(deploys::routes())
            .merge(tenants::routes())
            .merge(people::routes())
            .merge(settings::routes())
            .merge(usage::routes())
            .merge(shares::routes())
            .merge(admins::routes())
            .merge(windows::routes())
            .merge(rollouts::routes())
            .merge(builds::routes())
            .layer(axum::middleware::map_response_with_state(
                self.clone(),
                strict_headers,
            ))
            .merge(self.identity_passthrough())
            .with_state(self.clone())
    }

    /// The identity service under the console's own origin, when its base
    /// path is set (`ORDO_IDENTITY_BASE_PATH`): `<base>` and everything
    /// under it pass through to the service as they came, its answers with
    /// its own headers (its pages carry their own policy). Outside the
    /// console's strict headers on purpose. No routes otherwise.
    fn identity_passthrough(&self) -> Router<Console> {
        let base = self.0.identity.settings().base_path.clone();
        if base.is_empty() {
            return Router::new();
        }
        Router::new()
            .route(&base, axum::routing::any(identity_passthrough))
            .route(
                &format!("{base}/"),
                axum::routing::any(identity_passthrough),
            )
            .route(
                &format!("{base}/{{*rest}}"),
                axum::routing::any(identity_passthrough),
            )
    }

    /// Listen and serve until interrupted.
    pub async fn serve(self) -> Result<(), ConsoleError> {
        let addr = self.0.cfg.listen;
        let listener = tokio::net::TcpListener::bind(addr).await.map_err(|e| {
            ConsoleError::setting_caused(
                LISTEN_ENV,
                format!("is {addr}, and the console could not listen there"),
                format!("Set {LISTEN_ENV} to a free address and port"),
                e,
            )
        })?;
        eprintln!(
            "ordo-console: listening on {addr} for deployment `{}`",
            self.0.cfg.deployment
        );
        // The visitor's address reaches the identity service's guessing
        // limits through a passed-through call (`identity_passthrough`).
        let served = axum::serve(
            listener,
            self.router()
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(stop_signal())
        .await
        .map_err(|e| ConsoleError::Internal(format!("the server stopped: {e}")));
        self.shutdown().await;
        served
    }

    fn now(&self) -> u64 {
        self.0.clock.now()
    }

    /// The deployment is one this console manages, and a write comes from
    /// the console's own page.
    fn admit(&self, call: &Call, headers: &HeaderMap, write: bool) -> Result<(), ConsoleError> {
        if call.deployment != self.0.cfg.deployment {
            return Err(ConsoleError::UnknownDeployment(call.deployment.clone()));
        }
        if write {
            let origin = headers.get(ORIGIN).and_then(|v| v.to_str().ok());
            if origin != Some(self.0.cfg.origin.as_str()) {
                return Err(ConsoleError::OriginRefused);
            }
        }
        Ok(())
    }

    /// Write the audit row, then answer.
    async fn finish(
        &self,
        call: &Call,
        action: &str,
        result: Result<Reply, ConsoleError>,
    ) -> Response {
        let outcome = match &result {
            Ok(_) => "ok".to_string(),
            Err(e) => format!("refused:{}", e.code()),
        };
        if let Err(e) = self
            .0
            .store
            .audit(
                &call.deployment,
                &call.actor,
                action,
                &outcome,
                &call.detail,
                self.now(),
            )
            .await
        {
            eprintln!(
                "ordo-console: the audit row for {action} by {} ({outcome}) was not written: {e}",
                call.actor
            );
        }
        match result {
            Ok(r) => r.into_response(),
            Err(e) => e.into_response(),
        }
    }

    /// Who a call is from: the bearer token, verified with the identity
    /// service's published keys (`iss`, `aud`, `exp`, signature), from a
    /// person, and with a touch in the step-up window when `need` asks for
    /// one.
    async fn who(
        &self,
        call: &mut Call,
        headers: &HeaderMap,
        need: Need,
    ) -> Result<Who, ConsoleError> {
        let token = bearer(headers).ok_or(ConsoleError::NotSignedIn)?;
        let claims = self
            .0
            .identity
            .verify(&token)
            .await
            .map_err(ConsoleError::TokenRefused)?;
        call.actor = format!("{}:{}", claims.kind.as_str(), claims.sub);
        // A person only. A machine key has no page, and a break-glass
        // token is for the host's own `ordo` CLI (plan 5.8): neither uses
        // the console.
        if claims.kind != Kind::Person {
            return Err(ConsoleError::PersonOnly);
        }
        if need == Need::Touch && !fresh_token_touch(claims.touched_at, self.now()) {
            return Err(ConsoleError::StepUpNeeded {
                window_secs: STEP_UP_WINDOW_SECS,
            });
        }
        Ok(Who { token, claims })
    }
}

/// Ctrl-C, or SIGTERM: what `docker stop` and an orchestrator send.
async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// One browser request passed through to the identity service (see
/// `Console::identity_passthrough`). A service that does not answer is the
/// console's own `identity_service_not_answering`, which says to retry.
async fn identity_passthrough(State(c): State<Console>, req: axum::extract::Request) -> Response {
    let client = c.0.identity.clone();
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.ip());
    let method = req.method().as_str().to_string();
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "/".into());
    let headers: Vec<(String, Vec<u8>)> = req
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str().to_string(), v.as_bytes().to_vec()))
        .collect();
    let max = client.settings().limits.pass_max_bytes;
    let body = match axum::body::to_bytes(req.into_body(), max).await {
        Ok(b) => b.to_vec(),
        Err(_) => {
            return ConsoleError::BadRequest(format!(
                "a request to the identity service is at most {max} bytes; to allow more, \
                 raise {} (now {max} bytes)",
                crate::identity::PASS_MAX_BYTES_ENV
            ))
            .into_response()
        }
    };
    match client
        .forward(&method, &path_and_query, &headers, peer, body)
        .await
    {
        Ok(p) => {
            let mut res = Response::new(axum::body::Body::from(p.body));
            *res.status_mut() = StatusCode::from_u16(p.status).unwrap_or(StatusCode::BAD_GATEWAY);
            for (k, v) in p.headers {
                if let (Ok(name), Ok(value)) = (
                    axum::http::HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_bytes(&v),
                ) {
                    res.headers_mut().append(name, value);
                }
            }
            res
        }
        Err(e) => e.into_response(),
    }
}

async fn strict_headers(State(c): State<Console>, mut res: Response) -> Response {
    let h = res.headers_mut();
    h.insert(CONTENT_SECURITY_POLICY, c.0.csp.clone());
    h.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    if !h.contains_key(CACHE_CONTROL) {
        h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    h.insert(
        "cross-origin-opener-policy",
        HeaderValue::from_static("same-origin"),
    );
    res
}

async fn live() -> Json<Value> {
    Json(json!({ "status": "live" }))
}

/// Ready once booted. It never asks the deployment; it reports whether the
/// console's own database answers, and stays ready when it does not, so
/// the sign-in page keeps answering (`plan-console.md` 5.2). It stays ready
/// while the child is down or crash-looping too (6.2), and says which.
async fn ready(State(c): State<Console>) -> Json<Value> {
    let db = tokio::time::timeout(Duration::from_secs(1), c.0.store.pool().rows("SELECT 1")).await;
    let database = match db {
        Ok(Ok(_)) => "ok",
        _ => "unreachable",
    };
    // Asked of the supervisor, briefly: the console's readiness never
    // waits on it.
    let deployment = match &c.0.runtime {
        Some(s) => match tokio::time::timeout(Duration::from_secs(1), s.status()).await {
            Ok(Ok(st)) => json!(st.state),
            _ => json!("unknown"),
        },
        None => json!("door-only"),
    };
    Json(json!({ "status": "ready", "consoleDatabase": database, "deployment": deployment }))
}

async fn root(State(c): State<Console>) -> Redirect {
    Redirect::to(&format!("/d/{}/", c.0.cfg.deployment))
}

async fn to_page(Path(handle): Path<String>) -> Redirect {
    Redirect::to(&format!("/d/{handle}/"))
}

/// The page shell for a deployment this console manages. The page routes
/// itself from the path.
async fn page(State(c): State<Console>, Path(handle): Path<String>) -> Response {
    if handle != c.0.cfg.deployment {
        return ConsoleError::UnknownDeployment(handle).into_response();
    }
    c.0.page.index()
}

/// A deeper page route (`/d/<handle>/owners`). An unknown `api/` path is a
/// JSON 404, never the page.
async fn page_deep(
    State(c): State<Console>,
    Path((handle, rest)): Path<(String, String)>,
) -> Response {
    if rest == "api" || rest.starts_with("api/") {
        return (
            StatusCode::NOT_FOUND,
            Json(
                json!({ "error": "not_found", "message": "no such console call", "retry": false }),
            ),
        )
            .into_response();
    }
    page(State(c), Path(handle)).await
}

async fn asset(State(c): State<Console>, Path(path): Path<String>) -> Response {
    c.0.page.asset(&path).await
}

/// What the page needs before anyone signs in: where to sign in. The page
/// asks the identity service for a token for `audience`, and sends the
/// browser to `origin` to sign in when it has none.
async fn status(State(c): State<Console>, Path(handle): Path<String>) -> Response {
    if handle != c.0.cfg.deployment {
        return ConsoleError::UnknownDeployment(handle).into_response();
    }
    let i = c.0.identity.settings();
    Json(json!({
        "deployment": handle,
        "identity": {
            "origin": i.public_url(),
            "audience": i.audience,
            "rpId": i.rp_id,
        },
    }))
    .into_response()
}

async fn session_get(
    c: &Console,
    call: &mut Call,
    headers: &HeaderMap,
) -> Result<Reply, ConsoleError> {
    let Who { claims, .. } = c.who(call, headers, Need::Signed).await?;
    Ok(Reply::json(json!({
        "person": claims.sub,
        "kind": claims.kind.as_str(),
        "sid": claims.sid,
        "createdAt": claims.iat,
        "endsAt": claims.exp,
        "touchFreshUntil": claims.touched_at.map(|t| t + STEP_UP_WINDOW_SECS),
    })))
}

/// The runtime, or the door-only refusal that names the setting.
fn supervisor(c: &Console) -> Result<&Runtime, ConsoleError> {
    c.0.runtime.as_ref().ok_or(ConsoleError::DoorOnly)
}

/// The first sync with the supervisor (`crate::runtime`), at boot. The
/// supervisor binds its socket before it starts any child, so it answers
/// at once in the one image; should it not, boot goes on and the sync is
/// tried again every 5 s in the background, said in the log.
async fn sync_until_done(rt: Runtime) {
    match rt.sync().await {
        Ok(s) => eprintln!("ordo-console: runtime in step with the supervisor: {s:?}"),
        Err(e) => {
            eprintln!(
                "ordo-console: the supervisor did not answer the first sync ({e}); trying \
                 again every 5 s"
            );
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    match rt.sync().await {
                        Ok(s) => {
                            eprintln!("ordo-console: runtime in step with the supervisor: {s:?}");
                            return;
                        }
                        Err(e) => eprintln!("ordo-console: the sync failed again: {e}"),
                    }
                }
            });
        }
    }
}

fn revision_json(r: &RevisionRow) -> Value {
    let settings: Value = serde_json::from_str(&r.settings).unwrap_or_else(|_| json!({}));
    let secrets: Value = serde_json::from_str(&r.secret_refs).unwrap_or_else(|_| json!([]));
    json!({
        "number": r.number,
        "settings": settings,
        "secrets": secrets,
        "actor": r.actor,
        "reason": r.reason,
        "outcome": r.outcome,
        "detail": r.detail,
        "createdAt": r.created_at,
        "decidedAt": r.decided_at,
    })
}

/// The Runtime screen: status, the live revision, the last log lines. In
/// door-only mode it says the console has no runtime control.
async fn runtime_get(
    c: &Console,
    call: &mut Call,
    headers: &HeaderMap,
) -> Result<Reply, ConsoleError> {
    let who = c.who(call, headers, Need::Signed).await?;
    match &c.0.runtime {
        Some(s) => Ok(Reply::json(s.describe().await?)),
        None => Ok(Reply::json(door_only_runtime(c, &who).await)),
    }
}

/// The Runtime screen in door-only mode (`plan-console.md` 9.2): read-only,
/// what the deployment reports through its door (`/health/ready`, and
/// `/health/deep` with its boot record, G16), and nothing about the process,
/// which the console does not see. A silent door is "not answering", no more.
async fn door_only_runtime(c: &Console, who: &Who) -> Value {
    let message = ConsoleError::DoorOnly.to_string();
    let Ok(door) = who.door(c) else {
        return json!({
            "mode": "door-only",
            "message": message,
            "answering": false,
            "reported": null,
            "doorError": format!(
                "no door address is set; set {DOOR_URL_ENV} to the deployment's door"
            ),
        });
    };
    let health = door.health().await;
    let answering = health["ready"]["error"] != "deployment_not_answering";
    let boot = health["deep"].get("boot").cloned().unwrap_or(Value::Null);
    json!({
        "mode": "door-only",
        "message": message,
        "answering": answering,
        "reported": { "ready": health["ready"], "deep": health["deep"], "boot": boot },
        "doorError": null,
    })
}

async fn revisions_list(
    c: &Console,
    call: &mut Call,
    headers: &HeaderMap,
) -> Result<Reply, ConsoleError> {
    let _ = c.who(call, headers, Need::Signed).await?;
    let rows = c.0.store.revisions(&call.deployment, 100).await?;
    let live = c.0.store.live_revision(&call.deployment).await?;
    Ok(Reply::json(json!({
        "live": live,
        "revisions": rows.iter().map(revision_json).collect::<Vec<_>>(),
    })))
}

async fn runtime_apply(
    c: &Console,
    call: &mut Call,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Reply, ConsoleError> {
    let who = c.who(call, headers, Need::Touch).await?;
    let sup = supervisor(c)?;
    let patch: Patch = parse(body)?;
    let actor = who.actor();
    let result = sup.apply(&patch, &actor).await;
    call.detail = match &result {
        Ok(a) => format!("revision={} {}", a.revision, a.diff.summary()),
        Err(ConsoleError::SettingsRefused { revision, .. }) => format!("revision={revision}"),
        Err(ConsoleError::RolledBack { revision, to, .. }) => {
            format!("revision={revision} rolled_back_to={to}")
        }
        Err(_) => String::new(),
    };
    let a = result?;
    Ok(Reply::json(json!({
        "revision": a.revision,
        "diff": a.diff,
        "status": sup.status().await?,
    })))
}

#[derive(Deserialize)]
struct RollbackBody {
    revision: u64,
    #[serde(default)]
    reason: String,
}

async fn runtime_rollback(
    c: &Console,
    call: &mut Call,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Reply, ConsoleError> {
    let who = c.who(call, headers, Need::Touch).await?;
    let sup = supervisor(c)?;
    let req: RollbackBody = parse(body)?;
    let actor = who.actor();
    let result = sup.rollback(req.revision, &req.reason, &actor).await;
    call.detail = match &result {
        Ok(a) => format!("to={} revision={}", req.revision, a.revision),
        Err(ConsoleError::RolledBack { revision, to, .. }) => {
            format!(
                "to={} revision={revision} rolled_back_to={to}",
                req.revision
            )
        }
        Err(_) => format!("to={}", req.revision),
    };
    let a = result?;
    Ok(Reply::json(json!({
        "revision": a.revision,
        "diff": a.diff,
        "status": sup.status().await?,
    })))
}

async fn runtime_restart(
    c: &Console,
    call: &mut Call,
    headers: &HeaderMap,
    _body: &[u8],
) -> Result<Reply, ConsoleError> {
    let _ = c.who(call, headers, Need::Touch).await?;
    let sup = supervisor(c)?;
    sup.restart().await?;
    let status = sup.status().await?;
    call.detail = format!("revision={}", status.live);
    Ok(Reply::json(json!({ "status": status })))
}

/// The deployment's door, or the refusal that names the setting.
fn deployment_door(c: &Console) -> Result<&DeploymentDoor, ConsoleError> {
    c.0.door.as_ref().ok_or_else(|| {
        ConsoleError::setting(
            DOOR_URL_ENV,
            "is not set, so the console does not know where the deployment is",
            format!(
                "Set {DOOR_URL_ENV} to the deployment's address, such as https://app.example.com"
            ),
        )
    })
}

/// The deployment's door, for the page: its address, and whether it
/// answers.
async fn door_status(
    c: &Console,
    call: &mut Call,
    headers: &HeaderMap,
) -> Result<Reply, ConsoleError> {
    let who = c.who(call, headers, Need::Signed).await?;
    let reachable = who.door(c)?.reachable().await;
    Ok(Reply::json(json!({
        "door": deployment_door(c)?.client().url().display(),
        "reachable": reachable.is_ok(),
        "reachError": reachable.err().map(|e| e.to_string()),
    })))
}

/// What the console says of itself: how old the keys are that it checks
/// people's tokens with. Apart from the door's health, so it answers when the
/// door does not. Anyone signed in may ask, so it leaves the service's address
/// out.
async fn own_health(
    c: &Console,
    call: &mut Call,
    headers: &HeaderMap,
) -> Result<Reply, ConsoleError> {
    let _ = c.who(call, headers, Need::Signed).await?;
    let keys = c.0.identity.key_set_health().without_address();
    Ok(Reply::json(json!({
        "identity_keys": keys.json(),
        "warnings": keys.warning().into_iter().collect::<Vec<_>>(),
    })))
}

/// Health from the door (`plan-console.md` 4.1).
async fn door_health(
    c: &Console,
    call: &mut Call,
    headers: &HeaderMap,
) -> Result<Reply, ConsoleError> {
    let who = c.who(call, headers, Need::Signed).await?;
    let mut out = who.door(c)?.health().await;
    out["door"] = json!(deployment_door(c)?.client().url().display());
    Ok(Reply::json(out))
}
