//! The identity service's one typed error, and the one place it becomes an
//! HTTP answer (AGENTS.md rule 9).
//!
//! Every failure is an [`IdentityError`]. It keeps its cause (the database
//! client's [`PoolError`], the passkey provider's [`AuthError`], an I/O
//! error), says what a caller can do through [`IdentityError::class`], read
//! from the cause's type and never from its words, and, when the deployment
//! owner can fix it, names the setting ([`IdentityError::setting_name`]).
//!
//! [`IntoResponse`] below is the only place a status and the error body are
//! chosen.

use std::fmt;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ordo_fault::FaultClass;
use ordo_identity::deployment_token::DeploymentTokenError;
use ordo_identity::AuthError;
use ordo_pool::PoolError;

use crate::config::{
    CLIENT_ORIGINS_ENV, DEPLOYMENT_ENV, KEY_MAX_AGE_SECS_ENV, SESSION_IDLE_ENV, SESSION_MAX_ENV,
};

/// The cause a setting refusal keeps.
pub type Cause = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Why a session no longer answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEnd {
    /// Unused for longer than `ORDO_IDENTITY_SESSION_IDLE_HOURS`.
    Idle { limit_hours: u64 },
    /// Older than `ORDO_IDENTITY_SESSION_MAX_HOURS`.
    Absolute { limit_hours: u64 },
    /// Ended on purpose: signed out, or the person's access ended.
    Ended,
}

impl SessionEnd {
    /// The word stored as the session's `ended_why`.
    pub fn why(self) -> &'static str {
        match self {
            SessionEnd::Idle { .. } => "idle",
            SessionEnd::Absolute { .. } => "max",
            SessionEnd::Ended => "ended",
        }
    }
}

/// Every way a call to the identity service, or its boot, can fail.
#[derive(Debug)]
#[non_exhaustive]
pub enum IdentityError {
    /// A setting is missing or wrong. `fix` says what to set it to.
    Setting {
        setting: &'static str,
        problem: String,
        fix: String,
        cause: Option<Cause>,
    },
    /// The service's own database did not answer as asked.
    Store(PoolError),
    /// A passkey ceremony was refused or could not be completed.
    Passkey(AuthError),
    /// No session, or one this service does not know.
    NotSignedIn,
    /// The session existed and has ended.
    SessionEnded(SessionEnd),
    /// A bearer token this service did not issue, or no longer accepts.
    TokenRefused(DeploymentTokenError),
    /// A token was asked for another deployment's audience.
    WrongAudience { asked: String, serves: String },
    /// A browser call from a page this service does not serve.
    OriginRefused,
    /// A browser call only the service's own page, or a page of its own
    /// deployment, may make: it names what was asked.
    OwnPageOnly(&'static str),
    /// An invite link, a recovery code or a CLI code that is unknown,
    /// expired, spent or revoked. One answer for all, so a guess learns
    /// nothing; the audit log has the reason.
    CodeRefused,
    /// A machine key sign-in that did not verify: unknown key, ended key,
    /// stale or foreign challenge, bad signature. One answer for all.
    MachineRefused,
    /// Too many tries of one kind on this node; try again after this many
    /// seconds.
    Throttled { retry_after_secs: u64 },
    /// A recovery code signed this session in: it may only enrol a passkey
    /// until it has.
    MustEnrolPasskey,
    /// This write needs a passkey touch within the window.
    TouchNeeded { window_secs: u64 },
    /// Ending this person would leave the deployment with no admin.
    LastAdmin,
    /// No live person with that id.
    UnknownPerson,
    /// No invite with that id that can still be revoked.
    UnknownInvite,
    /// No live machine key with that id.
    UnknownMachineKey,
    /// The signed-in person holds no passkey with that id.
    UnknownPasskey,
    /// Removing this passkey would leave the person with none.
    LastPasskey,
    /// A live machine key already has that name.
    NameTaken(String),
    /// A machine key asked to make a key its minting grant does not cover.
    /// Says what the deployment owner gives.
    MintRefused(String),
    /// A machine key lacks the grant this act needs. Names the grant and
    /// what the key holds.
    GrantNeeded {
        grant: &'static str,
        holds: Vec<String>,
    },
    /// The person holds no membership of the deployment a token was asked
    /// for. Names the handle.
    NotAMember(String),
    /// A person holds an app membership of this deployment, made by open
    /// sign-up, and asked for its token, which is an admin's. Names the
    /// handle.
    AppMemberOnly(String),
    /// Open sign-up was asked of a deployment that takes people by
    /// invite. Names the handle.
    InviteOnly(String),
    /// The service's own deployment takes people by invite only, so its
    /// sign-up mode cannot be set. Names the handle.
    HomeInviteOnly(String),
    /// No live registered deployment has that handle.
    UnknownDeployment(String),
    /// A live deployment already has that handle.
    DeploymentTaken(String),
    /// An ended deployment still has live members, so registering it again
    /// would bring them back under new origins.
    DeploymentHasMembers { handle: String, live: u64 },
    /// A sign-in asked to send the browser back somewhere the deployment
    /// does not list.
    ReturnRefused,
    /// This act is the service's own: a token for a registered deployment
    /// may not do it. Names the act and the service's handle.
    HomeOnly { act: &'static str, home: String },
    /// The audit log or one of its checkpoints does not check out.
    AuditBroken(crate::audit::AuditBreak),
    /// OIDC: `client_id` is not a live deployment registered here. Names
    /// it. Shown on the service's page, never sent back to a redirect.
    UnknownClient(String),
    /// OIDC: `redirect_uri` is not one of that deployment's return URLs.
    /// Shown on the service's page, never followed.
    RedirectRefused { client: String },
    /// OIDC: an authorization request the app's sign-in can be told about:
    /// `error` is the RFC 6749 word sent back with the browser.
    AuthorizeRefused { error: &'static str, why: String },
    /// OIDC: a code that is unknown, spent, expired, for another client or
    /// redirect, with the wrong PKCE verifier, or whose person is no
    /// longer a member. One answer for all; the app starts sign-in again.
    GrantRefused,
    /// OIDC: the token request sent a client secret. This service's
    /// clients are public (PKCE only).
    ClientSecretRefused,
    /// OIDC: a `grant_type` this service does not serve.
    UnsupportedGrant(String),
    /// Federation (`crate::exchange`): the grantee did not prove itself.
    /// Its client assertion is missing, malformed, expired, too long-lived,
    /// for another audience, spent before, or not signed by the grantee
    /// key registered for it; or it has none registered. One answer for
    /// all, naming the client the request claimed.
    ClientAssertionRefused(String),
    /// A token for a registered deployment tried to replace or remove the
    /// grantee key the service already holds for it. Only a rotation
    /// signed with that key, or the service's own admin, does (G9).
    GranteeKeyHeld { handle: String, home: String },
    /// A key rotation statement did not check out: not signed with the key
    /// registered now, for another deployment or service, expired, spent
    /// before, or naming another key than the body. Says which.
    KeyRotationRefused { handle: String, why: &'static str },
    /// Federation: the person's token is not one this grantee may
    /// exchange: unknown, expired, foreign, not an ID token, issued to
    /// another client, or its person is no longer a member, or has not
    /// signed in to the grantee themselves. One answer.
    SubjectRefused,
    /// Federation: `audience` is not a live deployment registered here
    /// that the grantee may call. RFC 8693's `invalid_target`.
    TargetRefused(String),
    /// The request body or a field in it is malformed.
    BadRequest(String),
    /// This replica has not read its signing keys from the database for
    /// longer than `ORDO_IDENTITY_KEY_MAX_AGE_SECS`, so one it holds may be
    /// retired: it publishes and signs nothing until it reads them.
    KeysNotRead { age_secs: u64, limit_secs: u64 },
    /// Something that should not happen; the log has the detail.
    Internal(String),
}

impl IdentityError {
    /// A setting refusal with no cause.
    pub fn setting(
        setting: &'static str,
        problem: impl Into<String>,
        fix: impl Into<String>,
    ) -> IdentityError {
        IdentityError::Setting {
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
    ) -> IdentityError {
        IdentityError::Setting {
            setting,
            problem: problem.into(),
            fix: fix.into(),
            cause: Some(Box::new(cause)),
        }
    }

    /// What a caller can do about it, read from the cause's type.
    pub fn class(&self) -> FaultClass {
        match self {
            IdentityError::Store(e) => e.class(),
            IdentityError::Passkey(AuthError::StoreUnavailable(e)) => e.class(),
            IdentityError::Throttled { .. } | IdentityError::KeysNotRead { .. } => FaultClass::Busy,
            IdentityError::Internal(_) => FaultClass::Broken,
            _ => FaultClass::Refused,
        }
    }

    /// The setting a fixable refusal names, if it names one.
    pub fn setting_name(&self) -> Option<&'static str> {
        match self {
            IdentityError::Setting { setting, .. } => Some(setting),
            IdentityError::SessionEnded(SessionEnd::Idle { .. }) => Some(SESSION_IDLE_ENV),
            IdentityError::SessionEnded(SessionEnd::Absolute { .. }) => Some(SESSION_MAX_ENV),
            IdentityError::WrongAudience { .. } => Some(DEPLOYMENT_ENV),
            IdentityError::OriginRefused => Some(CLIENT_ORIGINS_ENV),
            IdentityError::KeysNotRead { .. } => Some(KEY_MAX_AGE_SECS_ENV),
            _ => None,
        }
    }

    /// The one word a page or a script decides by.
    pub fn code(&self) -> &'static str {
        match self {
            IdentityError::Setting { .. } => "setting_refused",
            IdentityError::Store(e) => match e.class() {
                FaultClass::Busy => "server_busy",
                FaultClass::Retryable => "try_again",
                _ => "identity_database_unavailable",
            },
            IdentityError::Passkey(AuthError::StoreUnavailable(_)) => {
                "identity_database_unavailable"
            }
            IdentityError::Passkey(_) => "passkey_refused",
            IdentityError::NotSignedIn => "not_signed_in",
            IdentityError::SessionEnded(_) => "session_ended",
            IdentityError::TokenRefused(_) => "token_refused",
            IdentityError::WrongAudience { .. } => "wrong_audience",
            IdentityError::OriginRefused | IdentityError::OwnPageOnly(_) => "origin_refused",
            IdentityError::CodeRefused => "code_refused",
            IdentityError::MachineRefused => "machine_refused",
            IdentityError::Throttled { .. } => "too_many_attempts",
            IdentityError::MustEnrolPasskey => "enrol_a_new_passkey",
            IdentityError::TouchNeeded { .. } => "presence_required",
            IdentityError::LastAdmin => "last_admin",
            IdentityError::UnknownPerson => "unknown_person",
            IdentityError::UnknownInvite => "unknown_invite",
            IdentityError::UnknownMachineKey => "unknown_machine_key",
            IdentityError::UnknownPasskey => "unknown_passkey",
            IdentityError::LastPasskey => "last_passkey",
            IdentityError::NameTaken(_) => "name_taken",
            IdentityError::MintRefused(_) => "mint_refused",
            IdentityError::GrantNeeded { .. } => "grant_needed",
            IdentityError::NotAMember(_) => "not_a_member",
            IdentityError::AppMemberOnly(_) => "app_member_only",
            IdentityError::InviteOnly(_) => "invite_only",
            IdentityError::HomeInviteOnly(_) => "home_invite_only",
            IdentityError::UnknownDeployment(_) => "unknown_deployment",
            IdentityError::DeploymentTaken(_) => "deployment_taken",
            IdentityError::DeploymentHasMembers { .. } => "deployment_has_members",
            IdentityError::ReturnRefused => "return_refused",
            IdentityError::HomeOnly { .. } => "home_only",
            IdentityError::AuditBroken(_) => "audit_broken",
            IdentityError::UnknownClient(_) | IdentityError::ClientSecretRefused => {
                "invalid_client"
            }
            IdentityError::RedirectRefused { .. } => "invalid_redirect_uri",
            IdentityError::AuthorizeRefused { error, .. } => error,
            IdentityError::GrantRefused => "invalid_grant",
            IdentityError::UnsupportedGrant(_) => "unsupported_grant_type",
            IdentityError::ClientAssertionRefused(_) => "invalid_client",
            // The code keeps the earlier word "consumer" (renamed "grantee"
            // 2026-12-12): a caller of this API may match on it.
            IdentityError::GranteeKeyHeld { .. } => "consumer_key_held",
            IdentityError::KeyRotationRefused { .. } => "key_rotation_refused",
            IdentityError::SubjectRefused => "invalid_grant",
            IdentityError::TargetRefused(_) => "invalid_target",
            IdentityError::BadRequest(_) => "bad_request",
            IdentityError::KeysNotRead { .. } => "signing_keys_not_read",
            IdentityError::Internal(_) => "internal",
        }
    }

    pub(crate) fn status(&self) -> StatusCode {
        match self {
            IdentityError::Store(_) | IdentityError::Passkey(AuthError::StoreUnavailable(_)) => {
                match self.class() {
                    FaultClass::Busy | FaultClass::Retryable => StatusCode::SERVICE_UNAVAILABLE,
                    _ => StatusCode::INTERNAL_SERVER_ERROR,
                }
            }
            IdentityError::Setting { .. }
            | IdentityError::Internal(_)
            | IdentityError::AuditBroken(_) => StatusCode::INTERNAL_SERVER_ERROR,
            IdentityError::Passkey(_)
            | IdentityError::NotSignedIn
            | IdentityError::SessionEnded(_)
            | IdentityError::TokenRefused(_)
            | IdentityError::CodeRefused
            | IdentityError::MachineRefused => StatusCode::UNAUTHORIZED,
            IdentityError::WrongAudience { .. }
            | IdentityError::OriginRefused
            | IdentityError::OwnPageOnly(_)
            | IdentityError::MustEnrolPasskey
            | IdentityError::MintRefused(_)
            | IdentityError::GrantNeeded { .. }
            | IdentityError::NotAMember(_)
            | IdentityError::AppMemberOnly(_)
            | IdentityError::InviteOnly(_)
            | IdentityError::HomeOnly { .. }
            | IdentityError::TouchNeeded { .. } => StatusCode::FORBIDDEN,
            IdentityError::DeploymentTaken(_)
            | IdentityError::DeploymentHasMembers { .. }
            | IdentityError::HomeInviteOnly(_) => StatusCode::CONFLICT,
            IdentityError::UnknownDeployment(_) => StatusCode::NOT_FOUND,
            IdentityError::ReturnRefused => StatusCode::BAD_REQUEST,
            IdentityError::Throttled { .. } => StatusCode::TOO_MANY_REQUESTS,
            IdentityError::KeysNotRead { .. } => StatusCode::SERVICE_UNAVAILABLE,
            IdentityError::LastAdmin | IdentityError::NameTaken(_) | IdentityError::LastPasskey => {
                StatusCode::CONFLICT
            }
            IdentityError::UnknownPerson
            | IdentityError::UnknownInvite
            | IdentityError::UnknownMachineKey
            | IdentityError::UnknownPasskey => StatusCode::NOT_FOUND,
            IdentityError::BadRequest(_)
            | IdentityError::RedirectRefused { .. }
            | IdentityError::AuthorizeRefused { .. }
            | IdentityError::GrantRefused
            | IdentityError::SubjectRefused
            | IdentityError::TargetRefused(_)
            | IdentityError::UnsupportedGrant(_) => StatusCode::BAD_REQUEST,
            IdentityError::UnknownClient(_)
            | IdentityError::ClientSecretRefused
            | IdentityError::ClientAssertionRefused(_)
            | IdentityError::KeyRotationRefused { .. } => StatusCode::UNAUTHORIZED,
            IdentityError::GranteeKeyHeld { .. } => StatusCode::FORBIDDEN,
        }
    }
}

impl fmt::Display for IdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IdentityError::Setting {
                setting,
                problem,
                fix,
                ..
            } => write!(f, "{setting}: {problem}. {fix}"),
            IdentityError::Store(e) => write!(f, "the identity service's database: {e}"),
            IdentityError::Passkey(e) => write!(f, "the passkey was refused: {e}"),
            IdentityError::NotSignedIn => f.write_str("sign in to the identity service first"),
            IdentityError::SessionEnded(SessionEnd::Idle { limit_hours }) => write!(
                f,
                "the session was unused for more than {limit_hours} hours; sign in again, or \
                 raise {SESSION_IDLE_ENV} to keep idle sessions longer"
            ),
            IdentityError::SessionEnded(SessionEnd::Absolute { limit_hours }) => write!(
                f,
                "the session is older than {limit_hours} hours; sign in again, or raise \
                 {SESSION_MAX_ENV} to keep sessions longer"
            ),
            IdentityError::SessionEnded(SessionEnd::Ended) => {
                f.write_str("this session was ended; sign in again")
            }
            IdentityError::TokenRefused(e) => {
                write!(f, "{e}; get a new token from the identity service")
            }
            IdentityError::WrongAudience { asked, serves } => write!(
                f,
                "a token was asked for `{asked}`, and this identity service serves `{serves}` \
                 and the deployments registered with it; ask for one of those, set \
                 {DEPLOYMENT_ENV} to the deployment's handle, or register the deployment \
                 (`ordo-identity-service deployment add`)"
            ),
            IdentityError::OriginRefused => write!(
                f,
                "this page may not call the identity service; add its origin to \
                 {CLIENT_ORIGINS_ENV}"
            ),
            IdentityError::OwnPageOnly(what) => write!(
                f,
                "only the identity service's own page may {what}; open the service's page for it"
            ),
            IdentityError::CodeRefused => f.write_str("this link or code does not work"),
            IdentityError::MachineRefused => f.write_str("the machine key did not sign in"),
            IdentityError::Throttled { retry_after_secs } => {
                write!(f, "too many tries; try again in {retry_after_secs} seconds")
            }
            IdentityError::KeysNotRead {
                age_secs,
                limit_secs,
            } => write!(
                f,
                "this replica last read its signing keys from the database {age_secs} seconds \
                 ago, and {KEY_MAX_AGE_SECS_ENV} allows {limit_secs}. One it holds may be \
                 retired, so it publishes and signs nothing until it reads them again. Check \
                 that it reaches the identity database"
            ),
            IdentityError::MustEnrolPasskey => f.write_str(
                "a recovery code signed you in; enrol a new passkey before anything else",
            ),
            IdentityError::TouchNeeded { window_secs } => write!(
                f,
                "this needs a passkey touch in the last {window_secs} seconds; touch your \
                 passkey and try again"
            ),
            IdentityError::LastAdmin => f.write_str(
                "that is the deployment's last admin; invite another admin first, or use \
                 `ordo-identity-service invite --role admin` on the host (break-glass)",
            ),
            IdentityError::UnknownPerson => f.write_str("no live deployment person has that id"),
            IdentityError::UnknownInvite => f.write_str("no unspent, unrevoked invite has that id"),
            IdentityError::UnknownMachineKey => f.write_str("no live machine key has that id"),
            IdentityError::UnknownPasskey => f.write_str("you hold no passkey with that id"),
            IdentityError::LastPasskey => f.write_str(
                "that is your only passkey; add another passkey first, then remove this one",
            ),
            IdentityError::MintRefused(why) => f.write_str(why),
            IdentityError::GrantNeeded { grant, holds } => write!(
                f,
                "this machine key holds {} and this act needs the `{grant}` grant; a \
                 deployment owner makes a key whose `grants` names `{grant}`, or a person \
                 does this act",
                if holds.is_empty() {
                    "no grant".to_string()
                } else {
                    format!("`{}`", holds.join("`, `"))
                }
            ),
            IdentityError::NameTaken(name) => write!(
                f,
                "a live machine key is already named `{name}`; choose another name, or end it \
                 first"
            ),
            IdentityError::NotAMember(handle) => write!(
                f,
                "you are not a member of deployment `{handle}`; an admin of `{handle}` invites \
                 you, or the identity service's owner runs `ordo-identity-service member add \
                 {handle} <person>`"
            ),
            IdentityError::AppMemberOnly(handle) => write!(
                f,
                "you joined deployment `{handle}` by open sign-up, which gives an account and a \
                 membership and no token for the deployment, since its tokens are admin tokens; \
                 an admin of `{handle}` invites you to make you one of its admins"
            ),
            IdentityError::InviteOnly(handle) => write!(
                f,
                "deployment `{handle}` takes people by invite; ask one of its admins for an \
                 invite link, or its owner turns open sign-up on \
                 (`ordo-identity-service deployment sign-up {handle} open`)"
            ),
            IdentityError::HomeInviteOnly(handle) => write!(
                f,
                "`{handle}` is this identity service's own deployment, and it takes people by \
                 invite only; set open sign-up on a registered deployment instead"
            ),
            IdentityError::UnknownDeployment(handle) => write!(
                f,
                "no deployment `{handle}` is registered with this identity service; its owner \
                 runs `ordo-identity-service deployment add {handle} --origin <console origin>`"
            ),
            IdentityError::DeploymentTaken(handle) => write!(
                f,
                "deployment `{handle}` is already registered; end it first to change its \
                 origins (`ordo-identity-service deployment end {handle}`, which ends its \
                 memberships too), or choose another handle"
            ),
            IdentityError::DeploymentHasMembers { handle, live } => write!(
                f,
                "deployment `{handle}` was ended and still has {live} live members, who would \
                 come back under the new origins; end each first \
                 (`ordo-identity-service member end {handle} <person>`), then register it again"
            ),
            IdentityError::ReturnRefused => f.write_str(
                "that return address is not one this deployment lists; sign-in goes to the \
                 account page instead",
            ),
            IdentityError::HomeOnly { act, home } => write!(
                f,
                "{act} is done at the identity service's own deployment `{home}`, with a token \
                 for it"
            ),
            IdentityError::AuditBroken(b) => write!(f, "the audit log does not check out: {b}"),
            IdentityError::UnknownClient(client) => write!(
                f,
                "`{client}` is not a deployment registered with this identity service; set the \
                 app's ORDO_AUTH_<NAME>_CLIENT_ID to its handle, or register it \
                 (`ordo-identity-service deployment add`)"
            ),
            IdentityError::RedirectRefused { client } => write!(
                f,
                "that redirect URI is not exactly one of deployment `{client}`'s return URLs; \
                 register the app's callback, `<ORDO_PUBLIC_URL>/auth/callback/<name>`, with \
                 `--return`, exactly as the app sends it"
            ),
            IdentityError::AuthorizeRefused { why, .. } => {
                write!(f, "the sign-in request was refused: {why}")
            }
            IdentityError::GrantRefused => f.write_str(
                "this code does not work: it is unknown, used, expired, for another app, or its \
                 person is no longer a member; start sign-in again",
            ),
            IdentityError::ClientSecretRefused => f.write_str(
                "this identity service's clients are public and prove themselves with PKCE; \
                 set the app's ORDO_AUTH_<NAME>_CLIENT_AUTH=none and drop its client secret",
            ),
            IdentityError::UnsupportedGrant(g) => write!(
                f,
                "grant_type `{g}` is not served here; use `authorization_code`, \
                 `urn:ietf:params:oauth:grant-type:token-exchange` or `client_credentials`"
            ),
            IdentityError::ClientAssertionRefused(client) => write!(
                f,
                "`{client}` did not prove itself: send a client assertion signed with its \
                 grantee key with the header `typ` `ordo-client-assertion+jwt`, made just \
                 now, for this token endpoint, used once. If it has \
                 no grantee key registered, or a different one, register its public half \
                 (`ordo-identity-service deployment grantee-key {client} <key>`)"
            ),
            IdentityError::GranteeKeyHeld { handle, home } => write!(
                f,
                "`{handle}` already has a grantee key registered, and a token for it does not \
                 replace or remove it. The deployment rotates it with a statement signed by \
                 that key (`ordo peers rotate-key`); a lost key is replaced, or removed, by an \
                 admin of the identity service's own deployment `{home}` \
                 (`ordo-identity-service deployment grantee-key {handle} <key>|--none`)"
            ),
            IdentityError::KeyRotationRefused { handle, why } => write!(
                f,
                "the key rotation for `{handle}` was refused: {why}. Sign it with the grantee \
                 key registered now, not one a rotation replaced, name the new key in \
                 `granteeKey`, address it to this service's issuer, and send it once, made \
                 just now (`ordo peers rotate-key` does all of this). A deployment that lost \
                 its key has an admin of the identity service's own deployment replace it \
                 (`ordo-identity-service deployment grantee-key {handle} <key>`)"
            ),
            IdentityError::SubjectRefused => f.write_str(
                "this subject token does not work: send the person's ID token this service \
                 issued to the calling deployment, before it expires; a person who is no longer \
                 a member of it, or who has not signed in to it since becoming one, signs in \
                 to it again",
            ),
            IdentityError::TargetRefused(why) => write!(f, "this audience is refused: {why}"),
            IdentityError::BadRequest(why) => write!(f, "bad request: {why}"),
            IdentityError::Internal(why) => write!(f, "internal: {why}"),
        }
    }
}

impl std::error::Error for IdentityError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            IdentityError::Store(e) => Some(e),
            IdentityError::Passkey(e) => Some(e),
            IdentityError::TokenRefused(e) => Some(e),
            IdentityError::AuditBroken(b) => Some(b),
            IdentityError::Setting { cause, .. } => cause
                .as_deref()
                .map(|c| c as &(dyn std::error::Error + 'static)),
            _ => None,
        }
    }
}

impl From<PoolError> for IdentityError {
    fn from(e: PoolError) -> IdentityError {
        IdentityError::Store(e)
    }
}

impl From<AuthError> for IdentityError {
    fn from(e: AuthError) -> IdentityError {
        IdentityError::Passkey(e)
    }
}

/// The edge: the one place an [`IdentityError`] becomes a status and a
/// body, `{"error", "message", "retry"}`, plus `"setting"` when the refusal
/// names one, `"windowSecs"` for a touch and `"retryAfterSecs"` for a
/// throttle. A broken store's text stays in the log.
impl IntoResponse for IdentityError {
    fn into_response(self) -> Response {
        let status = self.status();
        let message = match &self {
            IdentityError::Store(_) | IdentityError::Passkey(AuthError::StoreUnavailable(_))
                if !self.class().may_retry() =>
            {
                eprintln!("ordo-identity-service: {self}");
                "the identity service's database did not answer; its log has the cause".to_string()
            }
            IdentityError::Internal(_) | IdentityError::Setting { .. } => {
                eprintln!("ordo-identity-service: {self}");
                "the identity service failed; its log has the cause".to_string()
            }
            _ => self.to_string(),
        };
        let mut body = serde_json::json!({
            "error": self.code(),
            "message": message,
            "retry": self.class().may_retry(),
        });
        if let Some(setting) = self.setting_name() {
            body["setting"] = serde_json::Value::String(setting.to_string());
        }
        match &self {
            IdentityError::TouchNeeded { window_secs } => {
                body["windowSecs"] = serde_json::json!(window_secs);
            }
            IdentityError::Throttled { retry_after_secs } => {
                body["retryAfterSecs"] = serde_json::json!(retry_after_secs);
            }
            // RFC 6749 5.2: an OAuth client reads `error_description`.
            IdentityError::UnknownClient(_)
            | IdentityError::ClientSecretRefused
            | IdentityError::GrantRefused
            | IdentityError::UnsupportedGrant(_)
            | IdentityError::ClientAssertionRefused(_)
            | IdentityError::SubjectRefused
            | IdentityError::TargetRefused(_)
            | IdentityError::AuthorizeRefused { .. } => {
                body["error_description"] = body["message"].clone();
            }
            _ => {}
        }
        (status, axum::Json(body)).into_response()
    }
}
