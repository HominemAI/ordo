//! The one client to the identity service's key set
//! (`plan-identity-service.md` 4.2).
//!
//! The identity service signs deployment tokens with Ed25519 and publishes
//! the public halves at [`JWKS_PATH`]. A door and a console verify those
//! tokens with the set this client holds.
//!
//! # When it asks
//!
//! - **At boot**, and whole again every `refresh` (600 s by default). That
//!   is the backstop.
//! - **Every `check`** (10 s by default), with the set's `ETag` in
//!   `If-None-Match` ([`KeySetClient::check`]). Nothing changed is a 304
//!   with no body. A change is the new set in the same answer. So a key
//!   retired by `rotate-keys --now` is refused here within one `check` and
//!   one call (owner, 2027-01-01).
//! - **When a token names a `kid` it does not hold**, at most once per
//!   `unknown_kid_gap_secs`, so a stream of forged `kid`s cannot make it
//!   hammer the service ([`KeySetClient::prepare`]).
//!
//! Every request says `Cache-Control: no-cache`, so a proxy on the way asks
//! the service again and never answers from its own copy.
//!
//! An identity service from before the `ETag`, or a proxy that strips it,
//! leaves nothing to compare. The checks then ask nothing, the full read
//! every `refresh` does the work as it did before, and the log says so once.
//!
//! # What it holds
//!
//! - Only Ed25519 keys whose `kid` is their RFC 7638 thumbprint
//!   ([`usable_set`]).
//! - A set read replaces the one held whole, so a retired key verifies
//!   nothing after it.
//! - A read that fails leaves the set as it was. [`KeySetClient::held`] is
//!   the one place the set is given out.
//! - A caller that must verify after a restart with the service down keeps
//!   a copy of its own through [`KeepSet`].
//!
//! # One error
//!
//! [`KeySetError`]: the shared door client's [`DoorError`] kept whole, or
//! the caller's own copy that could not be stored. [`describe`] says the
//! first in words that name the identity service and its settings.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use ordo_door_client::{DoorClient, DoorError, DoorUrl};
use ordo_fault::StoreFault;
use ordo_identity::deployment_token;
pub use ordo_identity::deployment_token::{
    JWKS_PATH, KEY_SET_CHECK_SECS, KEY_SET_FETCH_SECS, KEY_SET_REFRESH_SECS,
};
use ordo_identity::jose::{self, Alg, Jwks};
use serde_json::Value;
use tokio::time::MissedTickBehavior;

/// Where a door and a console reach the identity service.
pub const URL_ENV: &str = "ORDO_IDENTITY_URL";

/// The shortest `check` a setting may ask for: a call a second from each
/// door, answered from memory.
pub const KEY_SET_CHECK_SECS_MIN: u64 = 1;
/// The longest: the default full read, past which a check adds nothing.
pub const KEY_SET_CHECK_SECS_MAX: u64 = KEY_SET_REFRESH_SECS;
/// The least time between two reads an unknown `kid` causes, by default.
pub const UNKNOWN_KID_GAP_SECS: u64 = 60;
/// The largest set read, by default. A real one is well under 2 KiB.
pub const MAX_SET_BYTES: usize = 64 * 1024;

/// How often and how much the client asks, and the settings that say so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeySetLimits {
    /// Between two full reads.
    pub refresh: Duration,
    /// Between two checks for a change.
    pub check: Duration,
    /// Between two reads that unknown `kid`s cause.
    pub unknown_kid_gap_secs: u64,
    /// For one call.
    pub timeout: Duration,
    /// The setting that holds `timeout`, named when a call hits it.
    pub timeout_setting: &'static str,
    pub max_bytes: usize,
    /// The setting that holds `max_bytes`.
    pub max_bytes_setting: &'static str,
}

// ── the one error ────────────────────────────────────────────────────────

/// Why the key set was not read or kept.
#[derive(Debug)]
pub enum KeySetError {
    /// The call to the service at `url` failed, was refused, or answered no
    /// key set this can use.
    Service { url: String, error: DoorError },
    /// The set was read and is held, and the copy was not stored.
    Store(StoreFault),
}

impl KeySetError {
    /// Can the same read succeed later with nothing changed here?
    pub fn retryable(&self) -> bool {
        match self {
            KeySetError::Service { error, .. } => error.retryable(),
            KeySetError::Store(f) => f.class().may_retry(),
        }
    }
}

impl fmt::Display for KeySetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeySetError::Service { url, error } => describe(f, url, error),
            KeySetError::Store(fault) => write!(
                f,
                "the identity service's keys could not be stored: {fault}"
            ),
        }
    }
}

impl std::error::Error for KeySetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            KeySetError::Service { error, .. } => Some(error),
            KeySetError::Store(f) => Some(f),
        }
    }
}

/// A failed call to the identity service at `url`, said as the deployment
/// owner reads it: what happened, and which setting to look at. `url` is the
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
            "the identity service at {url} answered nothing this can use ({why})"
        ),
        DoorError::TooLarge { url, max, setting } => {
            write!(
                f,
                "the identity service at {url} answered nothing this can use (the \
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

/// Keep only the Ed25519 keys whose `kid` is their RFC 7638 thumbprint, and
/// parse what is left. The answer is the set and its text, which is what a
/// copy stores.
pub fn usable_set(bytes: &[u8]) -> Result<(Jwks, String), &'static str> {
    let v: Value = serde_json::from_slice(bytes).map_err(|_| "not JSON")?;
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
    let jwks = Jwks::parse(text.as_bytes()).map_err(|e| e.0)?;
    Ok((jwks, text))
}

/// Where a caller keeps its own copy of each set read.
#[async_trait::async_trait]
pub trait KeepSet: Send + Sync {
    /// Keep `jwks` as the set of the service at `source`, read at `at`.
    async fn keep(&self, source: &str, jwks: &str, at: u64) -> Result<(), StoreFault>;
}

/// What the service said the set held is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Revision {
    /// Not known: nothing was read from the service yet, or the last set
    /// read was not stored. The next check reads the set whole.
    Unread,
    /// The service, or a proxy before it, sends none.
    NotOffered,
    /// Its `ETag`, as it came.
    Tag(Vec<u8>),
}

struct Held {
    jwks: Option<Arc<Jwks>>,
    revision: Revision,
    /// When the service last said the set held is its set, by the caller's
    /// clock.
    confirmed_at: u64,
    /// When an unknown `kid` last caused a read.
    last_kid_read: Option<u64>,
}

/// The clock a caller reads, in seconds since the epoch.
pub type Now = Arc<dyn Fn() -> u64 + Send + Sync>;

/// The client. Share it as an `Arc`.
pub struct KeySetClient {
    /// Who asks, first in each log line.
    who: &'static str,
    client: DoorClient,
    limits: KeySetLimits,
    copy: Option<Arc<dyn KeepSet>>,
    held: RwLock<Held>,
    /// One call at a time, so an older answer never replaces a newer one.
    asking: tokio::sync::Mutex<()>,
    /// Calls made, so a [`KeySetClient::refresh`] that waited out another's
    /// call does not make its own.
    asked: AtomicU64,
    told_no_revision: AtomicBool,
    now: Now,
}

impl fmt::Debug for KeySetClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "KeySetClient({})", self.client.url().display())
    }
}

/// What one call answered.
enum Answer {
    /// The set named is still the service's: a 304, or the same `ETag` from
    /// behind a proxy that does not pass the condition on.
    Same,
    Set {
        jwks: Jwks,
        text: String,
        revision: Revision,
    },
}

impl KeySetClient {
    pub fn new(who: &'static str, url: DoorUrl, limits: KeySetLimits, now: Now) -> KeySetClient {
        KeySetClient {
            who,
            client: DoorClient::new(url)
                .with_max_answer(limits.max_bytes)
                .with_limit_settings(limits.timeout_setting, limits.max_bytes_setting),
            limits,
            copy: None,
            held: RwLock::new(Held {
                jwks: None,
                revision: Revision::Unread,
                confirmed_at: 0,
                last_kid_read: None,
            }),
            asking: tokio::sync::Mutex::new(()),
            asked: AtomicU64::new(0),
            told_no_revision: AtomicBool::new(false),
            now,
        }
    }

    /// Store each set read in `copy` too.
    pub fn keeping(mut self, copy: Arc<dyn KeepSet>) -> KeySetClient {
        self.copy = Some(copy);
        self
    }

    /// The service's address, as messages show it and a copy names it.
    pub fn source(&self) -> String {
        self.client.url().display()
    }

    /// Hold the caller's stored copy until the service answers. Text that is
    /// no usable set is passed over.
    pub fn hold_copy(&self, text: &str, read_at: u64) {
        if let Ok((jwks, _)) = usable_set(text.as_bytes()) {
            let mut held = self.held.write().expect("identity keys");
            held.jwks = Some(Arc::new(jwks));
            held.confirmed_at = read_at;
        }
    }

    /// The set to verify with, `None` before the first. Every caller gets it
    /// here, so a limit on how long an unconfirmed set may be used would be
    /// checked here, against [`KeySetClient::confirmed_at`].
    pub fn held(&self) -> Option<Arc<Jwks>> {
        self.held.read().expect("identity keys").jwks.clone()
    }

    /// When the service last said the set held is its set: a read or a 304,
    /// or the time a stored copy was read.
    pub fn confirmed_at(&self) -> u64 {
        self.held.read().expect("identity keys").confirmed_at
    }

    /// Read the set whole and hold it. A caller that waited for another's
    /// call does not make one.
    pub async fn refresh(&self) -> Result<(), KeySetError> {
        let seen = self.asked.load(Ordering::SeqCst);
        let _one = self.asking.lock().await;
        if self.asked.load(Ordering::SeqCst) != seen {
            return Ok(());
        }
        self.read(None).await
    }

    /// Ask whether the set changed, and hold the new one if it did. With no
    /// revision to compare it asks nothing ([`Revision::NotOffered`]); with
    /// nothing read yet it reads the set whole.
    ///
    /// It never counts another's call as its own: that one may have begun
    /// before the change this is here to find.
    pub async fn check(&self) -> Result<(), KeySetError> {
        let _one = self.asking.lock().await;
        let revision = self.held.read().expect("identity keys").revision.clone();
        match revision {
            Revision::NotOffered => Ok(()),
            Revision::Unread => self.read(None).await,
            Revision::Tag(tag) => self.read(Some(tag)).await,
        }
    }

    /// One call and what it changes. The caller holds `asking`.
    async fn read(&self, known: Option<Vec<u8>>) -> Result<(), KeySetError> {
        let at = (self.now)();
        let answer = self.ask(known).await;
        self.asked.fetch_add(1, Ordering::SeqCst);
        let (jwks, text, revision) = match answer? {
            Answer::Same => {
                self.held.write().expect("identity keys").confirmed_at = at;
                return Ok(());
            }
            Answer::Set {
                jwks,
                text,
                revision,
            } => (jwks, text, revision),
        };
        {
            let mut held = self.held.write().expect("identity keys");
            held.jwks = Some(Arc::new(jwks));
            held.confirmed_at = at;
            // Until the copy is stored: a 304 would leave it behind, with a
            // retired key in it.
            held.revision = Revision::Unread;
        }
        if revision == Revision::NotOffered && !self.told_no_revision.swap(true, Ordering::SeqCst) {
            eprintln!(
                "{}: the identity service at {} sends no ETag with its keys (an older release, \
                 or a proxy that strips it). So they are not checked every {} s, only read \
                 every {} s, and a key retired by `rotate-keys --now` is accepted here until \
                 then",
                self.who,
                self.source(),
                self.limits.check.as_secs(),
                self.limits.refresh.as_secs(),
            );
        }
        if let Some(copy) = &self.copy {
            copy.keep(&self.source(), &text, at)
                .await
                .map_err(KeySetError::Store)?;
        }
        self.held.write().expect("identity keys").revision = revision;
        Ok(())
    }

    /// `GET` the set, unless it is still the one `known` names.
    async fn ask(&self, known: Option<Vec<u8>>) -> Result<Answer, KeySetError> {
        let url = self.client.url().url(JWKS_PATH);
        let failed = |error| KeySetError::Service {
            url: url.clone(),
            error,
        };
        let mut headers = vec![
            ("accept".to_string(), b"application/json".to_vec()),
            ("cache-control".to_string(), b"no-cache".to_vec()),
        ];
        headers.extend(known.clone().map(|tag| ("if-none-match".to_string(), tag)));
        let answer = self
            .client
            .pass("GET", JWKS_PATH, &headers, Vec::new(), self.limits.timeout)
            .await
            .map_err(failed)?;
        let unusable = |why: &str| {
            failed(DoorError::Unreadable {
                url: url.clone(),
                status: answer.status,
                why: why.to_string(),
            })
        };
        match answer.status {
            200 => {}
            304 if known.is_some() => return Ok(Answer::Same),
            status => {
                return Err(
                    match ordo_door_client::answer(&url, status, None, &answer.body) {
                        Err(e) => failed(e),
                        Ok(_) => unusable("a success that is not a key set"),
                    },
                )
            }
        }
        let tag = answer
            .headers
            .iter()
            .find(|(k, v)| k.eq_ignore_ascii_case("etag") && !v.is_empty())
            .map(|(_, v)| v.clone());
        if known.is_some() && known == tag {
            return Ok(Answer::Same);
        }
        let (jwks, text) = usable_set(&answer.body).map_err(unusable)?;
        let revision = tag.map_or(Revision::NotOffered, Revision::Tag);
        Ok(Answer::Set {
            jwks,
            text,
            revision,
        })
    }

    /// Before a token is checked: if it names a `kid` not held, read the set
    /// once, unless an unknown `kid` already caused a read within the gap.
    /// Never fails the request: a read that fails leaves the set as it was.
    pub async fn prepare(&self, token: &str) {
        let Ok(header) = jose::peek_header(token, &[Alg::EdDSA]) else {
            return;
        };
        let Some(kid) = header.kid else {
            return;
        };
        let now = (self.now)();
        {
            let mut held = self.held.write().expect("identity keys");
            if held.jwks.as_ref().is_some_and(|j| j.has(&kid)) {
                return;
            }
            if held
                .last_kid_read
                .is_some_and(|t| now < t.saturating_add(self.limits.unknown_kid_gap_secs))
            {
                return;
            }
            held.last_kid_read = Some(now);
        }
        if let Err(e) = self.refresh().await {
            eprintln!(
                "{}: a token named an unknown key, and the identity service's keys were not \
                 read: {e}",
                self.who
            );
        }
    }

    /// Keep the set held the same as the service's for as long as the caller
    /// runs: [`KeySetClient::check`] on the short period, a full read on the
    /// long one. Never returns. Begin it after the boot's own read.
    pub async fn follow(&self) {
        // A late tick moves the ones after it, so a slow service is not asked
        // twice in a row to catch up.
        let every = |period| {
            let mut t = tokio::time::interval(period);
            t.set_missed_tick_behavior(MissedTickBehavior::Delay);
            t
        };
        let (mut full, mut check) = (every(self.limits.refresh), every(self.limits.check));
        // The first tick of each is at once, and the boot has just read.
        full.tick().await;
        check.tick().await;
        let mut failing = false;
        loop {
            let (read, whole) = tokio::select! {
                biased;
                _ = full.tick() => {
                    check.reset();
                    let _one = self.asking.lock().await;
                    (self.read(None).await, true)
                }
                _ = check.tick() => (self.check().await, false),
            };
            self.say(&mut failing, read, whole);
        }
    }

    /// Log a failure of [`KeySetClient::follow`] when it begins, again at
    /// each full read while it lasts, and its end.
    fn say(&self, failing: &mut bool, read: Result<(), KeySetError>, whole: bool) {
        match read {
            Ok(()) if *failing => {
                eprintln!("{}: the identity service's keys are read again", self.who);
                *failing = false;
            }
            Ok(()) => {}
            Err(e) => {
                if whole || !*failing {
                    eprintln!(
                        "{}: the identity service's keys were not read again, and the ones held \
                         stay in use: {e}. Tried again on schedule",
                        self.who
                    );
                }
                *failing = true;
            }
        }
    }
}

#[cfg(test)]
mod tests;
