//! **The one client to an Ordo deployment's door** (AGENTS.md rule 9;
//! owner 2026-12-05, `rule-9-the-database-error-loses` ask 3: "Yes For
//! Now").
//!
//! Every Rust caller of a door goes through [`DoorClient`]: the console
//! (`ordo-console`), the CLI's `--host` commands (`ordo-cli`), a
//! deployment reading its step before (`ordo-evolution`'s `step_door`) and
//! a grantee calling a peer granter (`ordo-peer`). It began as the
//! console's client, which already held the rule, and moved here so the
//! other three stop carrying their own.
//!
//! The identity service speaks the same wire (JSON and the house error
//! envelope), so the CLI's `ordo login`, `whoami` and `people` and the
//! console's key fetch, relayed calls and pass-through reach it through
//! this client too. [`DoorClient::pass`] is the pass-through: a request
//! sent as it came, its answer kept whole.
//!
//! Every failure is one [`DoorError`]. It keeps the door's error code, the
//! HTTP status, the `Retry-After` the door sent, the setting a refusal
//! names, the door's own `retry` word and the cause underneath, and says
//! what a caller can do: [`DoorError::action`] (retry, refuse, fix input)
//! and [`DoorError::class`] (the house [`FaultClass`]). Each caller turns
//! it into its own answer at one edge: an HTTP answer in the console, a
//! printed refusal in the CLI, a refusal line in promotion. Its `Display`
//! speaks of "the deployment"; a caller of another service writes its own
//! words from the case.
//!
//! # What it does not do
//!
//! One connection per call, HTTP/1.1, no redirects, no decompression. The
//! answer is bounded ([`MAX_ANSWER_BYTES`] unless
//! [`DoorClient::with_max_answer`] says otherwise) and the call is timed,
//! connect to last byte. A live stream (a peer's grant feed) is not a call
//! and is not read through this client.
//!
//! # Plain HTTP
//!
//! Whether a plain `http://` address is taken is each caller's setting
//! (`ORDO_CONSOLE_DOOR_PLAIN_HTTP`, `ORDO_PROMOTION_PLAIN_HTTP`,
//! `ORDO_PEER_PLAIN_HTTP`, `ORDO_IDENTITY_PLAIN_HTTP`), so
//! [`DoorUrl::parse`] only parses and [`DoorUrl::plain_to_remote`] says
//! when a caller's rule applies.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt as _, Full, Limited};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
pub use ordo_api::router::SPACE_HEADER;
pub use ordo_fault::FaultClass;
use serde_json::Value;

/// How long one call may take, connect to last byte, unless the request
/// says otherwise.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(15);
/// The largest answer read unless [`DoorClient::with_max_answer`] says
/// otherwise.
pub const MAX_ANSWER_BYTES: usize = 4 * 1024 * 1024;
/// How much of an answer that is not the door's JSON is kept as its
/// message.
const SHOWN_BYTES: usize = 512;

// ── the one error ─────────────────────────────────────────────────────────

/// What a caller can do about a [`DoorError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// The same call can succeed later with nothing changed here.
    Retry,
    /// The door refused it; it will not succeed as asked.
    Refuse,
    /// An address, a certificate or a limit on this side is wrong; the
    /// message names it.
    FixInput,
}

/// Every way a call to a door can fail.
#[derive(Debug)]
#[non_exhaustive]
pub enum DoorError {
    /// No connection: the deployment is down, restarting, or not at the
    /// address held. Worth retrying.
    Unreachable { url: String, cause: std::io::Error },
    /// The call did not finish within its time, `secs`. Worth retrying.
    /// `setting` is the setting that holds the time, when the caller named
    /// one ([`DoorClient::with_limit_settings`], [`DoorError::naming_timeout`]).
    TimedOut {
        url: String,
        secs: u64,
        setting: Option<String>,
    },
    /// TLS could not be set up with the address. A setting or a
    /// certificate to fix, not a retry.
    Tls {
        url: String,
        cause: Box<dyn std::error::Error + Send + Sync>,
    },
    /// The request could not be built: a header value it cannot carry.
    Request {
        url: String,
        cause: hyper::http::Error,
    },
    /// The door answered that it is busy (429 or 503). Worth retrying,
    /// after `retry_after` when it sent one.
    Busy {
        status: u16,
        retry_after: Option<Duration>,
        code: String,
        message: String,
        setting: Option<String>,
        retry: Option<bool>,
    },
    /// The door answered with a refusal (another 4xx). `code` is the
    /// door's own word (empty when the answer carried none), `message` its
    /// sentence, `setting` the setting it names to change, and `retry` its
    /// own word on whether the same call can succeed later (the identity
    /// service and the console send one; a door does not).
    Refused {
        status: u16,
        code: String,
        message: String,
        setting: Option<String>,
        retry: Option<bool>,
    },
    /// The door answered with a failure of its own (5xx).
    Failed {
        status: u16,
        code: String,
        message: String,
        setting: Option<String>,
        retry: Option<bool>,
    },
    /// The door answered something this client cannot read: a success
    /// that is not JSON, or an op's answer without rows.
    Unreadable {
        url: String,
        status: u16,
        why: String,
    },
    /// The answer was longer than the most this reads, `max` bytes.
    /// `setting` is the setting that holds the limit, when the caller
    /// named one.
    TooLarge {
        url: String,
        max: usize,
        setting: Option<String>,
    },
    /// The HTTP exchange broke part way.
    Protocol {
        url: String,
        cause: Box<dyn std::error::Error + Send + Sync>,
    },
}

impl DoorError {
    /// What a caller can do about it, from the case and never the words.
    /// An answer that carried the door's own `retry` word goes by it.
    pub fn action(&self) -> Action {
        match self.retry_word() {
            Some(true) => return Action::Retry,
            Some(false) => return Action::Refuse,
            None => {}
        }
        match self {
            DoorError::Unreachable { .. }
            | DoorError::TimedOut { .. }
            | DoorError::Protocol { .. }
            | DoorError::Busy { .. }
            | DoorError::Failed { .. } => Action::Retry,
            DoorError::Refused { .. } | DoorError::Unreadable { .. } => Action::Refuse,
            DoorError::Tls { .. } | DoorError::Request { .. } | DoorError::TooLarge { .. } => {
                Action::FixInput
            }
        }
    }

    /// The house class of it: busy, retryable, refused, broken. A refusal
    /// the door itself says is worth retrying is retryable.
    pub fn class(&self) -> FaultClass {
        if let DoorError::Refused {
            retry: Some(true), ..
        } = self
        {
            return FaultClass::Retryable;
        }
        match self {
            DoorError::Unreachable { .. }
            | DoorError::TimedOut { .. }
            | DoorError::Protocol { .. } => FaultClass::Retryable,
            DoorError::Busy { .. } => FaultClass::Busy,
            DoorError::Refused { .. }
            | DoorError::Tls { .. }
            | DoorError::Request { .. }
            | DoorError::TooLarge { .. } => FaultClass::Refused,
            DoorError::Failed { .. } | DoorError::Unreadable { .. } => FaultClass::Broken,
        }
    }

    /// Can the same call succeed later with nothing changed here?
    pub fn retryable(&self) -> bool {
        self.action() == Action::Retry
    }

    /// The HTTP status, when the door answered.
    pub fn status(&self) -> Option<u16> {
        match self {
            DoorError::Busy { status, .. }
            | DoorError::Refused { status, .. }
            | DoorError::Failed { status, .. }
            | DoorError::Unreadable { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// The door's own error word, when it answered with one.
    pub fn door_code(&self) -> Option<&str> {
        match self {
            DoorError::Busy { code, .. }
            | DoorError::Refused { code, .. }
            | DoorError::Failed { code, .. }
                if !code.is_empty() =>
            {
                Some(code)
            }
            _ => None,
        }
    }

    /// The door's own sentence, when it answered with one.
    pub fn door_message(&self) -> Option<&str> {
        match self {
            DoorError::Busy { message, .. }
            | DoorError::Refused { message, .. }
            | DoorError::Failed { message, .. } => Some(message),
            _ => None,
        }
    }

    /// The setting the door's refusal names to change, when it named one.
    pub fn setting(&self) -> Option<&str> {
        match self {
            DoorError::Busy { setting, .. }
            | DoorError::Refused { setting, .. }
            | DoorError::Failed { setting, .. }
            | DoorError::TimedOut { setting, .. }
            | DoorError::TooLarge { setting, .. } => setting.as_deref(),
            _ => None,
        }
    }

    /// This error, with `name` as the setting that holds the time it ran
    /// past. Only a [`DoorError::TimedOut`] takes it; any other error comes
    /// back as it was. A caller that allows a call more time than its
    /// client's default names the setting that holds that time here.
    pub fn naming_timeout(mut self, name: &str) -> DoorError {
        if let DoorError::TimedOut { setting, .. } = &mut self {
            *setting = Some(name.to_string());
        }
        self
    }

    /// The door's own `retry` word, when its answer carried one.
    pub fn retry_word(&self) -> Option<bool> {
        match self {
            DoorError::Busy { retry, .. }
            | DoorError::Refused { retry, .. }
            | DoorError::Failed { retry, .. } => *retry,
            _ => None,
        }
    }

    /// The wait the door asked for, when it sent `Retry-After` in seconds.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            DoorError::Busy { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    /// The deployment did not answer at all.
    pub fn not_answering(&self) -> bool {
        matches!(
            self,
            DoorError::Unreachable { .. } | DoorError::TimedOut { .. } | DoorError::Protocol { .. }
        )
    }

    /// The door answered with an error status (its envelope or not).
    pub fn answered(&self) -> bool {
        matches!(
            self,
            DoorError::Busy { .. } | DoorError::Refused { .. } | DoorError::Failed { .. }
        )
    }
}

fn status_and_code(status: u16, code: &str) -> String {
    if code.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}, {code}")
    }
}

impl fmt::Display for DoorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DoorError::Unreachable { url, cause } => {
                write!(f, "the deployment is not answering at {url}: {cause}")
            }
            DoorError::TimedOut { url, secs, setting } => {
                write!(
                    f,
                    "the deployment at {url} did not answer within {secs} seconds"
                )?;
                match setting {
                    Some(s) => write!(f, "; to wait longer, raise {s} (now {secs} seconds)"),
                    None => Ok(()),
                }
            }
            DoorError::Tls { url, cause } => write!(
                f,
                "a TLS connection to {url} could not be made ({cause}); check the address \
                 and the deployment's certificate"
            ),
            DoorError::Request { url, cause } => {
                write!(f, "the request to {url} could not be built: {cause}")
            }
            DoorError::Busy {
                status,
                code,
                retry_after,
                ..
            } => {
                let when = match retry_after {
                    Some(d) => format!("try again in {} seconds", d.as_secs()),
                    None => "try again shortly".to_string(),
                };
                write!(
                    f,
                    "the deployment is busy ({}); {when}",
                    status_and_code(*status, code)
                )
            }
            DoorError::Refused {
                status,
                code,
                message,
                ..
            } => write!(
                f,
                "the deployment refused ({}): {message}",
                status_and_code(*status, code)
            ),
            DoorError::Failed {
                status,
                code,
                message,
                ..
            } => write!(
                f,
                "the deployment failed ({}): {message}",
                status_and_code(*status, code)
            ),
            DoorError::Unreadable { url, status, why } => {
                write!(f, "the deployment at {url} answered {status} {why}")
            }
            DoorError::TooLarge { url, max, setting } => {
                write!(
                    f,
                    "the deployment at {url} answered more than {max} bytes, the most this reads"
                )?;
                match setting {
                    Some(s) => write!(f, "; to read more, raise {s} (now {max} bytes)"),
                    None => Ok(()),
                }
            }
            DoorError::Protocol { url, cause } => {
                write!(f, "the exchange with {url} broke off: {cause}")
            }
        }
    }
}

impl std::error::Error for DoorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DoorError::Unreachable { cause, .. } => Some(cause),
            DoorError::Tls { cause, .. } | DoorError::Protocol { cause, .. } => {
                Some(cause.as_ref())
            }
            DoorError::Request { cause, .. } => Some(cause),
            _ => None,
        }
    }
}

// ── the address ───────────────────────────────────────────────────────────

/// Why an address is not a door's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressFault {
    /// Not `http://` or `https://`.
    NoScheme,
    /// Not `scheme://host[:port][/path]`.
    Shape,
    /// The port is not a number from 0 to 65535.
    Port,
    /// No host.
    NoHost,
}

/// An address that is not a door's, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressError {
    pub address: String,
    pub fault: AddressFault,
}

impl AddressError {
    /// What is wrong, as the end of "the address is `x`, which ...".
    pub fn why(&self) -> &'static str {
        match self.fault {
            AddressFault::NoScheme => "is not an http:// or https:// address",
            AddressFault::Shape => "is not scheme://host[:port][/path]",
            AddressFault::Port => "has a port that is not a number",
            AddressFault::NoHost => "names no host",
        }
    }
}

impl fmt::Display for AddressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}` {}", self.address, self.why())
    }
}

impl std::error::Error for AddressError {}

/// Where a door is: scheme, host, port and a path prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoorUrl {
    pub https: bool,
    pub host: String,
    pub port: u16,
    /// Empty, or a path starting `/` with no trailing `/`.
    pub prefix: String,
}

impl DoorUrl {
    /// `http[s]://host[:port][/path]`. A bare host is refused; a caller
    /// that defaults one (the CLI's `--host`) adds the scheme first.
    pub fn parse(text: &str) -> Result<DoorUrl, AddressError> {
        let bad = |fault| AddressError {
            address: text.to_string(),
            fault,
        };
        let t = text.trim().trim_end_matches('/');
        let (https, rest) = if let Some(r) = t.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = t.strip_prefix("http://") {
            (false, r)
        } else {
            return Err(bad(AddressFault::NoScheme));
        };
        let (authority, prefix) = match rest.find('/') {
            Some(i) => (&rest[..i], rest[i..].to_string()),
            None => (rest, String::new()),
        };
        if authority.is_empty() || authority.contains('@') || prefix.contains(['?', '#']) {
            return Err(bad(AddressFault::Shape));
        }
        let default = if https { 443 } else { 80 };
        let (host, port_text) = if let Some(v6) = authority.strip_prefix('[') {
            match v6.split_once(']') {
                Some((h, "")) => (h, None),
                Some((h, p)) => match p.strip_prefix(':') {
                    Some(p) => (h, Some(p)),
                    None => return Err(bad(AddressFault::Shape)),
                },
                None => return Err(bad(AddressFault::Shape)),
            }
        } else {
            match authority.split_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (authority, None),
            }
        };
        let port = match port_text {
            None => default,
            Some(p) => p.parse::<u16>().map_err(|_| bad(AddressFault::Port))?,
        };
        if host.is_empty() {
            return Err(bad(AddressFault::NoHost));
        }
        Ok(DoorUrl {
            https,
            host: host.to_string(),
            port,
            prefix,
        })
    }

    /// Plain `http://` to a host that is not loopback: a bearer would
    /// cross the wire in the clear, so each caller refuses it unless its
    /// own setting allows it.
    pub fn plain_to_remote(&self) -> bool {
        !self.https && !is_loopback(&self.host)
    }

    /// The address as text, for messages: the port always shown.
    pub fn display(&self) -> String {
        format!(
            "{}://{}:{}{}",
            self.scheme(),
            self.bracketed(),
            self.port,
            self.prefix
        )
    }

    /// The address with `path`, the port left out when it is the scheme's
    /// own.
    pub fn url(&self, path: &str) -> String {
        format!(
            "{}://{}{}{path}",
            self.scheme(),
            self.authority(),
            self.prefix
        )
    }

    /// `host[:port]`, the port left out when it is the scheme's own: the
    /// `Host` header.
    pub fn authority(&self) -> String {
        let default = if self.https { 443 } else { 80 };
        if self.port == default {
            self.bracketed()
        } else {
            format!("{}:{}", self.bracketed(), self.port)
        }
    }

    fn scheme(&self) -> &'static str {
        if self.https {
            "https"
        } else {
            "http"
        }
    }

    fn bracketed(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        }
    }
}

/// `localhost`, or an address on the loopback interface.
pub fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Percent-encode one query value: everything but unreserved characters.
pub fn encode(v: &str) -> String {
    let mut out = String::new();
    for b in v.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `/op/<name>` with `params` as its query, as a read or a delete op takes
/// them. A string is sent as itself, a null is left out, anything else as
/// its JSON.
pub fn op_path(name: &str, params: &Value) -> String {
    let query: Vec<String> = params
        .as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| {
                    let v = match v {
                        Value::String(s) => s.clone(),
                        Value::Null => return None,
                        other => other.to_string(),
                    };
                    Some(format!("{}={}", encode(k), encode(&v)))
                })
                .collect()
        })
        .unwrap_or_default();
    if query.is_empty() {
        format!("/op/{name}")
    } else {
        format!("/op/{name}?{}", query.join("&"))
    }
}

/// An op's answer: its rows, or [`DoorError::Unreadable`] naming the op.
pub fn op_rows(url: &DoorUrl, name: &str, answer: &Value) -> Result<Vec<Value>, DoorError> {
    match answer.get("rows").and_then(Value::as_array) {
        Some(rows) => Ok(rows.clone()),
        None => Err(DoorError::Unreadable {
            url: url.url(&format!("/op/{name}")),
            status: 200,
            why: "without rows".to_string(),
        }),
    }
}

// ── one request ───────────────────────────────────────────────────────────

/// How long a call may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timeout {
    /// The client's own ([`DoorClient::with_call_timeout`], else
    /// [`CALL_TIMEOUT`]).
    Client,
    /// This long.
    Within(Duration),
    /// No bound, as a caller that sets its own (the CLI's
    /// `--door-timeout-secs`) chooses when it sets none.
    Unbounded,
}

/// One call to a door.
#[derive(Debug, Clone)]
pub struct DoorRequest<'a> {
    pub method: &'static str,
    /// The path under the address's prefix, with its query.
    pub path: String,
    pub bearer: Option<&'a str>,
    pub space: Option<&'a str>,
    pub body: Option<&'a Value>,
    /// How long the call may take, connect to last byte.
    pub timeout: Timeout,
    /// A 2xx answer is one JSON record a line (`/usage`), gathered into an
    /// array.
    pub lines: bool,
}

impl<'a> DoorRequest<'a> {
    pub fn new(method: &'static str, path: impl Into<String>) -> DoorRequest<'a> {
        DoorRequest {
            method,
            path: path.into(),
            bearer: None,
            space: None,
            body: None,
            timeout: Timeout::Client,
            lines: false,
        }
    }

    pub fn get(path: impl Into<String>) -> DoorRequest<'a> {
        DoorRequest::new("GET", path)
    }

    pub fn post(path: impl Into<String>, body: &'a Value) -> DoorRequest<'a> {
        let mut r = DoorRequest::new("POST", path);
        r.body = Some(body);
        r
    }

    pub fn bearer(mut self, bearer: &'a str) -> Self {
        self.bearer = Some(bearer);
        self
    }

    pub fn space(mut self, space: &'a str) -> Self {
        self.space = Some(space);
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Timeout::Within(timeout);
        self
    }

    /// The bound given, or none at all.
    pub fn timeout_or_none(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = match timeout {
            Some(t) => Timeout::Within(t),
            None => Timeout::Unbounded,
        };
        self
    }
}

// ── the client ────────────────────────────────────────────────────────────

/// The one client. Cheap to clone.
#[derive(Clone)]
pub struct DoorClient {
    url: DoorUrl,
    tls: Option<Arc<rustls::ClientConfig>>,
    idempotency_key: Option<String>,
    max_answer: usize,
    call_timeout: Duration,
    /// The settings a client-side limit names when it is hit.
    timeout_setting: Option<String>,
    answer_setting: Option<String>,
}

impl fmt::Debug for DoorClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DoorClient({})", self.url.display())
    }
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    use std::sync::OnceLock;
    static CFG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        Arc::new(
            rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )
    })
    .clone()
}

impl DoorClient {
    pub fn new(url: DoorUrl) -> DoorClient {
        let tls = url.https.then(tls_config);
        DoorClient {
            url,
            tls,
            idempotency_key: None,
            max_answer: MAX_ANSWER_BYTES,
            call_timeout: CALL_TIMEOUT,
            timeout_setting: None,
            answer_setting: None,
        }
    }

    /// A request-scoped clone: a retry of this logical write keeps its key,
    /// sent on every `POST`. The shared client is never mutated.
    pub fn with_idempotency_key(&self, key: &str) -> Self {
        let mut client = self.clone();
        client.idempotency_key = Some(key.to_string());
        client
    }

    /// This client reading answers of at most `max` bytes.
    pub fn with_max_answer(mut self, max: usize) -> Self {
        self.max_answer = max;
        self
    }

    /// This client giving each call that names no time of its own `timeout`
    /// rather than [`CALL_TIMEOUT`].
    pub fn with_call_timeout(mut self, timeout: Duration) -> Self {
        self.call_timeout = timeout;
        self
    }

    /// This client naming `timeout` and `answer`, the settings that hold
    /// its call time and its answer size, in the error a call that hits
    /// either limit returns. The client reads no environment: its caller
    /// reads the settings and says here what they are called.
    pub fn with_limit_settings(mut self, timeout: &str, answer: &str) -> Self {
        self.timeout_setting = Some(timeout.to_string());
        self.answer_setting = Some(answer.to_string());
        self
    }

    pub fn url(&self) -> &DoorUrl {
        &self.url
    }

    /// The time a call gets when it names none.
    pub fn call_timeout(&self) -> Duration {
        self.call_timeout
    }

    /// A limit this client hit, naming the setting that holds it.
    fn named(&self, e: DoorError) -> DoorError {
        match &e {
            DoorError::TimedOut { .. } => match &self.timeout_setting {
                Some(s) => e.naming_timeout(s),
                None => e,
            },
            DoorError::TooLarge { url, max, .. } => match &self.answer_setting {
                Some(s) => DoorError::TooLarge {
                    url: url.clone(),
                    max: *max,
                    setting: Some(s.clone()),
                },
                None => e,
            },
            _ => e,
        }
    }

    /// `POST <path>` with a JSON body, and the bearer when there is one.
    pub async fn post(
        &self,
        path: &str,
        bearer: Option<&str>,
        space: Option<&str>,
        body: &Value,
    ) -> Result<Value, DoorError> {
        let mut r = DoorRequest::post(path, body);
        r.bearer = bearer;
        r.space = space;
        self.send(r).await
    }

    /// `GET <path>`.
    pub async fn get(
        &self,
        path: &str,
        bearer: Option<&str>,
        space: Option<&str>,
    ) -> Result<Value, DoorError> {
        let mut r = DoorRequest::get(path);
        r.bearer = bearer;
        r.space = space;
        self.send(r).await
    }

    /// Call a platform op in `space`: a read as `GET` with its parameters
    /// in the query, anything else as `POST` with them as the body.
    /// Answers the op's rows.
    pub async fn op(
        &self,
        name: &str,
        space: &str,
        bearer: &str,
        read: bool,
        params: &Value,
    ) -> Result<Vec<Value>, DoorError> {
        self.op_within(name, space, bearer, read, params, self.call_timeout)
            .await
    }

    /// [`DoorClient::op`], allowed `timeout` rather than the client's own.
    pub async fn op_within(
        &self,
        name: &str,
        space: &str,
        bearer: &str,
        read: bool,
        params: &Value,
        timeout: Duration,
    ) -> Result<Vec<Value>, DoorError> {
        let r = if read {
            DoorRequest::get(op_path(name, params))
        } else {
            DoorRequest::post(format!("/op/{name}"), params)
        };
        let answer = self
            .send(r.bearer(bearer).space(space).timeout(timeout))
            .await?;
        op_rows(&self.url, name, &answer)
    }

    /// Call a delete op in `space`: the door serves a delete op on
    /// `DELETE` only. Its parameters ride in the query, and in the body when
    /// one is a list or a document. Answers the op's rows.
    pub async fn op_delete(
        &self,
        name: &str,
        space: &str,
        bearer: &str,
        params: &Value,
    ) -> Result<Vec<Value>, DoorError> {
        let structured = params
            .as_object()
            .is_some_and(|m| m.values().any(|v| v.is_array() || v.is_object()));
        let mut r = if structured {
            DoorRequest::new("DELETE", format!("/op/{name}"))
        } else {
            DoorRequest::new("DELETE", op_path(name, params))
        };
        r.body = structured.then_some(params);
        let r = r.bearer(bearer).space(space);
        let answer = self.send(r).await?;
        op_rows(&self.url, name, &answer)
    }

    /// `GET <path>` for a route that answers one JSON record a line
    /// (`/usage`): the records, in order.
    pub async fn get_lines(
        &self,
        path: &str,
        bearer: Option<&str>,
        space: Option<&str>,
    ) -> Result<Vec<Value>, DoorError> {
        let mut r = DoorRequest::get(path);
        r.bearer = bearer;
        r.space = space;
        r.lines = true;
        Ok(match self.send(r).await? {
            Value::Array(lines) => lines,
            _ => Vec::new(),
        })
    }

    /// One call: a 2xx answer's JSON (`null` when it has no body), or the
    /// one error.
    pub async fn send(&self, r: DoorRequest<'_>) -> Result<Value, DoorError> {
        let shown = self.url.url(&r.path);
        let accept = if r.lines {
            "application/x-ndjson, application/json"
        } else {
            "application/json"
        };
        let mut req = hyper::Request::builder()
            .method(r.method)
            .uri(format!("{}{}", self.url.prefix, r.path))
            .header(hyper::header::HOST, self.url.authority())
            .header(hyper::header::ACCEPT, accept);
        if let Some(t) = r.bearer {
            req = req.header(hyper::header::AUTHORIZATION, format!("Bearer {t}"));
        }
        if let Some(s) = r.space {
            req = req.header(SPACE_HEADER, s);
        }
        if r.method == "POST" {
            if let Some(key) = &self.idempotency_key {
                req = req.header("Idempotency-Key", key);
            }
        }
        let bytes = match r.body {
            Some(b) => {
                req = req.header(hyper::header::CONTENT_TYPE, "application/json");
                Bytes::from(b.to_string())
            }
            None => Bytes::new(),
        };
        let req = req
            .body(Full::new(bytes))
            .map_err(|cause| DoorError::Request {
                url: shown.clone(),
                cause,
            })?;
        let (status, headers, raw) = self
            .timed(
                &shown,
                req,
                match r.timeout {
                    Timeout::Client => Some(self.call_timeout),
                    Timeout::Within(t) => Some(t),
                    Timeout::Unbounded => None,
                },
            )
            .await?;
        let retry_after = headers
            .get(hyper::header::RETRY_AFTER)
            .and_then(|v| retry_after(v.as_bytes()));
        read_answer(&shown, status, retry_after, &raw, r.lines)
    }

    /// Pass a request through as it came: `method`, `path_and_query` under
    /// the address's prefix, `headers` but the hop-by-hop ones and `Host`,
    /// and `body`. The answer comes back whole, whatever its status, with
    /// its headers but the hop-by-hop ones and `Content-Length`. Only a
    /// failure to get an answer is a [`DoorError`]; `timeout` bounds the
    /// whole exchange.
    pub async fn pass(
        &self,
        method: &str,
        path_and_query: &str,
        headers: &[(String, Vec<u8>)],
        body: Vec<u8>,
        timeout: Duration,
    ) -> Result<Passed, DoorError> {
        let shown = self
            .url
            .url(path_and_query.split('?').next().unwrap_or(path_and_query));
        let mut req = hyper::Request::builder()
            .method(method)
            .uri(format!("{}{path_and_query}", self.url.prefix))
            .header(hyper::header::HOST, self.url.authority());
        for (k, v) in headers {
            let name = k.to_ascii_lowercase();
            if HOP_BY_HOP.contains(&name.as_str()) || name == "host" {
                continue;
            }
            req = req.header(k.as_str(), v.as_slice());
        }
        let req = req
            .body(Full::new(Bytes::from(body)))
            .map_err(|cause| DoorError::Request {
                url: shown.clone(),
                cause,
            })?;
        let (status, headers, raw) = self.timed(&shown, req, Some(timeout)).await?;
        let headers = headers
            .iter()
            .filter(|(k, _)| !HOP_BY_HOP.contains(&k.as_str()) && k.as_str() != "content-length")
            .map(|(k, v)| (k.as_str().to_string(), v.as_bytes().to_vec()))
            .collect();
        Ok(Passed {
            status,
            headers,
            body: raw.to_vec(),
        })
    }

    /// One exchange, bounded by `timeout` when there is one.
    async fn timed(
        &self,
        shown: &str,
        req: hyper::Request<Full<Bytes>>,
        timeout: Option<Duration>,
    ) -> Result<(u16, hyper::HeaderMap, Bytes), DoorError> {
        let exchange = self.exchange(shown, req);
        let answer = match timeout {
            None => exchange.await,
            Some(limit) => match tokio::time::timeout(limit, exchange).await {
                Ok(answer) => answer,
                Err(_) => Err(DoorError::TimedOut {
                    url: shown.to_string(),
                    secs: limit.as_secs(),
                    setting: None,
                }),
            },
        };
        answer.map_err(|e| self.named(e))
    }

    async fn exchange(
        &self,
        shown: &str,
        req: hyper::Request<Full<Bytes>>,
    ) -> Result<(u16, hyper::HeaderMap, Bytes), DoorError> {
        let tcp = tokio::net::TcpStream::connect((self.url.host.as_str(), self.url.port))
            .await
            .map_err(|cause| DoorError::Unreachable {
                url: shown.to_string(),
                cause,
            })?;
        tcp.set_nodelay(true).ok();
        let max = self.max_answer;
        match &self.tls {
            None => drive(TokioIo::new(tcp), req, shown, max).await,
            Some(cfg) => {
                let name = rustls::pki_types::ServerName::try_from(self.url.host.clone()).map_err(
                    |e| DoorError::Tls {
                        url: shown.to_string(),
                        cause: Box::new(e),
                    },
                )?;
                let tls = tokio_rustls::TlsConnector::from(cfg.clone())
                    .connect(name, tcp)
                    .await
                    .map_err(|e| DoorError::Tls {
                        url: shown.to_string(),
                        cause: Box::new(e),
                    })?;
                drive(TokioIo::new(tls), req, shown, max).await
            }
        }
    }
}

/// One request passed through ([`DoorClient::pass`]): the answer whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Passed {
    pub status: u16,
    pub headers: Vec<(String, Vec<u8>)>,
    pub body: Vec<u8>,
}

/// Headers that belong to one connection, never passed on.
const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

async fn drive<T>(
    io: T,
    req: hyper::Request<Full<Bytes>>,
    shown: &str,
    max: usize,
) -> Result<(u16, hyper::HeaderMap, Bytes), DoorError>
where
    T: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let protocol = |cause: Box<dyn std::error::Error + Send + Sync>| DoorError::Protocol {
        url: shown.to_string(),
        cause,
    };
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| protocol(Box::new(e)))?;
    let driver = tokio::spawn(async move {
        let _ = conn.await;
    });
    let res = sender
        .send_request(req)
        .await
        .map_err(|e| protocol(Box::new(e)));
    let res = match res {
        Ok(r) => r,
        Err(e) => {
            driver.abort();
            return Err(e);
        }
    };
    let status = res.status().as_u16();
    let (parts, body) = res.into_parts();
    let body = Limited::new(body, max).collect().await;
    driver.abort();
    match body {
        Ok(b) => Ok((status, parts.headers, b.to_bytes())),
        Err(e) if e.is::<http_body_util::LengthLimitError>() => Err(DoorError::TooLarge {
            url: shown.to_string(),
            max,
            setting: None,
        }),
        Err(e) => Err(protocol(e)),
    }
}

/// The text of an answer that is not the door's JSON, bounded.
fn shown_text(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(&raw[..raw.len().min(SHOWN_BYTES)]);
    text.trim().to_string()
}

/// A `Retry-After` header's wait, when it is in seconds.
pub fn retry_after(value: &[u8]) -> Option<Duration> {
    let secs = std::str::from_utf8(value).ok()?.trim().parse().ok()?;
    Some(Duration::from_secs(secs))
}

/// A door's answer that was read some other way (a live stream that
/// opened with an error), read as [`DoorClient::send`] reads one: a 2xx
/// answer's JSON, or the one error its status and envelope say. `url` is
/// for messages.
pub fn answer(
    url: &str,
    status: u16,
    retry_after: Option<Duration>,
    raw: &[u8],
) -> Result<Value, DoorError> {
    read_answer(url, status, retry_after, raw, false)
}

/// A door's answer, read: a 2xx answer's JSON, or the error its status and
/// its envelope say.
fn read_answer(
    shown: &str,
    status: u16,
    retry_after: Option<Duration>,
    raw: &[u8],
    lines: bool,
) -> Result<Value, DoorError> {
    if (200..=299).contains(&status) {
        if lines {
            let text = String::from_utf8_lossy(raw);
            return text
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| {
                    serde_json::from_str::<Value>(l).map_err(|e| DoorError::Unreadable {
                        url: shown.to_string(),
                        status,
                        why: format!("a line that is not JSON: {e}"),
                    })
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Value::Array);
        }
        if raw.iter().all(u8::is_ascii_whitespace) {
            return Ok(Value::Null);
        }
        return serde_json::from_slice(raw).map_err(|e| DoorError::Unreadable {
            url: shown.to_string(),
            status,
            why: format!("with something that is not JSON ({e}): {}", shown_text(raw)),
        });
    }
    let Envelope {
        code,
        message,
        setting,
        retry,
    } = envelope(raw);
    Err(match status {
        429 | 503 => DoorError::Busy {
            status,
            retry_after,
            code,
            message,
            setting,
            retry,
        },
        400..=499 => DoorError::Refused {
            status,
            code,
            message,
            setting,
            retry,
        },
        _ => DoorError::Failed {
            status,
            code,
            message,
            setting,
            retry,
        },
    })
}

/// What an error answer says: the door's code, its sentence, the setting
/// it names and its own `retry` word.
struct Envelope {
    code: String,
    message: String,
    setting: Option<String>,
    retry: Option<bool>,
}

/// The door's error code and message, from either of its two envelopes
/// (`{"error": {"code", "message"}}` and `{"error": "code", "message"}`),
/// and the `setting` and `retry` either may carry, inside `error` or
/// beside it. An answer in neither keeps no code, and its text as the
/// message.
fn envelope(raw: &[u8]) -> Envelope {
    let json: Value = match serde_json::from_slice(raw) {
        Ok(v) => v,
        Err(_) => {
            return Envelope {
                code: String::new(),
                message: shown_text(raw),
                setting: None,
                retry: None,
            }
        }
    };
    let text = |v: Option<&Value>| v.and_then(Value::as_str).map(str::to_string);
    let inner = json.get("error").and_then(Value::as_object);
    let either = |k: &str| inner.and_then(|o| o.get(k)).or_else(|| json.get(k));
    let setting = text(either("setting")).filter(|s| !s.is_empty());
    let retry = either("retry").and_then(Value::as_bool);
    let (code, message) = match json.get("error") {
        Some(Value::Object(o)) => (
            text(o.get("code")).unwrap_or_default(),
            text(o.get("message"))
                .or_else(|| text(json.get("message")))
                .unwrap_or_default(),
        ),
        Some(Value::String(code)) => (
            code.clone(),
            text(json.get("message"))
                .or_else(|| text(json.get("error_description")))
                .unwrap_or_default(),
        ),
        _ => (
            String::new(),
            text(json.get("message")).unwrap_or_else(|| json.to_string()),
        ),
    };
    Envelope {
        code,
        message,
        setting,
        retry,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_parses_and_says_why_it_does_not() {
        let u = DoorUrl::parse("http://127.0.0.1:8080").unwrap();
        assert_eq!(
            (u.https, u.host.as_str(), u.port),
            (false, "127.0.0.1", 8080)
        );
        assert!(!u.plain_to_remote());
        assert!(!DoorUrl::parse("http://[::1]:8080")
            .unwrap()
            .plain_to_remote());
        assert!(DoorUrl::parse("http://ordo-host:8080")
            .unwrap()
            .plain_to_remote());
        let s = DoorUrl::parse("https://app.example.com/door").unwrap();
        assert_eq!((s.port, s.prefix.as_str()), (443, "/door"));
        assert_eq!(s.url("/op/x"), "https://app.example.com/door/op/x");
        for (bad, fault) in [
            ("ftp://x", AddressFault::NoScheme),
            ("app.example.com", AddressFault::NoScheme),
            ("https://", AddressFault::NoScheme),
            ("https://[::1", AddressFault::Shape),
            ("https://u@h", AddressFault::Shape),
            ("https://h:port", AddressFault::Port),
            ("https://h/?q", AddressFault::Shape),
            ("https://:80", AddressFault::NoHost),
        ] {
            assert_eq!(DoorUrl::parse(bad).unwrap_err().fault, fault, "{bad}");
        }
    }

    #[tokio::test]
    async fn a_pass_keeps_the_answer_whole_and_drops_hop_by_hop_headers() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let seen = tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = s.read(&mut buf).await.unwrap();
            s.write_all(
                b"HTTP/1.1 418 I'm a teapot\r\nx-kept: 1\r\nconnection: close\r\n\
                  content-length: 2\r\n\r\nno",
            )
            .await
            .unwrap();
            String::from_utf8_lossy(&buf[..n]).to_lowercase()
        });
        let client =
            DoorClient::new(DoorUrl::parse(&format!("http://127.0.0.1:{port}/id")).unwrap());
        let p = client
            .pass(
                "POST",
                "/cli/redeem?x=1",
                &[
                    ("Upgrade".into(), b"h2c".to_vec()),
                    ("x-sent".into(), b"yes".to_vec()),
                ],
                b"{}".to_vec(),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!((p.status, p.body.as_slice()), (418, b"no".as_slice()));
        assert!(p.headers.iter().any(|(k, _)| k == "x-kept"));
        assert!(!p
            .headers
            .iter()
            .any(|(k, _)| k == "connection" || k == "content-length"));
        let req = seen.await.unwrap();
        assert!(req.starts_with("post /id/cli/redeem?x=1 "), "{req}");
        assert!(
            req.contains("x-sent: yes") && !req.contains("upgrade"),
            "{req}"
        );
    }

    #[test]
    fn query_values_are_percent_encoded_and_nulls_left_out() {
        assert_eq!(encode("a b&c=d"), "a%20b%26c%3Dd");
        assert_eq!(
            op_path("x", &serde_json::json!({"a": "1 2", "b": null, "c": 3})),
            "/op/x?a=1%202&c=3"
        );
    }

    #[test]
    fn an_answer_keeps_the_door_code_the_status_and_retry_after() {
        let e = read_answer(
            "u",
            503,
            Some(Duration::from_secs(2)),
            br#"{"error":{"code":"server_busy","message":"m"}}"#,
            false,
        )
        .unwrap_err();
        assert_eq!(e.status(), Some(503));
        assert_eq!(e.door_code(), Some("server_busy"));
        assert_eq!(e.retry_after(), Some(Duration::from_secs(2)));
        assert_eq!(e.action(), Action::Retry);
        assert_eq!(e.class(), FaultClass::Busy);

        let e = read_answer(
            "u",
            403,
            None,
            br#"{"error":"presence_required","message":"touch"}"#,
            false,
        )
        .unwrap_err();
        assert_eq!(e.door_code(), Some("presence_required"));
        assert_eq!(e.door_message(), Some("touch"));
        assert_eq!(e.action(), Action::Refuse);

        let e = read_answer("u", 502, None, b"<html>bad gateway</html>", false).unwrap_err();
        assert_eq!(e.door_code(), None);
        assert_eq!(e.door_message(), Some("<html>bad gateway</html>"));
        assert_eq!(e.action(), Action::Retry);

        // A door's envelope with a setting inside `error`; no retry word, so
        // the case decides.
        let e = read_answer(
            "u",
            409,
            None,
            br#"{"error":{"code":"link_locked","message":"m","setting":"S"}}"#,
            false,
        )
        .unwrap_err();
        assert_eq!(e.setting(), Some("S"));
        assert_eq!(e.retry_word(), None);
        assert_eq!(e.action(), Action::Refuse);

        // The identity service's envelope: `retry` and `setting` beside
        // `error`, and its word decides.
        let e = read_answer(
            "u",
            500,
            None,
            br#"{"error":"setting_refused","message":"m","retry":false,"setting":"ORDO_SECURITY_LEVEL"}"#,
            false,
        )
        .unwrap_err();
        assert_eq!(e.setting(), Some("ORDO_SECURITY_LEVEL"));
        assert_eq!(e.action(), Action::Refuse);
        assert!(!e.retryable());
        let e = read_answer(
            "u",
            409,
            None,
            br#"{"error":"try_again","message":"m","retry":true}"#,
            false,
        )
        .unwrap_err();
        assert!(e.retryable());
        assert_eq!(e.class(), FaultClass::Retryable);

        let e = read_answer("u", 200, None, b"nope", false).unwrap_err();
        assert!(matches!(e, DoorError::Unreadable { status: 200, .. }));
        assert_eq!(
            read_answer("u", 204, None, b"", false).unwrap(),
            Value::Null
        );
    }

    #[tokio::test]
    async fn a_delete_with_a_list_sends_it_in_the_body() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let sent = |params: Value| async move {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = l.local_addr().unwrap().port();
            let seen = tokio::spawn(async move {
                let (mut s, _) = l.accept().await.unwrap();
                let (mut got, mut buf) = (Vec::new(), [0u8; 4096]);
                // The head and the body may come in two reads.
                let whole = |got: &[u8]| {
                    let text = String::from_utf8_lossy(got).to_lowercase();
                    text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                        !head.contains("content-type") || body.ends_with('}')
                    })
                };
                while !whole(&got) {
                    let n = s.read(&mut buf).await.unwrap();
                    assert!(n > 0, "the request ended early");
                    got.extend_from_slice(&buf[..n]);
                }
                s.write_all(
                    b"HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 11\r\n\r\n\
                      {\"rows\":[]}",
                )
                .await
                .unwrap();
                String::from_utf8(got).unwrap()
            });
            let url = DoorUrl::parse(&format!("http://127.0.0.1:{port}")).unwrap();
            DoorClient::new(url)
                .op_delete("drop", "s1", "tok", &params)
                .await
                .unwrap();
            seen.await.unwrap()
        };
        let one = sent(serde_json::json!({ "id": "a" })).await;
        assert!(one.starts_with("DELETE /op/drop?id=a HTTP"), "{one}");
        let many = sent(serde_json::json!({ "gone": [{ "id": "a" }] })).await;
        assert!(many.starts_with("DELETE /op/drop HTTP"), "{many}");
        assert!(many.ends_with(r#"{"gone":[{"id":"a"}]}"#), "{many}");
    }

    /// A server that reads a request, waits `wait`, then answers `body`.
    async fn slow_server(wait: Duration, body: String) -> DoorUrl {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = s.read(&mut buf).await;
                    tokio::time::sleep(wait).await;
                    let _ = s
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                                 connection: close\r\ncontent-length: {}\r\n\r\n{body}",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                });
            }
        });
        DoorUrl::parse(&format!("http://127.0.0.1:{port}")).unwrap()
    }

    #[tokio::test]
    async fn a_call_time_the_caller_sets_applies_and_a_limit_hit_names_its_setting() {
        let url = slow_server(Duration::from_millis(1500), "{}".into()).await;
        assert_eq!(DoorClient::new(url.clone()).call_timeout(), CALL_TIMEOUT);
        let tight = DoorClient::new(url.clone())
            .with_call_timeout(Duration::from_secs(1))
            .with_limit_settings("X_TIMEOUT_SETTING", "X_MAX_BYTES_SETTING");
        let e = tight.get("/p", None, None).await.unwrap_err();
        assert!(matches!(e, DoorError::TimedOut { secs: 1, .. }), "{e}");
        assert_eq!(e.setting(), Some("X_TIMEOUT_SETTING"));
        assert!(
            e.to_string()
                .ends_with("raise X_TIMEOUT_SETTING (now 1 seconds)"),
            "{e}"
        );
        // A client that names nothing says nothing.
        let bare = DoorClient::new(url.clone()).with_call_timeout(Duration::from_secs(1));
        let e = bare.get("/p", None, None).await.unwrap_err();
        assert_eq!(e.setting(), None);
        // A raised time lets the same call through.
        let roomy = DoorClient::new(url.clone()).with_call_timeout(Duration::from_secs(5));
        roomy.get("/p", None, None).await.unwrap();
        // A request's own time outranks the client's, and a caller names
        // the setting that holds it.
        let e = roomy
            .send(DoorRequest::get("/p").timeout(Duration::from_secs(1)))
            .await
            .unwrap_err()
            .naming_timeout("Y_TIMEOUT_SETTING");
        assert_eq!(e.setting(), Some("Y_TIMEOUT_SETTING"));
        // No bound at all.
        roomy
            .send(DoorRequest::get("/p").timeout_or_none(None))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_answer_past_the_cap_names_its_setting_and_a_raised_cap_reads_it() {
        let big = format!("\"{}\"", "x".repeat(2000));
        let url = slow_server(Duration::ZERO, big).await;
        let capped = DoorClient::new(url.clone())
            .with_max_answer(1000)
            .with_limit_settings("X_TIMEOUT_SETTING", "X_MAX_BYTES_SETTING");
        let e = capped.get("/p", None, None).await.unwrap_err();
        assert!(matches!(e, DoorError::TooLarge { max: 1000, .. }), "{e}");
        assert_eq!(e.setting(), Some("X_MAX_BYTES_SETTING"));
        assert!(
            e.to_string()
                .ends_with("raise X_MAX_BYTES_SETTING (now 1000 bytes)"),
            "{e}"
        );
        let raised = DoorClient::new(url).with_max_answer(4000);
        assert!(raised.get("/p", None, None).await.unwrap().is_string());
        // Naming a timeout leaves a size error alone.
        let e = DoorError::TooLarge {
            url: "u".into(),
            max: 1,
            setting: None,
        }
        .naming_timeout("Y_SETTING");
        assert_eq!(e.setting(), None);
    }
}
