//! The grantee's one client to another Ordo deployment's door
//! (`plan-federation-grants.md` 4, 5 and 7, step G4).
//!
//! This deployment is the **grantee**; the deployment it calls is the
//! **granter**. Every call to a granter, and every request to the identity
//! service that makes one possible, goes through [`PeerClient`] and fails as
//! one [`PeerClientError`] (AGENTS.md rule 9).
//!
//! # What it does
//!
//! - Holds the **grantee key**, derived from the deployment's master key
//!   ([`grantee_key_from_custody`]), so no person makes or copies a key.
//!   Only its public half leaves: [`PeerClient::register_key`] registers it
//!   at the identity service with a token for this deployment's own admin
//!   (`POST /deployments/{handle}/grantee-key`, step G2), the first time
//!   only. [`PeerClient::rotate_key`] and [`PeerClient::follow_index_key`]
//!   replace it with a statement signed by the key registered now, with
//!   no token (G9).
//! - Signs a fresh client assertion (RFC 7523) for each token it asks for,
//!   and asks the service's token endpoint for a token addressed to the
//!   granter: as itself (`client_credentials`) or on behalf of a person (RFC
//!   8693 token exchange, with the person's ID token this deployment holds).
//! - Passes the call chain on: the chain of the call this deployment is
//!   serving goes to the service as `ordo_chain`, which writes it into the
//!   token under its signature (rule 9, the loop check).
//! - Calls the granter's door: `GET /op/<read>` or `POST /op/<write>`, in
//!   a space in the granter deployment, with that token.
//!
//! # Where it reaches
//!
//! The identity service at `ORDO_IDENTITY_URL`, under the rules
//! [`ordo_signin::identity_keys`] keeps. A granter at `ORDO_PEER_<NAME>_URL`,
//! where `<NAME>` is the `peer` block's nickname upper-cased; its handle at
//! the identity service is `ORDO_PEER_<NAME>_DEPLOYMENT` (default the
//! nickname). A call is made in the space the app named at that granter
//! (`$peerSpace`, owner 2026-12-06), or else in `ORDO_PEER_<NAME>_SPACE`,
//! the default. A call as itself reaches only the default.
//! The address is a setting, never the file, so one file works in every
//! environment. Plain `http://` reaches loopback only, unless
//! `ORDO_PEER_PLAIN_HTTP=on`: the token would cross the wire in the clear.
//! A granter is the deployment owner's own sibling, reached directly and not
//! through the egress kernel, as the identity service is.
//!
//! # One error
//!
//! [`PeerClientError`] keeps its cause and says what a caller can do
//! ([`PeerClientError::action`]): retry, refuse, or fix a setting. The apply
//! turns it into a refusal line; a door op into an [`ExecError`].

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use ed25519_dalek::SigningKey;
use ordo_api::{ErrorCode, ExecError};
use ordo_identity::federation::form_encode;
use ordo_identity::peer_token::{
    self, ASSERTION_TYPE, CHAIN_PARAM, GRANT_CLIENT_CREDENTIALS, GRANT_TOKEN_EXCHANGE, SPACE_PARAM,
    TOKEN_TYPE_ID_TOKEN, TOKEN_TYPE_JWT,
};
use serde_json::{json, Value};

use ordo_signin::identity_keys::{
    service_url, DoorUrl, DEFAULT_DEPLOYMENT, DEPLOYMENT_ENV, ISSUER_ENV,
    PLAIN_HTTP_ENV as IDS_PLAIN_ENV, URL_ENV as IDS_URL_ENV,
};

/// `on` lets a granter's door be plain `http://` to a host that is not
/// loopback.
pub const PLAIN_HTTP_ENV: &str = "ORDO_PEER_PLAIN_HTTP";
/// How long one request to a granter or the identity service may take,
/// connect to last byte: `ORDO_PEER_TIMEOUT_SECS`, a whole number of
/// seconds from 1. A granter slower than this refuses the op touching it
/// (step G5).
pub const TIMEOUT_ENV: &str = "ORDO_PEER_TIMEOUT_SECS";
/// [`TIMEOUT_ENV`]'s default.
pub const DEFAULT_TIMEOUT_SECS: u64 = 10;
/// The largest answer read from a granter or the identity service, in
/// bytes: `ORDO_PEER_MAX_ANSWER_BYTES`.
pub const MAX_ANSWER_BYTES_ENV: &str = "ORDO_PEER_MAX_ANSWER_BYTES";
/// [`MAX_ANSWER_BYTES_ENV`]'s default, 4 MiB.
pub const DEFAULT_MAX_ANSWER_BYTES: u64 = 4 * 1024 * 1024;
/// How long a client assertion, a session statement or a key rotation
/// statement this deployment signs lives: `ORDO_PEER_ASSERTION_SECS`. The
/// service takes at most `ORDO_IDENTITY_CLIENT_ASSERTION_SECS` (120 by
/// default).
pub const ASSERTION_SECS_ENV: &str = "ORDO_PEER_ASSERTION_SECS";
/// [`ASSERTION_SECS_ENV`]'s default.
pub const DEFAULT_ASSERTION_SECS: u64 = 60;
/// How often, at most, a node looks at the stored grantee key version to
/// take up a rotation another node made: `ORDO_PEER_KEY_SYNC_SECS`.
pub const KEY_SYNC_SECS_ENV: &str = "ORDO_PEER_KEY_SYNC_SECS";
/// [`KEY_SYNC_SECS_ENV`]'s default.
pub const DEFAULT_KEY_SYNC_SECS: u64 = 15;
/// How long the live subscription to a granter's grant waits before it
/// opens again after its first failure: `ORDO_PEER_RECONNECT_SECS`, 1 to
/// 3600. Each failure in a row doubles it, up to
/// [`RECONNECT_MAX_SECS_ENV`]. A stream that ended in order after it had
/// answered opens again at once.
pub const RECONNECT_SECS_ENV: &str = "ORDO_PEER_RECONNECT_SECS";
/// [`RECONNECT_SECS_ENV`]'s default.
pub const DEFAULT_RECONNECT_SECS: u64 = 5;
/// The longest wait between tries, however long a granter stays down, and
/// the wait after a failure no retry fixes (a setting, a granter whose
/// release cannot send its grant live): `ORDO_PEER_RECONNECT_MAX_SECS`, 1
/// to 86400.
pub const RECONNECT_MAX_SECS_ENV: &str = "ORDO_PEER_RECONNECT_MAX_SECS";
/// [`RECONNECT_MAX_SECS_ENV`]'s default.
pub const DEFAULT_RECONNECT_MAX_SECS: u64 = 300;
/// How long before its token's `exp` a live stream is closed and opened
/// again with a fresh token: 2 of the door's heartbeats, so a heartbeat
/// always falls inside the window. The granter re-checks a stream's token
/// on its own tick, and closes it with an error once the token expired.
pub const RENEW_BEFORE_SECS: u64 = 2 * ordo_api::router::HEARTBEAT_SECS;

/// The wait before try `failures` + 1: `first`, doubled for each failure
/// in a row after the first, never past `cap` (nor under `first`).
pub fn reconnect_wait(first: u64, cap: u64, failures: u32) -> Duration {
    let doubled = first.saturating_mul(1u64 << failures.saturating_sub(1).min(20));
    Duration::from_secs(doubled.min(cap.max(first)))
}
/// How long a live stream from a granter may stay silent before it is taken
/// as lost: 4 of the door's heartbeats.
pub const LIVE_SILENCE: Duration = Duration::from_secs(4 * ordo_api::router::HEARTBEAT_SECS);

/// Read a whole-number setting from `min` to `max`, `default` when unset
/// or empty. `Err` names the setting, its range and its default.
pub fn whole_setting(
    var: &dyn Fn(&str) -> Option<String>,
    name: &str,
    default: u64,
    min: u64,
    max: u64,
) -> Result<u64, String> {
    match var(name).map(|v| v.trim().to_string()) {
        None => Ok(default),
        Some(v) if v.is_empty() => Ok(default),
        Some(v) => match v.parse::<u64>() {
            Ok(n) if (min..=max).contains(&n) => Ok(n),
            _ => Err(format!(
                "{name} is `{v}`: it is a whole number from {min} to {max}. Set \
                 {name}={default}, the default, or unset it"
            )),
        },
    }
}

/// The client's limits, each a setting.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// [`TIMEOUT_ENV`].
    pub timeout: Duration,
    /// [`MAX_ANSWER_BYTES_ENV`].
    pub max_answer_bytes: usize,
    /// [`ASSERTION_SECS_ENV`].
    pub assertion_secs: u64,
    /// [`KEY_SYNC_SECS_ENV`].
    pub key_sync_secs: u64,
    /// [`RECONNECT_SECS_ENV`].
    pub reconnect_secs: u64,
    /// [`RECONNECT_MAX_SECS_ENV`].
    pub reconnect_max_secs: u64,
}

impl Limits {
    /// Read every limit. `Err` names the first setting that is wrong.
    pub fn from_vars(var: &dyn Fn(&str) -> Option<String>) -> Result<Limits, PeerClientError> {
        let timeout = timeout_from(var)?;
        let whole = |name: &str, default, min, max| {
            whole_setting(var, name, default, min, max).map_err(|why| PeerClientError::Setting {
                setting: name.into(),
                why: why
                    .strip_prefix(&format!("{name} "))
                    .unwrap_or(&why)
                    .to_string(),
            })
        };
        Ok(Limits {
            timeout,
            max_answer_bytes: whole(
                MAX_ANSWER_BYTES_ENV,
                DEFAULT_MAX_ANSWER_BYTES,
                1024,
                1 << 30,
            )? as usize,
            assertion_secs: whole(ASSERTION_SECS_ENV, DEFAULT_ASSERTION_SECS, 5, 600)?,
            key_sync_secs: whole(KEY_SYNC_SECS_ENV, DEFAULT_KEY_SYNC_SECS, 1, 3600)?,
            reconnect_secs: whole(RECONNECT_SECS_ENV, DEFAULT_RECONNECT_SECS, 1, 3600)?,
            reconnect_max_secs: whole(
                RECONNECT_MAX_SECS_ENV,
                DEFAULT_RECONNECT_MAX_SECS,
                1,
                86400,
            )?,
        })
    }
}
/// The token endpoint's path under the service's address.
pub const TOKEN_PATH: &str = "/oidc/token";

/// How a setting is read: the process environment, or a test's map.
pub type Settings = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// `ORDO_PEER_<NAME>_URL`: where the granter's door answers. Named once,
/// where the program's externals are resolved.
pub use ordo_exec::peer::door_url_env as url_env;

/// `ORDO_PEER_<NAME>_DEPLOYMENT`: the granter's handle at the identity
/// service.
pub fn deployment_env(peer: &str) -> String {
    format!("ORDO_PEER_{}_DEPLOYMENT", peer.to_ascii_uppercase())
}

/// `ORDO_PEER_<NAME>_SPACE`: the space in the granter deployment a call is made in when the
/// app names none (`$peerSpace`), and the only one a call as itself reaches.
pub fn space_env(peer: &str) -> String {
    format!("ORDO_PEER_{}_SPACE", peer.to_ascii_uppercase())
}

/// The grantee key from the deployment's custody: a seed the key provider
/// computes under its own key material, never returned, then
/// [`peer_token::grantee_key`] over it. Every node holding the deployment
/// derives the same key, and no person sees it.
pub fn grantee_key_from_custody(
    keys: &dyn ordo_crypto::KeyProvider,
    home: &str,
    handle: &str,
) -> Result<SigningKey, ordo_crypto::KeyError> {
    grantee_key_version(keys, home, handle, 1)
}

/// The deployment's one client, built as the boot builds it and as `ordo
/// apply --direct` builds it (owner, 2026-11-30, ask 28), so both sign with
/// the same key and read the same settings.
pub struct ForDeployment {
    pub client: Arc<PeerClient>,
    /// Why the key's stored version could not be read, when it could not:
    /// the client signs with version 1 until it can.
    pub warning: Option<PeerClientError>,
}

/// The client of the deployment whose home space is `home`: its handle
/// from [`DEPLOYMENT_ENV`] through `var` (default
/// [`DEFAULT_DEPLOYMENT`]), its key derived from `keys`
/// ([`grantee_key_from_custody`]), and the key's version kept in the
/// control database `control` ([`crate::peer_key::KeyStore`]), so a
/// rotation lasts across restarts and reaches every node.
pub async fn for_deployment(
    keys: Arc<dyn ordo_crypto::KeyProvider>,
    home: &str,
    control: ordo_exec::Pool,
    var: Settings,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
) -> Result<ForDeployment, ordo_crypto::KeyError> {
    let handle = var(DEPLOYMENT_ENV)
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| DEFAULT_DEPLOYMENT.to_string());
    let key = grantee_key_from_custody(keys.as_ref(), home, &handle)?;
    let client = Arc::new(PeerClient::new(key, var, now));
    let home = home.to_string();
    let derive: Derive = Arc::new(move |version| {
        grantee_key_version(keys.as_ref(), &home, &handle, version).map_err(|e| e.to_string())
    });
    let store = Arc::new(crate::peer_key::KeyStore::new(control));
    let warning = client.with_custody(store, derive).await.err();
    Ok(ForDeployment { client, warning })
}

/// The grantee key of label version `version` (`v1`, `v2`, ...): a
/// rotation bumps the version and needs no new index key
/// ([`crate::peer_key`]).
pub fn grantee_key_version(
    keys: &dyn ordo_crypto::KeyProvider,
    home: &str,
    handle: &str,
    version: u32,
) -> Result<SigningKey, ordo_crypto::KeyError> {
    let seed = keys.blind_index(
        &ordo_crypto::SpaceId(home.to_string()),
        // The derivation label keeps the earlier word "consumer" (renamed
        // "grantee" 2026-12-12): it is an input to the key, so a new label
        // would derive a key the identity service has never registered.
        "$consumerkey",
        &crate::peer_key::label(version),
        ordo_crypto::BlindValue::Text(handle),
    )?;
    Ok(peer_token::grantee_key(&seed, handle))
}

// ── the one error ─────────────────────────────────────────────────────────

/// What a caller can do about a [`PeerClientError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// The same call can succeed later with nothing changed here.
    Retry,
    /// The granter or the service refused it; it will not succeed as asked.
    Refuse,
    /// A setting or a registration is missing or wrong; the message names
    /// it.
    FixInput,
}

/// Who was asked: a name any caller may read, and the address, which is the
/// deployment owner's ([`PeerClientError::caller_words`] leaves it out).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Party {
    pub who: String,
    pub at: Option<String>,
}

impl Party {
    fn at(who: impl Into<String>, address: String) -> Party {
        Party {
            who: who.into(),
            at: Some(address),
        }
    }
}

impl<T: Into<String>> From<T> for Party {
    fn from(who: T) -> Party {
        Party {
            who: who.into(),
            at: None,
        }
    }
}

impl fmt::Display for Party {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.at {
            Some(at) => write!(f, "{} at {at}", self.who),
            None => f.write_str(&self.who),
        }
    }
}

/// Why a party was not reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cause {
    /// A sentence written for whoever reads it, such as what the other door
    /// answered.
    Said(String),
    /// A client's own error text: the connection's or the database's. It
    /// can name hosts, so only the deployment's log has it.
    Beneath(String),
    /// A limit this deployment set, naming the setting: for the deployment
    /// owner and the log. Who called cannot change it.
    Limit(String),
}

impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Cause::Said(text) | Cause::Beneath(text) | Cause::Limit(text) => f.write_str(text),
        }
    }
}

/// Why a call to a granter, or a request to the identity service for one,
/// failed. Each variant names the address or the setting and keeps its
/// cause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerClientError {
    /// A setting is missing or not usable. `setting` is its name.
    Setting { setting: String, why: String },
    /// The service or the granter could not be reached, or did not answer
    /// in time, or answered 5xx.
    ///
    /// `retry_after` is the wait the granter asked for, in seconds, when
    /// it answered busy with `Retry-After`.
    Unreachable {
        what: Party,
        cause: Cause,
        retry_after: Option<u64>,
    },
    /// The identity service did not take this deployment's client
    /// assertion: no grantee key registered for it, or another one.
    KeyNotRegistered { handle: String, message: String },
    /// The identity service refused the token asked for: an audience that
    /// is not a registered deployment, a person's token it does not take.
    TokenRefused { code: String, message: String },
    /// The granter refused the call: the message says which grant line or
    /// setting would allow it.
    ///
    /// `retry_after` is the wait the granter asked for, in seconds, when it
    /// refused with 429 and `Retry-After`.
    GranterRefused {
        peer: String,
        op: String,
        status: u16,
        code: String,
        message: String,
        retry_after: Option<u64>,
    },
    /// The identity service refused to register the key: the token is not
    /// this deployment's admin's, or holds no fresh touch.
    RegistrationRefused { status: u16, message: String },
    /// The identity service holds a grantee key this deployment no longer
    /// derives (the home space's index key changed and the old key did not
    /// sign the new one), and a deployment's token does not replace a held
    /// key. `held` is the service's key, `public` the one derived now.
    KeyLost {
        handle: String,
        held: String,
        public: String,
    },
    /// An answer that is not what the protocol promises.
    Answer { what: Party, why: String },
    /// An answer longer than this deployment reads ([`MAX_ANSWER_BYTES_ENV`]).
    /// `why` names the setting, for the deployment owner and the log.
    TooLarge { what: Party, why: String },
    /// The key could not be derived from custody.
    Custody(String),
}

impl PeerClientError {
    /// What a caller can do.
    pub fn action(&self) -> Action {
        match self {
            PeerClientError::Unreachable { .. } => Action::Retry,
            PeerClientError::GranterRefused { status, .. } if *status == 429 => Action::Retry,
            PeerClientError::Setting { .. }
            | PeerClientError::KeyNotRegistered { .. }
            | PeerClientError::KeyLost { .. }
            | PeerClientError::Custody(_) => Action::FixInput,
            PeerClientError::TokenRefused { .. }
            | PeerClientError::GranterRefused { .. }
            | PeerClientError::RegistrationRefused { .. }
            | PeerClientError::Answer { .. }
            | PeerClientError::TooLarge { .. } => Action::Refuse,
        }
    }

    /// Can the same call succeed later with nothing changed here?
    pub fn retryable(&self) -> bool {
        self.action() == Action::Retry
    }

    /// Does it wait for a person, so trying again soon changes nothing? A
    /// setting to fix ([`Action::FixInput`]), or a granter whose release
    /// cannot serve its grant live (`not_live`): it is upgraded by its
    /// owner, not by a retry.
    pub fn waits_for_a_person(&self) -> bool {
        self.action() == Action::FixInput
            || matches!(self, PeerClientError::GranterRefused { code, .. } if code == ordo_api::ErrorCode::NotLive.as_str())
    }

    /// The wait the granter asked for, in seconds, when it answered busy
    /// with `Retry-After`.
    pub fn retry_after(&self) -> Option<u64> {
        match self {
            PeerClientError::Unreachable { retry_after, .. }
            | PeerClientError::GranterRefused { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    /// What a person who is not the deployment owner reads: who was asked
    /// and what to do, with no address, no setting's value and no client's
    /// own error text (owner, 2027-01-02). `Display` has all of it, for the
    /// log and for the deployment owner's ops.
    pub fn caller_words(&self) -> String {
        match self {
            PeerClientError::Unreachable {
                what,
                cause,
                retry_after,
            } => {
                let why = match cause {
                    Cause::Said(text) => format!(" ({text})"),
                    Cause::Beneath(_) | Cause::Limit(_) => String::new(),
                };
                let wait = match retry_after {
                    Some(secs) => format!(" in {secs} s"),
                    None => String::new(),
                };
                format!("{} could not be reached{why}; try again{wait}", what.who)
            }
            PeerClientError::Answer { what, why } => format!("{} answered {why}", what.who),
            PeerClientError::TooLarge { what, .. } => format!(
                "{} answered with more than this deployment reads at once. Ask for less, or \
                 tell the deployment owner, whose log has the limit",
                what.who
            ),
            PeerClientError::Setting { setting, .. } => format!(
                "{setting} is unset or cannot be used on this deployment. Fix: the deployment \
                 owner sets it; the deployment's log says what is wrong with it"
            ),
            PeerClientError::KeyNotRegistered { .. } => "the identity service did not take this \
                 deployment's grantee key. Fix: the deployment owner registers it with \
                 `std.peer.registerKey`"
                .into(),
            PeerClientError::KeyLost { .. } => "the identity service holds another grantee key \
                 for this deployment. Fix: the deployment owner replaces it as the deployment's \
                 log says"
                .into(),
            PeerClientError::Custody(_) => "this deployment's grantee key could not be derived. \
                 Fix: tell the deployment owner, whose log has the cause"
                .into(),
            // The other door's own answer, which passed its own edge.
            PeerClientError::TokenRefused { .. }
            | PeerClientError::GranterRefused { .. }
            | PeerClientError::RegistrationRefused { .. } => self.to_string(),
        }
    }

    /// [`Self::caller_words`], with the whole error in the log when they
    /// leave something out.
    pub fn told_to_caller(&self) -> String {
        let told = self.caller_words();
        let whole = self.to_string();
        if told != whole {
            eprintln!("peer: the caller got less: {whole}");
        }
        told
    }

    /// The door's answer for an op whose caller is not the deployment owner.
    pub fn to_caller_error(&self) -> ExecError {
        ExecError {
            message: self.told_to_caller(),
            ..self.to_exec_error()
        }
    }

    /// The door's answer for it, at the one edge a deployment owner's op
    /// has. A granter's `Retry-After` goes on to the caller.
    pub fn to_exec_error(&self) -> ExecError {
        let code = match self.action() {
            Action::Retry => ErrorCode::ServerBusy,
            Action::FixInput => ErrorCode::InvalidParam,
            Action::Refuse => ErrorCode::ApplyRefused,
        };
        ExecError::new(code, self.to_string()).with_retry_after(self.retry_after())
    }
}

impl fmt::Display for PeerClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PeerClientError::Setting { setting, why } => write!(f, "{setting} {why}"),
            PeerClientError::Unreachable {
                what,
                cause,
                retry_after,
            } => match retry_after {
                Some(secs) => write!(
                    f,
                    "{what} could not be reached ({cause}); try again in {secs} s"
                ),
                None => write!(f, "{what} could not be reached ({cause}); try again"),
            },
            PeerClientError::KeyNotRegistered { handle, message } => write!(
                f,
                "the identity service did not take this deployment's grantee key ({message}). \
                 Fix: register it once with `std.peer.registerKey`, giving a token for an \
                 admin of `{handle}`, or have the service's admin run `ordo-identity-service \
                 deployment grantee-key {handle} <key>`, where `ordo peers key` prints \
                 `<key>` (`ordo peers key --direct` when no host is up)"
            ),
            PeerClientError::TokenRefused { code, message } => {
                write!(
                    f,
                    "the identity service refused the token: {code}: {message}"
                )
            }
            PeerClientError::GranterRefused {
                peer,
                op,
                status,
                code,
                message,
                ..
            } => write!(
                f,
                "peer `{peer}` refused `{op}` ({status} {code}): {message}"
            ),
            PeerClientError::RegistrationRefused { status, message } => write!(
                f,
                "the identity service did not register the grantee key ({status}): {message}. \
                 Fix: what the service names; the first registration takes a token for an \
                 admin of this deployment, signed in a moment ago"
            ),
            PeerClientError::KeyLost {
                handle,
                held,
                public,
            } => write!(
                f,
                "the identity service holds grantee key {held} for `{handle}`, which this \
                 deployment no longer derives: the home space's index key changed and the old \
                 key did not sign the new one, and a token for `{handle}` does not replace a \
                 held key. Fix: an admin of the identity service's own deployment replaces it \
                 (`ordo-identity-service deployment grantee-key {handle} {public}`). The \
                 command that rotates the index key signs the new key with the old one, so \
                 this is not needed after it"
            ),
            PeerClientError::Answer { what, why } | PeerClientError::TooLarge { what, why } => {
                write!(f, "{what} answered {why}")
            }
            PeerClientError::Custody(why) => write!(
                f,
                "the grantee key could not be derived from this deployment's custody: {why}"
            ),
        }
    }
}

impl std::error::Error for PeerClientError {}

// ── settings ──────────────────────────────────────────────────────────────

/// Where this deployment reaches the identity service, and who it is there.
#[derive(Debug, Clone)]
struct ServiceSettings {
    handle: String,
    url: DoorUrl,
    /// The service's issuer: the `aud` of a client assertion.
    issuer: String,
}

impl ServiceSettings {
    fn from_vars(var: &dyn Fn(&str) -> Option<String>) -> Result<Self, PeerClientError> {
        let set = |k: &str| {
            var(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let url_text = set(IDS_URL_ENV).ok_or_else(|| PeerClientError::Setting {
            setting: IDS_URL_ENV.into(),
            why: "is unset, so this deployment cannot ask the identity service for a token to \
                  call another deployment. Set it to where the identity service answers"
                .into(),
        })?;
        let plain_ok = set(IDS_PLAIN_ENV).as_deref() == Some("on");
        let url = service_url(&url_text, plain_ok).map_err(|why| PeerClientError::Setting {
            setting: IDS_URL_ENV.into(),
            why,
        })?;
        // The issuer of the sign-in connection to the service, when there is
        // one; the service's origin otherwise.
        let issuer = crate::peer_settings::PeerSettings::from_vars(var)
            .ok()
            .map(|s| s.issuer)
            .filter(|i| !i.is_empty())
            .or_else(|| set(ISSUER_ENV))
            .ok_or_else(|| PeerClientError::Setting {
                setting: ISSUER_ENV.into(),
                why: "is unset. Set it to the identity service's public origin, the `iss` of \
                      its tokens"
                    .into(),
            })?;
        let handle = set(DEPLOYMENT_ENV).unwrap_or_else(|| DEFAULT_DEPLOYMENT.into());
        if !peer_token::valid_handle(&handle) {
            return Err(PeerClientError::Setting {
                setting: DEPLOYMENT_ENV.into(),
                why: format!("is `{handle}`, which is not a deployment handle"),
            });
        }
        Ok(ServiceSettings {
            handle,
            url,
            issuer: issuer.trim_end_matches('/').to_string(),
        })
    }
}

/// One granter, as the settings place it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Granter {
    /// The `peer` block's nickname.
    pub peer: String,
    /// The granter's handle at the identity service.
    pub handle: String,
    /// The space a call is made in: the default, `ORDO_PEER_<NAME>_SPACE`,
    /// until a read for a person sets the one the app named.
    pub space: String,
    url: DoorUrl,
}

impl Granter {
    /// The door's address, for messages.
    pub fn address(&self) -> String {
        self.url.display()
    }
}

fn loopback(host: &str) -> bool {
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Who a call speaks for.
#[derive(Debug, Clone, Copy)]
pub enum Acting<'a> {
    /// The grantee alone: the granter needs a grant marked `as itself`.
    AsItself,
    /// A person, by the ID token the identity service issued this
    /// deployment for them: the granter applies its own rules for them.
    OnBehalf { id_token: &'a str },
    /// A person, by their id at the identity service (`sub`), on the
    /// strength of this deployment's own session for them: a session
    /// statement signed with the grantee key (step G5). It holds as long
    /// as the person is a member here, past their ID token's 10 minutes.
    ForPerson { subject: &'a str },
}

/// An op's kind decides the method the door takes: `GET`, `POST` or
/// `DELETE` (`ordo_api::router::method_for`). A granter's grant answer
/// carries each granted op's kind ([`GranterGrant::kind`]).
pub use ordo_api::OpKind as Method;

// ── the client ────────────────────────────────────────────────────────────

/// The client. One per deployment; share it as an `Arc`.
pub struct PeerClient {
    service: Result<ServiceSettings, PeerClientError>,
    limits: Result<Limits, PeerClientError>,
    /// The label version and the key derived under it.
    key: RwLock<(u32, SigningKey)>,
    /// Where the version is kept, and how a version becomes a key: set by
    /// [`PeerClient::with_custody`].
    custody: OnceLock<Custody>,
    /// When the stored version was last looked at, in seconds.
    synced: AtomicU64,
    var: Settings,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// How long a live stream may stay silent before it is taken as lost:
    /// [`LIVE_SILENCE`] unless [`PeerClient::with_live_silence`] says
    /// otherwise.
    live_silence: Duration,
}

/// Derives the key of a label version.
pub type Derive = Arc<dyn Fn(u32) -> Result<SigningKey, String> + Send + Sync>;

struct Custody {
    store: Arc<crate::peer_key::KeyStore>,
    derive: Derive,
}

/// What a rotation did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rotated {
    pub version: u32,
    pub public: String,
    /// The key it replaced, still accepted until the overlap ends.
    pub previous: String,
}

/// What a registration did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registered {
    pub public: String,
    /// The key the service held before, when it was another: the home
    /// space's index key changed. Still accepted until the overlap ends.
    pub replaced: Option<String>,
}

impl fmt::Debug for PeerClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.service {
            Ok(s) => write!(f, "PeerClient({} at {})", s.handle, s.url.display()),
            Err(_) => f.write_str("PeerClient(unconfigured)"),
        }
    }
}

impl PeerClient {
    /// A client signing with `key`, reading its settings through `var`.
    pub fn new(
        key: SigningKey,
        var: Settings,
        now: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> PeerClient {
        PeerClient {
            service: ServiceSettings::from_vars(&*var),
            limits: Limits::from_vars(&*var),
            key: RwLock::new((1, key)),
            custody: OnceLock::new(),
            synced: AtomicU64::new(0),
            var,
            now,
            live_silence: LIVE_SILENCE,
        }
    }

    /// This client with `silence` as the wait for a silent live stream in
    /// place of [`LIVE_SILENCE`]. For a test that cannot wait a minute.
    pub fn with_live_silence(mut self, silence: Duration) -> PeerClient {
        self.live_silence = silence;
        self
    }

    fn service(&self) -> Result<&ServiceSettings, PeerClientError> {
        self.service.as_ref().map_err(Clone::clone)
    }

    /// How long one request may take ([`TIMEOUT_ENV`]).
    pub fn timeout(&self) -> Result<Duration, PeerClientError> {
        self.limits().map(|l| l.timeout)
    }

    /// The client's limits, or the setting that is wrong.
    pub fn limits(&self) -> Result<Limits, PeerClientError> {
        self.limits.clone()
    }

    /// This deployment's handle at the identity service.
    pub fn handle(&self) -> Option<&str> {
        self.service.as_ref().ok().map(|s| s.handle.as_str())
    }

    /// The grantee key's public half, as the service registers it.
    pub fn public_key(&self) -> String {
        peer_token::public_text(&self.signing_key().verifying_key())
    }

    fn signing_key(&self) -> SigningKey {
        self.key.read().unwrap_or_else(|e| e.into_inner()).1.clone()
    }

    /// The label version this node signs with now.
    pub fn key_version(&self) -> u32 {
        self.key.read().unwrap_or_else(|e| e.into_inner()).0
    }

    /// Keep the key's version in `store`, and derive a version's key with
    /// `derive`, so a rotation persists and every node takes it up
    /// ([`PeerClient::sync_key`]). The version stored now becomes this
    /// node's key at once.
    pub async fn with_custody(
        &self,
        store: Arc<crate::peer_key::KeyStore>,
        derive: Derive,
    ) -> Result<(), PeerClientError> {
        let _ = self.custody.set(Custody { store, derive });
        self.sync_key_now().await
    }

    /// Take up the stored version when another node rotated: looked at
    /// every [`KEY_SYNC_SECS_ENV`] seconds, never more often.
    async fn sync_key(&self) {
        let now = (self.now)();
        let last = self.synced.load(Ordering::Relaxed);
        let every = self
            .limits()
            .map(|l| l.key_sync_secs)
            .unwrap_or(DEFAULT_KEY_SYNC_SECS);
        if self.custody.get().is_none() || (last != 0 && now < last + every) {
            return;
        }
        self.synced.store(now, Ordering::Relaxed);
        // A store that cannot be read leaves the key this node has.
        let _ = self.sync_key_now().await;
    }

    async fn sync_key_now(&self) -> Result<(), PeerClientError> {
        let Some(c) = self.custody.get() else {
            return Ok(());
        };
        let record = c.store.load().await.map_err(store_error)?;
        if record.version != self.key_version() {
            let key = (c.derive)(record.version).map_err(PeerClientError::Custody)?;
            *self.key.write().unwrap_or_else(|e| e.into_inner()) = (record.version, key);
        }
        Ok(())
    }

    /// What the identity service was last given, against this node's key.
    /// Only a deployment with its custody wired can say.
    pub async fn key_state(&self) -> Result<crate::peer_key::KeyState, PeerClientError> {
        let public = self.public_key();
        let Some(c) = self.custody.get() else {
            return Ok(crate::peer_key::KeyState {
                version: self.key_version(),
                public,
                registered: false,
                registered_at: 0,
                replaces: None,
            });
        };
        let record = c.store.load().await.map_err(store_error)?;
        let registered = record.registered.as_deref() == Some(public.as_str());
        Ok(crate::peer_key::KeyState {
            version: self.key_version(),
            registered,
            registered_at: record.registered_at,
            replaces: record.registered.filter(|_| !registered),
            public,
        })
    }

    /// The granter the nickname `peer` names, from its settings.
    pub fn granter(&self, peer: &str) -> Result<Granter, PeerClientError> {
        let set = |k: &str| {
            (self.var)(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let url_setting = url_env(peer);
        let text = set(&url_setting).ok_or_else(|| PeerClientError::Setting {
            setting: url_setting.clone(),
            why: format!(
                "is unset, and `peer {peer}` calls that deployment's door. Set it to where its \
                 door answers, such as https://notes.example.com"
            ),
        })?;
        let url = service_url(&text, true).map_err(|_| PeerClientError::Setting {
            setting: url_setting.clone(),
            why: format!(
                "is `{text}`, which is not scheme://host[:port]. Set it to where the door of \
                 `peer {peer}` answers"
            ),
        })?;
        if !url.https
            && !loopback(&url.host)
            && !set(PLAIN_HTTP_ENV)
                .as_deref()
                .and_then(ordo_env::parse_switch)
                .unwrap_or(false)
        {
            return Err(PeerClientError::Setting {
                setting: url_setting,
                why: format!(
                    "is `{text}`: plain http:// to a host that is not loopback would carry a \
                     token in the clear. Use https://, or set {PLAIN_HTTP_ENV}=on if both \
                     deployments share a private network you trust"
                ),
            });
        }
        let dep_setting = deployment_env(peer);
        let handle = set(&dep_setting).unwrap_or_else(|| peer.to_string());
        if !peer_token::valid_handle(&handle) {
            return Err(PeerClientError::Setting {
                setting: dep_setting,
                why: format!(
                    "is `{handle}`, which is not a deployment handle. Set it to the handle of \
                     `peer {peer}` at the identity service"
                ),
            });
        }
        let space_setting = space_env(peer);
        let space = set(&space_setting).ok_or_else(|| PeerClientError::Setting {
            setting: space_setting,
            why: format!(
                "is unset, and a call to `peer {peer}` that names none of its spaces is made in \
                 this one. Set it \
                 to that deployment's own space (its ORDO_SPACE)"
            ),
        })?;
        Ok(Granter {
            peer: peer.to_string(),
            handle,
            space,
            url,
        })
    }

    // ── the identity service ──────────────────────────────────────────────

    /// Register this deployment's grantee key at the identity service,
    /// with `admin_token`: a token for an admin of this deployment, which
    /// the service takes for its own registration (step G2). Registering
    /// the key the service already holds changes nothing there. What it was
    /// given is kept ([`crate::peer_key`]), so a plan can say so.
    ///
    /// The token sets the first key only: the service refuses it for a
    /// deployment that holds one (G9). So when the home space's index key
    /// changed and the key derived now is not the one the service holds,
    /// this refuses before asking ([`PeerClientError::KeyLost`]), naming
    /// the home reset. [`PeerClient::follow_index_key`] is what keeps a
    /// planned index-key rotation from getting there.
    pub async fn register_key(&self, admin_token: &str) -> Result<Registered, PeerClientError> {
        self.sync_key_now().await?;
        let public = self.public_key();
        if let Some(c) = self.custody.get() {
            if let Some(held) = c
                .store
                .load()
                .await
                .map_err(store_error)?
                .registered
                .filter(|r| *r != public)
            {
                return Err(PeerClientError::KeyLost {
                    handle: self.service()?.handle.clone(),
                    held,
                    public,
                });
            }
        }
        self.post_key(
            Some(admin_token),
            json!({ "granteeKey": public, "consumerKey": public }),
        )
        .await?;
        self.keep_registered(&public).await?;
        Ok(Registered {
            public,
            replaced: None,
        })
    }

    /// Move to `next`, the grantee key the home space's new index key
    /// derives at the same version: called by the command that rotates the
    /// index key, which holds both, before this node's key is swapped. The
    /// key this node signs with now signs the new one in, so no token is
    /// needed, and the old one stays accepted for the overlap
    /// (`ORDO_IDENTITY_GRANTEE_KEY_OVERLAP_SECS`), so peer calls hold.
    pub async fn follow_index_key(&self, next: SigningKey) -> Result<Registered, PeerClientError> {
        self.sync_key_now().await?;
        let replaced = self.public_key();
        let public = peer_token::public_text(&next.verifying_key());
        self.post_rotation(&public, None).await?;
        let version = self.key_version();
        *self.key.write().unwrap_or_else(|e| e.into_inner()) = (version, next);
        self.keep_registered(&public).await?;
        Ok(Registered {
            replaced: Some(replaced).filter(|r| *r != public),
            public,
        })
    }

    /// Rotate the grantee key: bump its label version, register the new
    /// public key with a statement signed by the key registered now, and
    /// keep the old one accepted for `overlap_secs` (the service's default
    /// with `None`, never more than its setting). No token: a stolen one
    /// cannot rotate it. Asked again after a failure part way, it registers
    /// the same new key.
    pub async fn rotate_key(&self, overlap_secs: Option<u64>) -> Result<Rotated, PeerClientError> {
        let Some(c) = self.custody.get() else {
            return Err(PeerClientError::Custody(
                "this node keeps no record of the grantee key's version, so it cannot rotate it"
                    .into(),
            ));
        };
        self.sync_key_now().await?;
        let record = c.store.load().await.map_err(store_error)?;
        // The key the service holds now: the stored one, or the one this
        // node signs with when nothing was stored yet.
        let previous = record
            .registered
            .clone()
            .unwrap_or_else(|| self.public_key());
        let version = record.version + 1;
        let key = (c.derive)(version).map_err(PeerClientError::Custody)?;
        let public = peer_token::public_text(&key.verifying_key());
        self.post_rotation(&public, overlap_secs).await?;
        c.store
            .save(&crate::peer_key::KeyRecord {
                version,
                registered: Some(public.clone()),
                registered_at: (self.now)(),
            })
            .await
            .map_err(store_error)?;
        *self.key.write().unwrap_or_else(|e| e.into_inner()) = (version, key);
        Ok(Rotated {
            version,
            public,
            previous,
        })
    }

    async fn keep_registered(&self, public: &str) -> Result<(), PeerClientError> {
        let Some(c) = self.custody.get() else {
            return Ok(());
        };
        c.store
            .save(&crate::peer_key::KeyRecord {
                version: self.key_version(),
                registered: Some(public.to_string()),
                registered_at: (self.now)(),
            })
            .await
            .map_err(store_error)
    }

    /// Register `public` in place of the key the service holds now, with a
    /// statement signed by the key this node signs with (G9).
    async fn post_rotation(
        &self,
        public: &str,
        overlap_secs: Option<u64>,
    ) -> Result<Value, PeerClientError> {
        let s = self.service()?;
        let now = (self.now)();
        let mut jti = [0u8; 16];
        ordo_crypto::fill_random(&mut jti);
        let statement = peer_token::key_rotation(
            &s.handle,
            &s.issuer,
            public,
            overlap_secs,
            &self.signing_key(),
            now,
            now + self.limits()?.assertion_secs,
            &ordo_identity::webauthn::b64url_encode(&jti),
        );
        self.post_key(
            None,
            // `consumerKey` beside it: the name an identity service on
            // the release before "consumer" became "grantee" reads.
            json!({ "rotation": statement, "granteeKey": public, "consumerKey": public }),
        )
        .await
    }

    async fn post_key(&self, bearer: Option<&str>, body: Value) -> Result<Value, PeerClientError> {
        let s = self.service()?;
        // The path every identity service release serves, the ones before
        // "consumer" became "grantee" (owner, 2026-12-12) included; this
        // release serves `/grantee-key` beside it.
        let path = format!("{}/deployments/{}/consumer-key", s.url.prefix, s.handle);
        let mut headers = vec![("content-type".into(), "application/json".into())];
        if let Some(t) = bearer {
            headers.push(("authorization".into(), format!("Bearer {t}")));
        }
        let (status, answer) = send(
            self.limits(),
            &s.url,
            "POST",
            &path,
            headers,
            Some(body.to_string().into_bytes()),
            "the identity service",
        )
        .await?;
        match status {
            200 => Ok(serde_json::from_slice(&answer).unwrap_or(Value::Null)),
            s if s >= 500 => Err(PeerClientError::Unreachable {
                retry_after: None,
                what: Party::at("the identity service", self.service()?.url.display()),
                cause: Cause::Said(format!("it answered {s}")),
            }),
            s => Err(PeerClientError::RegistrationRefused {
                status: s,
                message: message_of(&answer),
            }),
        }
    }

    /// A token for `granter` (its handle at the service): as this deployment
    /// itself, or on behalf of the person whose ID token is given. `chain`
    /// is the chain of the call being served, oldest first; empty for a
    /// call that starts here. It names no calling space: for a call this
    /// deployment makes for itself, outside any space (`std.peer.grant`).
    pub async fn token(
        &self,
        granter: &str,
        acting: Acting<'_>,
        chain: &[String],
    ) -> Result<String, PeerClientError> {
        self.token_until(granter, acting, chain, None)
            .await
            .map(|(token, _)| token)
    }

    /// [`Self::token`] for a call made from `from`, the space here the call
    /// is executing in. The service writes it into the token as `from`
    /// (`plan-federation-service-spaces.md` I1). The caller takes it from
    /// its execution context, never from a request
    /// ([`ordo_exec::peer_reads::Fetch::from_space`]). A token is minted
    /// for each call and kept by no one past it, so one made for one
    /// calling space is never used for another.
    pub async fn token_from(
        &self,
        granter: &str,
        acting: Acting<'_>,
        chain: &[String],
        from: &str,
    ) -> Result<String, PeerClientError> {
        self.token_until(granter, acting, chain, Some(from))
            .await
            .map(|(token, _)| token)
    }

    /// [`Self::token`], with when it expires, unix seconds, on this
    /// deployment's clock: when the service said how long it lasts.
    async fn token_until(
        &self,
        granter: &str,
        acting: Acting<'_>,
        chain: &[String],
        from: Option<&str>,
    ) -> Result<(String, Option<u64>), PeerClientError> {
        let s = self.service()?;
        self.sync_key().await;
        let key = self.signing_key();
        let now = (self.now)();
        let mut jti = [0u8; 16];
        ordo_crypto::fill_random(&mut jti);
        let assertion = peer_token::client_assertion(
            &s.handle,
            &s.issuer,
            &key,
            now,
            now + self.limits()?.assertion_secs,
            &ordo_identity::webauthn::b64url_encode(&jti),
        );
        let chain_text = chain.join(" ");
        let session: String;
        let mut form: Vec<(&str, &str)> = vec![
            ("client_assertion_type", ASSERTION_TYPE),
            ("client_assertion", &assertion),
            ("audience", granter),
        ];
        match acting {
            Acting::AsItself => form.push(("grant_type", GRANT_CLIENT_CREDENTIALS)),
            Acting::OnBehalf { id_token } => {
                form.push(("grant_type", GRANT_TOKEN_EXCHANGE));
                form.push(("subject_token", id_token));
                form.push(("subject_token_type", TOKEN_TYPE_ID_TOKEN));
            }
            Acting::ForPerson { subject } => {
                session = peer_token::session_subject(
                    &s.handle,
                    &s.issuer,
                    subject,
                    &key,
                    now,
                    now + self.limits()?.assertion_secs,
                );
                form.push(("grant_type", GRANT_TOKEN_EXCHANGE));
                form.push(("subject_token", &session));
                form.push(("subject_token_type", TOKEN_TYPE_JWT));
            }
        }
        if !chain.is_empty() {
            form.push((CHAIN_PARAM, &chain_text));
        }
        // An identity service on an older release ignores it and writes no
        // `from`; the granter reads none as before.
        if let Some(space) = from {
            form.push((SPACE_PARAM, space));
        }
        let (status, answer) = send(
            self.limits(),
            &s.url,
            "POST",
            &format!("{}{TOKEN_PATH}", s.url.prefix),
            vec![(
                "content-type".into(),
                "application/x-www-form-urlencoded".into(),
            )],
            Some(form_encode(&form).into_bytes()),
            "the identity service",
        )
        .await?;
        let v: Value = serde_json::from_slice(&answer).unwrap_or(Value::Null);
        let code = v["error"].as_str().unwrap_or_default().to_string();
        match status {
            200 => v["access_token"]
                .as_str()
                .map(|t| {
                    let until = v["expires_in"].as_u64().map(|n| now.saturating_add(n));
                    (t.to_string(), until)
                })
                .ok_or_else(|| PeerClientError::Answer {
                    what: "the identity service".into(),
                    why: "200 with no access_token".into(),
                }),
            s if s >= 500 => Err(PeerClientError::Unreachable {
                retry_after: None,
                what: Party::at("the identity service", self.service()?.url.display()),
                cause: Cause::Said(format!("it answered {s}")),
            }),
            _ if code == "invalid_client" => Err(PeerClientError::KeyNotRegistered {
                handle: s.handle.clone(),
                message: message_of(&answer),
            }),
            _ => Err(PeerClientError::TokenRefused {
                code,
                message: message_of(&answer),
            }),
        }
    }

    // ── the granter's door ─────────────────────────────────────────────────

    /// Call `op` on the granter `peer` names. A read is `GET` with `params`
    /// as the query; a write is `POST` with `params` as the body. The whole
    /// answer on success.
    pub async fn call(
        &self,
        peer: &str,
        op: &str,
        method: Method,
        params: &Value,
        acting: Acting<'_>,
        chain: &[String],
    ) -> Result<Value, PeerClientError> {
        let granter = self.granter(peer)?;
        let token = self.token(&granter.handle, acting, chain).await?;
        self.call_with(&granter, &token, op, method, params).await
    }

    /// [`Self::call`] with a token already in hand.
    pub async fn call_with(
        &self,
        granter: &Granter,
        token: &str,
        op: &str,
        method: Method,
        params: &Value,
    ) -> Result<Value, PeerClientError> {
        let limits = self.limits()?;
        let what = Party::at(format!("peer `{}`", granter.peer), granter.address());
        let request = match method {
            Method::Read => {
                ordo_door_client::DoorRequest::get(ordo_door_client::op_path(op, params))
            }
            Method::Write | Method::Delete => {
                let mut r = ordo_door_client::DoorRequest::new(
                    ordo_api::router::method_for(method).1,
                    format!("/op/{op}"),
                );
                r.body = Some(params);
                r
            }
        };
        let request = request
            .bearer(token)
            .space(&granter.space)
            .timeout(limits.timeout);
        door_client(&granter.url, &limits)
            .send(request)
            .await
            .map_err(|e| granter_error(granter, op, &what, &limits, e))
    }

    /// What the granter `peer` grants this deployment, and the shape of
    /// each op it grants: `std.peer.grant`, as itself.
    pub async fn grant(&self, peer: &str) -> Result<GranterGrant, PeerClientError> {
        let v = self
            .call(
                peer,
                crate::peer_uses::GRANT,
                Method::Read,
                &json!({}),
                Acting::AsItself,
                &[],
            )
            .await?;
        GranterGrant::from_answer(peer, &v)
    }

    // ── the granter's grant, followed live ─────────────────────────────────

    /// **Follow the granter `peer`'s grant for this deployment over one
    /// stream**: a live read of [`crate::peer_uses::GRANT`]
    /// (`GET /op/std.peer.grant?live=1`, as itself). Each answer goes to
    /// `heard`: the stream's first frame, and a fresh read at each
    /// `invalidate` the granter sends, which a change of its grants does.
    ///
    /// - The granter closes the stream in order (its version moved, it
    ///   ended), or the token nears its `exp` ([`RENEW_BEFORE_SECS`]):
    ///   [`Ended::Again`], opened again at once.
    /// - The granter refuses the stream: one read with a fresh token says
    ///   why. Answered, the refusal was the token's (it expired on the
    ///   granter's clock): [`Ended::Again`]. Refused again (the grant tying
    ///   this deployment is gone, the space is wrong): `heard` gets
    ///   [`GranterGrant::refused`], nothing granted, in the granter's words,
    ///   and [`Ended::Refused`].
    /// - A granter whose release cannot serve the grant live (`not_live`):
    ///   `Err`, which [`PeerClientError::waits_for_a_person`] names.
    /// - `Err` when it could not be opened or went silent for
    ///   [`LIVE_SILENCE`].
    pub async fn follow_grant(
        &self,
        peer: &str,
        heard: &mut (dyn FnMut(GranterGrant) + Send),
    ) -> Result<Ended, PeerClientError> {
        use futures::StreamExt;
        let op = crate::peer_uses::GRANT;
        let granter = self.granter(peer)?;
        let (token, until) = self
            .token_until(&granter.handle, Acting::AsItself, &[], None)
            .await?;
        let limits = self.limits()?;
        let what = Party::at(format!("peer `{}`", granter.peer), granter.address());
        let unreachable = |cause: Cause| PeerClientError::Unreachable {
            retry_after: None,
            what: what.clone(),
            cause,
        };
        let request = ordo_blob::http::Request {
            method: "GET",
            path: format!("{}/op/{op}?live=1", granter.url.prefix),
            headers: vec![
                ("authorization".into(), format!("Bearer {token}")),
                ("accept".into(), "text/event-stream".into()),
                (ordo_api::router::SPACE_HEADER.into(), granter.space.clone()),
            ],
            body: None,
        };
        let opened = tokio::time::timeout(
            limits.timeout,
            ordo_blob::http::send(&endpoint_of(&granter.url), request),
        )
        .await
        .map_err(|_| {
            unreachable(Cause::Limit(format!(
                "no answer in {} seconds, the setting {TIMEOUT_ENV}",
                limits.timeout.as_secs()
            )))
        })?
        .map_err(|e| unreachable(Cause::Beneath(e.to_string())))?;
        let retry_after = opened.retry_after();
        let mut body = opened.body;
        if opened.status != 200 {
            let mut answer = Vec::new();
            while let Ok(Some(Ok(chunk))) = tokio::time::timeout(limits.timeout, body.next()).await
            {
                if answer.len() + chunk.len() > limits.max_answer_bytes {
                    break;
                }
                answer.extend_from_slice(&chunk);
            }
            let read =
                ordo_door_client::answer(&what.to_string(), opened.status, retry_after, &answer)
                    .map_err(|e| granter_error(&granter, op, &what, &limits, e));
            let e = match read {
                Ok(_) => PeerClientError::Answer {
                    what,
                    why: format!("{} to a live read", opened.status),
                },
                Err(e) => e,
            };
            return self.after_refusal(peer, e, heard).await;
        }
        let mut buf: Vec<u8> = Vec::new();
        loop {
            let chunk = match tokio::time::timeout(self.live_silence, body.next()).await {
                Err(_) => {
                    let said = if self.live_silence.subsec_nanos() == 0 {
                        format!("{} seconds", self.live_silence.as_secs())
                    } else {
                        format!("{} ms", self.live_silence.as_millis())
                    };
                    return Err(unreachable(Cause::Said(format!(
                        "its live stream was silent for {said}"
                    ))));
                }
                Ok(None) => return Ok(Ended::Again("it closed the stream".into())),
                Ok(Some(Err(e))) => return Err(unreachable(Cause::Beneath(e.to_string()))),
                Ok(Some(Ok(chunk))) => chunk,
            };
            buf.extend_from_slice(&chunk);
            if buf.len() > limits.max_answer_bytes {
                return Err(PeerClientError::TooLarge {
                    what,
                    why: format!(
                        "a live frame of more than {} bytes. Fix: raise \
                         {MAX_ANSWER_BYTES_ENV} on this deployment",
                        limits.max_answer_bytes
                    ),
                });
            }
            while let Some((frame, rest)) = next_frame(&buf) {
                let (event, data) = frame_parts(&buf[..frame]);
                buf.drain(..rest);
                match event.as_deref() {
                    None | Some("message") if !data.is_empty() => {
                        let v: Value =
                            serde_json::from_str(&data).map_err(|_| PeerClientError::Answer {
                                what: what.clone(),
                                why: "a live frame that is not JSON".into(),
                            })?;
                        heard(GranterGrant::from_answer(peer, &v)?);
                    }
                    Some("invalidate") => heard(self.grant(peer).await?),
                    Some(ordo_api::error::VERSION_CHANGED_EVENT) => {
                        return Ok(Ended::Again("its version changed".into()))
                    }
                    Some("error") => {
                        let v: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
                        let e = PeerClientError::GranterRefused {
                            retry_after: None,
                            peer: granter.peer.clone(),
                            op: op.to_string(),
                            status: 0,
                            code: v["error"]["code"].as_str().unwrap_or_default().to_string(),
                            message: message_of(data.as_bytes()),
                        };
                        return self.after_refusal(peer, e, heard).await;
                    }
                    // The granter's own space was paused: it comes back.
                    Some("space_paused") => {
                        return Err(unreachable(Cause::Said(format!(
                            "its own space is paused: {}",
                            message_of(data.as_bytes())
                        ))))
                    }
                    // A heartbeat, or a frame this client does not use.
                    _ => {}
                }
            }
            // Every heartbeat asks: is the token near its end?
            if until.is_some_and(|exp| (self.now)().saturating_add(RENEW_BEFORE_SECS) >= exp) {
                return Ok(Ended::Again("its token nears its end".into()));
            }
        }
    }

    /// The granter refused the live read with `e`. One plain read with a
    /// fresh token says what holds now ([`Self::follow_grant`]).
    async fn after_refusal(
        &self,
        peer: &str,
        e: PeerClientError,
        heard: &mut (dyn FnMut(GranterGrant) + Send),
    ) -> Result<Ended, PeerClientError> {
        // An older granter (`not_live`) waits for its owner's upgrade; the
        // apply still reads its grant.
        if !matches!(e, PeerClientError::GranterRefused { .. }) || e.waits_for_a_person() {
            return Err(e);
        }
        match self.grant(peer).await {
            Ok(answer) => {
                heard(answer);
                Ok(Ended::Again(format!("it refused the stream ({e})")))
            }
            Err(again @ PeerClientError::GranterRefused { status, .. })
                if status == 401 || status == 403 =>
            {
                heard(GranterGrant::refused(&again));
                Ok(Ended::Refused)
            }
            Err(other) => Err(other),
        }
    }

    /// **Follow `peer`'s grant for as long as the caller runs this**,
    /// opening the stream again whenever it ends ([`Self::follow_grant`]).
    /// A stream that ended in order after staying open at least
    /// [`RECONNECT_SECS_ENV`] opens again at once, so the granter's next
    /// answer is read with no gap. Otherwise each end in a row waits
    /// longer ([`reconnect_wait`]), up to [`RECONNECT_MAX_SECS_ENV`]; one
    /// that waits for a person ([`PeerClientError::waits_for_a_person`])
    /// waits that cap at once. `lost` hears each `Err`, with the wait
    /// before the next try. Never returns: the caller aborts the task.
    pub async fn watch_grant(
        &self,
        peer: &str,
        heard: &mut (dyn FnMut(GranterGrant) + Send),
        lost: &mut (dyn FnMut(&PeerClientError, Duration) + Send),
    ) {
        let mut failures: u32 = 0;
        loop {
            let (first, cap) = self
                .limits()
                .map(|l| (l.reconnect_secs, l.reconnect_max_secs))
                .unwrap_or((DEFAULT_RECONNECT_SECS, DEFAULT_RECONNECT_MAX_SECS));
            let opened = tokio::time::Instant::now();
            let ended = self.follow_grant(peer, heard).await;
            let pause = match &ended {
                Ok(Ended::Again(_)) if opened.elapsed() >= Duration::from_secs(first) => {
                    failures = 0;
                    Duration::ZERO
                }
                Err(e) if e.waits_for_a_person() => {
                    failures = failures.saturating_add(1);
                    Duration::from_secs(cap.max(first))
                }
                _ => {
                    failures = failures.saturating_add(1);
                    reconnect_wait(first, cap, failures)
                }
            };
            if let Err(e) = &ended {
                lost(e, pause);
            }
            tokio::time::sleep(pause).await;
        }
    }
}

/// How one live read of a granter's grant ended without an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// In order: open it again. Why, for a log.
    Again(String),
    /// The granter refuses this deployment its grant: heard as
    /// [`GranterGrant::refused`]. Tried again after a wait, since its owner
    /// may grant it again.
    Refused,
}

/// What a granter answers to `std.peer.grant`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GranterGrant {
    /// The calling deployment, as the granter names it.
    pub grantee: String,
    /// The version the granter serves.
    pub version: Option<String>,
    /// The Ordo release the granter runs.
    pub release: Option<String>,
    /// Each grant that covers the grantee.
    pub grants: Vec<crate::grantee_grants::Expanded>,
    /// Each granted op's shape: `op`, `kind` (`read` or `write`) and
    /// `params`, as the granter's compiled program states them.
    pub ops: Vec<Value>,
    /// The granter refused this deployment its grant, in its words: no
    /// grant ties it any more, or a setting here is wrong. Nothing is
    /// granted then.
    pub refused: Option<String>,
}

impl GranterGrant {
    /// The answer of a read of [`crate::peer_uses::GRANT`]: its first row.
    fn from_answer(peer: &str, v: &Value) -> Result<GranterGrant, PeerClientError> {
        let row = v["rows"]
            .as_array()
            .and_then(|r| r.first())
            .ok_or_else(|| PeerClientError::Answer {
                what: format!("peer `{peer}`").into(),
                why: "no row for its grant".into(),
            })?;
        GranterGrant::from_row(row).map_err(|why| PeerClientError::Answer {
            what: format!("peer `{peer}`").into(),
            why,
        })
    }

    fn from_row(row: &Value) -> Result<GranterGrant, String> {
        let grants = row["grants"]
            .as_array()
            .ok_or("no `grants` list")?
            .iter()
            .map(|g| {
                Some(crate::grantee_grants::Expanded {
                    name: g["name"].as_str()?.to_string(),
                    provider: g["provider"].as_bool()?,
                    as_itself: g["asItself"].as_bool()?,
                    ops: g["ops"]
                        .as_array()?
                        .iter()
                        .filter_map(|o| o.as_str().map(str::to_string))
                        .collect(),
                })
            })
            .collect::<Option<Vec<_>>>()
            .ok_or("a grant without its name, kind or ops")?;
        Ok(GranterGrant {
            // `consumer`, its name before "consumer" became "grantee", from a
            // granter on the release before.
            grantee: peer_token::renamed_field(row, "grantee", "consumer")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            version: row["version"].as_str().map(str::to_string),
            release: row["release"].as_str().map(str::to_string),
            grants,
            ops: row["ops"].as_array().cloned().unwrap_or_default(),
            refused: None,
        })
    }

    /// What a refusal of `std.peer.grant` says: nothing granted, with the
    /// granter's words.
    pub fn refused(e: &PeerClientError) -> GranterGrant {
        GranterGrant {
            grantee: String::new(),
            version: None,
            release: None,
            grants: Vec::new(),
            ops: Vec::new(),
            refused: Some(e.to_string()),
        }
    }

    /// Every op some grant opens to the grantee.
    pub fn granted(&self) -> std::collections::BTreeSet<&str> {
        self.grants
            .iter()
            .flat_map(|g| g.ops.iter().map(String::as_str))
            .collect()
    }

    /// The grants that open `op`.
    pub fn grants_of(&self, op: &str) -> Vec<&crate::grantee_grants::Expanded> {
        self.grants
            .iter()
            .filter(|g| g.ops.iter().any(|o| o == op))
            .collect()
    }

    /// `op`'s shape, when granted.
    pub fn shape(&self, op: &str) -> Option<&Value> {
        self.ops.iter().find(|o| o["op"].as_str() == Some(op))
    }

    /// `op`'s kind, when granted: what [`PeerClient::call`] takes.
    pub fn kind(&self, op: &str) -> Option<Method> {
        match self.shape(op)?["kind"].as_str()? {
            "read" => Some(Method::Read),
            "write" => Some(Method::Write),
            "delete" => Some(Method::Delete),
            _ => None,
        }
    }
}

/// [`TIMEOUT_ENV`], or the default when unset. Anything but a whole number
/// of seconds from 1 is a setting error naming it.
fn store_error(e: ordo_exec::PoolError) -> PeerClientError {
    PeerClientError::Unreachable {
        retry_after: None,
        what: "the control database, which keeps the grantee key's version".into(),
        cause: Cause::Beneath(e.to_string()),
    }
}

fn timeout_from(var: &dyn Fn(&str) -> Option<String>) -> Result<Duration, PeerClientError> {
    match var(TIMEOUT_ENV).map(|v| v.trim().to_string()) {
        None => Ok(Duration::from_secs(DEFAULT_TIMEOUT_SECS)),
        Some(v) if v.is_empty() => Ok(Duration::from_secs(DEFAULT_TIMEOUT_SECS)),
        Some(v) => match v.parse::<u64>() {
            Ok(n) if n >= 1 => Ok(Duration::from_secs(n)),
            _ => Err(PeerClientError::Setting {
                setting: TIMEOUT_ENV.into(),
                why: format!(
                    "is `{v}`: it is a whole number of seconds, 1 or more. Set \
                     {TIMEOUT_ENV}={DEFAULT_TIMEOUT_SECS}, the default, or unset it"
                ),
            }),
        },
    }
}

/// A granter door's failure, from the one door client's typed error, in the
/// words and with the action this client has always given it: not reached
/// or failing (retry), refused (the granter's code and message, kept), or
/// an answer it cannot read.
fn granter_error(
    granter: &Granter,
    op: &str,
    what: &Party,
    limits: &Limits,
    e: ordo_door_client::DoorError,
) -> PeerClientError {
    use ordo_door_client::DoorError;
    let unreachable = |cause: Cause| PeerClientError::Unreachable {
        retry_after: None,
        what: what.clone(),
        cause,
    };
    match e {
        DoorError::Refused {
            status,
            code,
            message,
            ..
        } => PeerClientError::GranterRefused {
            retry_after: None,
            peer: granter.peer.clone(),
            op: op.to_string(),
            status,
            code,
            message,
        },
        // A granter's busy answer keeps the wait it asked for, so the
        // grantee's own answer carries it on (`to_exec_error`).
        DoorError::Busy {
            status: status @ 429,
            code,
            message,
            retry_after,
            ..
        } => PeerClientError::GranterRefused {
            retry_after: retry_after.map(|d| d.as_secs().max(1)),
            peer: granter.peer.clone(),
            op: op.to_string(),
            status,
            code,
            message,
        },
        DoorError::Busy {
            message,
            retry_after,
            ..
        } => PeerClientError::Unreachable {
            retry_after: retry_after.map(|d| d.as_secs().max(1)),
            what: what.clone(),
            cause: Cause::Said(format!("it is busy: {message}")),
        },
        DoorError::Failed {
            status, message, ..
        } => PeerClientError::Unreachable {
            retry_after: None,
            what: what.clone(),
            cause: Cause::Said(format!("it answered {status}: {message}")),
        },
        DoorError::Unreadable { status, .. } => PeerClientError::Answer {
            what: what.clone(),
            why: format!("{status} with something that is not JSON"),
        },
        DoorError::TooLarge { .. } => PeerClientError::TooLarge {
            what: what.clone(),
            why: format!(
                "more than {} bytes. Fix: raise {MAX_ANSWER_BYTES_ENV} on this deployment",
                limits.max_answer_bytes
            ),
        },
        DoorError::TimedOut { .. } => unreachable(Cause::Limit(format!(
            "no answer in {} seconds, the setting {TIMEOUT_ENV}",
            limits.timeout.as_secs()
        ))),
        other => unreachable(Cause::Beneath(other.to_string())),
    }
}

/// The one door client to a granter, reading at most
/// [`MAX_ANSWER_BYTES_ENV`].
fn door_client(url: &DoorUrl, limits: &Limits) -> ordo_door_client::DoorClient {
    ordo_door_client::DoorClient::new(url.clone()).with_max_answer(limits.max_answer_bytes)
}

/// The end of the first whole server-sent event in `buf`: the frame's
/// length and where the next one starts. `None` until a blank line ends
/// one.
fn next_frame(buf: &[u8]) -> Option<(usize, usize)> {
    let lf = buf
        .windows(2)
        .position(|w| w == b"\n\n")
        .map(|i| (i, i + 2));
    let crlf = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| (i, i + 4));
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (a, b) => a.or(b),
    }
}

/// A server-sent event's name and its data, its `data:` lines joined.
/// Comments (a heartbeat) carry neither.
fn frame_parts(frame: &[u8]) -> (Option<String>, String) {
    let text = String::from_utf8_lossy(frame);
    let mut event = None;
    let mut data: Vec<&str> = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(v) = line.strip_prefix("event:") {
            event = Some(v.trim_start().to_string());
        } else if let Some(v) = line.strip_prefix("data:") {
            data.push(v.strip_prefix(' ').unwrap_or(v));
        }
    }
    (event, data.join("\n"))
}

/// Where a service or granter answers, for the one HTTP client.
fn endpoint_of(url: &DoorUrl) -> ordo_blob::http::Endpoint {
    ordo_blob::http::Endpoint {
        host: url.host.clone(),
        port: url.port,
        tls: url.https,
    }
}

/// The message of an error answer, whichever shape it has.
fn message_of(body: &[u8]) -> String {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    v["error"]["message"]
        .as_str()
        .or_else(|| v["error_description"].as_str())
        .or_else(|| v["message"].as_str())
        .unwrap_or("no message")
        .to_string()
}

/// One HTTP exchange: the status and the body, at most
/// [`MAX_ANSWER_BYTES_ENV`], in at most `timeout` ([`TIMEOUT_ENV`]).
async fn send(
    limits: Result<Limits, PeerClientError>,
    url: &DoorUrl,
    method: &'static str,
    path: &str,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
    what: &str,
) -> Result<(u16, Vec<u8>), PeerClientError> {
    let limits = limits?;
    let timeout = limits.timeout;
    use futures::StreamExt;
    let shown = Party::at(what, url.display());
    let unreachable = |cause: Cause| PeerClientError::Unreachable {
        retry_after: None,
        what: shown.clone(),
        cause,
    };
    let endpoint = endpoint_of(url);
    let body = body.map(|bytes| {
        let len = bytes.len() as u64;
        let stream: ordo_blob::ByteStream =
            Box::pin(futures::stream::once(async move { Ok(bytes) }));
        (len, stream)
    });
    let exchange = async {
        let response = ordo_blob::http::send(
            &endpoint,
            ordo_blob::http::Request {
                method,
                path: path.to_string(),
                headers,
                body,
            },
        )
        .await
        .map_err(|e| unreachable(Cause::Beneath(e.to_string())))?;
        let status = response.status;
        let mut out = Vec::new();
        let mut stream = response.body;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| unreachable(Cause::Beneath(e.to_string())))?;
            if out.len() + chunk.len() > limits.max_answer_bytes {
                return Err(PeerClientError::TooLarge {
                    what: shown.clone(),
                    why: format!(
                        "more than {} bytes. Fix: raise {MAX_ANSWER_BYTES_ENV} on this \
                         deployment",
                        limits.max_answer_bytes
                    ),
                });
            }
            out.extend_from_slice(&chunk);
        }
        Ok((status, out))
    };
    match tokio::time::timeout(timeout, exchange).await {
        Ok(r) => r,
        Err(_) => Err(unreachable(Cause::Limit(format!(
            "no answer in {} seconds, the setting {TIMEOUT_ENV}",
            timeout.as_secs()
        )))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn client(pairs: &[(&str, &str)]) -> PeerClient {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        PeerClient::new(
            peer_token::grantee_key(&[1; 32], "viewer"),
            Arc::new(move |k: &str| map.get(k).cloned()),
            Arc::new(|| 0),
        )
    }

    const SERVICE: &[(&str, &str)] = &[
        ("ORDO_IDENTITY_URL", "http://127.0.0.1:8082"),
        ("ORDO_IDENTITY_ORIGIN", "https://id.example"),
        ("ORDO_IDENTITY_DEPLOYMENT", "viewer"),
    ];

    #[test]
    fn each_missing_setting_is_named() {
        let c = client(&[]);
        let e = c.service().unwrap_err();
        assert!(
            e.to_string().starts_with("ORDO_IDENTITY_URL is unset"),
            "{e}"
        );
        assert_eq!(e.action(), Action::FixInput);

        let c = client(SERVICE);
        assert_eq!(c.handle(), Some("viewer"));
        let e = c.granter("notes").unwrap_err();
        assert!(
            e.to_string().starts_with("ORDO_PEER_NOTES_URL is unset"),
            "{e}"
        );

        let mut with_url = SERVICE.to_vec();
        with_url.push(("ORDO_PEER_NOTES_URL", "http://10.0.0.5:8080"));
        let e = client(&with_url).granter("notes").unwrap_err();
        assert!(e.to_string().contains(PLAIN_HTTP_ENV), "{e}");

        with_url[3] = ("ORDO_PEER_NOTES_URL", "https://notes.example");
        let e = client(&with_url).granter("notes").unwrap_err();
        assert!(
            e.to_string().starts_with("ORDO_PEER_NOTES_SPACE is unset"),
            "{e}"
        );

        with_url.push(("ORDO_PEER_NOTES_SPACE", "notes_home"));
        let h = client(&with_url).granter("notes").unwrap();
        assert_eq!(
            (h.handle.as_str(), h.space.as_str()),
            ("notes", "notes_home")
        );
        with_url.push(("ORDO_PEER_NOTES_DEPLOYMENT", "notes-prod"));
        assert_eq!(
            client(&with_url).granter("notes").unwrap().handle,
            "notes-prod"
        );
    }

    /// Plain `http://` carries the peer token in the clear: refused for a
    /// host that is not loopback unless `ORDO_PEER_PLAIN_HTTP` is on
    /// (the refusal itself is first checked in `each_missing_setting_is_named`).
    #[test]
    fn plain_http_to_a_peer_that_is_not_loopback_needs_the_setting() {
        let granter = |url: &str, plain: Option<&str>| {
            let mut pairs = SERVICE.to_vec();
            pairs.push(("ORDO_PEER_NOTES_URL", url));
            pairs.push(("ORDO_PEER_NOTES_SPACE", "notes_home"));
            if let Some(v) = plain {
                pairs.push((PLAIN_HTTP_ENV, v));
            }
            client(&pairs).granter("notes").map(|h| h.address())
        };
        for url in ["http://10.0.0.5:8080", "http://notes.internal:8080"] {
            let e = granter(url, None).unwrap_err();
            assert!(e.to_string().starts_with("ORDO_PEER_NOTES_URL is"), "{e}");
            assert!(e.to_string().contains("in the clear"), "{e}");
            assert!(e.to_string().contains(PLAIN_HTTP_ENV), "{e}");
            assert_eq!(e.action(), Action::FixInput);
            // Only an on switch lifts it.
            assert!(granter(url, Some("off")).is_err(), "{url}");
            assert!(granter(url, Some("on")).is_ok(), "{url}");
        }
        for url in [
            "http://127.0.0.1:8080",
            "http://localhost:8080",
            "http://[::1]:8080",
            "https://notes.example",
        ] {
            assert!(granter(url, None).is_ok(), "{url}");
        }
    }

    #[test]
    fn a_live_stream_is_read_frame_by_frame() {
        let wire = b": hb\n\ndata: {\"rows\":[]}\n\nevent: invalidate\ndata: {}\n\nevent: ver";
        let (n, rest) = next_frame(wire).unwrap();
        assert_eq!(frame_parts(&wire[..n]), (None, String::new()));
        let wire = &wire[rest..];
        let (n, rest) = next_frame(wire).unwrap();
        assert_eq!(frame_parts(&wire[..n]), (None, "{\"rows\":[]}".to_string()));
        let wire = &wire[rest..];
        let (n, rest) = next_frame(wire).unwrap();
        assert_eq!(
            frame_parts(&wire[..n]),
            (Some("invalidate".to_string()), "{}".to_string())
        );
        // Half a frame waits for the rest.
        assert!(next_frame(&wire[rest..]).is_none());
        let crlf = b"event: version_changed\r\ndata: {}\r\n\r\n";
        let (n, _) = next_frame(crlf).unwrap();
        assert_eq!(
            frame_parts(&crlf[..n]).0.as_deref(),
            Some(ordo_api::error::VERSION_CHANGED_EVENT)
        );
    }

    #[test]
    fn the_reconnect_wait_is_a_setting_with_a_default() {
        let limits = Limits::from_vars(&|_| None).unwrap();
        assert_eq!(limits.reconnect_secs, DEFAULT_RECONNECT_SECS);
        let e =
            Limits::from_vars(&|k| (k == RECONNECT_SECS_ENV).then(|| "0".to_string())).unwrap_err();
        assert!(
            e.to_string().starts_with("ORDO_PEER_RECONNECT_SECS is `0`"),
            "{e}"
        );
        assert!(e.to_string().contains("ORDO_PEER_RECONNECT_SECS=5"), "{e}");
        assert_eq!(limits.reconnect_max_secs, DEFAULT_RECONNECT_MAX_SECS);
        // Each failure in a row doubles the wait, up to the cap.
        let waits: Vec<u64> = (1..=8)
            .map(|n| reconnect_wait(5, 300, n).as_secs())
            .collect();
        assert_eq!(waits, [5, 10, 20, 40, 80, 160, 300, 300]);
        // A cap under the first wait is the first wait.
        assert_eq!(reconnect_wait(5, 1, 3).as_secs(), 5);
        assert_eq!(reconnect_wait(5, 300, u32::MAX).as_secs(), 300);
    }

    #[test]
    fn the_timeout_is_a_setting_with_a_default() {
        assert_eq!(
            client(SERVICE).timeout().unwrap(),
            Duration::from_secs(DEFAULT_TIMEOUT_SECS)
        );
        let mut set = SERVICE.to_vec();
        set.push((TIMEOUT_ENV, "3"));
        assert_eq!(client(&set).timeout().unwrap(), Duration::from_secs(3));
        set.pop();
        set.push((TIMEOUT_ENV, "0"));
        let e = client(&set).timeout().unwrap_err();
        assert!(
            e.to_string().starts_with("ORDO_PEER_TIMEOUT_SECS is `0`"),
            "{e}"
        );
        assert_eq!(e.action(), Action::FixInput);
    }

    /// A granter's busy answer keeps the wait it asked for, and the
    /// grantee's own answer carries it on as `Retry-After` (rule 9).
    #[test]
    fn a_granters_retry_after_reaches_the_grantees_answer() {
        use ordo_door_client::DoorError;
        let granter = Granter {
            peer: "notes".into(),
            handle: "notes".into(),
            space: "main".into(),
            url: DoorUrl::parse("http://127.0.0.1:9").unwrap(),
        };
        let limits = Limits::from_vars(&|_| None).unwrap();
        let busy = |status| DoorError::Busy {
            status,
            retry_after: Some(Duration::from_secs(7)),
            code: "server_busy".into(),
            message: "pool is full".into(),
            setting: None,
            retry: None,
        };
        for status in [429u16, 503] {
            let e = granter_error(&granter, "list", &"a read".into(), &limits, busy(status));
            assert!(e.retryable(), "{e}");
            assert_eq!(e.retry_after(), Some(7), "{e}");
            let x = e.to_exec_error();
            assert_eq!(x.code, ErrorCode::ServerBusy);
            assert_eq!(x.retry_after, Some(7));
        }
        // No wait asked for: none invented.
        let none = DoorError::Busy {
            status: 503,
            retry_after: None,
            code: String::new(),
            message: "busy".into(),
            setting: None,
            retry: None,
        };
        let e = granter_error(&granter, "list", &"a read".into(), &limits, none);
        assert_eq!(e.to_exec_error().retry_after, None);
    }

    #[test]
    fn the_error_says_what_a_caller_can_do() {
        let busy = PeerClientError::Unreachable {
            retry_after: None,
            what: "x".into(),
            cause: Cause::Said("y".into()),
        };
        assert!(busy.retryable());
        let refused = PeerClientError::GranterRefused {
            retry_after: None,
            peer: "notes".into(),
            op: "archiveNote".into(),
            status: 403,
            code: "access_denied".into(),
            message: "add the line".into(),
        };
        assert_eq!(refused.action(), Action::Refuse);
        assert!(refused
            .to_string()
            .contains("peer `notes` refused `archiveNote`"));
        let key = PeerClientError::KeyNotRegistered {
            handle: "viewer".into(),
            message: "m".into(),
        };
        assert!(key.to_string().contains("std.peer.registerKey"));
    }

    /// A caller who is not the deployment owner reads who was asked and what
    /// to do, never an address, a setting's value or the client's own text
    /// (owner, 2027-01-02). The log line (`Display`) keeps all of it.
    #[test]
    fn a_callers_words_hold_no_address_and_no_transport_cause() {
        let down = |cause| PeerClientError::Unreachable {
            what: Party::at("the identity service", "http://10.0.0.7:4900".into()),
            cause,
            retry_after: Some(7),
        };
        let beneath = down(Cause::Beneath("tcp connect 10.0.0.7: refused".into()));
        assert!(beneath.to_string().contains("10.0.0.7:4900"));
        let said = beneath.to_caller_error();
        assert_eq!(
            said.message,
            "the identity service could not be reached; try again in 7 s"
        );
        assert_eq!(
            (said.code, said.retry_after),
            (ErrorCode::ServerBusy, Some(7))
        );
        // A limit of this deployment is the owner's to change.
        let slow = down(Cause::Limit(format!(
            "no answer in 3 seconds, the setting {TIMEOUT_ENV}"
        )));
        assert!(slow.to_string().contains(TIMEOUT_ENV));
        assert_eq!(slow.caller_words(), beneath.caller_words());
        let long = PeerClientError::TooLarge {
            what: Party::at("peer `notes`", "http://10.0.0.7:4900".into()),
            why: format!("more than 2048 bytes. Fix: raise {MAX_ANSWER_BYTES_ENV}"),
        };
        assert!(long.to_string().contains(MAX_ANSWER_BYTES_ENV));
        let words = long.caller_words();
        assert!(!words.contains(MAX_ANSWER_BYTES_ENV) && !words.contains("2048"));
        let setting = PeerClientError::Setting {
            setting: "ORDO_PEER_NOTES_URL".into(),
            why: "is `ftp://10.0.0.7`, which is not scheme://host".into(),
        };
        let words = setting.caller_words();
        assert!(words.contains("ORDO_PEER_NOTES_URL") && !words.contains("10.0.0.7"));
    }

    /// A door that gives a token to any request and opens every live read
    /// with a 200 it never writes to. Counts the live reads.
    async fn silent_granter() -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = opened.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let count = count.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        if sock.read_exact(&mut byte).await.is_err() {
                            return;
                        }
                        head.push(byte[0]);
                    }
                    if head.starts_with(b"POST") {
                        // Read the form body, which nothing here uses.
                        let text = String::from_utf8_lossy(&head).to_lowercase();
                        let len = text
                            .split("content-length: ")
                            .nth(1)
                            .and_then(|r| r.split("\r\n").next())
                            .and_then(|n| n.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        let mut form = vec![0u8; len];
                        let _ = sock.read_exact(&mut form).await;
                        let body = br#"{"access_token":"t","expires_in":300}"#;
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                             content-length: {}\r\nconnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(reply.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                    } else {
                        count.fetch_add(1, Ordering::SeqCst);
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                                  connection: close\r\n\r\n",
                            )
                            .await;
                        tokio::time::sleep(Duration::from_secs(30)).await;
                    }
                });
            }
        });
        (port, opened)
    }

    fn client_of_silent(port: u16, reconnect_secs: &str) -> PeerClient {
        let url = format!("http://127.0.0.1:{port}");
        client(&[
            ("ORDO_IDENTITY_URL", &url),
            ("ORDO_IDENTITY_ORIGIN", "https://id.example"),
            ("ORDO_IDENTITY_DEPLOYMENT", "viewer"),
            ("ORDO_PEER_NOTES_URL", &url),
            ("ORDO_PEER_NOTES_SPACE", "notes"),
            (RECONNECT_SECS_ENV, reconnect_secs),
        ])
        .with_live_silence(Duration::from_millis(200))
    }

    #[test]
    fn the_wait_for_a_silent_stream_is_the_constant_unless_set() {
        assert_eq!(client(&[]).live_silence, LIVE_SILENCE);
        let short = client(&[]).with_live_silence(Duration::from_millis(5));
        assert_eq!(short.live_silence, Duration::from_millis(5));
    }

    #[tokio::test]
    async fn a_live_stream_that_goes_silent_is_lost() {
        let (port, _) = silent_granter().await;
        let started = std::time::Instant::now();
        let e = client_of_silent(port, "1")
            .follow_grant("notes", &mut |_| {})
            .await
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(matches!(e, PeerClientError::Unreachable { .. }), "{e}");
        assert!(e.to_string().contains("silent for 200 ms"), "{e}");
        assert!(e.retryable());
    }

    #[tokio::test]
    async fn a_lost_stream_is_reported_and_opened_again_after_the_wait() {
        let (port, opened) = silent_granter().await;
        let c = client_of_silent(port, "1");
        let lost: Arc<std::sync::Mutex<Vec<(String, Duration)>>> = Arc::default();
        let heard = lost.clone();
        let mut on_grant = |_| {};
        let mut on_loss =
            |e: &PeerClientError, wait| heard.lock().unwrap().push((e.to_string(), wait));
        let watch = c.watch_grant("notes", &mut on_grant, &mut on_loss);
        // Lost at about 200 ms, the wait 1 s, opened again.
        let _ = tokio::time::timeout(Duration::from_millis(2500), watch).await;
        let lost = lost.lock().unwrap();
        assert!(!lost.is_empty(), "the loss was reported");
        assert!(lost[0].0.contains("silent for 200 ms"), "{}", lost[0].0);
        assert_eq!(lost[0].1, Duration::from_secs(1));
        assert!(opened.load(Ordering::SeqCst) >= 2, "opened again");
    }
}
