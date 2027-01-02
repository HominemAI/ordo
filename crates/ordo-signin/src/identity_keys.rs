//! The door's one client to the identity service's keys
//! (`plan-identity-service.md` 4.2, step 3).
//!
//! The identity service signs deployment tokens with Ed25519 and publishes
//! the public halves at `GET /.well-known/jwks.json`. The door verifies
//! those tokens with this client and holds no deployment people itself.
//!
//! # What it does
//!
//! - Holds and follows the set through the one client the console uses too
//!   ([`ordo_identity_keys::KeySetClient`]): a check every
//!   `ORDO_IDENTITY_KEY_CHECK_SECS`, a full read every
//!   `ORDO_IDENTITY_REFRESH_SECS`, and one when a token names a `kid` it
//!   does not hold.
//! - Writes every set it read to `$identitykeys` in the control database,
//!   and reads it back at boot. So a door that restarts while the service is
//!   down still verifies the tokens already issued: the thing that manages
//!   the deployment must not be a dependency of it (owner, 2026-10-27). Only
//!   new sign-ins wait for the service.
//!
//! # Where it reaches
//!
//! `ORDO_IDENTITY_URL`: plain `http://` to loopback (the one image,
//! `http://127.0.0.1:8082`), `https://` anywhere, and plain `http://` to
//! another host only with `ORDO_IDENTITY_PLAIN_HTTP=on`, because a set
//! fetched in the clear can be swapped on the way. It is the deployment
//! owner's own sibling service, so it is reached directly and not through
//! the egress kernel, which is for hosts a customer names. The bytes go
//! through the one client to such an address (`ordo-door-client`).
//!
//! # One error
//!
//! Every failure is [`KeySetError`], which keeps its cause and says
//! whether a retry can help. The door never fails a request on it: a door
//! with no keys refuses deployment tokens, with the reason in the security
//! record.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use ordo_door_client::DoorUrl;
use ordo_exec::{sql_lit, Pool};
use ordo_identity::deployment_token::{self, DeploymentClaims, DeploymentTokenError, Expect};
use ordo_identity::jose::{self, Alg, JoseError, Jwks};
use ordo_identity::origin::Origin;
use ordo_identity::StoreFault;
use ordo_identity_keys::{usable_set, KeepSet, KeySetClient, Now};
pub use ordo_identity_keys::{
    KeySetError, KeySetLimits, JWKS_PATH, KEY_SET_CHECK_SECS, KEY_SET_CHECK_SECS_MAX,
    KEY_SET_CHECK_SECS_MIN, MAX_SET_BYTES, UNKNOWN_KID_GAP_SECS, URL_ENV,
};

/// The `iss` the door expects: the service's public origin.
pub const ISSUER_ENV: &str = "ORDO_IDENTITY_ORIGIN";
/// The handle the door's tokens name in `aud`.
pub const DEPLOYMENT_ENV: &str = "ORDO_IDENTITY_DEPLOYMENT";
/// `on` lets `ORDO_IDENTITY_URL` be plain `http://` to a host that is not
/// loopback.
pub const PLAIN_HTTP_ENV: &str = "ORDO_IDENTITY_PLAIN_HTTP";
/// Said wherever a deployment without the identity service refuses a
/// deployment person.
pub use ordo_env::HOW_TO_TURN_ON_IDENTITY as HOW_TO_TURN_ON;
/// The handle when [`DEPLOYMENT_ENV`] is unset: the console's and the
/// service's `main`.
pub const DEFAULT_DEPLOYMENT: &str = "main";

/// How often the set is read whole by default (`ORDO_IDENTITY_REFRESH_SECS`,
/// 60 to 86400).
pub const REFRESH_SECS: u64 = deployment_token::KEY_SET_REFRESH_SECS;
/// How long one call may take, by default ([`FETCH_TIMEOUT_ENV`], 1 to 60).
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(deployment_token::KEY_SET_FETCH_SECS);
/// The setting behind [`FETCH_TIMEOUT`].
pub const FETCH_TIMEOUT_ENV: &str = "ORDO_IDENTITY_FETCH_TIMEOUT_SECS";
/// The setting behind [`MAX_SET_BYTES`], 1 KiB to 4 MiB.
pub const MAX_SET_BYTES_ENV: &str = "ORDO_IDENTITY_KEY_SET_MAX_BYTES";

static REFRESH: AtomicU64 = AtomicU64::new(REFRESH_SECS);
static CHECK: AtomicU64 = AtomicU64::new(KEY_SET_CHECK_SECS);
static KID_GAP: AtomicU64 = AtomicU64::new(UNKNOWN_KID_GAP_SECS);
static FETCH_SECS: AtomicU64 = AtomicU64::new(FETCH_TIMEOUT.as_secs());
static SET_BYTES: AtomicU64 = AtomicU64::new(MAX_SET_BYTES as u64);

/// Set the five limits from the deployment's settings: the time between two
/// full reads, between two checks for a change and between two reads an
/// unknown `kid` causes, the time one call may take and the largest set
/// read. Called once at boot, like `federation::set_fetch_timeout_secs`; the
/// host checks the ranges.
pub fn set_limits(
    refresh_secs: u64,
    check_secs: u64,
    unknown_kid_gap_secs: u64,
    fetch_secs: u64,
    max_bytes: u64,
) {
    REFRESH.store(refresh_secs, Ordering::Relaxed);
    CHECK.store(check_secs, Ordering::Relaxed);
    KID_GAP.store(unknown_kid_gap_secs, Ordering::Relaxed);
    FETCH_SECS.store(fetch_secs, Ordering::Relaxed);
    SET_BYTES.store(max_bytes, Ordering::Relaxed);
}

/// The limits in force.
pub fn limits() -> KeySetLimits {
    KeySetLimits {
        refresh: Duration::from_secs(REFRESH.load(Ordering::Relaxed)),
        check: Duration::from_secs(CHECK.load(Ordering::Relaxed)),
        unknown_kid_gap_secs: KID_GAP.load(Ordering::Relaxed),
        timeout: Duration::from_secs(FETCH_SECS.load(Ordering::Relaxed)),
        timeout_setting: FETCH_TIMEOUT_ENV,
        max_bytes: SET_BYTES.load(Ordering::Relaxed) as usize,
        max_bytes_setting: MAX_SET_BYTES_ENV,
    }
}

// ── settings ─────────────────────────────────────────────────────────────

/// Read `ORDO_IDENTITY_URL` into the shared door address
/// ([`ordo_door_client::DoorUrl`], the one address type). `plain_ok` is
/// `ORDO_IDENTITY_PLAIN_HTTP=on`.
pub fn service_url(text: &str, plain_ok: bool) -> Result<DoorUrl, String> {
    let url = DoorUrl::parse(text).map_err(|e| {
        format!(
            "is `{text}`, which {}. Set it to where the door reaches the identity \
             service, such as http://127.0.0.1:8082 in the one image",
            e.why()
        )
    })?;
    if url.plain_to_remote() && !plain_ok {
        return Err(format!(
            "is `{text}`: plain http:// to a host that is not loopback would let anyone \
             on the way swap the keys the door trusts. Use https://, or set \
             {PLAIN_HTTP_ENV}=on if the door and the identity service share a private \
             network you trust"
        ));
    }
    Ok(url)
}

fn valid_handle(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 63
        && h.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// What the door needs to verify deployment tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentitySettings {
    pub url: DoorUrl,
    /// The `iss` every token must carry: `ORDO_IDENTITY_ORIGIN`, as the
    /// service writes it.
    pub issuer: String,
    /// `ordo-deployment:<handle>`.
    pub audience: String,
}

impl IdentitySettings {
    /// From the environment, through `get`. `Ok(None)` when
    /// `ORDO_IDENTITY_URL` is unset: the door then accepts no deployment
    /// token, and says so at boot. A bad value is the setting's name and
    /// what to do, for the boot refusal.
    pub fn from_vars(
        get: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Option<IdentitySettings>, (&'static str, String)> {
        let set = |k: &str| {
            get(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let Some(url_text) = set(URL_ENV) else {
            return Ok(None);
        };
        // The one on/off reader (AGENTS.md rule 9).
        let plain_ok = ordo_env::switch_from(set(PLAIN_HTTP_ENV).as_deref(), false)
            .map_err(|e| (PLAIN_HTTP_ENV, e))?;
        let url = service_url(&url_text, plain_ok).map_err(|e| (URL_ENV, e))?;
        let Some(issuer_text) = set(ISSUER_ENV) else {
            return Err((
                ISSUER_ENV,
                format!(
                    "is unset, and {URL_ENV} is set. Set {ISSUER_ENV} to the identity \
                     service's public origin, the same value the service has, such as \
                     https://console.example.com:8082. Its tokens name it in `iss`"
                ),
            ));
        };
        let issuer = Origin::parse(&issuer_text).ok_or_else(|| {
            (
                ISSUER_ENV,
                format!(
                    "is `{issuer_text}`, which is not scheme://host[:port]. Set it to the \
                     identity service's public origin, such as https://console.example.com:8082"
                ),
            )
        })?;
        let handle = set(DEPLOYMENT_ENV).unwrap_or_else(|| DEFAULT_DEPLOYMENT.into());
        if !valid_handle(&handle) {
            return Err((
                DEPLOYMENT_ENV,
                format!(
                    "is `{handle}`, which is not a deployment handle. Set it to lowercase \
                     letters, digits and dashes, at most 63, the same value the identity \
                     service has, or unset it for `{DEFAULT_DEPLOYMENT}`"
                ),
            ));
        }
        Ok(Some(IdentitySettings {
            url,
            issuer: issuer.to_string(),
            audience: deployment_token::audience(&handle),
        }))
    }

    /// [`IdentitySettings::from_vars`] over the process environment.
    pub fn from_env() -> Result<Option<IdentitySettings>, (&'static str, String)> {
        IdentitySettings::from_vars(&|k: &str| std::env::var(k).ok())
    }
}

// ── the stored copy ──────────────────────────────────────────────────────

const DDL: &str = r#"CREATE TABLE IF NOT EXISTS "$identitykeys" (
  "source"     text   PRIMARY KEY,
  "jwks"       text   NOT NULL,
  "fetched_at" bigint NOT NULL
)"#;

enum Backend {
    Pg(Pool),
    Memory(Mutex<Option<(String, u64)>>),
}

/// Where the last set fetched is kept: `$identitykeys` in the control
/// database, one row per service address.
#[derive(Clone)]
pub struct IdentityKeyStore(Arc<Backend>);

fn fault(e: ordo_exec::PoolError) -> StoreFault {
    crate::store_failure::pool_fault(
        e,
        "the identity service's keys could not be read or written",
    )
}

impl IdentityKeyStore {
    /// Over the control database.
    pub fn pg(pool: Pool) -> IdentityKeyStore {
        IdentityKeyStore(Arc::new(Backend::Pg(pool)))
    }

    /// In memory. For tests.
    pub fn memory() -> IdentityKeyStore {
        IdentityKeyStore(Arc::new(Backend::Memory(Mutex::new(None))))
    }

    /// Make the table if it is missing.
    pub async fn ensure_table(&self) -> Result<(), StoreFault> {
        if let Backend::Pg(pool) = self.0.as_ref() {
            pool.rows(DDL).await.map_err(fault)?;
        }
        Ok(())
    }

    /// The set stored for `source`, and when it was fetched.
    pub async fn load(&self, source: &str) -> Result<Option<(String, u64)>, StoreFault> {
        match self.0.as_ref() {
            Backend::Memory(m) => Ok(m.lock().expect("identity keys memory").clone()),
            Backend::Pg(pool) => {
                let rows = pool
                    .rows(&format!(
                        r#"SELECT "jwks", "fetched_at" FROM "$identitykeys" WHERE "source" = {}"#,
                        sql_lit(source)
                    ))
                    .await
                    .map_err(fault)?;
                Ok(rows.first().and_then(|r| {
                    let jwks = r.first().cloned().flatten()?;
                    let at = r.get(1).cloned().flatten()?.parse().ok()?;
                    Some((jwks, at))
                }))
            }
        }
    }

    /// Keep `jwks` as the set for `source`.
    pub async fn save(&self, source: &str, jwks: &str, at: u64) -> Result<(), StoreFault> {
        match self.0.as_ref() {
            Backend::Memory(m) => {
                *m.lock().expect("identity keys memory") = Some((jwks.to_string(), at));
                Ok(())
            }
            Backend::Pg(pool) => {
                pool.rows(&format!(
                    r#"INSERT INTO "$identitykeys" ("source", "jwks", "fetched_at")
                       VALUES ({s}, {j}, {at})
                       ON CONFLICT ("source") DO UPDATE
                       SET "jwks" = EXCLUDED."jwks", "fetched_at" = EXCLUDED."fetched_at""#,
                    s = sql_lit(source),
                    j = sql_lit(jwks),
                ))
                .await
                .map_err(fault)?;
                Ok(())
            }
        }
    }
}

#[async_trait::async_trait]
impl KeepSet for IdentityKeyStore {
    async fn keep(&self, source: &str, jwks: &str, at: u64) -> Result<(), StoreFault> {
        self.save(source, jwks, at).await
    }
}

// ── the set ──────────────────────────────────────────────────────────────

/// Where the set comes from.
enum Source {
    /// The identity service, and the copy kept of its last answer.
    Service {
        set: Arc<KeySetClient>,
        store: IdentityKeyStore,
    },
    /// [`ProcessIssuer`]'s one key, which nothing serves: it is never read
    /// again and never stored.
    Process(Arc<Jwks>),
}

/// The door's keys. Share it as an `Arc`.
pub struct IdentityKeys {
    /// The `iss` and `aud` every token must carry.
    issuer: String,
    audience: String,
    source: Source,
}

impl fmt::Debug for IdentityKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.source {
            Source::Service { set, .. } => write!(f, "IdentityKeys({})", set.source()),
            Source::Process(_) => write!(f, "IdentityKeys(this process)"),
        }
    }
}

impl IdentityKeys {
    /// Under the limits in force ([`limits`]).
    pub fn new(settings: IdentitySettings, store: IdentityKeyStore, now: Now) -> IdentityKeys {
        IdentityKeys::with_limits(settings, store, now, limits())
    }

    /// Under limits of the caller's own.
    pub fn with_limits(
        settings: IdentitySettings,
        store: IdentityKeyStore,
        now: Now,
        limits: KeySetLimits,
    ) -> IdentityKeys {
        let set = KeySetClient::new("identity keys", settings.url, limits, now)
            .keeping(Arc::new(store.clone()));
        IdentityKeys {
            issuer: settings.issuer,
            audience: settings.audience,
            source: Source::Service {
                set: Arc::new(set),
                store,
            },
        }
    }

    /// Is the key trusted here this process's own ([`ProcessIssuer`])? Only
    /// `ordo dev` makes one.
    pub fn of_this_process(&self) -> bool {
        matches!(self.source, Source::Process(_))
    }

    /// The set to verify with.
    fn held(&self) -> Option<Arc<Jwks>> {
        match &self.source {
            Source::Service { set, .. } => set.held(),
            Source::Process(jwks) => Some(jwks.clone()),
        }
    }

    /// How many keys the door holds now.
    pub fn held_keys(&self) -> usize {
        self.held().map_or(0, |j| j.len())
    }

    /// At boot: the stored set first, so the door verifies even when the
    /// service is down, then a read of the service's. A failed read is
    /// answered, not fatal; the caller logs it. A failed read of the store
    /// is answered the same way, after the service was asked.
    pub async fn boot(&self) -> Result<(), KeySetError> {
        let Source::Service { set, store } = &self.source else {
            return Ok(());
        };
        let stored = store.load(&set.source()).await;
        if let Ok(Some((text, at))) = &stored {
            set.hold_copy(text, *at);
        }
        set.refresh().await?;
        stored.map(|_| ()).map_err(KeySetError::Store)
    }

    /// Read the set whole, hold it, and store it ([`KeySetClient::refresh`]).
    pub async fn refresh(&self) -> Result<(), KeySetError> {
        match &self.source {
            Source::Service { set, .. } => set.refresh().await,
            Source::Process(_) => Ok(()),
        }
    }

    /// Before a token is checked ([`KeySetClient::prepare`]).
    pub async fn prepare(&self, token: &str) {
        if let Source::Service { set, .. } = &self.source {
            set.prepare(token).await;
        }
    }

    /// Verify a deployment token against the set held: signature and
    /// `kid`, then `iss`, `aud`, `exp` (`deployment_token::verify`). No set
    /// held is a refusal, `no-keys`.
    pub fn verify(&self, token: &str, now: u64) -> Result<DeploymentClaims, DeploymentTokenError> {
        let jwks = self.held();
        let Some(jwks) = jwks else {
            return Err(DeploymentTokenError::Unverifiable(JoseError("no-keys")));
        };
        deployment_token::verify(
            token,
            &jwks,
            &Expect {
                issuer: &self.issuer,
                audience: &self.audience,
                now,
                leeway_secs: deployment_token::DEFAULT_LEEWAY_SECS,
            },
        )
    }

    /// Verify a token another deployment presents (`ordo-peer+jwt`,
    /// `ordo-client+jwt`; `plan-federation-grants.md` 5, step G3) against
    /// the set held: the service signs them with the same keys. No set held
    /// is `no-keys`.
    pub fn verify_peer(
        &self,
        token: &str,
        expect: &ordo_identity::peer_token::Expect<'_>,
    ) -> Result<ordo_identity::peer_token::PeerClaims, ordo_identity::peer_token::PeerTokenError>
    {
        let jwks = self.held();
        let Some(jwks) = jwks else {
            return Err(ordo_identity::peer_token::PeerTokenError::Unverifiable(
                JoseError("no-keys"),
            ));
        };
        ordo_identity::peer_token::verify(token, &jwks, expect)
    }

    /// Whether the service signed `token`, whatever it says.
    pub fn signature_holds(&self, token: &str) -> bool {
        let jwks = self.held();
        jwks.is_some_and(|j| jose::verify_with_jwks(token, &j, &[Alg::EdDSA]).is_ok())
    }

    /// Follow the service's set for as long as the door runs
    /// ([`KeySetClient::follow`]).
    pub fn spawn_refresher(&self) -> tokio::task::JoinHandle<()> {
        let set = match &self.source {
            Source::Service { set, .. } => Some(set.clone()),
            Source::Process(_) => None,
        };
        tokio::spawn(async move {
            if let Some(set) = set {
                set.follow().await;
            }
        })
    }
}

// ── `ordo dev`'s own issuer ──────────────────────────────────────────────

/// How long the token `ordo dev` prints lasts. The key dies with the
/// process, long before this.
const PROCESS_TOKEN_SECS: u64 = 365 * 24 * 3600;

/// A signing key of this process, for `ordo dev` (owner, 2026-12-28). Its
/// host trusts it as the identity service's, for this run only.
///
/// It is made here from fresh randomness and never leaves: it is not
/// written, not logged, and not read from a setting. The one way to give it
/// to a host is a call in the same process
/// (`ordo_host::runtime::assemble_dev`), which the `ordo-host` binary does
/// not make. The issuer's name holds the key's id, so no two runs share one.
pub struct ProcessIssuer {
    key: ed25519_dalek::SigningKey,
}

impl ProcessIssuer {
    #[allow(clippy::new_without_default)]
    pub fn new() -> ProcessIssuer {
        ProcessIssuer {
            key: ed25519_dalek::SigningKey::from_bytes(&ordo_identity::codes::random_bytes()),
        }
    }

    fn kid(&self) -> String {
        deployment_token::key_id(&self.key.verifying_key())
    }

    fn issuer(&self) -> String {
        format!("ordo-dev:{}", self.kid())
    }

    /// Do `bytes` hold the private key, raw, in hex or in base64url? For the
    /// test that it is written nowhere: the key itself is never handed out.
    pub fn secret_appears_in(&self, bytes: &[u8]) -> bool {
        let raw = self.key.to_bytes();
        let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let b64 = ordo_identity::webauthn::b64url_encode(&raw);
        [&raw[..], hex.as_bytes(), b64.as_bytes()]
            .iter()
            .any(|n| bytes.windows(n.len()).any(|w| w == *n))
    }

    /// A machine key's token with the grant `deployment`: the deployment's
    /// own ops in its own space, no reauth asked, as of any machine key.
    pub fn token(&self, now: u64) -> String {
        deployment_token::sign(
            &DeploymentClaims {
                iss: self.issuer(),
                aud: deployment_token::audience(DEV_DEPLOYMENT),
                sub: "m_dev".into(),
                kind: deployment_token::Kind::Machine,
                role: deployment_token::ROLE_ADMIN.into(),
                client: "ordo-dev".into(),
                sid: "s_dev".into(),
                touched_at: None,
                grants: vec![deployment_token::GRANT_DEPLOYMENT.into()],
                iat: now,
                exp: now + PROCESS_TOKEN_SECS,
                jti: "j_dev".into(),
            },
            &self.kid(),
            &self.key,
        )
    }

    /// The set a door in this process verifies with: this key's public half,
    /// held from the start.
    pub fn keys(&self) -> IdentityKeys {
        let set = serde_json::json!({
            "keys": [deployment_token::public_jwk(&self.kid(), &self.key.verifying_key())]
        });
        let (jwks, _) = usable_set(set.to_string().as_bytes()).expect("a key made here");
        IdentityKeys {
            issuer: self.issuer(),
            audience: deployment_token::audience(DEV_DEPLOYMENT),
            source: Source::Process(Arc::new(jwks)),
        }
    }
}

/// The handle `ordo dev`'s own tokens name.
const DEV_DEPLOYMENT: &str = "dev";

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

    #[test]
    fn unset_url_means_no_deployment_tokens() {
        assert_eq!(IdentitySettings::from_vars(&vars(&[])), Ok(None));
    }

    #[test]
    fn the_settings_read_and_each_refusal_names_its_setting() {
        let ok = IdentitySettings::from_vars(&vars(&[
            (URL_ENV, "http://127.0.0.1:8082/"),
            (ISSUER_ENV, "https://console.example.com:8082"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(ok.url.display(), "http://127.0.0.1:8082");
        assert_eq!(ok.issuer, "https://console.example.com:8082");
        assert_eq!(ok.audience, "ordo-deployment:main");

        let e = IdentitySettings::from_vars(&vars(&[(URL_ENV, "http://127.0.0.1:8082")]));
        assert_eq!(e.unwrap_err().0, ISSUER_ENV);
        let e = IdentitySettings::from_vars(&vars(&[
            (URL_ENV, "http://identity:8082"),
            (ISSUER_ENV, "https://id.example.com"),
        ]))
        .unwrap_err();
        assert_eq!(e.0, URL_ENV);
        assert!(e.1.contains(PLAIN_HTTP_ENV), "{}", e.1);
        assert!(IdentitySettings::from_vars(&vars(&[
            (URL_ENV, "http://identity:8082"),
            (ISSUER_ENV, "https://id.example.com"),
            (PLAIN_HTTP_ENV, "on"),
        ]))
        .is_ok());
        let e = IdentitySettings::from_vars(&vars(&[
            (URL_ENV, "https://id.example.com"),
            (ISSUER_ENV, "https://id.example.com"),
            (PLAIN_HTTP_ENV, "maybe"),
        ]))
        .unwrap_err();
        assert_eq!(e.0, PLAIN_HTTP_ENV);
        let e = IdentitySettings::from_vars(&vars(&[
            (URL_ENV, "ftp://x"),
            (ISSUER_ENV, "https://id.example.com"),
        ]))
        .unwrap_err();
        assert_eq!(e.0, URL_ENV);
        let e = IdentitySettings::from_vars(&vars(&[
            (URL_ENV, "https://id.example.com"),
            (ISSUER_ENV, "https://id.example.com/path"),
        ]))
        .unwrap_err();
        assert_eq!(e.0, ISSUER_ENV);
        let e = IdentitySettings::from_vars(&vars(&[
            (URL_ENV, "https://id.example.com"),
            (ISSUER_ENV, "https://id.example.com"),
            (DEPLOYMENT_ENV, "Main!"),
        ]))
        .unwrap_err();
        assert_eq!(e.0, DEPLOYMENT_ENV);
    }
}
