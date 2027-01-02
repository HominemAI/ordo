//! The console's one typed error, and the one place it becomes an HTTP
//! answer (AGENTS.md rule 9).
//!
//! Every console failure is a [`ConsoleError`]. It keeps its cause: the
//! database client's [`PoolError`], the shared door client's error, an I/O
//! error. It says what a caller can do through [`ConsoleError::class`],
//! read from the cause's type and never from its words. A refusal the
//! deployment owner can fix names the setting and the value to set
//! ([`ConsoleError::Setting`]).
//!
//! [`IntoResponse`] below is the only place a status and the error body are
//! chosen. A handler names what happened and never a number.

use std::fmt;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ordo_exec::PoolError;
use ordo_fault::FaultClass;

/// The cause a setting refusal keeps.
pub type Cause = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Every way a console call or the console's boot can fail.
#[derive(Debug)]
#[non_exhaustive]
pub enum ConsoleError {
    /// A setting is missing or wrong. `fix` says what to set it to.
    Setting {
        setting: &'static str,
        problem: String,
        fix: String,
        cause: Option<Cause>,
    },
    /// The console's own database did not answer as asked.
    Store(PoolError),
    /// No bearer token from the identity service.
    NotSignedIn,
    /// This call needs a passkey touch within the step-up window.
    StepUpNeeded { window_secs: u64 },
    /// No deployment with that handle.
    UnknownDeployment(String),
    /// The request body or a field in it is malformed.
    BadRequest(String),
    /// A state-changing request without the console's own `Origin`.
    OriginRefused,
    /// The console runs in door-only mode: it holds no runtime control.
    DoorOnly,
    /// `ordo-host check-config` refused the new settings. Nothing running
    /// was touched. `output` is what it said.
    SettingsRefused { revision: u64, output: String },
    /// The new revision did not come up, and the supervisor put the last
    /// good one back.
    RolledBack { revision: u64, to: u64, why: String },
    /// No runtime revision with that number.
    UnknownRevision(u64),
    /// A call to the deployment's door failed (`crate::door`).
    Door(crate::door::DoorError),
    /// The bearer token from the identity service did not verify
    /// (`crate::identity`): expired, signed by a key the service does not
    /// publish, or for another issuer or deployment.
    TokenRefused(ordo_identity::deployment_token::DeploymentTokenError),
    /// A machine key's token: the console is for people. Machine keys
    /// call the door themselves.
    PersonOnly,
    /// A call to the identity service at `url` failed or was refused
    /// (`crate::identity::IdentityClient`): the shared door client's one
    /// error, kept whole. Its `presence_required` is turned into
    /// [`ConsoleError::StepUpNeeded`] where it is met.
    Identity {
        url: String,
        error: crate::door::DoorError,
    },
    /// Nothing has been applied to the deployment (`DoorAs::app_is_served`).
    NoProgram,
    /// A call to the supervisor's socket failed or was refused
    /// (`crate::runtime`): it did not answer, refused the call, or a
    /// setting is wrong. `check-config` refusals and rollbacks are
    /// [`ConsoleError::SettingsRefused`] and [`ConsoleError::RolledBack`].
    Supervisor(ordo_supervisor::SupervisorError),
    /// Work handed to a blocking thread did not come back.
    Internal(String),
}

impl ConsoleError {
    /// A setting refusal with no cause.
    pub fn setting(
        setting: &'static str,
        problem: impl Into<String>,
        fix: impl Into<String>,
    ) -> ConsoleError {
        ConsoleError::Setting {
            setting,
            problem: problem.into(),
            fix: fix.into(),
            cause: None,
        }
    }

    /// A setting refusal, keeping what caused it.
    pub fn setting_caused(
        setting: &'static str,
        problem: impl Into<String>,
        fix: impl Into<String>,
        cause: impl std::error::Error + Send + Sync + 'static,
    ) -> ConsoleError {
        ConsoleError::Setting {
            setting,
            problem: problem.into(),
            fix: fix.into(),
            cause: Some(Box::new(cause)),
        }
    }

    /// What a caller can do about it, read from the cause's type.
    pub fn class(&self) -> FaultClass {
        match self {
            ConsoleError::Store(e) => e.class(),
            ConsoleError::Internal(_) => FaultClass::Broken,
            ConsoleError::Door(e) => e.class(),
            ConsoleError::Identity { error, .. } if error.retryable() => FaultClass::Retryable,
            ConsoleError::Identity { error, .. } if error.door_code().is_some() => {
                FaultClass::Refused
            }
            ConsoleError::Identity { .. } => FaultClass::Broken,
            ConsoleError::Supervisor(e) => match e.kind() {
                ordo_supervisor::Kind::Unavailable => FaultClass::Retryable,
                ordo_supervisor::Kind::Internal => FaultClass::Broken,
                _ => FaultClass::Refused,
            },
            ConsoleError::Setting { .. } => FaultClass::Refused,
            _ => FaultClass::Refused,
        }
    }

    /// The setting a fixable refusal names, if it names one.
    pub fn setting_name(&self) -> Option<&'static str> {
        match self {
            ConsoleError::Setting { setting, .. } => Some(setting),
            ConsoleError::DoorOnly => Some(crate::config::SUPERVISOR_SOCKET_ENV),
            ConsoleError::Supervisor(e) => e.setting_name(),
            ConsoleError::Door(crate::door::DoorError::Tls { .. }) => {
                Some(crate::config::DOOR_URL_ENV)
            }
            ConsoleError::TokenRefused(e) => token_setting(e),
            ConsoleError::Identity { error, .. } if error.door_code().is_none() => {
                Some(crate::identity::URL_ENV)
            }
            _ => None,
        }
    }

    /// The setting that holds a call's time or an answer's size, when the
    /// call hit one of the console's own limits.
    pub fn limit_setting(&self) -> Option<&str> {
        match self {
            ConsoleError::Door(e) | ConsoleError::Identity { error: e, .. }
                if matches!(
                    e,
                    crate::door::DoorError::TimedOut { .. }
                        | crate::door::DoorError::TooLarge { .. }
                ) =>
            {
                e.setting()
            }
            _ => None,
        }
    }

    /// The one word a page or a script decides by.
    pub fn code(&self) -> &'static str {
        match self {
            ConsoleError::Setting { .. } => "setting_refused",
            ConsoleError::Store(e) => match e.class() {
                FaultClass::Busy => "server_busy",
                FaultClass::Retryable => "try_again",
                _ => "console_database_unavailable",
            },
            ConsoleError::NotSignedIn => "not_signed_in",
            ConsoleError::StepUpNeeded { .. } => "step_up_required",
            ConsoleError::UnknownDeployment(_) => "unknown_deployment",
            ConsoleError::BadRequest(_) => "bad_request",
            ConsoleError::OriginRefused => "origin_refused",
            ConsoleError::DoorOnly => "door_only",
            ConsoleError::SettingsRefused { .. } => "settings_refused",
            ConsoleError::RolledBack { .. } => "apply_rolled_back",
            ConsoleError::UnknownRevision(_) => "unknown_revision",
            ConsoleError::Door(e) if e.not_answering() => "deployment_not_answering",
            ConsoleError::Door(crate::door::DoorError::Busy { .. }) => "deployment_busy",
            ConsoleError::Door(crate::door::DoorError::Refused { .. }) => "deployment_refused",
            ConsoleError::Door(_) => "deployment_failed",
            ConsoleError::TokenRefused(_) => "token_refused",
            ConsoleError::PersonOnly => "person_only",
            ConsoleError::NoProgram => "no_program",
            ConsoleError::Identity { error, .. } if error.door_code().is_some() => {
                "identity_refused"
            }
            ConsoleError::Identity { .. } => "identity_service_not_answering",
            ConsoleError::Supervisor(e) => match e.kind() {
                ordo_supervisor::Kind::Unavailable => "supervisor_not_answering",
                ordo_supervisor::Kind::NotAllowed => "not_allowed",
                ordo_supervisor::Kind::Setting => "setting_refused",
                _ => "supervisor_failed",
            },
            ConsoleError::Internal(_) => "internal",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            ConsoleError::Store(_) => match self.class() {
                FaultClass::Busy | FaultClass::Retryable => StatusCode::SERVICE_UNAVAILABLE,
                FaultClass::Refused => StatusCode::BAD_REQUEST,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            },
            ConsoleError::Setting { .. } | ConsoleError::Internal(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
            ConsoleError::NotSignedIn | ConsoleError::TokenRefused(_) => StatusCode::UNAUTHORIZED,
            ConsoleError::PersonOnly
            | ConsoleError::StepUpNeeded { .. }
            | ConsoleError::OriginRefused => StatusCode::FORBIDDEN,
            ConsoleError::DoorOnly | ConsoleError::NoProgram => StatusCode::CONFLICT,
            ConsoleError::SettingsRefused { .. } | ConsoleError::RolledBack { .. } => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            ConsoleError::UnknownDeployment(_) | ConsoleError::UnknownRevision(_) => {
                StatusCode::NOT_FOUND
            }
            ConsoleError::BadRequest(_) => StatusCode::BAD_REQUEST,
            ConsoleError::Door(e) => match e.class() {
                FaultClass::Busy | FaultClass::Retryable => StatusCode::SERVICE_UNAVAILABLE,
                FaultClass::Refused => StatusCode::FORBIDDEN,
                _ => StatusCode::BAD_GATEWAY,
            },
            ConsoleError::Identity { error, .. } if error.door_code().is_some() => {
                match error.status().unwrap_or(502) {
                    400 => StatusCode::BAD_REQUEST,
                    404 => StatusCode::NOT_FOUND,
                    409 => StatusCode::CONFLICT,
                    429 => StatusCode::TOO_MANY_REQUESTS,
                    s if s >= 500 => StatusCode::BAD_GATEWAY,
                    _ => StatusCode::FORBIDDEN,
                }
            }
            ConsoleError::Identity { error, .. } if error.retryable() => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            ConsoleError::Supervisor(e) => match e.kind() {
                ordo_supervisor::Kind::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
                ordo_supervisor::Kind::NotAllowed => StatusCode::FORBIDDEN,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            },
            ConsoleError::Identity { .. } => StatusCode::BAD_GATEWAY,
        }
    }
}

impl fmt::Display for ConsoleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConsoleError::Setting {
                setting,
                problem,
                fix,
                ..
            } => write!(f, "{setting}: {problem}. {fix}"),
            ConsoleError::Store(e) => write!(f, "the console's database: {e}"),
            ConsoleError::NotSignedIn => f.write_str("sign in to the console first"),
            ConsoleError::StepUpNeeded { window_secs } => write!(
                f,
                "this needs a passkey touch in the last {window_secs} seconds; touch your \
                 passkey and try again"
            ),
            ConsoleError::NoProgram => f.write_str(
                "No program has been applied to this deployment yet. The deployment owner \
                 applies one with `ordo apply <dir> --host <h>` (docs/first-deployment.md), \
                 and then this page reads it",
            ),
            ConsoleError::UnknownDeployment(h) => {
                write!(f, "this console manages no deployment named `{h}`")
            }
            ConsoleError::BadRequest(why) => write!(f, "bad request: {why}"),
            ConsoleError::OriginRefused => f.write_str(
                "a console write must come from the console's own page (its Origin header)",
            ),
            ConsoleError::DoorOnly => write!(
                f,
                "this console runs in door-only mode and cannot start, stop or change the \
                 deployment: {} is not set. Run the one image `ordo`, whose supervisor sets \
                 it, or change the deployment's settings on your own platform",
                crate::config::SUPERVISOR_SOCKET_ENV
            ),
            ConsoleError::SettingsRefused { revision, output } => write!(
                f,
                "revision {revision} was refused by `ordo-host check-config`, and nothing \
                 running was touched: {output}"
            ),
            ConsoleError::RolledBack { revision, to, why } => write!(
                f,
                "revision {revision} did not come up ({why}); revision {to} is running again"
            ),
            ConsoleError::UnknownRevision(n) => write!(f, "there is no runtime revision {n}"),
            ConsoleError::Door(e) => e.fmt(f),
            ConsoleError::TokenRefused(e) => token_refusal(f, e),
            ConsoleError::PersonOnly => f.write_str(
                "only a person signed in at the identity service can use the console; a \
                 machine key calls the deployment's door itself, and a break-glass token is \
                 for the `ordo` CLI on the host",
            ),
            ConsoleError::Identity { url, error } => ordo_identity_keys::describe(f, url, error),
            ConsoleError::Supervisor(e) => write!(f, "the supervisor: {e}"),
            ConsoleError::Internal(why) => write!(f, "internal: {why}"),
        }
    }
}

/// The setting a token refusal points at, when the deployment owner can
/// fix it by changing one.
fn token_setting(
    e: &ordo_identity::deployment_token::DeploymentTokenError,
) -> Option<&'static str> {
    use ordo_identity::deployment_token::DeploymentTokenError as T;
    match e {
        T::WrongIssuer => Some(crate::identity::ISSUER_ENV),
        T::WrongAudience => Some(crate::config::DEPLOYMENT_ENV),
        T::Unverifiable(j) if j.0 == "no-keys" => Some(crate::identity::URL_ENV),
        _ => None,
    }
}

fn token_refusal(
    f: &mut fmt::Formatter<'_>,
    e: &ordo_identity::deployment_token::DeploymentTokenError,
) -> fmt::Result {
    use ordo_identity::deployment_token::DeploymentTokenError as T;
    match e {
        T::Expired => f.write_str("your sign-in token has expired; the page asks for a new one"),
        T::WrongIssuer => write!(
            f,
            "the token was issued by another identity service than the one this console \
             trusts; set {} to the identity service's public origin, the value it has",
            crate::identity::ISSUER_ENV
        ),
        T::WrongAudience => write!(
            f,
            "the token is for another deployment; set {} on the identity service to this \
             console's handle, {}",
            crate::identity::DEPLOYMENT_ENV,
            crate::config::DEPLOYMENT_ENV
        ),
        T::Unverifiable(j) if j.0 == "no-keys" => write!(
            f,
            "the console holds no keys from the identity service yet; check that it runs \
             and that {} names it",
            crate::identity::URL_ENV
        ),
        other => write!(f, "the token was refused ({}); sign in again", other.word()),
    }
}

impl std::error::Error for ConsoleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ConsoleError::Store(e) => Some(e),
            ConsoleError::Door(e) => Some(e),
            ConsoleError::TokenRefused(e) => Some(e),
            ConsoleError::Identity { error, .. } => Some(error),
            ConsoleError::Supervisor(e) => Some(e),
            ConsoleError::Setting { cause, .. } => cause
                .as_deref()
                .map(|c| c as &(dyn std::error::Error + 'static)),
            _ => None,
        }
    }
}

impl From<ordo_identity_keys::KeySetError> for ConsoleError {
    fn from(e: ordo_identity_keys::KeySetError) -> ConsoleError {
        match e {
            ordo_identity_keys::KeySetError::Service { url, error } => {
                ConsoleError::Identity { url, error }
            }
            // The console keeps the set in memory only, so nothing is stored.
            e @ ordo_identity_keys::KeySetError::Store(_) => ConsoleError::Internal(e.to_string()),
        }
    }
}

impl From<PoolError> for ConsoleError {
    fn from(e: PoolError) -> ConsoleError {
        ConsoleError::Store(e)
    }
}

/// The edge: the one place a [`ConsoleError`] becomes a status and a body.
///
/// The body is `{"error", "message", "retry"}`, plus `"setting"` when the
/// refusal names one. A broken store's text stays in the log: a statement
/// can name a table, and the page has no use for it.
impl IntoResponse for ConsoleError {
    fn into_response(self) -> Response {
        let status = self.status();
        let message = match &self {
            ConsoleError::Store(_) if !self.class().may_retry() => {
                eprintln!("ordo-console: {self}");
                "the console's database did not answer; the console's log has the cause".to_string()
            }
            ConsoleError::Internal(_) => {
                eprintln!("ordo-console: {self}");
                "the console failed; its log has the cause".to_string()
            }
            _ => self.to_string(),
        };
        let mut body = serde_json::json!({
            "error": self.code(),
            "message": message,
            "retry": self.class().may_retry(),
        });
        // The console's own limit on a call (its time, an answer's size)
        // is named by the client that hit it, and is the one to change.
        if let Some(setting) = self.limit_setting().or(self.setting_name()) {
            body["setting"] = serde_json::Value::String(setting.to_string());
        }
        if let Some(code) = match &self {
            ConsoleError::Door(e) => e.door_code(),
            _ => None,
        } {
            body["doorError"] = serde_json::Value::String(code.to_string());
        }
        if let ConsoleError::Identity { error, .. } = &self {
            if let Some(code) = error.door_code() {
                body["identityError"] = serde_json::Value::String(code.to_string());
            }
            // The setting the service's own refusal names, beside the
            // console's `setting`, which names the console's.
            if let Some(setting) = error.setting().filter(|_| error.answered()) {
                body["identitySetting"] = serde_json::Value::String(setting.to_string());
            }
        }
        if let ConsoleError::StepUpNeeded { window_secs } = &self {
            body["windowSecs"] = serde_json::json!(window_secs);
        }
        match &self {
            ConsoleError::SettingsRefused { revision, .. } => {
                body["revision"] = serde_json::json!(revision);
            }
            ConsoleError::RolledBack { revision, to, .. } => {
                body["revision"] = serde_json::json!(revision);
                body["rolledBackTo"] = serde_json::json!(to);
            }
            _ => {}
        }
        (status, axum::Json(body)).into_response()
    }
}
