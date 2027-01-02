//! `ordo login`, `logout`, `whoami`, and the token every door command
//! sends (`plan-identity-service.md` 5.5, 5.6, step 5).
//!
//! # Signing in
//!
//! `ordo login <identity url>` listens on `127.0.0.1` at a port the system
//! picks, makes a PKCE verifier (S256) and a random state, and opens the
//! browser at `<url>/cli?port&state&code_challenge`. It prints the link
//! too, for a browser on another screen. The person approves with a
//! passkey; the page sends the browser to
//! `http://127.0.0.1:<port>/callback?code&state`. The CLI checks the state,
//! redeems the code with the verifier (`POST /cli/redeem`) and stores the
//! session it gets.
//!
//! `ordo login --touch` runs the same flow for a fresh passkey touch on the
//! session it already holds; nothing new is opened.
//!
//! # The session file
//!
//! `sessions.json` in the config directory ([`config_dir`]), mode 0600 in
//! a 0700 directory, one entry per identity service (one service serves one
//! deployment). It holds the session's renewal secret and the last token.
//! Neither is ever printed. A token is asked for again from the session
//! when it has under [`REFRESH_MARGIN_SECS`] left (tokens live 10 minutes).
//!
//! # Which credential a command uses
//!
//! 1. `--token` or `ORDO_TOKEN`: a raw token, as before.
//! 2. `ORDO_MACHINE_KEY` or `ORDO_MACHINE_KEY_FILE`, with `ORDO_IDENTITY_URL`:
//!    a machine key signs a challenge for a 10 minute token. For CI.
//! 3. The session from `ordo login`: the one for `ORDO_IDENTITY_URL`, or the
//!    only one held.
//!
//! # One client, one error
//!
//! Every call to the identity service goes through [`IdentityClient`],
//! which sends it through the shared [`DoorClient`] (AGENTS.md rule 9).
//! A failure of the call is the client's one [`DoorError`], kept whole in
//! [`SignInError::Service`]: its code, the setting it names and the
//! service's own `retry` word. Every failure here is a [`SignInError`].
//! Each says what to do next, and names the setting when one applies.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ed25519_dalek::{Signer as _, SigningKey};
use ordo_door_client::{DoorClient, DoorError, DoorRequest, DoorUrl};
use ordo_identity::clock::Clock;
use ordo_identity::codes::random_bytes;
use ordo_identity::webauthn::{b64url_decode, b64url_encode};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::deployment::Outcome;

/// The identity service's public address.
pub const IDENTITY_URL_ENV: &str = "ORDO_IDENTITY_URL";
/// The deployment handle the token is for (`aud: ordo-deployment:<h>`).
pub const DEPLOYMENT_ENV: &str = "ORDO_IDENTITY_DEPLOYMENT";
/// The handle when none is given: the service's own default.
pub const DEFAULT_DEPLOYMENT: &str = "main";
/// A machine key's secret, `ordo-mk-v1:<id>:<seed>`.
pub const MACHINE_KEY_ENV: &str = "ORDO_MACHINE_KEY";
/// A file holding a machine key's secret.
pub const MACHINE_KEY_FILE_ENV: &str = "ORDO_MACHINE_KEY_FILE";
/// Where `sessions.json` lives, instead of the platform's config directory.
pub const CONFIG_DIR_ENV: &str = "ORDO_CONFIG_DIR";
/// `on` lets the identity URL be plain `http://` to a host that is not
/// this computer.
pub const PLAIN_HTTP_ENV: &str = "ORDO_IDENTITY_PLAIN_HTTP";
/// The raw token, as `wire.rs` reads it.
pub const TOKEN_ENV: &str = crate::wire::TOKEN_ENV;

/// The session file's name.
pub const SESSIONS_FILE: &str = "sessions.json";
/// A token with less than this left is asked for again.
pub const REFRESH_MARGIN_SECS: u64 = 60;
/// How long an ask for a token may hold up an answer that is already here:
/// a refusal to show, or a wait that reads the same without a token.
pub const RENEW_WAIT: Duration = Duration::from_secs(5);
/// The machine-key tokens this process was given, by identity service and
/// key id: a command signs in once, as the service limits sign-ins.
static MACHINE_TOKENS: Mutex<BTreeMap<(String, String), String>> = Mutex::new(BTreeMap::new());
/// How long `ordo login` waits for the browser by default.
pub const DEFAULT_WAIT_SECS: u64 = 300;
/// How long one call to the identity service may take, in whole seconds.
pub const IDENTITY_TIMEOUT_ENV: &str = "ORDO_IDENTITY_TIMEOUT_SECS";
/// The flag form of [`IDENTITY_TIMEOUT_ENV`], on `login`, `logout`,
/// `whoami` and `people`.
pub const IDENTITY_TIMEOUT_FLAG: &str = "--identity-timeout-secs";
/// The largest answer from the identity service this reads, in bytes.
pub const IDENTITY_MAX_ANSWER_ENV: &str = "ORDO_IDENTITY_MAX_ANSWER_BYTES";
/// The flag form of [`IDENTITY_MAX_ANSWER_ENV`].
pub const IDENTITY_MAX_ANSWER_FLAG: &str = "--identity-max-answer-bytes";

/// A limit's default, floor and cap.
#[derive(Debug, Clone, Copy)]
pub struct Bounds {
    pub default: u64,
    pub min: u64,
    pub max: u64,
}
/// 30 seconds, 1 to 600. 0 would refuse every call; past 10 minutes a
/// stuck call looks like a hung command.
pub const IDENTITY_TIMEOUT_SECS: Bounds = Bounds {
    default: 30,
    min: 1,
    max: 600,
};
/// 1 MiB, 4 KiB to 64 MiB. Below 4 KiB a people list no longer fits; above
/// 64 MiB the cap no longer protects this process's memory.
pub const IDENTITY_MAX_ANSWER_BYTES: Bounds = Bounds {
    default: 1024 * 1024,
    min: 4 * 1024,
    max: 64 * 1024 * 1024,
};

/// This CLI's limits on a call to the identity service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdentityLimits {
    pub timeout: Duration,
    pub max_answer: usize,
}

impl Default for IdentityLimits {
    fn default() -> IdentityLimits {
        IdentityLimits {
            timeout: Duration::from_secs(IDENTITY_TIMEOUT_SECS.default),
            max_answer: IDENTITY_MAX_ANSWER_BYTES.default as usize,
        }
    }
}

/// What the limit flags said, taken out of a command's arguments.
#[derive(Debug, Clone, Default)]
pub struct LimitFlags {
    pub timeout: Option<String>,
    pub max_answer: Option<String>,
}

impl LimitFlags {
    /// The two flags as a command's own flag reader gives them.
    pub fn from_reader(named: &dyn Fn(&str) -> Option<String>) -> LimitFlags {
        LimitFlags {
            timeout: named(IDENTITY_TIMEOUT_FLAG),
            max_answer: named(IDENTITY_MAX_ANSWER_FLAG),
        }
    }

    /// The two limit flags and their values out of `args`; the rest back.
    pub fn take(args: &[String]) -> Result<(LimitFlags, Vec<String>), String> {
        let mut flags = LimitFlags::default();
        let mut rest = Vec::with_capacity(args.len());
        let mut it = args.iter();
        while let Some(a) = it.next() {
            let slot = match a.as_str() {
                IDENTITY_TIMEOUT_FLAG => &mut flags.timeout,
                IDENTITY_MAX_ANSWER_FLAG => &mut flags.max_answer,
                _ => {
                    rest.push(a.clone());
                    continue;
                }
            };
            *slot = Some(
                it.next()
                    .ok_or_else(|| format!("`{a}` needs a value"))?
                    .clone(),
            );
        }
        Ok((flags, rest))
    }
}

/// One limit: the flag, then the environment, else the default. Anything
/// outside the bounds refuses, naming the setting, the value and the range.
fn limit_from(
    flag: Option<&str>,
    env: Option<String>,
    names: (&'static str, &'static str),
    b: Bounds,
    unit: &str,
) -> Result<u64, SignInError> {
    let (raw, from) = match flag {
        Some(v) => (v.to_string(), names.0),
        None => match env.filter(|v| !v.trim().is_empty()) {
            Some(v) => (v, names.1),
            None => return Ok(b.default),
        },
    };
    match raw.trim().parse::<u64>() {
        Ok(n) if (b.min..=b.max).contains(&n) => Ok(n),
        _ => Err(SignInError::Setting {
            setting: from,
            problem: format!(
                "is `{raw}`, which is not a whole number of {unit} from {} to {}",
                b.min, b.max
            ),
            fix: format!(
                "set {} or {} to {} to {} {unit}, or leave both unset for {}",
                names.0, names.1, b.min, b.max, b.default
            ),
        }),
    }
}

/// The limits for this command, from its flags and the environment.
pub fn identity_limits(ctx: &Ctx) -> Result<IdentityLimits, SignInError> {
    let secs = limit_from(
        ctx.limit_flags.timeout.as_deref(),
        ctx.var(IDENTITY_TIMEOUT_ENV),
        (IDENTITY_TIMEOUT_FLAG, IDENTITY_TIMEOUT_ENV),
        IDENTITY_TIMEOUT_SECS,
        "seconds",
    )?;
    let bytes = limit_from(
        ctx.limit_flags.max_answer.as_deref(),
        ctx.var(IDENTITY_MAX_ANSWER_ENV),
        (IDENTITY_MAX_ANSWER_FLAG, IDENTITY_MAX_ANSWER_ENV),
        IDENTITY_MAX_ANSWER_BYTES,
        "bytes",
    )?;
    Ok(IdentityLimits {
        timeout: Duration::from_secs(secs),
        max_answer: bytes as usize,
    })
}
/// The prefix of a machine key's secret form.
const MACHINE_KEY_PREFIX: &str = "ordo-mk-v1";

// ───────────────────────────── the one error ─────────────────────────────

/// Every way signing in, or getting a token, can fail.
#[derive(Debug)]
pub enum SignInError {
    /// A setting is missing or wrong. `fix` says what to set.
    Setting {
        setting: &'static str,
        problem: String,
        fix: String,
    },
    /// No session is held for this identity service.
    NotSignedIn { origin: Option<String> },
    /// Several sessions are held and nothing says which one.
    WhichSession { origins: Vec<String> },
    /// A call to the identity service at `origin` failed: not answering,
    /// refused, or answered something unreadable. The client's one error,
    /// kept whole.
    Service { origin: String, error: DoorError },
    /// The identity service's answer lacks what this command needs.
    BadAnswer { origin: String, what: String },
    /// The browser never came back in time.
    TimedOut { secs: u64 },
    /// The browser came back with another login's state: refused, because
    /// that answer was not for this login.
    WrongState,
    /// The browser came back with no code.
    NoCode,
    /// The session file or the loopback socket failed.
    Local { what: String, cause: std::io::Error },
}

impl SignInError {
    /// May running the same command again help, unchanged?
    pub fn may_retry(&self) -> bool {
        match self {
            SignInError::Service { error, .. } => error.retryable(),
            _ => false,
        }
    }

    /// The setting a fixable refusal names.
    pub fn setting(&self) -> Option<&str> {
        match self {
            SignInError::Setting { setting, .. } => Some(setting),
            SignInError::Service { error, .. } => error.setting(),
            SignInError::WhichSession { .. } => Some(IDENTITY_URL_ENV),
            _ => None,
        }
    }

    /// The service's refusal word, when it answered with one.
    pub fn code(&self) -> Option<&str> {
        match self {
            SignInError::Service { error, .. } => error.door_code(),
            _ => None,
        }
    }

    /// The client's error underneath, when a call to the service failed.
    pub fn service_error(&self) -> Option<&DoorError> {
        match self {
            SignInError::Service { error, .. } => Some(error),
            _ => None,
        }
    }

    /// What to do next, in one line.
    fn next(&self) -> String {
        match self {
            SignInError::Setting { fix, .. } => fix.clone(),
            SignInError::NotSignedIn { origin: Some(o) } => format!("run `ordo login {o}`"),
            SignInError::NotSignedIn { origin: None } => format!(
                "run `ordo login <identity url>`; in CI set {MACHINE_KEY_ENV} and \
                 {IDENTITY_URL_ENV}; or pass `--token <t>`"
            ),
            SignInError::WhichSession { origins } => format!(
                "set {IDENTITY_URL_ENV} (or `--identity <url>`) to one of: {}",
                origins.join(", ")
            ),
            SignInError::Service { origin, error } => match error.door_code() {
                Some(code) => refusal_next(code, origin, error.retryable()),
                None if matches!(error, DoorError::TooLarge { .. })
                    && error.setting().is_some() =>
                {
                    "raise the limit named above, or ask for less".into()
                }
                None if reached(error) => NOT_THE_SERVICE.into(),
                None if matches!(error, DoorError::TimedOut { .. })
                    && error.setting().is_some() =>
                {
                    "run it again, or give it more time with the limit named above".into()
                }
                None => format!(
                    "check the address and try again; it comes from {IDENTITY_URL_ENV} or \
                     `ordo login <url>`"
                ),
            },
            SignInError::BadAnswer { .. } => NOT_THE_SERVICE.into(),
            SignInError::TimedOut { .. } => {
                "run `ordo login` again; `--wait-secs <n>` waits longer".into()
            }
            SignInError::WrongState | SignInError::NoCode => {
                "run `ordo login` again, and approve only the request you just started".into()
            }
            SignInError::Local { .. } => "fix the file or folder named, then run this again".into(),
        }
    }

    /// The refusal as a person reads it: what happened, then what to do.
    pub fn render(&self) -> String {
        let mut out = format!("REFUSED  {self}\n         next: {}\n", self.next());
        if let Some(s) = self.setting() {
            out.push_str(&format!("         setting: {s}\n"));
        }
        out
    }

    /// The refusal as an exit: 2 for a usage or setting mistake, 1 otherwise.
    pub fn outcome(&self) -> Outcome {
        let code = match self {
            SignInError::Setting { .. } | SignInError::WhichSession { .. } => 2,
            _ => 1,
        };
        Outcome {
            report: self.render(),
            code,
        }
    }
}

const NOT_THE_SERVICE: &str =
    "check that the address is the identity service, not the deployment or the console";

/// The service answered, but not with its own refusal: a status with no
/// code, an answer that is not JSON, or one too large.
fn reached(e: &DoorError) -> bool {
    e.answered() || matches!(e, DoorError::Unreadable { .. } | DoorError::TooLarge { .. })
}

/// What to do next about the service's refusal `code`.
fn refusal_next(code: &str, origin: &str, retry: bool) -> String {
    match code {
        "presence_required" => "run `ordo login --touch`, then run this again".into(),
        "not_signed_in" | "session_ended" | "token_refused" | "code_refused" => {
            format!("run `ordo login {origin}`")
        }
        "machine_refused" => format!(
            "check {MACHINE_KEY_ENV}: the key may be ended, or belong to another \
                     deployment; an admin can make a new one with `ordo people machine-key add`"
        ),
        "wrong_audience" => format!(
            "set {DEPLOYMENT_ENV} (or `--deployment <handle>`) to the deployment this \
                     service serves, then run `ordo login {origin}` again"
        ),
        "enrol_a_new_passkey" => {
            format!("open {origin}/account and enrol a passkey, then run this again")
        }
        "last_admin" => "invite another admin first with `ordo people invite`".into(),
        _ if retry => "try again in a moment".into(),
        _ => "fix what the message says, then run this again".into(),
    }
}

impl fmt::Display for SignInError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SignInError::Setting {
                setting, problem, ..
            } => write!(f, "{setting} {problem}"),
            SignInError::NotSignedIn { origin: Some(o) } => {
                write!(f, "you are not signed in to {o}")
            }
            SignInError::NotSignedIn { origin: None } => {
                f.write_str("you are not signed in to any identity service")
            }
            SignInError::WhichSession { origins } => write!(
                f,
                "you are signed in to {} identity services, and nothing says which one",
                origins.len()
            ),
            SignInError::Service { origin, error } => service_text(f, origin, error),
            SignInError::BadAnswer { origin, what } => {
                write!(
                    f,
                    "{origin} answered something this CLI cannot read: {what}"
                )
            }
            SignInError::TimedOut { secs } => {
                write!(f, "the browser did not come back within {secs} seconds")
            }
            SignInError::WrongState => f.write_str(
                "the browser came back with a state this login did not make, so it was refused",
            ),
            SignInError::NoCode => f.write_str("the browser came back with no code"),
            SignInError::Local { what, cause } => write!(f, "{what}: {cause}"),
        }
    }
}

/// A failed call, in the identity service's words rather than the door
/// client's ("the deployment ...").
fn service_text(f: &mut fmt::Formatter<'_>, origin: &str, error: &DoorError) -> fmt::Result {
    let unreadable = |f: &mut fmt::Formatter<'_>, what: &dyn fmt::Display| {
        write!(
            f,
            "{origin} answered something this CLI cannot read: {what}"
        )
    };
    match error {
        DoorError::Busy { code, message, .. }
        | DoorError::Refused { code, message, .. }
        | DoorError::Failed { code, message, .. }
            if !code.is_empty() =>
        {
            write!(f, "[{code}] {message} ({origin})")
        }
        DoorError::Busy {
            status, message, ..
        }
        | DoorError::Refused {
            status, message, ..
        }
        | DoorError::Failed {
            status, message, ..
        } => unreadable(f, &format_args!("{status}: {message}")),
        DoorError::Unreadable { status, why, .. } => unreadable(f, &format_args!("{status} {why}")),
        DoorError::TooLarge { max, setting, .. } => {
            const MIB: usize = 1024 * 1024;
            let size = if *max >= MIB && *max % MIB == 0 {
                format!("{} MiB", *max / MIB)
            } else {
                format!("{max} bytes")
            };
            let raise = match setting.as_deref() {
                Some(IDENTITY_MAX_ANSWER_ENV) => format!(
                    "; to read more, raise {IDENTITY_MAX_ANSWER_FLAG} or \
                     {IDENTITY_MAX_ANSWER_ENV} (now {size})"
                ),
                Some(other) => format!("; to read more, raise {other} (now {size})"),
                None => String::new(),
            };
            unreadable(f, &format_args!("an answer over {size}{raise}"))
        }
        DoorError::Unreachable { url, cause } => {
            write!(f, "the identity service at {url} did not answer: {cause}")
        }
        DoorError::TimedOut { url, secs, setting } => {
            write!(
                f,
                "the identity service at {url} did not answer: no answer in {secs} seconds"
            )?;
            match setting.as_deref() {
                Some(IDENTITY_TIMEOUT_ENV) => write!(
                    f,
                    "; to wait longer, raise {IDENTITY_TIMEOUT_FLAG} or {IDENTITY_TIMEOUT_ENV} \
                     (now {secs} seconds)"
                ),
                Some(other) => write!(f, "; to wait longer, raise {other} (now {secs} seconds)"),
                None => Ok(()),
            }
        }
        DoorError::Tls { url, cause } => write!(
            f,
            "the identity service at {url} did not answer: TLS could not be set up ({cause})"
        ),
        DoorError::Protocol { url, cause } => {
            write!(f, "the identity service at {url} did not answer: {cause}")
        }
        other => write!(f, "the identity service at {origin}: {other}"),
    }
}

impl std::error::Error for SignInError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SignInError::Local { cause, .. } => Some(cause),
            SignInError::Service { error, .. } => Some(error),
            _ => None,
        }
    }
}

fn local(what: impl Into<String>) -> impl FnOnce(std::io::Error) -> SignInError {
    let what = what.into();
    move |cause| SignInError::Local { what, cause }
}

// ───────────────────────────── the context ─────────────────────────────

/// Reads one setting by name.
pub type Vars = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Opens a link in a browser.
pub type Opener = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// What these commands read from outside: settings, the clock, the
/// config directory and the browser. [`Ctx::from_process`] is the real one;
/// a test builds its own.
#[derive(Clone)]
pub struct Ctx {
    pub vars: Vars,
    pub clock: Clock,
    pub config_dir: Option<PathBuf>,
    pub opener: Opener,
    /// A person is at a terminal (stdin and stdout both). Only then does a
    /// `presence_required` run the touch flow itself (plan 5.5 step 5).
    pub interactive: bool,
    /// What `--identity-timeout-secs` and `--identity-max-answer-bytes`
    /// said, when given.
    pub limit_flags: LimitFlags,
}

impl Ctx {
    pub fn from_process() -> Ctx {
        Ctx {
            vars: Arc::new(|k| std::env::var(k).ok()),
            clock: Clock::system(),
            config_dir: None,
            opener: Arc::new(open_browser),
            interactive: {
                use std::io::IsTerminal as _;
                std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
            },
            limit_flags: LimitFlags::default(),
        }
    }

    /// [`Ctx::from_process`], with the limit flags a command was given.
    pub fn from_process_with(limit_flags: LimitFlags) -> Ctx {
        Ctx {
            limit_flags,
            ..Ctx::from_process()
        }
    }

    fn var(&self, k: &str) -> Option<String> {
        (self.vars)(k).filter(|v| !v.trim().is_empty())
    }

    /// The directory `sessions.json` lives in.
    pub fn dir(&self) -> Result<PathBuf, SignInError> {
        if let Some(d) = &self.config_dir {
            return Ok(d.clone());
        }
        config_dir(&|k| self.var(k)).ok_or(SignInError::Setting {
            setting: CONFIG_DIR_ENV,
            problem: "is unset, and no home directory was found".into(),
            fix: format!("set {CONFIG_DIR_ENV} to a folder only you can read"),
        })
    }
}

/// The platform's config directory for Ordo: `ORDO_CONFIG_DIR`, else
/// `$XDG_CONFIG_HOME/ordo`, else `%APPDATA%\ordo` on Windows, else
/// `~/.config/ordo` (the plan's path, on macOS and Linux both).
pub fn config_dir(get: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(d) = get(CONFIG_DIR_ENV) {
        return Some(PathBuf::from(d));
    }
    if let Some(x) = get("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(x).join("ordo"));
    }
    if cfg!(windows) {
        if let Some(a) = get("APPDATA") {
            return Some(PathBuf::from(a).join("ordo"));
        }
    }
    get("HOME").map(|h| PathBuf::from(h).join(".config").join("ordo"))
}

/// Open `url` with the system's browser.
fn open_browser(url: &str) -> Result<(), String> {
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    } else if cfg!(windows) {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    } else {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

// ───────────────────────────── PKCE and state ─────────────────────────────

/// A PKCE pair (RFC 7636, S256).
#[derive(Clone)]
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

impl fmt::Debug for Pkce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pkce")
            .field("challenge", &self.challenge)
            .finish_non_exhaustive()
    }
}

impl Pkce {
    /// 32 random bytes, base64url: a 43 character verifier.
    pub fn new() -> Pkce {
        let verifier = b64url_encode(&random_bytes::<32>());
        let challenge = challenge_of(&verifier);
        Pkce {
            verifier,
            challenge,
        }
    }
}

impl Default for Pkce {
    fn default() -> Pkce {
        Pkce::new()
    }
}

/// `BASE64URL(SHA256(verifier))`.
pub fn challenge_of(verifier: &str) -> String {
    b64url_encode(&Sha256::digest(verifier.as_bytes()))
}

/// A fresh state: 24 random bytes, base64url, 32 characters.
pub fn new_state() -> String {
    b64url_encode(&random_bytes::<24>())
}

/// Do two states match? Compared in constant time.
pub fn state_matches(expected: &str, got: &str) -> bool {
    let (a, b) = (expected.as_bytes(), got.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ───────────────────────────── the address ─────────────────────────────

/// An identity service's address, checked, as the shared door address
/// ([`DoorUrl`], the one address type): `https://h[:p]`, or plain
/// `http://` to this computer (or anywhere with `ORDO_IDENTITY_PLAIN_HTTP=on`),
/// with an optional base path, such as `https://console.example.com/identity`
/// when the console passes the service through on its own origin
/// (`ORDO_IDENTITY_BASE_PATH`). A bare host is taken as `https://`. Every
/// route is asked for under the base path; [`origin_text`] is the whole
/// address, the key of its session in `sessions.json`.
pub fn identity_url(raw: &str, plain_ok: bool) -> Result<DoorUrl, SignInError> {
    let bad = |why: &str| SignInError::Setting {
        setting: IDENTITY_URL_ENV,
        problem: format!("is `{raw}`, which {why}"),
        fix: format!(
            "give the identity service's address, such as https://id.example.com, to \
             `ordo login` or in {IDENTITY_URL_ENV}"
        ),
    };
    let t = raw.trim();
    let t = if t.contains("://") {
        t.to_string()
    } else {
        format!("https://{t}")
    };
    let url = DoorUrl::parse(&t).map_err(|e| bad(e.why()))?;
    let plain_segments = url.prefix.split('/').skip(1).all(|seg| {
        !seg.is_empty()
            && seg != "."
            && seg != ".."
            && seg
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-._~".contains(c))
    });
    if !url.prefix.is_empty() && !plain_segments {
        return Err(bad(
            "has a path that is not plain segments, such as /identity",
        ));
    }
    if url.plain_to_remote() && !plain_ok {
        return Err(SignInError::Setting {
            setting: PLAIN_HTTP_ENV,
            problem: format!(
                "is not `on`, and `{raw}` is plain http:// to another computer, where a \
                 session secret could be read on the way"
            ),
            fix: format!("use https://, or set {PLAIN_HTTP_ENV}=on on a network you trust"),
        });
    }
    Ok(url)
}

/// The whole address as text, base path included, the port left out when
/// it is the scheme's own: how a session is keyed and how it is shown.
pub fn origin_text(url: &DoorUrl) -> String {
    url.url("")
}

// ───────────────────────────── the client ─────────────────────────────

/// The one client to the identity service: the shared [`DoorClient`], with
/// this CLI's bounds on a call ([`IdentityLimits`], 30 seconds and
/// 1 MiB unless the flags or the environment say otherwise).
pub struct IdentityClient {
    origin: String,
    client: DoorClient,
}

impl IdentityClient {
    pub fn new(url: DoorUrl, limits: IdentityLimits) -> IdentityClient {
        IdentityClient {
            origin: origin_text(&url),
            client: DoorClient::new(url)
                .with_max_answer(limits.max_answer)
                .with_call_timeout(limits.timeout)
                .with_limit_settings(IDENTITY_TIMEOUT_ENV, IDENTITY_MAX_ANSWER_ENV),
        }
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// `POST path` with a JSON body and an optional bearer.
    pub async fn post(
        &self,
        path: &str,
        body: Value,
        bearer: Option<&str>,
    ) -> Result<Value, SignInError> {
        let mut r = DoorRequest::post(path, &body);
        r.bearer = bearer;
        self.send(r).await
    }

    /// `GET path` with a bearer.
    pub async fn get(&self, path: &str, bearer: Option<&str>) -> Result<Value, SignInError> {
        let mut r = DoorRequest::get(path);
        r.bearer = bearer;
        self.send(r).await
    }

    async fn send(&self, r: DoorRequest<'_>) -> Result<Value, SignInError> {
        self.client
            .send(r)
            .await
            .map_err(|error| SignInError::Service {
                origin: self.origin.clone(),
                error,
            })
    }

    fn bad(&self, what: &str) -> SignInError {
        SignInError::BadAnswer {
            origin: self.origin.clone(),
            what: what.to_string(),
        }
    }
}

fn field<'a>(v: &'a Value, name: &str, client: &IdentityClient) -> Result<&'a str, SignInError> {
    v[name]
        .as_str()
        .ok_or_else(|| client.bad(&format!("no `{name}` in {v}")))
}

// ───────────────────────────── the session file ─────────────────────────────

/// One session, as stored. Its secrets never reach `Debug` or a report.
#[derive(Clone, PartialEq, Eq)]
pub struct Stored {
    pub origin: String,
    pub deployment: String,
    pub person: String,
    pub sid: String,
    pub session: String,
    pub ends_at: u64,
    pub token: Option<String>,
    pub token_exp: u64,
}

impl fmt::Debug for Stored {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Stored")
            .field("origin", &self.origin)
            .field("deployment", &self.deployment)
            .field("person", &self.person)
            .field("sid", &self.sid)
            .field("ends_at", &self.ends_at)
            .finish_non_exhaustive()
    }
}

impl Stored {
    fn to_json(&self) -> Value {
        json!({
            "deployment": self.deployment,
            "person": self.person,
            "sid": self.sid,
            "session": self.session,
            "sessionEndsAt": self.ends_at,
            "token": self.token,
            "tokenExp": self.token_exp,
        })
    }

    fn from_json(origin: &str, v: &Value) -> Option<Stored> {
        Some(Stored {
            origin: origin.to_string(),
            deployment: v["deployment"].as_str()?.to_string(),
            person: v["person"].as_str()?.to_string(),
            sid: v["sid"].as_str().unwrap_or("").to_string(),
            session: v["session"].as_str()?.to_string(),
            ends_at: v["sessionEndsAt"].as_u64().unwrap_or(0),
            token: v["token"].as_str().map(str::to_string),
            token_exp: v["tokenExp"].as_u64().unwrap_or(0),
        })
    }
}

/// `sessions.json`: every session held, keyed by the identity origin.
#[derive(Debug, Default)]
pub struct SessionFile {
    pub path: PathBuf,
    pub sessions: BTreeMap<String, Stored>,
}

impl SessionFile {
    pub fn load(dir: &Path) -> Result<SessionFile, SignInError> {
        let path = dir.join(SESSIONS_FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(SessionFile {
                    path,
                    sessions: BTreeMap::new(),
                })
            }
            Err(e) => return Err(local(format!("reading {}", path.display()))(e)),
        };
        let v: Value = serde_json::from_str(&text).map_err(|e| SignInError::Local {
            what: format!(
                "{} is not JSON; delete it and run `ordo login` again",
                path.display()
            ),
            cause: std::io::Error::new(std::io::ErrorKind::InvalidData, e),
        })?;
        let mut sessions = BTreeMap::new();
        if let Some(m) = v["sessions"].as_object() {
            for (origin, s) in m {
                if let Some(s) = Stored::from_json(origin, s) {
                    sessions.insert(origin.clone(), s);
                }
            }
        }
        Ok(SessionFile { path, sessions })
    }

    /// Write the file whole, mode 0600, by a rename so a reader never sees
    /// half of it.
    pub fn save(&self) -> Result<(), SignInError> {
        let dir = self.path.parent().unwrap_or(Path::new("."));
        make_private_dir(dir)?;
        if self.sessions.is_empty() {
            return match std::fs::remove_file(&self.path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(local(format!("removing {}", self.path.display()))(e)),
            };
        }
        let mut m = serde_json::Map::new();
        for (k, s) in &self.sessions {
            m.insert(k.clone(), s.to_json());
        }
        let text = serde_json::to_string_pretty(&json!({ "version": 1, "sessions": m }))
            .unwrap_or_default();
        let tmp = dir.join(format!(".{SESSIONS_FILE}.{}", std::process::id()));
        write_private(&tmp, &text)?;
        std::fs::rename(&tmp, &self.path).map_err(local(format!("writing {}", self.path.display())))
    }

    /// The session for `origin`, or the only one held when `origin` is
    /// `None`.
    pub fn pick(&self, origin: Option<&str>) -> Result<&Stored, SignInError> {
        match origin {
            Some(o) => self
                .sessions
                .get(o)
                .ok_or_else(|| SignInError::NotSignedIn {
                    origin: Some(o.to_string()),
                }),
            None => match self.sessions.len() {
                0 => Err(SignInError::NotSignedIn { origin: None }),
                1 => Ok(self.sessions.values().next().expect("one session")),
                _ => Err(SignInError::WhichSession {
                    origins: self.sessions.keys().cloned().collect(),
                }),
            },
        }
    }
}

fn make_private_dir(dir: &Path) -> Result<(), SignInError> {
    if dir.is_dir() {
        return Ok(());
    }
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        b.mode(0o700);
    }
    b.create(dir)
        .map_err(local(format!("making the folder {}", dir.display())))
}

fn write_private(path: &Path, text: &str) -> Result<(), SignInError> {
    let _ = std::fs::remove_file(path);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(path)
        .map_err(local(format!("writing {}", path.display())))?;
    std::io::Write::write_all(&mut f, text.as_bytes())
        .and_then(|()| f.sync_all())
        .map_err(local(format!("writing {}", path.display())))
}

// ───────────────────────────── the loopback ─────────────────────────────

/// The listener the browser comes back to.
pub struct Loopback {
    listener: tokio::net::TcpListener,
    pub port: u16,
}

impl Loopback {
    /// Listen on `127.0.0.1` at a port the system picks.
    pub async fn bind() -> Result<Loopback, SignInError> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(local("listening on 127.0.0.1"))?;
        let port = listener
            .local_addr()
            .map_err(local("listening on 127.0.0.1"))?
            .port();
        Ok(Loopback { listener, port })
    }

    /// Wait for `GET /callback?code&state`. Anything else on the port gets
    /// a 404 and the wait goes on. A callback with another state is refused
    /// and ends the login.
    pub async fn wait(&self, state: &str, secs: u64) -> Result<String, SignInError> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        loop {
            let accepted = tokio::time::timeout_at(deadline, self.listener.accept()).await;
            let Ok(accepted) = accepted else {
                return Err(SignInError::TimedOut { secs });
            };
            let Ok((mut sock, _)) = accepted else {
                continue;
            };
            let Some(target) = read_target(&mut sock).await else {
                continue;
            };
            let (path, query) = target.split_once('?').unwrap_or((&target, ""));
            if path != "/callback" {
                reply(&mut sock, 404, "Not found.").await;
                continue;
            }
            let q = parse_query(query);
            let got = q.get("state").map(String::as_str).unwrap_or("");
            if !state_matches(state, got) {
                reply(
                    &mut sock,
                    400,
                    "This answer was not for the login running on this computer. Nothing was \
                     signed in. Run ordo login again.",
                )
                .await;
                return Err(SignInError::WrongState);
            }
            let Some(code) = q.get("code").filter(|c| !c.is_empty()) else {
                reply(&mut sock, 400, "No code came back. Run ordo login again.").await;
                return Err(SignInError::NoCode);
            };
            reply(
                &mut sock,
                200,
                "Approved. You can close this tab and go back to the terminal.",
            )
            .await;
            return Ok(code.clone());
        }
    }
}

/// The request target of one HTTP request, or `None` for anything that is
/// not a `GET` read within 5 seconds and 8 KiB.
async fn read_target(sock: &mut tokio::net::TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    let read = async {
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 8192 {
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Some(())
    };
    tokio::time::timeout(Duration::from_secs(5), read)
        .await
        .ok()??;
    let head = String::from_utf8_lossy(&buf);
    let line = head.lines().next()?;
    let mut parts = line.split(' ');
    if parts.next()? != "GET" {
        return None;
    }
    parts.next().map(str::to_string)
}

async fn reply(sock: &mut tokio::net::TcpStream, status: u16, text: &str) {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        _ => "Bad Request",
    };
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>ordo login</title>\
         <p style=\"font:16px system-ui;margin:2rem\">{text}</p>"
    );
    let res = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: text/html; charset=utf-8\r\n\
         content-length: {}\r\ncache-control: no-store\r\nreferrer-policy: no-referrer\r\n\
         connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = sock.write_all(res.as_bytes()).await;
    let _ = sock.shutdown().await;
}

/// `a=1&b=2`, percent-decoded.
pub fn parse_query(q: &str) -> BTreeMap<String, String> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(v) => {
                        out.push(v);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// The approval page's link.
pub fn approval_url(origin: &str, port: u16, state: &str, challenge: &str) -> String {
    format!(
        "{origin}/cli?port={port}&state={}&code_challenge={}",
        percent_encode(state),
        percent_encode(challenge)
    )
}

// ───────────────────────────── the commands ─────────────────────────────

/// The flags these commands take. Strict: an unknown flag is refused.
#[derive(Debug, Default)]
pub struct Args {
    pub positional: Vec<String>,
    pub named: BTreeMap<String, String>,
    pub switches: Vec<String>,
}

impl Args {
    pub fn parse(
        args: &[String],
        values: &[&str],
        switches: &[&str],
        usage: &str,
    ) -> Result<Args, String> {
        let mut out = Args::default();
        let mut it = args.iter();
        while let Some(a) = it.next() {
            if a.starts_with("--") {
                if switches.contains(&a.as_str()) {
                    out.switches.push(a.clone());
                } else if values.contains(&a.as_str()) {
                    let v = it
                        .next()
                        .ok_or_else(|| format!("`{a}` needs a value\n{usage}"))?;
                    out.named.insert(a.clone(), v.clone());
                } else {
                    return Err(format!("`{a}` is not a flag of this command\n{usage}"));
                }
            } else {
                out.positional.push(a.clone());
            }
        }
        Ok(out)
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.named.get(name).map(String::as_str)
    }

    pub fn has(&self, name: &str) -> bool {
        self.switches.iter().any(|s| s == name)
    }
}

pub const LOGIN_USAGE: &str = "\
usage: ordo login [<identity url>] [--deployment <handle>] [--touch] [--no-browser] [--wait-secs <n>]
  Signs this computer in through your browser.
  <identity url>     the identity service, such as https://console.example.com/identity
                     (the one image's default) or https://id.example.com.
                     Default: ORDO_IDENTITY_URL, or the one you are signed in to.
  --deployment <h>   the deployment's handle. Default: ORDO_IDENTITY_DEPLOYMENT, or main.
  --touch            confirm with your passkey again, for writes. Keeps the session.
  --no-browser       only print the link, for a browser on another screen.
  --wait-secs <n>    how long to wait for the browser. Default 300.
  It also takes --identity-timeout-secs <n> (1 to 600, default 30) and
  --identity-max-answer-bytes <n> (4096 to 67108864, default 1048576), or ORDO_IDENTITY_TIMEOUT_SECS
  and ORDO_IDENTITY_MAX_ANSWER_BYTES.
";

pub const LOGOUT_USAGE: &str = "\
usage: ordo logout [<identity url>]
  Ends this computer's session at the identity service and deletes it here.
  It also takes --identity-timeout-secs <n> (1 to 600, default 30) and
  --identity-max-answer-bytes <n> (4096 to 67108864, default 1048576), or ORDO_IDENTITY_TIMEOUT_SECS
  and ORDO_IDENTITY_MAX_ANSWER_BYTES.
";

pub const WHOAMI_USAGE: &str = "\
usage: ordo whoami [<identity url>]
  Says who the next command acts as, and until when.
  It also takes --identity-timeout-secs <n> (1 to 600, default 30) and
  --identity-max-answer-bytes <n> (4096 to 67108864, default 1048576), or ORDO_IDENTITY_TIMEOUT_SECS
  and ORDO_IDENTITY_MAX_ANSWER_BYTES.
";

/// `ordo login | logout | whoami | people …`, from `main`.
pub fn run(cmd: &str, args: &[String]) -> Outcome {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => return Outcome::failed(format!("runtime: {e}\n")),
    };
    rt.block_on(run_with(&Ctx::from_process(), cmd, args))
}

/// The same, with a context a test can build.
pub async fn run_with(ctx: &Ctx, cmd: &str, args: &[String]) -> Outcome {
    let (limit_flags, args) = match LimitFlags::take(args) {
        Ok(taken) => taken,
        Err(e) => return Outcome::usage(format!("{e}\n")),
    };
    let mut with_flags = ctx.clone();
    with_flags.limit_flags = limit_flags;
    let (ctx, args) = (&with_flags, args.as_slice());
    let r = match cmd {
        "login" => login(ctx, args).await,
        "logout" => logout(ctx, args).await,
        "whoami" => whoami(ctx, args).await,
        "people" => return crate::people::run(ctx, args).await,
        _ => return Outcome::usage(format!("unknown command `{cmd}`\n")),
    };
    match r {
        Ok(out) => out,
        Err(e) => e.outcome(),
    }
}

fn usage_err(e: String) -> Result<Outcome, SignInError> {
    Ok(Outcome::usage(e))
}

fn plain_ok(ctx: &Ctx) -> bool {
    // The one on/off reader (AGENTS.md rule 9).
    ctx.var(PLAIN_HTTP_ENV)
        .as_deref()
        .and_then(ordo_env::parse_switch)
        .unwrap_or(false)
}

/// The origin a command names: its argument, then `ORDO_IDENTITY_URL`.
fn named_origin(ctx: &Ctx, arg: Option<&str>) -> Result<Option<String>, SignInError> {
    match arg
        .map(str::to_string)
        .or_else(|| ctx.var(IDENTITY_URL_ENV))
    {
        Some(u) => identity_url(&u, plain_ok(ctx)).map(|u| Some(origin_text(&u))),
        None => Ok(None),
    }
}

fn deployment(ctx: &Ctx, arg: Option<&str>) -> String {
    arg.map(str::to_string)
        .or_else(|| ctx.var(DEPLOYMENT_ENV))
        .unwrap_or_else(|| DEFAULT_DEPLOYMENT.into())
}

async fn login(ctx: &Ctx, args: &[String]) -> Result<Outcome, SignInError> {
    let a = match Args::parse(
        args,
        &["--deployment", "--wait-secs", "--identity"],
        &["--touch", "--no-browser"],
        LOGIN_USAGE,
    ) {
        Ok(a) => a,
        Err(e) => return usage_err(e),
    };
    if a.positional.len() > 1 {
        return usage_err(LOGIN_USAGE.into());
    }
    let wait = match a.get("--wait-secs").map(str::parse::<u64>) {
        None => DEFAULT_WAIT_SECS,
        Some(Ok(n)) if n > 0 => n,
        Some(_) => return usage_err(format!("`--wait-secs` takes whole seconds\n{LOGIN_USAGE}")),
    };
    let dir = ctx.dir()?;
    let mut file = SessionFile::load(&dir)?;
    let arg = a
        .positional
        .first()
        .map(String::as_str)
        .or(a.get("--identity"));
    let origin = match named_origin(ctx, arg)? {
        Some(o) => o,
        None => {
            let only = file.pick(None).map_err(|e| match e {
                SignInError::NotSignedIn { .. } => SignInError::Setting {
                    setting: IDENTITY_URL_ENV,
                    problem: "is unset, and no identity service was named".into(),
                    fix: format!(
                        "run `ordo login https://id.example.com` with your identity \
                         service's address, or set {IDENTITY_URL_ENV}"
                    ),
                },
                other => other,
            })?;
            only.origin.clone()
        }
    };
    let touch = a.has("--touch");
    let existing = file.sessions.get(&origin).cloned();
    if touch && existing.is_none() {
        return Err(SignInError::NotSignedIn {
            origin: Some(origin.clone()),
        });
    }
    let client = IdentityClient::new(identity_url(&origin, true)?, identity_limits(ctx)?);

    let pkce = Pkce::new();
    let state = new_state();
    let lb = Loopback::bind().await?;
    let url = approval_url(&origin, lb.port, &state, &pkce.challenge);
    let what = if touch {
        "Confirm with your passkey"
    } else {
        "Sign this computer in"
    };
    eprintln!("{what} in the browser. If it did not open, open this link:\n  {url}");
    if !a.has("--no-browser") {
        if let Err(e) = (ctx.opener)(&url) {
            eprintln!("  (the browser could not be opened: {e})");
        }
    }
    eprintln!("Waiting up to {wait} seconds for the browser...");
    let code = lb.wait(&state, wait).await?;
    drop(lb);

    let mut body = json!({ "code": code, "verifier": pkce.verifier });
    if let Some(s) = &existing {
        if touch {
            body["session"] = json!(s.session);
        }
    }
    let answer = client.post("/cli/redeem", body, None).await?;
    if touch {
        let mut s = existing.expect("checked above");
        // The cached token carries the old touch; the next one is asked for
        // fresh.
        s.token = None;
        s.token_exp = 0;
        file.sessions.insert(origin.clone(), s);
        file.save()?;
        return Ok(Outcome::ok(format!(
            "Touched. Writes are allowed for the next 5 minutes ({}).\n",
            origin
        )));
    }
    let stored = Stored {
        origin: origin.clone(),
        deployment: deployment(ctx, a.get("--deployment")),
        person: field(&answer, "person", &client)?.to_string(),
        sid: answer["sid"].as_str().unwrap_or("").to_string(),
        session: field(&answer, "session", &client)?.to_string(),
        ends_at: answer["sessionEndsAt"].as_u64().unwrap_or(0),
        token: None,
        token_exp: 0,
    };
    // Ask for a token now, so a wrong deployment handle is refused here and
    // not at the first command.
    let mut stored = stored;
    if let Err(e) = refresh(&client, &mut stored, &ctx.clock).await {
        let _ = client
            .post("/sessions/end", json!({ "session": stored.session }), None)
            .await;
        return Err(e);
    }
    let person = stored.person.clone();
    let ends = stored.ends_at;
    file.sessions.insert(origin.clone(), stored);
    file.save()?;
    Ok(Outcome::ok(format!(
        "Signed in to {} as {person}.\nThe session ends {} at the latest.\nSaved in {}\n",
        origin,
        when(ends, ctx.clock.now()),
        file.path.display()
    )))
}

async fn logout(ctx: &Ctx, args: &[String]) -> Result<Outcome, SignInError> {
    let a = match Args::parse(args, &["--identity"], &[], LOGOUT_USAGE) {
        Ok(a) => a,
        Err(e) => return usage_err(e),
    };
    let arg = a
        .positional
        .first()
        .map(String::as_str)
        .or(a.get("--identity"));
    let named = named_origin(ctx, arg)?;
    let mut file = SessionFile::load(&ctx.dir()?)?;
    let s = file.pick(named.as_deref())?.clone();
    let client = IdentityClient::new(identity_url(&s.origin, true)?, identity_limits(ctx)?);
    match client
        .post("/sessions/end", json!({ "session": s.session }), None)
        .await
    {
        Ok(_) => {}
        // Already ended at the service: forgetting it here is all that is left.
        Err(e) if matches!(e.code(), Some("not_signed_in" | "session_ended")) => {}
        Err(e) => return Err(e),
    }
    file.sessions.remove(&s.origin);
    file.save()?;
    Ok(Outcome::ok(format!(
        "Signed out of {}. The session is ended and deleted from this computer.\n",
        s.origin
    )))
}

async fn whoami(ctx: &Ctx, args: &[String]) -> Result<Outcome, SignInError> {
    let a = match Args::parse(args, &["--identity"], &[], WHOAMI_USAGE) {
        Ok(a) => a,
        Err(e) => return usage_err(e),
    };
    let arg = a
        .positional
        .first()
        .map(String::as_str)
        .or(a.get("--identity"));
    let cred = credential(ctx, None, arg).await?;
    let claims = claims_of(&cred.token);
    let now = ctx.clock.now();
    let s = |k: &str| claims[k].as_str().unwrap_or("?").to_string();
    let mut out = format!(
        "who       {}\nkind      {}\nrole      {}\nfrom      {}\n",
        s("sub"),
        s("kind"),
        s("role"),
        cred.source.describe()
    );
    if let Some(o) = &cred.origin {
        out.push_str(&format!("identity  {o}\n"));
    }
    out.push_str(&format!("for       {}\n", s("aud")));
    if let Some(t) = claims["touched_at"].as_u64() {
        let age = now.saturating_sub(t);
        let fresh = if age <= 300 {
            "writes allowed"
        } else {
            "writes need `ordo login --touch`"
        };
        out.push_str(&format!("touched   {age} seconds ago ({fresh})\n"));
    }
    if let Some(exp) = claims["exp"].as_u64() {
        out.push_str(&format!("token     ends {}\n", when(exp, now)));
    }
    if let Some(ends) = cred.session_ends_at {
        out.push_str(&format!(
            "session   ends {} at the latest\n",
            when(ends, now)
        ));
    }
    Ok(Outcome::ok(out))
}

// ───────────────────────────── the token ─────────────────────────────

/// Where a token came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Flag,
    TokenEnv,
    MachineKey,
    Session,
}

impl Source {
    fn describe(&self) -> &'static str {
        match self {
            Source::Flag => "--token",
            Source::TokenEnv => "ORDO_TOKEN",
            Source::MachineKey => "a machine key (ORDO_MACHINE_KEY)",
            Source::Session => "the session from `ordo login`",
        }
    }
}

/// A token, where it came from, and the identity service behind it.
#[derive(Clone)]
pub struct Credential {
    pub token: String,
    pub source: Source,
    pub origin: Option<String>,
    pub session_ends_at: Option<u64>,
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credential")
            .field("source", &self.source)
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

/// After a `presence_required`: when a person is at a terminal and the
/// token came from the `ordo login` session, run the `--touch` flow and
/// answer `true`, so the caller sends the same call once more with a new
/// token. Answers `false` for a script, CI, a raw token or a machine key:
/// the caller prints the hint instead.
pub async fn touch_if_interactive(
    ctx: &Ctx,
    flag: Option<&str>,
    identity: Option<&str>,
) -> Result<bool, SignInError> {
    if !ctx.interactive {
        return Ok(false);
    }
    let cred = credential(ctx, flag, identity).await?;
    let (Source::Session, Some(origin)) = (&cred.source, &cred.origin) else {
        return Ok(false);
    };
    eprintln!("This needs a fresh passkey touch. Running `ordo login --touch`.");
    let out = login(ctx, &["--touch".to_string(), origin.clone()]).await?;
    if out.code != 0 {
        return Err(SignInError::BadAnswer {
            origin: origin.clone(),
            what: out.report,
        });
    }
    eprint!("{}", out.report);
    Ok(true)
}

/// The token a command sends: `flag` (`--token`), then `ORDO_TOKEN`, then a
/// machine key, then the session. `identity` names the service, over
/// `ORDO_IDENTITY_URL`.
pub async fn credential(
    ctx: &Ctx,
    flag: Option<&str>,
    identity: Option<&str>,
) -> Result<Credential, SignInError> {
    let named = named_origin(ctx, identity)?;
    if let Some(t) = flag.filter(|t| !t.trim().is_empty()) {
        return Ok(Credential {
            token: t.trim().to_string(),
            source: Source::Flag,
            origin: named,
            session_ends_at: None,
        });
    }
    if let Some(t) = ctx.var(TOKEN_ENV) {
        return Ok(Credential {
            token: t.trim().to_string(),
            source: Source::TokenEnv,
            origin: named,
            session_ends_at: None,
        });
    }
    if let Some(secret) = machine_secret(ctx)? {
        let origin = named.ok_or_else(|| SignInError::Setting {
            setting: IDENTITY_URL_ENV,
            problem: format!("is unset, and {MACHINE_KEY_ENV} needs it"),
            fix: format!("set {IDENTITY_URL_ENV} to the identity service's address"),
        })?;
        let client = IdentityClient::new(identity_url(&origin, true)?, identity_limits(ctx)?);
        let token = machine_token_once(&client, &secret, ctx.clock.now()).await?;
        return Ok(Credential {
            token,
            source: Source::MachineKey,
            origin: Some(client.origin().to_string()),
            session_ends_at: None,
        });
    }
    let mut file = SessionFile::load(&ctx.dir()?)?;
    let mut s = file.pick(named.as_deref())?.clone();
    let client = IdentityClient::new(identity_url(&s.origin, true)?, identity_limits(ctx)?);
    let now = ctx.clock.now();
    let fresh = s.token.is_some() && s.token_exp > now + REFRESH_MARGIN_SECS;
    if !fresh {
        refresh_stored(&client, &mut file, &mut s, &ctx.clock).await?;
    }
    Ok(Credential {
        token: s.token.clone().unwrap_or_default(),
        source: Source::Session,
        origin: Some(s.origin.clone()),
        session_ends_at: Some(s.ends_at),
    })
}

/// **The session's token, after a call that sent `refused` was turned
/// away**: the stored one when it already differs, else a new one from the
/// session, stored. A key retired by `rotate-keys --now` refuses a token
/// long before it expires, while the session goes on.
///
/// `None` when there is nothing else to send: the token did not come from
/// `ordo login` (`--token`, `ORDO_TOKEN`, a machine key), or the service
/// gives no new one (the session ended, say). The caller then answers with
/// the refusal it has. It is asked once for a call, and the call is sent
/// again at most once.
pub async fn renewed_token(
    ctx: &Ctx,
    flag: Option<&str>,
    identity: Option<&str>,
    refused: &str,
) -> Option<String> {
    let given = flag.is_some_and(|t| !t.trim().is_empty()) || ctx.var(TOKEN_ENV).is_some();
    if given || machine_secret(ctx).ok()?.is_some() {
        return None;
    }
    let named = named_origin(ctx, identity).ok()?;
    let mut file = SessionFile::load(&ctx.dir().ok()?).ok()?;
    let mut s = file.pick(named.as_deref()).ok()?.clone();
    if s.token.as_deref().is_none_or(|t| t == refused) {
        let url = identity_url(&s.origin, true).ok()?;
        let client = IdentityClient::new(url, identity_limits(ctx).ok()?);
        let ask = refresh_stored(&client, &mut file, &mut s, &ctx.clock);
        tokio::time::timeout(RENEW_WAIT, ask).await.ok()?.ok()?;
    }
    s.token.filter(|t| t != refused)
}

/// **A token for another deployment, from the same sign-in**: the session
/// `ordo login` stored asks its identity service for a token whose `aud`
/// names `handle`. The service gives one only to a member of that
/// deployment. Nothing is stored: the token is for one request. What
/// `ordo promote` sends the target, so it reads the step before as you
/// (owner ruling 2026-11-24, Q11).
pub async fn token_for_deployment(ctx: &Ctx, handle: &str) -> Result<String, SignInError> {
    let named = named_origin(ctx, None)?;
    let file = SessionFile::load(&ctx.dir()?)?;
    let s = file.pick(named.as_deref())?;
    let client = IdentityClient::new(identity_url(&s.origin, true)?, identity_limits(ctx)?);
    let answer = client
        .post(
            "/token",
            json!({
                "session": s.session,
                "aud": ordo_identity::deployment_token::audience(handle),
            }),
            None,
        )
        .await?;
    Ok(field(&answer, "token", &client)?.to_string())
}

/// [`refresh`] the session `s` and keep the result in the session file.
async fn refresh_stored(
    client: &IdentityClient,
    file: &mut SessionFile,
    s: &mut Stored,
    clock: &Clock,
) -> Result<(), SignInError> {
    refresh(client, s, clock).await?;
    file.sessions.insert(s.origin.clone(), s.clone());
    file.save()
}

/// Ask the service for a token from the session.
async fn refresh(
    client: &IdentityClient,
    s: &mut Stored,
    clock: &Clock,
) -> Result<(), SignInError> {
    let aud = format!("ordo-deployment:{}", s.deployment);
    let answer = client
        .post("/token", json!({ "session": s.session, "aud": aud }), None)
        .await?;
    let token = field(&answer, "token", client)?.to_string();
    s.token_exp = answer["exp"]
        .as_u64()
        .unwrap_or_else(|| clock.now() + REFRESH_MARGIN_SECS);
    s.token = Some(token);
    Ok(())
}

/// The machine key's secret, from `ORDO_MACHINE_KEY` or the file
/// `ORDO_MACHINE_KEY_FILE` names.
fn machine_secret(ctx: &Ctx) -> Result<Option<(String, SigningKey)>, SignInError> {
    let (raw, setting) = if let Some(v) = ctx.var(MACHINE_KEY_ENV) {
        (v, MACHINE_KEY_ENV)
    } else if let Some(p) = ctx.var(MACHINE_KEY_FILE_ENV) {
        let text = std::fs::read_to_string(&p).map_err(|e| SignInError::Setting {
            setting: MACHINE_KEY_FILE_ENV,
            problem: format!("is `{p}`, which could not be read ({e})"),
            fix: format!("set {MACHINE_KEY_FILE_ENV} to the file holding the key"),
        })?;
        (text, MACHINE_KEY_FILE_ENV)
    } else {
        return Ok(None);
    };
    parse_machine_key(&raw)
        .map(Some)
        .ok_or_else(|| SignInError::Setting {
            setting,
            problem: format!("is not a machine key (`{MACHINE_KEY_PREFIX}:<id>:<key>`)"),
            fix: format!(
                "paste the whole value `ordo people machine-key add` printed into {setting}"
            ),
        })
}

/// `ordo-mk-v1:<id>:<base64url seed>`.
pub fn parse_machine_key(secret: &str) -> Option<(String, SigningKey)> {
    let mut parts = secret.trim().splitn(3, ':');
    let (Some(MACHINE_KEY_PREFIX), Some(id), Some(seed)) =
        (parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let seed: [u8; 32] = b64url_decode(seed).ok()?.try_into().ok()?;
    Some((id.to_string(), SigningKey::from_bytes(&seed)))
}

/// [`machine_token`], or the one this process already holds while it has
/// [`REFRESH_MARGIN_SECS`] left.
async fn machine_token_once(
    client: &IdentityClient,
    secret: &(String, SigningKey),
    now: u64,
) -> Result<String, SignInError> {
    let at = (client.origin().to_string(), secret.0.clone());
    // A poisoned lock holds only whole tokens.
    let held = || MACHINE_TOKENS.lock().unwrap_or_else(|e| e.into_inner());
    let kept = held().get(&at).cloned();
    if let Some(t) = kept {
        if claims_of(&t)["exp"].as_u64().unwrap_or(0) > now + REFRESH_MARGIN_SECS {
            return Ok(t);
        }
    }
    let token = machine_token(client, secret).await?;
    held().insert(at, token.clone());
    Ok(token)
}

/// Sign in with a machine key: a challenge, signed, for a token.
async fn machine_token(
    client: &IdentityClient,
    (id, key): &(String, SigningKey),
) -> Result<String, SignInError> {
    let begun = client
        .post("/machine/begin", json!({ "key": id }), None)
        .await?;
    let challenge = field(&begun, "challenge", client)?.to_string();
    let bytes = b64url_decode(&challenge).map_err(|_| client.bad("a challenge not base64url"))?;
    let signature = b64url_encode(&key.sign(&bytes).to_bytes());
    let done = client
        .post(
            "/machine/complete",
            json!({ "key": id, "challenge": challenge, "signature": signature }),
            None,
        )
        .await?;
    Ok(field(&done, "token", client)?.to_string())
}

/// The token's claims, read without checking the signature: for showing,
/// never for deciding.
pub fn claims_of(token: &str) -> Value {
    token
        .split('.')
        .nth(1)
        .and_then(|p| b64url_decode(p).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null)
}

/// The id of the key a token says signed it, read as [`claims_of`] reads.
pub fn key_id_of(token: &str) -> Option<String> {
    let header = b64url_decode(token.split('.').next()?).ok()?;
    let header: Value = serde_json::from_slice(&header).ok()?;
    header["kid"].as_str().map(str::to_string)
}

/// `at` as a date, and how far off it is.
pub fn when(at: u64, now: u64) -> String {
    let (y, m, d, hh, mm) = civil(at);
    let left = at.saturating_sub(now);
    let rel = if left >= 2 * 86_400 {
        format!("in {} days", left / 86_400)
    } else if left >= 7200 {
        format!("in {} hours", left / 3600)
    } else {
        format!("in {} minutes", left / 60)
    };
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02} UTC ({rel})")
}

/// `at` as a UTC date and time to the second.
pub fn utc(at: u64) -> String {
    let (y, m, d, hh, mm) = civil(at);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{:02}Z", at % 60)
}

fn civil(t: u64) -> (i64, u32, u32, u64, u64) {
    let secs = t % 86_400;
    let (y, m, d) = ordo_schema::temporal::civil_from_days((t / 86_400) as i64);
    (
        i64::from(y),
        u32::from(m),
        u32::from(d),
        secs / 3600,
        (secs % 3600) / 60,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pkce_challenge_is_s256_of_the_verifier() {
        // RFC 7636 appendix B.
        assert_eq!(
            challenge_of("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let p = Pkce::new();
        assert_eq!(p.verifier.len(), 43);
        assert_eq!(p.challenge, challenge_of(&p.verifier));
        assert_ne!(Pkce::new().verifier, p.verifier);
        assert!(!format!("{p:?}").contains(&p.verifier));
    }

    #[test]
    fn the_state_is_random_and_fits_the_page() {
        let s = new_state();
        assert_eq!(s.len(), 32);
        assert!(s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        assert_ne!(new_state(), s);
        assert!(state_matches(&s, &s.clone()));
        assert!(!state_matches(&s, &new_state()));
        assert!(!state_matches(&s, ""));
        assert!(!state_matches(&s, &s[..31]));
    }

    #[test]
    fn the_approval_link_carries_port_state_and_challenge() {
        let url = approval_url("https://id.example.com", 51234, "abc_DEF-123", "x+y/z=");
        assert_eq!(
            url,
            "https://id.example.com/cli?port=51234&state=abc_DEF-123&code_challenge=x%2By%2Fz%3D"
        );
        let q = parse_query(url.split_once('?').unwrap().1);
        assert_eq!(q["code_challenge"], "x+y/z=");
        assert_eq!(q["port"], "51234");
    }

    #[test]
    fn plain_http_is_for_this_computer_unless_the_setting_says_so() {
        assert!(identity_url("http://127.0.0.1:8082", false).is_ok());
        assert!(identity_url("http://localhost:8082/", false).is_ok());
        assert!(identity_url("http://[::1]:8082", false).is_ok());
        let e = identity_url("http://id.example.com", false).unwrap_err();
        assert_eq!(e.setting(), Some(PLAIN_HTTP_ENV));
        assert!(identity_url("http://id.example.com", true).is_ok());
        assert_eq!(
            origin_text(&identity_url("id.example.com/", false).unwrap()),
            "https://id.example.com"
        );
        assert_eq!(
            origin_text(&identity_url("http://127.0.0.1:80", false).unwrap()),
            "http://127.0.0.1"
        );
    }

    #[test]
    fn a_base_path_is_kept_and_every_route_goes_under_it() {
        let o = identity_url("https://console.example.com/identity/", false).unwrap();
        assert_eq!(origin_text(&o), "https://console.example.com/identity");
        assert_eq!(o.prefix, "/identity");
        assert_eq!(o.host, "console.example.com");
        assert_eq!(
            approval_url(&origin_text(&o), 1, "s", "c"),
            "https://console.example.com/identity/cli?port=1&state=s&code_challenge=c"
        );
        assert_eq!(
            identity_url("http://localhost:8081/a/b", false)
                .unwrap()
                .prefix,
            "/a/b"
        );
        for bad in [
            "https://h.example.com/../x",
            "https://h.example.com/a//b",
            "https://h.example.com/a?b",
            "ftp://h.example.com",
            "https://h.example.com:port",
        ] {
            let e = identity_url(bad, false).unwrap_err();
            assert_eq!(e.setting(), Some(IDENTITY_URL_ENV), "{bad}");
        }
    }

    #[test]
    fn a_machine_key_reads_back_and_a_bad_one_does_not() {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let secret = format!("ordo-mk-v1:m_abc:{}", b64url_encode(&key.to_bytes()));
        let (id, back) = parse_machine_key(&secret).unwrap();
        assert_eq!(id, "m_abc");
        assert_eq!(back.to_bytes(), key.to_bytes());
        assert!(parse_machine_key("ordo-mk-v2:m:abc").is_none());
        assert!(parse_machine_key("ordo-mk-v1:m_abc:short").is_none());
    }

    fn service(error: DoorError) -> SignInError {
        SignInError::Service {
            origin: "https://id.example.com".into(),
            error,
        }
    }

    fn refused(code: &str, setting: Option<&str>, retry: Option<bool>) -> SignInError {
        service(DoorError::Refused {
            status: 403,
            code: code.into(),
            message: "m".into(),
            setting: setting.map(str::to_string),
            retry,
        })
    }

    #[test]
    fn every_refusal_says_what_to_do_next() {
        assert!(refused("presence_required", None, Some(false))
            .render()
            .contains("ordo login --touch"));
        assert!(refused("session_ended", None, Some(false))
            .render()
            .contains("ordo login https://id.example.com"));
        assert!(SignInError::NotSignedIn { origin: None }
            .render()
            .contains("ordo login"));
        let which = SignInError::WhichSession {
            origins: vec!["https://a".into(), "https://b".into()],
        };
        assert!(which.render().contains("setting: ORDO_IDENTITY_URL"));
    }

    #[test]
    fn a_refusal_naming_a_setting_prints_it() {
        let e = refused(
            "wrong_audience",
            Some("ORDO_IDENTITY_DEPLOYMENT"),
            Some(false),
        );
        assert_eq!(e.setting(), Some("ORDO_IDENTITY_DEPLOYMENT"));
        assert_eq!(e.code(), Some("wrong_audience"));
        let out = e.outcome();
        assert_eq!(out.code, 1);
        assert_eq!(
            out.report,
            "REFUSED  [wrong_audience] m (https://id.example.com)\n         next: set \
             ORDO_IDENTITY_DEPLOYMENT (or `--deployment <handle>`) to the deployment this \
             service serves, then run `ordo login https://id.example.com` again\n         \
             setting: ORDO_IDENTITY_DEPLOYMENT\n"
        );
    }

    #[test]
    fn the_services_retry_word_decides_the_next_step() {
        // Its own word, not the status, says whether a retry can help.
        let again = refused("try_again", None, Some(true));
        assert!(again.may_retry());
        assert!(again.render().contains("next: try again in a moment"));
        let broken = service(DoorError::Failed {
            status: 500,
            code: "setting_refused".into(),
            message: "m".into(),
            setting: None,
            retry: Some(false),
        });
        assert!(!broken.may_retry());
        assert!(broken
            .render()
            .contains("next: fix what the message says, then run this again"));
    }

    #[test]
    fn a_service_that_is_down_says_check_the_address() {
        let e = service(DoorError::Unreachable {
            url: "https://id.example.com/token".into(),
            cause: std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused"),
        });
        assert!(e.may_retry());
        assert_eq!(e.code(), None);
        assert_eq!(e.setting(), None);
        assert_eq!(
            e.render(),
            "REFUSED  the identity service at https://id.example.com/token did not answer: \
             refused\n         next: check the address and try again; it comes from \
             ORDO_IDENTITY_URL or `ordo login <url>`\n"
        );
        let t = service(DoorError::TimedOut {
            url: "https://id.example.com/token".into(),
            secs: 30,
            setting: None,
        });
        assert!(t
            .to_string()
            .ends_with("did not answer: no answer in 30 seconds"));
    }

    /// A service on a loopback port that answers every request with
    /// `answer`, whole.
    async fn stub(answer: Vec<u8>) -> DoorUrl {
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
        identity_url(&format!("http://127.0.0.1:{port}"), false).unwrap()
    }

    fn json_answer(status: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
             connection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    #[tokio::test]
    async fn the_client_keeps_the_services_setting_and_retry_word() {
        let url = stub(json_answer(
            "403 Forbidden",
            r#"{"error":"wrong_audience","message":"m","retry":false,"setting":"ORDO_IDENTITY_DEPLOYMENT"}"#,
        ))
        .await;
        let e = IdentityClient::new(url, IdentityLimits::default())
            .post("/token", json!({}), None)
            .await
            .unwrap_err();
        assert_eq!(e.code(), Some("wrong_audience"));
        assert_eq!(e.setting(), Some("ORDO_IDENTITY_DEPLOYMENT"));
        assert!(!e.may_retry());
        assert!(e.render().contains("setting: ORDO_IDENTITY_DEPLOYMENT"));

        let big = format!("\"{}\"", "x".repeat(IdentityLimits::default().max_answer));
        let url = stub(json_answer("200 OK", &big)).await;
        let e = IdentityClient::new(url, IdentityLimits::default())
            .get("/people", None)
            .await
            .unwrap_err();
        assert!(matches!(
            e.service_error(),
            Some(DoorError::TooLarge { .. })
        ));
    }

    #[test]
    fn an_answer_too_large_is_not_read() {
        let e = service(DoorError::TooLarge {
            url: "https://id.example.com/people".into(),
            max: IdentityLimits::default().max_answer,
            setting: Some(IDENTITY_MAX_ANSWER_ENV.into()),
        });
        assert!(!e.may_retry());
        assert_eq!(
            e.render(),
            "REFUSED  https://id.example.com answered something this CLI cannot read: an \
             answer over 1 MiB; to read more, raise --identity-max-answer-bytes or \
             ORDO_IDENTITY_MAX_ANSWER_BYTES (now 1 MiB)\n         next: raise the limit named \
             above, or ask for less\n         setting: ORDO_IDENTITY_MAX_ANSWER_BYTES\n"
        );
    }

    fn ctx_with(vars: &[(&str, &str)], flags: LimitFlags) -> Ctx {
        let vars: std::collections::HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Ctx {
            vars: Arc::new(move |k| vars.get(k).cloned()),
            clock: Clock::system(),
            config_dir: None,
            opener: Arc::new(|_| Ok(())),
            interactive: false,
            limit_flags: flags,
        }
    }

    #[test]
    fn the_limits_default_to_what_they_were_and_read_the_flag_then_the_environment() {
        let none = ctx_with(&[], LimitFlags::default());
        assert_eq!(
            identity_limits(&none).unwrap(),
            IdentityLimits {
                timeout: Duration::from_secs(30),
                max_answer: 1024 * 1024
            }
        );
        let env = ctx_with(
            &[
                (IDENTITY_TIMEOUT_ENV, "45"),
                (IDENTITY_MAX_ANSWER_ENV, "2097152"),
            ],
            LimitFlags::default(),
        );
        let l = identity_limits(&env).unwrap();
        assert_eq!(l.timeout, Duration::from_secs(45));
        assert_eq!(l.max_answer, 2 * 1024 * 1024);
        let flagged = ctx_with(
            &[(IDENTITY_TIMEOUT_ENV, "45")],
            LimitFlags {
                timeout: Some("7".into()),
                max_answer: Some("8192".into()),
            },
        );
        let l = identity_limits(&flagged).unwrap();
        assert_eq!(l.timeout, Duration::from_secs(7));
        assert_eq!(l.max_answer, 8192);
    }

    #[test]
    fn a_limit_outside_its_range_refuses_naming_the_setting_the_value_and_the_range() {
        for (env, flag, bad, range) in [
            (
                IDENTITY_TIMEOUT_ENV,
                IDENTITY_TIMEOUT_FLAG,
                "0",
                "from 1 to 600",
            ),
            (
                IDENTITY_TIMEOUT_ENV,
                IDENTITY_TIMEOUT_FLAG,
                "601",
                "from 1 to 600",
            ),
            (
                IDENTITY_TIMEOUT_ENV,
                IDENTITY_TIMEOUT_FLAG,
                "soon",
                "from 1 to 600",
            ),
            (
                IDENTITY_MAX_ANSWER_ENV,
                IDENTITY_MAX_ANSWER_FLAG,
                "4095",
                "from 4096 to 67108864",
            ),
            (
                IDENTITY_MAX_ANSWER_ENV,
                IDENTITY_MAX_ANSWER_FLAG,
                "67108865",
                "from 4096 to 67108864",
            ),
        ] {
            let by_env =
                identity_limits(&ctx_with(&[(env, bad)], LimitFlags::default())).unwrap_err();
            assert_eq!(by_env.setting(), Some(env), "{bad}");
            let text = by_env.render();
            assert!(
                text.contains(&format!("`{bad}`")) && text.contains(range),
                "{text}"
            );
            assert!(text.contains(flag), "{text}");
            let flags = if env == IDENTITY_TIMEOUT_ENV {
                LimitFlags {
                    timeout: Some(bad.into()),
                    max_answer: None,
                }
            } else {
                LimitFlags {
                    timeout: None,
                    max_answer: Some(bad.into()),
                }
            };
            let by_flag = identity_limits(&ctx_with(&[], flags)).unwrap_err();
            assert_eq!(by_flag.setting(), Some(flag), "{bad}");
        }
    }

    #[test]
    fn the_limit_flags_come_out_of_the_arguments() {
        let args: Vec<String> = ["login", "--identity-timeout-secs", "9", "https://x"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (flags, rest) = LimitFlags::take(&args).unwrap();
        assert_eq!(flags.timeout.as_deref(), Some("9"));
        assert_eq!(rest, ["login", "https://x"]);
        assert!(LimitFlags::take(&[IDENTITY_MAX_ANSWER_FLAG.to_string()]).is_err());
    }

    #[tokio::test]
    async fn a_raised_answer_limit_reads_what_the_default_refused() {
        let body = format!("\"{}\"", "x".repeat(IdentityLimits::default().max_answer));
        let url = stub(json_answer("200 OK", &body)).await;
        let refused = IdentityClient::new(url.clone(), IdentityLimits::default())
            .get("/people", None)
            .await
            .unwrap_err();
        let text = refused.render();
        assert!(
            text.contains(IDENTITY_MAX_ANSWER_FLAG) && text.contains(IDENTITY_MAX_ANSWER_ENV),
            "{text}"
        );
        let raised = IdentityLimits {
            max_answer: 2 * 1024 * 1024,
            ..IdentityLimits::default()
        };
        let read = IdentityClient::new(url, raised)
            .get("/people", None)
            .await
            .unwrap();
        assert!(read.is_string());
    }

    #[tokio::test]
    async fn a_call_past_its_time_names_the_setting_and_a_longer_time_waits() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                tokio::spawn(async move {
                    use tokio::io::AsyncReadExt as _;
                    let mut b = [0u8; 1024];
                    let _ = s.read(&mut b).await;
                    tokio::time::sleep(Duration::from_millis(2500)).await;
                    use tokio::io::AsyncWriteExt as _;
                    let _ = s.write_all(&json_answer("200 OK", "{\"ok\":true}")).await;
                });
            }
        });
        let url = DoorUrl::parse(&format!("http://127.0.0.1:{port}")).unwrap();
        let short = IdentityLimits {
            timeout: Duration::from_secs(1),
            ..IdentityLimits::default()
        };
        let e = IdentityClient::new(url.clone(), short)
            .get("/people", None)
            .await
            .unwrap_err();
        let text = e.render();
        assert!(
            text.contains("no answer in 1 seconds")
                && text.contains(IDENTITY_TIMEOUT_FLAG)
                && text.contains(IDENTITY_TIMEOUT_ENV)
                && text.contains("(now 1 seconds)"),
            "{text}"
        );
        let longer = IdentityLimits {
            timeout: Duration::from_secs(5),
            ..IdentityLimits::default()
        };
        let ok = IdentityClient::new(url, longer)
            .get("/people", None)
            .await
            .unwrap();
        assert_eq!(ok["ok"], true);
    }

    #[test]
    fn dates_print_in_utc() {
        assert_eq!(civil(0), (1970, 1, 1, 0, 0));
        assert_eq!(civil(1_800_000_000), (2027, 1, 15, 8, 0));
        assert!(when(1_800_000_000 + 7 * 86_400, 1_800_000_000).contains("in 7 days"));
    }
}
