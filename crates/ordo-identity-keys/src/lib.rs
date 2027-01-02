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
//!   one call (owner, 2027-01-01). With no `ETag` to send (an older service,
//!   or a proxy that strips it) each check reads the set whole, and the log
//!   says so once.
//! - **When a token names a `kid` it does not hold**, at most once per
//!   `unknown_kid_gap_secs`, so a stream of forged `kid`s cannot make it
//!   hammer the service ([`KeySetClient::prepare`]).
//!
//! Every request says `Cache-Control: no-cache`, so a proxy on the way asks
//! the service again and never answers from its own copy.
//!
//! # It never goes back
//!
//! Replicas of the service behind one address do not all know of a change at
//! the same moment. The service sends a [`Mark`] with the set, which counts
//! the changes its keys had. An answer that counts fewer than the set held
//! comes from a replica that is behind: it is passed over and the question
//! asked again at once, on a new connection, which may reach another
//! replica. A service from before the mark is taken at its word, in the
//! order it was asked.
//!
//! # What it holds
//!
//! - Only Ed25519 keys whose `kid` is their RFC 7638 thumbprint
//!   ([`usable_set`]).
//! - A set taken replaces the one held whole, so a retired key verifies
//!   nothing after it.
//! - A read that fails leaves the set as it was. [`KeySetClient::held`] is
//!   the one place the set is given out.
//! - A caller that must verify after a restart with the service down keeps
//!   a copy of its own through [`KeepSet`]. Storing it holds up no check.
//!
//! # One error
//!
//! [`KeySetError`]: the shared door client's [`DoorError`] kept whole, or
//! the caller's own copy that could not be stored. [`describe`] says the
//! first in words that name the identity service and its settings.
//!
//! # Where it reaches
//!
//! [`IdentitySettings`], read the same way by both.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use ordo_door_client::{DoorClient, DoorError, DoorUrl};
use ordo_fault::{FaultClass, StoreFault};
use ordo_identity::deployment_token;
pub use ordo_identity::deployment_token::{
    JWKS_PATH, KEY_SET_CHECK_SECS, KEY_SET_FETCH_SECS, KEY_SET_MARK_HEADER, KEY_SET_REFRESH_SECS,
};
use ordo_identity::jose::{self, Alg, Jwks};
use serde_json::Value;

mod health;
mod settings;
pub use health::KeySetHealth;
pub use settings::{
    service_url, service_url_from, IdentitySettings, SettingRefused, DEPLOYMENT_ENV, ISSUER_ENV,
    PLAIN_HTTP_ENV, URL_ENV,
};

/// The shortest `check` a setting may ask for: a call a second from each
/// door, answered from memory, each on a new connection (and a new TLS
/// handshake where the address is `https://`).
pub const KEY_SET_CHECK_SECS_MIN: u64 = 1;
/// The longest: the default full read, past which a check adds nothing.
pub const KEY_SET_CHECK_SECS_MAX: u64 = KEY_SET_REFRESH_SECS;
/// The least time between two reads an unknown `kid` causes, by default.
pub const UNKNOWN_KID_GAP_SECS: u64 = 60;
/// How much later than the set held a set that counts fewer changes must
/// have been read to be taken, by default: then the service's database was
/// restored from a backup.
///
/// A replica that is behind never looks later than the change it missed
/// ([`KEY_SET_MARK_HEADER`]), unless the database's clock was set back
/// between the two. So this must stay above any such step. Without the
/// exception every door would refuse the restored keys until a restart.
pub const RESTORED_AFTER_SECS: u64 = 60;
/// The least a setting may ask for: a step of the clock that a failover to a
/// standby can make.
pub const RESTORED_AFTER_SECS_MIN: u64 = 10;
/// The most: a door refuses every restored key for this long.
pub const RESTORED_AFTER_SECS_MAX: u64 = 3600;
/// How many times one read asks, by default, when a replica that is behind
/// or too busy answered.
pub const TRIES: u64 = 4;
/// The least a setting may ask for: the next check asks again.
pub const TRIES_MIN: u64 = 1;
/// The most: each is a connection, and all share one `timeout`.
pub const TRIES_MAX: u64 = 10;
/// How long ago the service may last have confirmed the set held before
/// health warns of it, by default. One shorter than [`AGE_WARN_CHECKS`]
/// checks counts as those.
pub const AGE_WARN_SECS: u64 = 60;
/// The least a setting may ask for.
pub const AGE_WARN_SECS_MIN: u64 = 10;
/// The most: a day on a key that may be retired.
pub const AGE_WARN_SECS_MAX: u64 = 86_400;
/// So that one check that failed is no warning.
const AGE_WARN_CHECKS: u32 = 3;
/// The wait before a read asks again, doubled at each try up to
/// [`PAUSE_MAX`].
const PAUSE: Duration = Duration::from_millis(50);
const PAUSE_MAX: Duration = Duration::from_secs(1);
/// The longest a request that names an unknown key waits between tries, all
/// of them together. Someone is signing in, and the next check is soon.
const REQUEST_PAUSES_MAX: Duration = Duration::from_millis(250);
/// The largest set read, by default. A real one is well under 2 KiB.
pub const MAX_SET_BYTES: usize = 64 * 1024;

/// How often and how much the client asks, and the settings that say so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeySetLimits {
    /// Between two full reads.
    pub refresh: Duration,
    /// Between two checks for a change. One longer than `refresh` counts as
    /// `refresh`.
    pub check: Duration,
    /// The setting that holds `check`.
    pub check_setting: &'static str,
    /// Between two reads that unknown `kid`s cause.
    pub unknown_kid_gap_secs: u64,
    /// See [`RESTORED_AFTER_SECS`].
    pub restored_after_secs: u64,
    /// Calls in one read, the first among them. See [`TRIES`].
    pub tries: u64,
    /// See [`AGE_WARN_SECS`].
    pub age_warn_secs: u64,
    /// The setting that holds `age_warn_secs`.
    pub age_warn_setting: &'static str,
    /// For one read, whatever it takes.
    pub timeout: Duration,
    /// The setting that holds `timeout`, named when a call hits it.
    pub timeout_setting: &'static str,
    pub max_bytes: usize,
    /// The setting that holds `max_bytes`.
    pub max_bytes_setting: &'static str,
}

impl KeySetLimits {
    /// Between two checks: never longer than between two full reads.
    fn check_every(&self) -> Duration {
        self.check.min(self.refresh)
    }

    /// The age past which health warns.
    fn warn_after_secs(&self) -> u64 {
        let checks = self.check_every().saturating_mul(AGE_WARN_CHECKS);
        self.age_warn_secs.max(checks.as_secs())
    }

    /// What to say at boot of a read that may take as long as the time
    /// between two checks. It is allowed: a deployment may have raised the
    /// one before the other existed.
    pub fn timeout_note(&self) -> Option<String> {
        let (check, timeout) = (self.check_every().as_secs(), self.timeout.as_secs());
        (timeout >= check).then(|| {
            format!(
                "WARNING: {timeout_setting} is {timeout} and the keys are checked every {check} s \
                 ({check_setting}), so while the identity service is slow each check begins as \
                 the last one ends. Set {timeout_setting} below {check_setting}",
                timeout_setting = self.timeout_setting,
                check_setting = self.check_setting,
            )
        })
    }
}

/// A random part of `of`, from none to just under the whole.
fn part(of: Duration) -> Duration {
    let draw = u32::from_le_bytes(ordo_identity::codes::random_bytes());
    of.mul_f64(f64::from(draw) / (f64::from(u32::MAX) + 1.0))
}

/// A period cut short by up to a tenth, so that clients that began or
/// recovered together do not go on asking together. Never longer: how soon a
/// retired key is refused is counted from the whole period.
fn spread(period: Duration) -> Duration {
    period - part(period / 10)
}

/// The wait after try number `tried`, the first being 1: from half to the
/// whole of a window that doubles.
fn pause(tried: u64) -> Duration {
    let doubled = 1u32 << tried.saturating_sub(1).min(10);
    let half = PAUSE.saturating_mul(doubled).min(PAUSE_MAX) / 2;
    half + part(half)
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

    /// The house class of it.
    pub fn class(&self) -> FaultClass {
        match self {
            KeySetError::Service { error, .. } => error.class(),
            KeySetError::Store(f) => f.class(),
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

/// How old a set is, as the service says in [`KEY_SET_MARK_HEADER`]:
/// `<changes> <as of>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mark {
    /// How many times a key was made or retired. It only grows, and every
    /// replica that read the same rows says the same.
    changes: u64,
    /// When the replica's keys were these, in seconds by the database's
    /// clock: its last read, or just after its own change was committed.
    as_of: u64,
}

/// Why one call gave no set.
struct Failed {
    error: DoorError,
    /// Another replica may do better at once.
    again: bool,
}

impl Mark {
    fn parse(text: &str) -> Option<Mark> {
        let (changes, as_of) = text.trim().split_once(' ')?;
        Some(Mark {
            changes: changes.parse().ok()?,
            as_of: as_of.parse().ok()?,
        })
    }

    /// Is a set with this mark from before the one with `held`? Not when it
    /// was read more than `restored_after` seconds later. Both times are the
    /// service's own and never the caller's clock. One far ahead holds its set
    /// until then, which shows as the age warning: the service is trusted for
    /// the keys themselves.
    fn behind(self, held: Mark, restored_after: u64) -> bool {
        self.changes < held.changes && self.as_of <= held.as_of.saturating_add(restored_after)
    }

    /// The mark of a set held with `self`, when a replica that holds the same
    /// set says `now`. One that is behind says nothing about it.
    fn confirmed(self, now: Mark, restored_after: u64) -> Mark {
        match now.behind(self, restored_after) {
            true => self,
            false => Mark {
                changes: now.changes,
                as_of: self.as_of.max(now.as_of),
            },
        }
    }
}

impl fmt::Display for Mark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.changes, self.as_of)
    }
}

/// The member a stored copy carries its [`Mark`] in, beside `keys`.
const COPY_MARK: &str = "ordoKeySet";

#[derive(Default)]
struct Held {
    jwks: Option<Arc<Jwks>>,
    /// The set's text, for a copy.
    text: String,
    /// Its `ETag`, as it came.
    tag: Option<Vec<u8>>,
    mark: Option<Mark>,
    /// Which call it came from. An unmarked answer to an earlier call never
    /// replaces it.
    call: u64,
    /// The copy does not have it yet.
    unstored: bool,
    /// When the service last said the set held is its set, by the caller's
    /// clock.
    confirmed_at: u64,
    /// The service said so since this client began. Until then
    /// `confirmed_at` is the time of a stored copy, which is written when a
    /// set changes and not at each check.
    confirmed: bool,
    /// The last read that failed: its class, and when.
    failed: Option<(FaultClass, u64)>,
    /// The same of the last write to the copy, `None` once one works.
    store_failed: Option<(FaultClass, u64)>,
    /// When an unknown `kid` may cause a read again.
    kid_read_from: u64,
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
    calls: AtomicU64,
    /// One store at a time, each of the newest set, so the copy never goes
    /// back either.
    storing: tokio::sync::Mutex<()>,
    /// A set was taken that the copy lacks.
    taken: tokio::sync::Notify,
    told_no_tag: AtomicBool,
    now: Now,
}

impl fmt::Debug for KeySetClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "KeySetClient({})", self.client.url().display())
    }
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
            held: RwLock::new(Held::default()),
            calls: AtomicU64::new(0),
            storing: tokio::sync::Mutex::new(()),
            taken: tokio::sync::Notify::new(),
            told_no_tag: AtomicBool::new(false),
            now,
        }
    }

    /// Store each set taken in `copy` too.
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
    pub fn hold_copy(&self, copy: &str, read_at: u64) {
        if let Ok((jwks, text)) = usable_set(copy.as_bytes()) {
            let mark = serde_json::from_str::<Value>(copy)
                .ok()
                .and_then(|v| Mark::parse(v.get(COPY_MARK)?.as_str()?));
            let mut held = self.held_mut();
            held.jwks = Some(Arc::new(jwks));
            held.text = text;
            held.mark = mark;
            held.confirmed_at = read_at;
        }
    }

    /// The set to verify with, `None` before the first. Every caller gets it
    /// here, so a limit on how long an unconfirmed set may be used would be
    /// checked here, against [`KeySetClient::confirmed_at`].
    pub fn held(&self) -> Option<Arc<Jwks>> {
        self.held_ref().jwks.clone()
    }

    /// When the service last said the set held is its set: a read or a 304,
    /// or the time a stored copy was read.
    pub fn confirmed_at(&self) -> u64 {
        self.held_ref().confirmed_at
    }

    /// Read the set whole, hold it, and store it.
    pub async fn refresh(&self) -> Result<(), KeySetError> {
        self.read(true, self.limits.timeout).await?;
        self.store().await
    }

    /// Ask whether the set changed, hold the new one if it did, and store it.
    pub async fn check(&self) -> Result<(), KeySetError> {
        self.read(false, self.limits.timeout).await?;
        self.store().await
    }

    /// One read, in at most `timeout` whatever it takes: asked again after a
    /// short [`pause`], or the wait the service asked for, up to `tries`
    /// times, when a replica that is behind or too busy answered.
    /// The waits between take at most `pauses`, all together.
    async fn read(&self, whole: bool, mut pauses: Duration) -> Result<(), KeySetError> {
        let url = self.client.url().url(JWKS_PATH);
        let end = tokio::time::Instant::now() + self.limits.timeout;
        let tries = async move {
            let mut tried = 1;
            loop {
                match self.ask(whole).await {
                    Err(Failed { error, again: true }) if tried < self.limits.tries => {
                        let wait = pause(tried).max(error.retry_after().unwrap_or_default());
                        // Compared and never added to a time: the service
                        // may say any number, and a sum past the clock's
                        // range panics. One that does not fit is left to the
                        // next check.
                        let left = end.saturating_duration_since(tokio::time::Instant::now());
                        if wait >= left.min(pauses) {
                            return Err(error);
                        }
                        pauses -= wait;
                        tokio::time::sleep(wait).await;
                        tried += 1;
                    }
                    Err(Failed { error, .. }) => return Err(error),
                    Ok(()) => return Ok(()),
                }
            }
        };
        let answer = tokio::time::timeout_at(end, tries).await;
        let late = || DoorError::TimedOut {
            url: url.clone(),
            secs: self.limits.timeout.as_secs(),
            setting: Some(self.limits.timeout_setting.to_string()),
        };
        answer.unwrap_or_else(|_| Err(late())).map_err(|error| {
            let at = (self.now)();
            self.held_mut().failed = Some((error.class(), at));
            KeySetError::Service {
                url: url.clone(),
                error,
            }
        })
    }

    /// One call and what it changes: `GET` the set, unless it is still the
    /// one held.
    async fn ask(&self, whole: bool) -> Result<(), Failed> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let at = (self.now)();
        let known = match whole {
            true => None,
            false => self.held_ref().tag.clone(),
        };
        let url = self.client.url().url(JWKS_PATH);
        let restored_after = self.limits.restored_after_secs;
        let failed = |error, again| Failed { error, again };
        let mut headers = vec![
            ("accept".to_string(), b"application/json".to_vec()),
            ("cache-control".to_string(), b"no-cache".to_vec()),
        ];
        headers.extend(known.clone().map(|tag| ("if-none-match".to_string(), tag)));
        let answer = self
            .client
            .pass("GET", JWKS_PATH, &headers, Vec::new(), self.limits.timeout)
            .await
            .map_err(|e| failed(e, false))?;
        let unusable = |why: &str| DoorError::Unreadable {
            url: url.clone(),
            status: answer.status,
            why: why.to_string(),
        };
        let header = |name: &str| {
            let mut all = answer.headers.iter();
            all.find(|(k, v)| k.eq_ignore_ascii_case(name) && !v.is_empty())
                .map(|(_, v)| v.clone())
        };
        let tag = header("etag");
        let mark =
            header(KEY_SET_MARK_HEADER).and_then(|v| Mark::parse(std::str::from_utf8(&v).ok()?));
        // The same tag with a whole set comes from behind a proxy that does
        // not pass the condition on.
        if known.is_some() && (answer.status == 304 || answer.status == 200 && known == tag) {
            let mut held = self.held_mut();
            // Unless another call took a newer set meanwhile.
            if held.tag == known {
                held.confirmed_at = at;
                held.confirmed = true;
                if let Some(now) = mark {
                    let was = held.mark;
                    let is = was.map_or(now, |w| w.confirmed(now, restored_after));
                    // The copy goes back no further than what is held.
                    held.unstored |= was.map(|w| w.changes) != Some(is.changes);
                    held.mark = Some(is);
                }
            }
            return Ok(());
        }
        if answer.status != 200 {
            let wait = header("retry-after").and_then(|v| ordo_door_client::retry_after(&v));
            return Err(
                match ordo_door_client::answer(&url, answer.status, wait, &answer.body) {
                    Err(e) => {
                        let busy = matches!(e, DoorError::Busy { .. });
                        failed(e, busy)
                    }
                    Ok(_) => failed(unusable("a success that is not a key set"), false),
                },
            );
        }
        let (jwks, text) = usable_set(&answer.body).map_err(|why| failed(unusable(why), false))?;
        {
            let mut held = self.held_mut();
            match (mark, held.mark) {
                (Some(now), Some(was)) if now.behind(was, restored_after) => {
                    let why = "an older key set than the one held, which stays in use: that \
                               replica has not read its keys since they changed";
                    return Err(failed(unusable(why), true));
                }
                (Some(_), Some(_)) => {}
                _ if call < held.call => return Ok(()),
                _ => {}
            }
            held.unstored |=
                held.text != text || mark.map(|m| m.changes) != held.mark.map(|m| m.changes);
            held.jwks = Some(Arc::new(jwks));
            held.text = text;
            held.mark = mark;
            held.call = call;
            held.confirmed_at = at;
            held.confirmed = true;
            held.tag = tag.clone();
        }
        if tag.is_none() && !self.told_no_tag.swap(true, Ordering::SeqCst) {
            eprintln!(
                "{}: the identity service at {} sends no ETag with its keys (an older release, \
                 or a proxy that strips it), so they are read whole every {} s",
                self.who,
                self.source(),
                self.check_every().as_secs(),
            );
        }
        Ok(())
    }

    /// Store the set held, if the copy lacks it. One that fails is tried
    /// again with the next set or the next check.
    async fn store(&self) -> Result<(), KeySetError> {
        let stored = self.store_held().await;
        let failed = stored.as_ref().err().map(|e| (e.class(), (self.now)()));
        self.held_mut().store_failed = failed;
        stored
    }

    async fn store_held(&self) -> Result<(), KeySetError> {
        let Some(copy) = &self.copy else {
            return Ok(());
        };
        let _one = self.storing.lock().await;
        let (text, mark, at) = {
            let held = self.held_ref();
            if !held.unstored {
                return Ok(());
            }
            (held.text.clone(), held.mark, held.confirmed_at)
        };
        let marked = match (mark, serde_json::from_str::<Value>(&text)) {
            (Some(mark), Ok(mut v)) => {
                v[COPY_MARK] = mark.to_string().into();
                v.to_string()
            }
            _ => text.clone(),
        };
        copy.keep(&self.source(), &marked, at)
            .await
            .map_err(KeySetError::Store)?;
        let mut held = self.held_mut();
        if held.text == text && held.mark.map(|m| m.changes) == mark.map(|m| m.changes) {
            held.unstored = false;
        }
        Ok(())
    }

    /// Before a token is checked: if it names a `kid` not held, read the set
    /// once, unless an unknown `kid` already caused a read within the gap. A
    /// read that failed could not have brought the key, so it keeps others
    /// back for one check only. Never fails the request: a read that fails
    /// leaves the set as it was. The whole of it, the store included, takes at
    /// most `timeout`.
    pub async fn prepare(&self, token: &str) {
        let Ok(header) = jose::peek_header(token, &[Alg::EdDSA]) else {
            return;
        };
        let Some(kid) = header.kid else {
            return;
        };
        let now = (self.now)();
        let gap = self.limits.unknown_kid_gap_secs;
        {
            let mut held = self.held_mut();
            if held.jwks.as_ref().is_some_and(|j| j.has(&kid)) || now < held.kid_read_from {
                return;
            }
            held.kid_read_from = now.saturating_add(gap);
        }
        let end = tokio::time::Instant::now() + self.limits.timeout;
        let read = self.read(true, REQUEST_PAUSES_MAX).await;
        if read.is_err() {
            let soon = gap.min(self.check_every().as_secs().max(1));
            self.held_mut().kid_read_from = now.saturating_add(soon);
        }
        let kept = match read {
            // One given up is stored at the next check.
            Ok(()) => tokio::time::timeout_at(end, self.store())
                .await
                .unwrap_or_else(|_| {
                    Err(KeySetError::Store(StoreFault::unavailable(format!(
                        "no answer in the {} s one read may take ({})",
                        self.limits.timeout.as_secs(),
                        self.limits.timeout_setting
                    ))))
                }),
            e => e,
        };
        if let Err(e) = kept {
            eprintln!("{}: a token named an unknown key: {e}", self.who);
        }
    }

    fn check_every(&self) -> Duration {
        self.limits.check_every()
    }

    /// How the set held stands, for a health page.
    pub fn health(&self) -> KeySetHealth {
        let held = self.held_ref();
        KeySetHealth {
            who: self.who,
            service: Some(self.source()),
            keys: held.jwks.as_ref().map_or(0, |j| j.len()),
            changes: held.mark.map(|m| m.changes),
            confirmed_at: held.confirmed.then_some(held.confirmed_at),
            stored_at: (held.jwks.is_some() && !held.confirmed).then_some(held.confirmed_at),
            now: (self.now)(),
            failed: held.failed,
            store_failed: held.store_failed,
            warn_after_secs: self.limits.warn_after_secs(),
            setting: self.limits.age_warn_setting,
        }
    }

    /// Keep the set held the same as the service's for as long as the caller
    /// runs: a check on the short period, a full read on the long one. Never
    /// returns. Begin it after the boot's own read.
    ///
    /// Nothing ends the checks or the storing, a panic included: it is logged,
    /// and the one that ended begins again after one check period. Neither
    /// stops the other. Each shows as the last error of its own.
    /// The caller does not exit instead, as the identity service does when
    /// its own following ends: what broke here may be an answer every caller
    /// gets, and all of them would go down together, again at each start.
    pub async fn follow(self: Arc<Self>) {
        if let Some(note) = self.limits.timeout_note() {
            eprintln!("{}: {note}", self.who);
        }
        let (checks, stores) = (self.clone(), self.clone());
        tokio::join!(
            self.keep_going("following", move |again| {
                let client = checks.clone();
                async move {
                    if again {
                        let at = (client.now)();
                        client.held_mut().failed = Some((FaultClass::Broken, at));
                    }
                    client.follow_service().await
                }
            }),
            self.keep_going("storing", move |again| {
                let client = stores.clone();
                async move {
                    if again {
                        let at = (client.now)();
                        client.held_mut().store_failed = Some((FaultClass::Broken, at));
                    }
                    client.follow_store().await
                }
            }),
        );
    }

    /// Run `job` in a task of its own, and again one check period after it
    /// ends. It is told whether it ended before. The task ends with this
    /// future.
    async fn keep_going<F>(&self, what: &str, job: impl Fn(bool) -> F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let mut again = false;
        loop {
            let mut task = tokio::task::JoinSet::new();
            task.spawn(job(again));
            let why = match task.join_next().await {
                Some(Err(e)) => e.to_string(),
                _ => "it returned".to_string(),
            };
            again = true;
            let wait = self.check_every();
            eprintln!(
                "{}: ERROR: {what} the identity service's keys stopped ({why}). It begins again \
                 in {wait:?}",
                self.who
            );
            tokio::time::sleep(wait).await;
        }
    }

    fn held_ref(&self) -> RwLockReadGuard<'_, Held> {
        // A panic while it was locked leaves each field whole. Refusing every
        // token from then on would be worse.
        self.held.read().unwrap_or_else(|e| e.into_inner())
    }

    fn held_mut(&self) -> RwLockWriteGuard<'_, Held> {
        self.held.write().unwrap_or_else(|e| e.into_inner())
    }

    async fn follow_service(&self) {
        use tokio::time::Instant;
        // The boot has just read. Those that booted together ask at times
        // spread over the whole first period.
        let mut full = Instant::now() + spread(self.limits.refresh);
        let mut check = Instant::now() + part(self.check_every());
        let mut failing = false;
        loop {
            tokio::time::sleep_until(full.min(check)).await;
            // Counted from the beginning of this one, so that a period and
            // one read bound how late a change is known.
            let begun = Instant::now();
            let whole = begun >= full;
            if whole {
                full = begun + spread(self.limits.refresh);
            }
            check = begun + spread(self.check_every());
            let read = self.read(whole, self.limits.timeout).await;
            self.taken.notify_one();
            self.say(&mut failing, read, whole);
            // One that outlasted the period would be followed at once, by
            // every client the same slow service held.
            if Instant::now() >= check {
                check = Instant::now() + part(self.check_every() / 10);
            }
        }
    }

    /// Store what [`KeySetClient::follow_service`] took, beside it, so a slow
    /// database holds up no check.
    async fn follow_store(&self) {
        let mut failing = false;
        loop {
            let stored = self.store().await;
            self.say(&mut failing, stored, false);
            self.taken.notified().await;
        }
    }

    /// Log a failure of [`KeySetClient::follow`] when it begins, again at
    /// each full read while it lasts, and its end.
    fn say(&self, failing: &mut bool, done: Result<(), KeySetError>, whole: bool) {
        match done {
            Ok(()) if *failing => {
                eprintln!(
                    "{}: the identity service's keys are followed again",
                    self.who
                );
                *failing = false;
            }
            Ok(()) => {}
            Err(e) => {
                if whole || !*failing {
                    eprintln!(
                        "{}: following the identity service's keys: {e}. The ones held stay in \
                         use, and it is tried again on schedule",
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
