//! The console's one client to the identity service
//! (`plan-identity-service.md` 4.2, 5.4, step 6).
//!
//! The identity service holds the deployment's people and signs their
//! tokens with Ed25519. The console page gets a token from the service and
//! sends it to the console as a bearer; the console verifies it here, with
//! the service's published keys, as the door does
//! (`ordo-signin/src/identity_keys.rs`). The console holds no people of its
//! own in this mode.
//!
//! # What it does
//!
//! - Fetches `GET /.well-known/jwks.json` at boot and every
//!   [`REFRESH_ENV`].
//! - Fetches again when a token names a `kid` it does not hold, at most
//!   once per [`UNKNOWN_KID_GAP_ENV`], so forged `kid`s cannot make the
//!   console hammer the service.
//! - Keeps only Ed25519 keys whose `kid` is their RFC 7638 thumbprint.
//! - A fetched set replaces the one held whole, so a retired key verifies
//!   nothing after the next fetch.
//!
//! The set is held in memory only. The door also keeps it in its control
//! database so a restart with the service down still verifies; the console
//! has no such need, because a console restarted while the service is down
//! has nobody who can sign in anyway (plan 5.4, "the service down means no
//! new sign-in anywhere").
//!
//! # Settings
//!
//! The same names the door reads, so the one image sets them once:
//! `ORDO_IDENTITY_URL` (where the console reaches the service),
//! `ORDO_IDENTITY_ORIGIN` (its public origin: the `iss` every token carries
//! and where the page sends the browser to sign in),
//! `ORDO_IDENTITY_PLAIN_HTTP` and `ORDO_IDENTITY_DEPLOYMENT`. Unset
//! `ORDO_IDENTITY_URL` keeps the console's own sign-in, as before step 6.
//!
//! - Relays a deployment admin's management calls ([`IdentityClient::call`]):
//!   people, invites, machine keys and the audit log, with the person's
//!   own token as the bearer, so the service decides who may.
//!
//! # One client, one error
//!
//! Every call to the service goes through the shared door client
//! ([`DoorClient`], `ordo-door-client`), the one the CLI's `ordo login`
//! uses too (AGENTS.md rule 9). Every failure to reach the service, and
//! every refusal it answers, is that client's [`DoorError`], kept whole
//! with the address in [`ConsoleError::Identity`]: its code, the setting
//! it names and the service's own `retry` word. [`describe`] says it in
//! the identity service's words. A token that does not verify is a
//! [`DeploymentTokenError`], which the console's edge answers as
//! `token_refused`.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

pub use ordo_door_client::Passed;
use ordo_door_client::{DoorClient, DoorError, DoorRequest, DoorUrl};
use ordo_identity::deployment_token::{self, DeploymentClaims, DeploymentTokenError, Expect};
use ordo_identity::jose::{self, Alg, JoseError, Jwks};
use ordo_identity::origin::Origin;
use serde_json::Value;

use crate::codes::Clock;
use crate::config::{bounded, Bounds};
use crate::error::ConsoleError;

/// Where the console reaches the identity service.
pub const URL_ENV: &str = "ORDO_IDENTITY_URL";
/// The service's public origin: the `iss` the console requires, and where
/// the page sends the browser to sign in.
pub const ISSUER_ENV: &str = "ORDO_IDENTITY_ORIGIN";
/// The handle the service names in `aud`: the console's own handle,
/// `ORDO_CONSOLE_DEPLOYMENT`, when unset. A shared identity service may
/// know the deployment by another handle.
pub const DEPLOYMENT_ENV: &str = "ORDO_IDENTITY_DEPLOYMENT";
/// `on` lets `ORDO_IDENTITY_URL` be plain `http://` to a host that is not
/// loopback.
pub const PLAIN_HTTP_ENV: &str = "ORDO_IDENTITY_PLAIN_HTTP";
/// Where browsers reach the service under its origin (step 7, board
/// `upgrading-with-an-old-compose-file`, ask 1). Set, and the service's
/// origin is the console's own, the console passes `<base>` and everything
/// under it through to the service ([`IdentityClient::forward`]), so no new
/// port is needed and the passkeys' relying party stays the console's host.
pub const BASE_PATH_ENV: &str = "ORDO_IDENTITY_BASE_PATH";
/// The passkeys' relying party id, the value the service has. The page
/// reads it to tell whether it can run a reauth itself or must go to the
/// service. Unset, it is the host of [`ISSUER_ENV`], the service's own
/// default.
pub const RP_ID_ENV: &str = "ORDO_IDENTITY_RP_ID";
/// The largest request or answer the console passes through to the
/// identity service. Read when [`URL_ENV`] is set.
pub const PASS_MAX_BYTES_ENV: &str = "ORDO_CONSOLE_IDENTITY_PASS_MAX_BYTES";
/// [`PASS_MAX_BYTES_ENV`]: 1 MiB, 64 KiB to 64 MiB. Below 64 KiB a sign-in
/// page's own body may not fit; above 64 MiB one visitor can hold the
/// console's memory.
pub const PASS_MAX_BYTES: Bounds = Bounds {
    default: 1024 * 1024,
    min: 64 * 1024,
    max: 64 * 1024 * 1024,
};
/// How long one passed-through call may take.
pub const PASS_TIMEOUT_ENV: &str = "ORDO_CONSOLE_IDENTITY_PASS_TIMEOUT_SECS";
/// [`PASS_TIMEOUT_ENV`]: 30 seconds, 1 to 300.
pub const PASS_TIMEOUT_SECS: Bounds = Bounds {
    default: 30,
    min: 1,
    max: 300,
};

/// How often the key set is fetched again (the service's `max-age`).
pub const REFRESH_ENV: &str = "ORDO_CONSOLE_IDENTITY_REFRESH_SECS";
/// [`REFRESH_ENV`]: 600 seconds, 60 to 86400. Below 60 the console would
/// fetch more than once a minute for nothing; above a day a retired key
/// verifies for too long.
pub const REFRESH_SECS: Bounds = Bounds {
    default: 600,
    min: 60,
    max: 86_400,
};
/// The least time between two fetches that unknown `kid`s cause.
pub const UNKNOWN_KID_GAP_ENV: &str = "ORDO_CONSOLE_IDENTITY_UNKNOWN_KEY_GAP_SECS";
/// [`UNKNOWN_KID_GAP_ENV`]: 60 seconds, 10 to 3600. The floor is what
/// stops forged `kid`s from making the console hammer the service: at 10
/// seconds a flood causes at most 6 fetches a minute. Above an hour a
/// real key rotation waits too long to be noticed.
pub const UNKNOWN_KID_GAP_SECS: Bounds = Bounds {
    default: 60,
    min: 10,
    max: 3600,
};
/// How long one key fetch or one management call may take.
pub const CALL_TIMEOUT_ENV: &str = "ORDO_CONSOLE_IDENTITY_CALL_TIMEOUT_SECS";
/// [`CALL_TIMEOUT_ENV`]: 5 seconds, 1 to 60. A fetch blocks a sign-in, so
/// a long wait is a long stall.
pub const CALL_TIMEOUT_SECS: Bounds = Bounds {
    default: 5,
    min: 1,
    max: 60,
};
/// The largest key set the console reads.
pub const KEY_SET_MAX_BYTES_ENV: &str = "ORDO_CONSOLE_IDENTITY_KEY_SET_MAX_BYTES";
/// [`KEY_SET_MAX_BYTES_ENV`]: 64 KiB, 1 KiB to 4 MiB.
pub const KEY_SET_MAX_BYTES: Bounds = Bounds {
    default: 64 * 1024,
    min: 1024,
    max: 4 * 1024 * 1024,
};
/// Where the service publishes its token keys.
pub const JWKS_PATH: &str = "/.well-known/jwks.json";
/// The largest answer to a management call the console reads.
pub const CALL_MAX_BYTES_ENV: &str = "ORDO_CONSOLE_IDENTITY_CALL_MAX_BYTES";
/// [`CALL_MAX_BYTES_ENV`]: 512 KiB, 4 KiB to 16 MiB.
pub const CALL_MAX_BYTES: Bounds = Bounds {
    default: 512 * 1024,
    min: 4 * 1024,
    max: 16 * 1024 * 1024,
};

/// The console's limits on its calls to the identity service, from the
/// settings above.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdentityLimits {
    pub call_timeout: Duration,
    pub pass_timeout: Duration,
    pub key_set_max_bytes: usize,
    pub call_max_bytes: usize,
    pub pass_max_bytes: usize,
    pub refresh: Duration,
    pub unknown_kid_gap_secs: u64,
}

impl Default for IdentityLimits {
    fn default() -> IdentityLimits {
        IdentityLimits {
            call_timeout: Duration::from_secs(CALL_TIMEOUT_SECS.default),
            pass_timeout: Duration::from_secs(PASS_TIMEOUT_SECS.default),
            key_set_max_bytes: KEY_SET_MAX_BYTES.default as usize,
            call_max_bytes: CALL_MAX_BYTES.default as usize,
            pass_max_bytes: PASS_MAX_BYTES.default as usize,
            refresh: Duration::from_secs(REFRESH_SECS.default),
            unknown_kid_gap_secs: UNKNOWN_KID_GAP_SECS.default,
        }
    }
}

impl IdentityLimits {
    fn from_vars(get: &dyn Fn(&str) -> Option<String>) -> Result<IdentityLimits, ConsoleError> {
        Ok(IdentityLimits {
            call_timeout: Duration::from_secs(bounded(
                get,
                CALL_TIMEOUT_ENV,
                CALL_TIMEOUT_SECS,
                "seconds",
            )?),
            pass_timeout: Duration::from_secs(bounded(
                get,
                PASS_TIMEOUT_ENV,
                PASS_TIMEOUT_SECS,
                "seconds",
            )?),
            key_set_max_bytes: bounded(get, KEY_SET_MAX_BYTES_ENV, KEY_SET_MAX_BYTES, "bytes")?
                as usize,
            call_max_bytes: bounded(get, CALL_MAX_BYTES_ENV, CALL_MAX_BYTES, "bytes")? as usize,
            pass_max_bytes: bounded(get, PASS_MAX_BYTES_ENV, PASS_MAX_BYTES, "bytes")? as usize,
            refresh: Duration::from_secs(bounded(get, REFRESH_ENV, REFRESH_SECS, "seconds")?),
            unknown_kid_gap_secs: bounded(
                get,
                UNKNOWN_KID_GAP_ENV,
                UNKNOWN_KID_GAP_SECS,
                "seconds",
            )?,
        })
    }
}

// ── settings ─────────────────────────────────────────────────────────────

/// Read `ORDO_IDENTITY_URL` into the shared door address
/// ([`DoorUrl`], the one address type). `plain_ok` is
/// `ORDO_IDENTITY_PLAIN_HTTP=on`.
pub fn service_url(text: &str, plain_ok: bool) -> Result<DoorUrl, ConsoleError> {
    let url = DoorUrl::parse(text).map_err(|e| {
        ConsoleError::setting(
            URL_ENV,
            format!("is `{text}`, which {}", e.why()),
            format!(
                "Set {URL_ENV} to where the console reaches the identity service, such \
                 as http://127.0.0.1:8082 in the one image, or unset it to keep the \
                 console's own sign-in"
            ),
        )
    })?;
    if url.plain_to_remote() && !plain_ok {
        return Err(ConsoleError::setting(
            URL_ENV,
            format!(
                "is `{text}`: plain http:// to a host that is not loopback would let \
                 anyone on the way swap the keys the console trusts"
            ),
            format!(
                "Use https://, or set {PLAIN_HTTP_ENV}=on if the console and the identity \
                 service share a private network you trust"
            ),
        ));
    }
    Ok(url)
}

/// What the console needs to send people to the service and verify the
/// tokens they come back with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentitySettings {
    pub url: DoorUrl,
    /// `ORDO_IDENTITY_ORIGIN`, as the service writes it in `iss`.
    pub issuer: String,
    /// [`BASE_PATH_ENV`], checked: empty, or `/` and plain segments.
    pub base_path: String,
    /// `ordo-deployment:<handle>`, the console's own handle.
    pub audience: String,
    /// The passkeys' relying party id: [`RP_ID_ENV`], lowercased, else the
    /// issuer's host (the service's own rule, `ORDO_IDENTITY_RP_ID`).
    pub rp_id: String,
    /// The console's limits on its calls to the service.
    pub limits: IdentityLimits,
}

impl IdentitySettings {
    /// From the environment, through `get`. `handle` is the console's own
    /// deployment handle. `Ok(None)` when `ORDO_IDENTITY_URL` is unset: the
    /// console keeps its own sign-in.
    pub fn from_vars(
        get: &dyn Fn(&str) -> Option<String>,
        handle: &str,
    ) -> Result<Option<IdentitySettings>, ConsoleError> {
        let set = |k: &str| {
            get(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let Some(url_text) = set(URL_ENV) else {
            return Ok(None);
        };
        // The one on/off reader (AGENTS.md rule 9).
        let plain_ok =
            ordo_env::switch_from(set(PLAIN_HTTP_ENV).as_deref(), false).map_err(|e| {
                ConsoleError::setting(
                    PLAIN_HTTP_ENV,
                    "is not on or off".to_string(),
                    format!("{PLAIN_HTTP_ENV}: {e}"),
                )
            })?;
        let url = service_url(&url_text, plain_ok)?;
        let Some(issuer_text) = set(ISSUER_ENV) else {
            return Err(ConsoleError::setting(
                ISSUER_ENV,
                format!("is unset, and {URL_ENV} is set"),
                format!(
                    "Set {ISSUER_ENV} to the identity service's public origin, the same value \
                     the service has, such as https://console.example.com:8082. The console \
                     sends people there to sign in, and its tokens name it in `iss`"
                ),
            ));
        };
        let issuer = Origin::parse(&issuer_text).ok_or_else(|| {
            ConsoleError::setting(
                ISSUER_ENV,
                format!("is `{issuer_text}`, which is not scheme://host[:port]"),
                format!(
                    "Set {ISSUER_ENV} to the identity service's public origin, such as \
                     https://console.example.com:8082"
                ),
            )
        })?;
        // The handle the service names in `aud`. Unset, it is the console's
        // own. A shared identity service knows this deployment by its own
        // handle there (`hal`), which may differ from the console's
        // (`main`), so the two are no longer required to match.
        let audience_handle = match set(DEPLOYMENT_ENV) {
            None => handle.to_string(),
            Some(named) => {
                if !crate::config::valid_handle(&named) {
                    return Err(ConsoleError::setting(
                        DEPLOYMENT_ENV,
                        format!("is `{named}`, which is not a deployment handle"),
                        format!(
                            "Set {DEPLOYMENT_ENV} to the handle the identity service knows this \
                             deployment by (lowercase letters, digits and dashes), or unset it \
                             for `{handle}`"
                        ),
                    ));
                }
                named
            }
        };
        let base_text = set(BASE_PATH_ENV).unwrap_or_default();
        let base_path = ordo_identity::origin::base_path(&base_text).map_err(|why| {
            ConsoleError::setting(
                BASE_PATH_ENV,
                format!("is `{base_text}`, and {why}"),
                format!(
                    "Set {BASE_PATH_ENV} to the same path the identity service has, such as \
                     /identity, or unset it"
                ),
            )
        })?;
        let rp_id = set(RP_ID_ENV)
            .map(|r| r.to_ascii_lowercase())
            .unwrap_or_else(|| issuer.host().to_string());
        Ok(Some(IdentitySettings {
            url,
            issuer: issuer.to_string(),
            rp_id,
            base_path,
            audience: deployment_token::audience(&audience_handle),
            limits: IdentityLimits::from_vars(get)?,
        }))
    }

    /// Where the page sends a browser: the service's origin and its base
    /// path.
    pub fn public_url(&self) -> String {
        format!("{}{}", self.issuer.trim_end_matches('/'), self.base_path)
    }
}

// ── the one error, in the service's words ────────────────────────────────

/// A failed call to the service at `url`, said as the deployment owner
/// reads it: what happened, and which setting to look at. `url` is the
/// address and path the call went to.
pub fn describe(f: &mut fmt::Formatter<'_>, url: &str, error: &DoorError) -> fmt::Result {
    match error {
        DoorError::Busy { code, message, .. }
        | DoorError::Refused { code, message, .. }
        | DoorError::Failed { code, message, .. }
            if !code.is_empty() =>
        {
            let message = if message.is_empty() { code } else { message };
            write!(f, "the identity service refused: {message}")
        }
        DoorError::Busy { status, .. }
        | DoorError::Refused { status, .. }
        | DoorError::Failed { status, .. } => write!(
            f,
            "the identity service at {url} answered {status}; check that {URL_ENV} names the \
             identity service"
        ),
        DoorError::Unreachable { url, cause } => write!(
            f,
            "the identity service at {url} could not be reached ({cause}); check that it \
             runs and that {URL_ENV} names it"
        ),
        DoorError::TimedOut { url, secs, setting } => {
            write!(
                f,
                "the identity service at {url} did not answer in {secs} s"
            )?;
            match setting {
                Some(s) => write!(f, "; to wait longer, raise {s} (now {secs} s)"),
                None => Ok(()),
            }
        }
        DoorError::Tls { url, cause } => write!(
            f,
            "TLS to the identity service at {url} failed ({cause}); check its certificate \
             and {URL_ENV}"
        ),
        DoorError::Protocol { url, cause } => {
            write!(f, "the exchange with {url} broke: {cause}")
        }
        DoorError::Unreadable { url, why, .. } => write!(
            f,
            "the identity service at {url} answered nothing the console can use ({why})"
        ),
        DoorError::TooLarge { url, max, setting } => {
            write!(
                f,
                "the identity service at {url} answered nothing the console can use (the \
                 answer is larger than {max} bytes)"
            )?;
            match setting {
                Some(s) => write!(f, "; to read more, raise {s} (now {max} bytes)"),
                None => Ok(()),
            }
        }
        other => write!(f, "the identity service at {url}: {other}"),
    }
}

// ── the set ──────────────────────────────────────────────────────────────

/// Keep only the Ed25519 keys whose `kid` is their RFC 7638 thumbprint.
pub fn usable_set(v: &Value) -> Result<Jwks, &'static str> {
    let list = v
        .get("keys")
        .and_then(Value::as_array)
        .ok_or("no `keys` array")?;
    let kept: Vec<Value> = list
        .iter()
        .filter(|k| {
            let text = |n: &str| k.get(n).and_then(Value::as_str);
            let (Some("OKP"), Some("Ed25519"), Some(x), Some(kid)) =
                (text("kty"), text("crv"), text("x"), text("kid"))
            else {
                return false;
            };
            ordo_identity::webauthn::b64url_decode(x)
                .ok()
                .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                .and_then(|b| ed25519_dalek::VerifyingKey::from_bytes(&b).ok())
                .is_some_and(|key| deployment_token::key_id(&key) == kid)
        })
        .cloned()
        .collect();
    if kept.is_empty() {
        return Err("no Ed25519 key whose kid is its thumbprint");
    }
    let text = serde_json::json!({ "keys": kept }).to_string();
    Jwks::parse(text.as_bytes()).map_err(|e| e.0)
}

#[derive(Default)]
struct Held {
    jwks: Option<Arc<Jwks>>,
    /// When an unknown `kid` last caused a fetch.
    last_kid_fetch: Option<u64>,
}

/// The one client. Share it as an `Arc`.
pub struct IdentityClient {
    settings: IdentitySettings,
    client: DoorClient,
    held: RwLock<Held>,
    fetching: tokio::sync::Mutex<()>,
    fetches: AtomicU64,
    clock: Clock,
}

impl fmt::Debug for IdentityClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "IdentityClient({})", self.settings.url.display())
    }
}

impl IdentityClient {
    pub fn new(settings: IdentitySettings, clock: Clock) -> IdentityClient {
        let client = DoorClient::new(settings.url.clone());
        IdentityClient {
            settings,
            client,
            held: RwLock::new(Held::default()),
            fetching: tokio::sync::Mutex::new(()),
            fetches: AtomicU64::new(0),
            clock,
        }
    }

    pub fn settings(&self) -> &IdentitySettings {
        &self.settings
    }

    /// How many keys the console holds now.
    pub fn held_keys(&self) -> usize {
        self.held
            .read()
            .expect("identity keys")
            .jwks
            .as_ref()
            .map_or(0, |j| j.len())
    }

    /// How many fetches were tried since boot, ok or not.
    pub fn fetches(&self) -> u64 {
        self.fetches.load(Ordering::SeqCst)
    }

    /// Fetch the set and hold it. One fetch at a time; a caller that waited
    /// for another's fetch does not fetch again.
    pub async fn refresh(&self) -> Result<(), ConsoleError> {
        let seen = self.fetches.load(Ordering::SeqCst);
        let _one = self.fetching.lock().await;
        if self.fetches.load(Ordering::SeqCst) != seen {
            return Ok(());
        }
        let answer = self.fetch_and_keep().await;
        self.fetches.fetch_add(1, Ordering::SeqCst);
        answer
    }

    async fn fetch_and_keep(&self) -> Result<(), ConsoleError> {
        let url = self.settings.url.url(JWKS_PATH);
        let failed = |error| ConsoleError::Identity {
            url: url.clone(),
            error,
        };
        let limits = &self.settings.limits;
        let set = self
            .client
            .clone()
            .with_max_answer(limits.key_set_max_bytes)
            .with_limit_settings(CALL_TIMEOUT_ENV, KEY_SET_MAX_BYTES_ENV)
            .send(DoorRequest::get(JWKS_PATH).timeout(limits.call_timeout))
            .await
            .map_err(failed)?;
        let jwks = usable_set(&set).map_err(|why| {
            failed(DoorError::Unreadable {
                url: url.clone(),
                status: 200,
                why: why.to_string(),
            })
        })?;
        self.held.write().expect("identity keys").jwks = Some(Arc::new(jwks));
        Ok(())
    }

    /// A failed call to `path` (its query left out), as the console's
    /// error.
    fn failed(&self, path: &str, error: DoorError) -> ConsoleError {
        ConsoleError::Identity {
            url: self
                .settings
                .url
                .url(path.split('?').next().unwrap_or(path)),
            error,
        }
    }

    /// Verify a bearer token: signature and `kid` against the set held,
    /// then `iss`, `aud`, `exp` and the shape of every claim. A token that
    /// names a `kid` the console does not hold causes one fetch, unless an
    /// unknown `kid` already caused one in the last
    /// [`UNKNOWN_KID_GAP_ENV`].
    pub async fn verify(&self, token: &str) -> Result<DeploymentClaims, DeploymentTokenError> {
        if !deployment_token::is_deployment_shape(token) {
            return Err(DeploymentTokenError::Unverifiable(JoseError(
                "not-compact-jws",
            )));
        }
        self.prepare(token).await;
        let jwks = self.held.read().expect("identity keys").jwks.clone();
        let Some(jwks) = jwks else {
            return Err(DeploymentTokenError::Unverifiable(JoseError("no-keys")));
        };
        deployment_token::verify(
            token,
            &jwks,
            &Expect {
                issuer: &self.settings.issuer,
                audience: &self.settings.audience,
                now: self.clock.now(),
                leeway_secs: deployment_token::DEFAULT_LEEWAY_SECS,
            },
        )
    }

    async fn prepare(&self, token: &str) {
        let Ok(header) = jose::peek_header(token, &[Alg::EdDSA]) else {
            return;
        };
        let Some(kid) = header.kid else {
            return;
        };
        let now = self.clock.now();
        {
            let mut held = self.held.write().expect("identity keys");
            if held.jwks.as_ref().is_some_and(|j| j.has(&kid)) {
                return;
            }
            if held
                .last_kid_fetch
                .is_some_and(|t| now < t.saturating_add(self.settings.limits.unknown_kid_gap_secs))
            {
                return;
            }
            held.last_kid_fetch = Some(now);
        }
        if let Err(e) = self.refresh().await {
            eprintln!("ordo-console: a token named an unknown key, and the fetch failed: {e}");
        }
    }

    /// Fetch every [`REFRESH_ENV`] for as long as the console runs.
    pub fn spawn_refresher(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let keys = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(keys.settings.limits.refresh);
            tick.tick().await;
            loop {
                tick.tick().await;
                if let Err(e) = keys.refresh().await {
                    eprintln!("ordo-console: the scheduled fetch of the identity keys failed: {e}");
                }
            }
        })
    }

    /// One management call to the service as the person whose `bearer`
    /// it is: `method` to `path` (with its query), with a JSON body for a
    /// `POST`. The answer's JSON, or the service's refusal kept whole in
    /// [`ConsoleError::Identity`]. The token goes to the service only and
    /// is never logged.
    pub async fn call(
        &self,
        method: &'static str,
        path: &str,
        bearer: &str,
        body: Option<&Value>,
    ) -> Result<Value, ConsoleError> {
        let mut r = DoorRequest::new(method, path)
            .bearer(bearer)
            .timeout(self.settings.limits.call_timeout);
        r.body = body;
        let answer = self
            .client
            .clone()
            .with_max_answer(self.settings.limits.call_max_bytes)
            .with_limit_settings(CALL_TIMEOUT_ENV, CALL_MAX_BYTES_ENV)
            .send(r)
            .await
            .map_err(|e| self.failed(path, e))?;
        if answer.is_null() {
            return Err(self.failed(
                path,
                DoorError::Unreadable {
                    url: self.settings.url.url(path),
                    status: 200,
                    why: "with no body".into(),
                },
            ));
        }
        Ok(answer)
    }

    /// Pass a browser's request through to the service, as it came: the
    /// method, the path under the base path and its query, the headers but
    /// the hop-by-hop ones, and the body (at most [`PASS_MAX_BYTES_ENV`]).
    /// `X-Forwarded-For` gains `peer`, the address the console saw, so the
    /// service's guessing limits count each visitor and not the console.
    /// The answer comes back whole, its headers as they are.
    pub async fn forward(
        &self,
        method: &str,
        path_and_query: &str,
        headers: &[(String, Vec<u8>)],
        peer: Option<std::net::IpAddr>,
        body: Vec<u8>,
    ) -> Result<Passed, ConsoleError> {
        let mut forwarded_for: Option<String> = None;
        let mut sent: Vec<(String, Vec<u8>)> = Vec::with_capacity(headers.len() + 1);
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("x-forwarded-for") {
                forwarded_for = std::str::from_utf8(v).ok().map(str::to_string);
                continue;
            }
            sent.push((k.clone(), v.clone()));
        }
        let chain = match (forwarded_for, peer) {
            (Some(f), Some(p)) => Some(format!("{f}, {p}")),
            (None, Some(p)) => Some(p.to_string()),
            (f, None) => f,
        };
        if let Some(c) = chain {
            sent.push(("x-forwarded-for".into(), c.into_bytes()));
        }
        self.client
            .clone()
            .with_max_answer(self.settings.limits.pass_max_bytes)
            .with_limit_settings(PASS_TIMEOUT_ENV, PASS_MAX_BYTES_ENV)
            .pass(
                method,
                path_and_query,
                &sent,
                body,
                self.settings.limits.pass_timeout,
            )
            .await
            .map_err(|e| self.failed(path_and_query, e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| map.get(k).cloned()
    }

    fn refused_setting(r: Result<Option<IdentitySettings>, ConsoleError>) -> &'static str {
        r.unwrap_err().setting_name().expect("names a setting")
    }

    #[test]
    fn unset_url_keeps_the_consoles_own_sign_in() {
        assert_eq!(
            IdentitySettings::from_vars(&vars(&[]), "main").unwrap(),
            None
        );
    }

    #[test]
    fn the_settings_read_and_each_refusal_names_its_setting() {
        let ok = IdentitySettings::from_vars(
            &vars(&[
                (URL_ENV, "http://127.0.0.1:8082/"),
                (ISSUER_ENV, "https://console.example.com:8082"),
            ]),
            "main",
        )
        .unwrap()
        .unwrap();
        assert_eq!(ok.url.display(), "http://127.0.0.1:8082");
        assert_eq!(ok.issuer, "https://console.example.com:8082");
        assert_eq!(ok.audience, "ordo-deployment:main");

        let r = IdentitySettings::from_vars(&vars(&[(URL_ENV, "http://127.0.0.1:8082")]), "main");
        assert_eq!(refused_setting(r), ISSUER_ENV);
        let r = IdentitySettings::from_vars(
            &vars(&[
                (URL_ENV, "http://identity:8082"),
                (ISSUER_ENV, "https://id.example.com"),
            ]),
            "main",
        );
        assert_eq!(refused_setting(r), URL_ENV);
        assert!(IdentitySettings::from_vars(
            &vars(&[
                (URL_ENV, "http://identity:8082"),
                (ISSUER_ENV, "https://id.example.com"),
                (PLAIN_HTTP_ENV, "on"),
            ]),
            "main",
        )
        .is_ok());
        let r = IdentitySettings::from_vars(
            &vars(&[
                (URL_ENV, "https://id.example.com"),
                (ISSUER_ENV, "https://id.example.com"),
                (PLAIN_HTTP_ENV, "maybe"),
            ]),
            "main",
        );
        assert_eq!(refused_setting(r), PLAIN_HTTP_ENV);
        let r = IdentitySettings::from_vars(
            &vars(&[
                (URL_ENV, "https://id.example.com"),
                (ISSUER_ENV, "https://id.example.com/path"),
            ]),
            "main",
        );
        assert_eq!(refused_setting(r), ISSUER_ENV);
        let r = IdentitySettings::from_vars(
            &vars(&[
                (URL_ENV, "https://id.example.com"),
                (ISSUER_ENV, "https://id.example.com"),
                (DEPLOYMENT_ENV, "Not A Handle"),
            ]),
            "main",
        );
        assert_eq!(refused_setting(r), DEPLOYMENT_ENV);
        // A shared identity service knows this deployment as `hal`; the
        // console's own handle stays `main`.
        let shared = IdentitySettings::from_vars(
            &vars(&[
                (URL_ENV, "https://auth.hominem.ai"),
                (ISSUER_ENV, "https://auth.hominem.ai"),
                (DEPLOYMENT_ENV, "hal"),
            ]),
            "main",
        )
        .unwrap()
        .unwrap();
        assert_eq!(shared.audience, "ordo-deployment:hal");
        assert!(IdentitySettings::from_vars(
            &vars(&[
                (URL_ENV, "https://id.example.com"),
                (ISSUER_ENV, "https://id.example.com"),
                (DEPLOYMENT_ENV, "main"),
            ]),
            "main",
        )
        .is_ok());
    }

    #[test]
    fn a_key_whose_kid_is_not_its_thumbprint_is_dropped() {
        let key = ed25519_dalek::SigningKey::from_bytes(&[3; 32]);
        let kid = deployment_token::key_id(&key.verifying_key());
        let good = deployment_token::public_jwk(&kid, &key.verifying_key());
        let liar = deployment_token::public_jwk("chosen-by-me", &key.verifying_key());
        let body = serde_json::json!({ "keys": [good, liar] });
        let jwks = usable_set(&body).unwrap();
        assert_eq!(jwks.len(), 1);
        assert!(jwks.has(&kid) && !jwks.has("chosen-by-me"));
        let only_liar = serde_json::json!({
            "keys": [deployment_token::public_jwk("x", &key.verifying_key())]
        });
        assert!(usable_set(&only_liar).is_err());
    }

    // ── each typed failure of a call, through the real client ────────────

    /// A service on a loopback port that answers every request with
    /// `answer`, whole.
    async fn stub(answer: Vec<u8>) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let answer = answer.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = s.read(&mut buf).await;
                    let _ = s.write_all(&answer).await;
                    let _ = s.shutdown().await;
                });
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    fn json_answer(status: &str, body: &Value) -> Vec<u8> {
        let b = body.to_string();
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
             connection: close\r\n\r\n{b}",
            b.len()
        )
        .into_bytes()
    }

    fn client_at(url: &str) -> IdentityClient {
        let settings = IdentitySettings {
            url: DoorUrl::parse(url).unwrap(),
            issuer: "https://id.example.com".into(),
            base_path: String::new(),
            audience: "ordo-deployment:main".into(),
            rp_id: "id.example.com".into(),
            limits: IdentityLimits::default(),
        };
        IdentityClient::new(settings, Clock::system())
    }

    /// What the console's edge answers for `e`: status and body.
    async fn edge(e: ConsoleError) -> (u16, Value) {
        use axum::response::IntoResponse as _;
        let res = e.into_response();
        let status = res.status().as_u16();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn a_refusal_naming_a_setting_keeps_it() {
        let url = stub(json_answer(
            "409 Conflict",
            &serde_json::json!({
                "error": "last_admin", "message": "keep one admin",
                "retry": false, "setting": "ORDO_SECURITY_LEVEL",
            }),
        ))
        .await;
        let e = client_at(&url)
            .call("POST", "/people/p_1/end", "t", None)
            .await
            .unwrap_err();
        assert_eq!(e.code(), "identity_refused");
        let (status, body) = edge(e).await;
        assert_eq!(status, 409);
        assert_eq!(body["identityError"], "last_admin");
        assert_eq!(body["identitySetting"], "ORDO_SECURITY_LEVEL");
        assert_eq!(
            body["message"],
            "the identity service refused: keep one admin"
        );
        assert_eq!(body["retry"], false);
    }

    #[tokio::test]
    async fn the_services_retry_word_is_kept() {
        // A 500 the service says not to retry: before, its status alone
        // made it a retry.
        let url = stub(json_answer(
            "500 Internal Server Error",
            &serde_json::json!({
                "error": "setting_refused", "message": "m", "retry": false,
            }),
        ))
        .await;
        let e = client_at(&url)
            .call("GET", "/people", "t", None)
            .await
            .unwrap_err();
        assert!(!e.class().may_retry());
        let (status, body) = edge(e).await;
        assert_eq!(status, 502);
        assert_eq!(body["retry"], false);
    }

    #[tokio::test]
    async fn a_service_that_is_down_says_retry_and_names_the_url_setting() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
        drop(l);
        let e = client_at(&url)
            .call("GET", "/people", "t", None)
            .await
            .unwrap_err();
        assert_eq!(e.code(), "identity_service_not_answering");
        assert!(e.to_string().contains("could not be reached"), "{e}");
        let (status, body) = edge(e).await;
        assert_eq!(status, 503);
        assert_eq!(body["retry"], true);
        assert_eq!(body["setting"], URL_ENV);
        // The key fetch fails the same way, and boot goes on.
        assert!(client_at(&url).refresh().await.is_err());
    }

    fn identity_vars(extra: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let mut pairs = vec![
            (URL_ENV, "http://127.0.0.1:8082"),
            (ISSUER_ENV, "https://id.example.com"),
        ];
        pairs.extend_from_slice(extra);
        vars(&pairs)
    }

    #[test]
    fn the_identity_limits_default_to_what_they_were_and_are_read() {
        let l = IdentitySettings::from_vars(&identity_vars(&[]), "main")
            .unwrap()
            .unwrap()
            .limits;
        assert_eq!(l, IdentityLimits::default());
        assert_eq!(l.call_timeout, Duration::from_secs(5));
        assert_eq!(l.pass_timeout, Duration::from_secs(30));
        assert_eq!(l.key_set_max_bytes, 64 * 1024);
        assert_eq!(l.call_max_bytes, 512 * 1024);
        assert_eq!(l.pass_max_bytes, 1024 * 1024);
        assert_eq!(l.refresh, Duration::from_secs(600));
        assert_eq!(l.unknown_kid_gap_secs, 60);
        let l = IdentitySettings::from_vars(
            &identity_vars(&[
                (CALL_TIMEOUT_ENV, "9"),
                (PASS_TIMEOUT_ENV, "99"),
                (KEY_SET_MAX_BYTES_ENV, "2048"),
                (CALL_MAX_BYTES_ENV, "8192"),
                (PASS_MAX_BYTES_ENV, "70000"),
                (REFRESH_ENV, "120"),
                (UNKNOWN_KID_GAP_ENV, "15"),
            ]),
            "main",
        )
        .unwrap()
        .unwrap()
        .limits;
        assert_eq!(l.call_timeout, Duration::from_secs(9));
        assert_eq!(l.pass_timeout, Duration::from_secs(99));
        assert_eq!(l.key_set_max_bytes, 2048);
        assert_eq!(l.call_max_bytes, 8192);
        assert_eq!(l.pass_max_bytes, 70000);
        assert_eq!(l.refresh, Duration::from_secs(120));
        assert_eq!(l.unknown_kid_gap_secs, 15);
    }

    #[test]
    fn each_identity_limit_refuses_outside_its_range_naming_it_and_the_range() {
        for (name, below, above, range) in [
            (CALL_TIMEOUT_ENV, "0", "61", "from 1 to 60"),
            (PASS_TIMEOUT_ENV, "0", "301", "from 1 to 300"),
            (
                KEY_SET_MAX_BYTES_ENV,
                "1023",
                "4194305",
                "from 1024 to 4194304",
            ),
            (
                CALL_MAX_BYTES_ENV,
                "4095",
                "16777217",
                "from 4096 to 16777216",
            ),
            (
                PASS_MAX_BYTES_ENV,
                "65535",
                "67108865",
                "from 65536 to 67108864",
            ),
            (REFRESH_ENV, "59", "86401", "from 60 to 86400"),
            (UNKNOWN_KID_GAP_ENV, "9", "3601", "from 10 to 3600"),
        ] {
            for bad in [below, above, "soon"] {
                let r = IdentitySettings::from_vars(&identity_vars(&[(name, bad)]), "main");
                let e = r.unwrap_err();
                assert_eq!(e.setting_name(), Some(name), "{name}={bad}");
                let text = e.to_string();
                assert!(text.contains(&format!("`{bad}`")), "{text}");
                assert!(text.contains(range), "{text}");
            }
        }
    }

    #[tokio::test]
    async fn a_raised_call_limit_reads_what_the_default_refused() {
        let big = Value::String("x".repeat(CALL_MAX_BYTES.default as usize + 1));
        let url = stub(json_answer("200 OK", &big)).await;
        assert!(client_at(&url)
            .call("GET", "/people", "t", None)
            .await
            .is_err());
        let mut raised = client_at(&url);
        raised.settings.limits.call_max_bytes = 1024 * 1024;
        assert!(raised.call("GET", "/people", "t", None).await.is_ok());
    }

    #[tokio::test]
    async fn a_call_past_its_time_names_the_setting_and_its_value() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((s, _)) = l.accept().await {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    drop(s);
                });
            }
        });
        let mut c = client_at(&format!("http://127.0.0.1:{port}"));
        c.settings.limits.call_timeout = Duration::from_secs(1);
        let e = c.call("GET", "/people", "t", None).await.unwrap_err();
        assert!(
            e.to_string()
                .contains(&format!("raise {CALL_TIMEOUT_ENV} (now 1 s)")),
            "{e}"
        );
        let (status, body) = edge(e).await;
        assert_eq!(status, 503);
        assert_eq!(body["retry"], true);
        assert_eq!(body["setting"], CALL_TIMEOUT_ENV);
        // The key fetch names the same setting.
        let e = c.refresh().await.unwrap_err();
        assert_eq!(e.limit_setting(), Some(CALL_TIMEOUT_ENV));
    }

    #[tokio::test]
    async fn an_answer_too_large_is_not_read() {
        let big = Value::String("x".repeat(CALL_MAX_BYTES.default as usize + 1));
        let url = stub(json_answer("200 OK", &big)).await;
        let e = client_at(&url)
            .call("GET", "/people", "t", None)
            .await
            .unwrap_err();
        assert!(
            e.to_string()
                .contains(&format!("larger than {} bytes", CALL_MAX_BYTES.default)),
            "{e}"
        );
        assert!(e.to_string().contains(CALL_MAX_BYTES_ENV), "{e}");
        let (status, body) = edge(e).await;
        assert_eq!(status, 502);
        assert_eq!(body["retry"], false);
        assert_eq!(body["setting"], CALL_MAX_BYTES_ENV);
    }
}
