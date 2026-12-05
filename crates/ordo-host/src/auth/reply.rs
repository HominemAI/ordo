//! The answers every `/auth` route gives the same way: the one refusal, the
//! unconfigured answer, the slowdown, the presence refusal, the stream's
//! words for a failed ceremony or session, and the request's bearer token.
//!
//! A leaf: it names no route and no other part of `auth`, so a handler that
//! needs one of these does not reach the router.

use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use ordo_api::{EdgeCode, EdgeError};
use ordo_signin::store_failure::StoreFailure;

/// The two ways to give a touch, for every `presence_required` refusal: a
/// passkey, or, for a person with no passkey, a fresh sign-in (owner,
/// 2026-11-05, `how-a-person-without-a-passkey`).
pub const PRESENCE_WAYS: &str = "Touch a passkey: POST /auth/step-up/begin, then \
     POST /auth/step-up. With no passkey, sign in again: POST /auth/complete with \
     \"reauth\": true, then POST /auth/step-up with the handle in the x-reauth header";

/// The `403 presence_required` an `/auth/*` route answers when `what` needs
/// a touch the session does not hold. Says both ways to give one.
pub(crate) fn presence_refusal(what: &str) -> Response {
    EdgeError::new(
        EdgeCode::PresenceRequired,
        format!("{what} needs a fresh touch. {PRESENCE_WAYS}"),
    )
    .into_response()
}

/// The word the stream carries for a session error.
pub(super) fn session_error_reason(e: &ordo_identity::SessionError) -> &'static str {
    match e {
        ordo_identity::SessionError::PresenceForAnotherPrincipal { .. } => {
            "passkey-of-another-principal"
        }
        ordo_identity::SessionError::PresenceNotDelegable { .. } => "presence-not-delegable",
        ordo_identity::SessionError::MethodCannotProvePresence { .. } => {
            "method-cannot-prove-presence"
        }
        ordo_identity::SessionError::AccountDeleted { .. } => "identity-deleted",
        ordo_identity::SessionError::PasskeyHeld { .. } => "passkey-held",
        ordo_identity::SessionError::StoreUnavailable(_) => "directory-unavailable",
        _ => "session-refused",
    }
}

/// The word the stream carries for a failed ceremony. A fixed vocabulary:
/// nothing the caller sent is copied into it.
pub(super) fn auth_error_reason(e: &ordo_identity::AuthError) -> &'static str {
    use ordo_identity::AuthError as E;
    match e {
        E::UnknownChallenge(_) => "unknown-challenge",
        E::BadCredentials => "bad-credentials",
        E::StateMismatch(_) => "state-mismatch",
        E::NonceMismatch => "nonce-mismatch",
        E::EmptyAuthorizationCode => "empty-authorization-code",
        E::MissingSubject => "missing-subject",
        E::MethodMismatch { .. } => "method-mismatch",
        E::WebAuthn(_) => "webauthn-refused",
        E::CredentialAlreadyEnrolled => "credential-already-enrolled",
        E::StoreUnavailable(_) => "credential-store-unavailable",
        E::UpstreamUnavailable(_) => "identity-provider-unavailable",
        E::UpstreamRefused(why) => why,
        E::TooManyPending { .. } => "too-many-pending",
        E::ReturnNotAllowed => {
            "return-not-allowed: add the return origin to ORDO_AUTH_RETURN_URLS (any path on a listed origin is allowed)"
        }
        _ => "ceremony-failed",
    }
}

/// The one refusal. See the module doc for why there is only one.
pub(super) fn refused() -> Response {
    EdgeError::new(EdgeCode::AuthenticationFailed, "that did not authenticate").into_response()
}

/// A ceremony's error as the route answers it: a store that did not answer
/// is its [`StoreFailure`] (busy or unavailable), anything else is the one
/// refusal.
pub(super) fn ceremony_refusal(e: &ordo_identity::AuthError) -> Response {
    match StoreFailure::from_auth(e) {
        Some(f) => f.into_response(),
        None => refused(),
    }
}

/// The slowdown's answer ([`crate::guess_limits`]): `429
/// too_many_attempts` with `Retry-After`, naming the setting that changes
/// it. The same for an account that exists and one that does not.
pub(crate) fn throttled(what: &str, retry_after: u64, setting: &'static str) -> Response {
    let retry_after = retry_after.max(1);
    EdgeError::new(
        EdgeCode::TooManyAttempts,
        format!(
            "too many wrong passwords for {what} in a row: try again in {retry_after} seconds. \
             The wait is set with {setting}"
        ),
    )
    .with("retry_after", retry_after)
    .with("setting", setting)
    .retry_after(retry_after)
    .into_response()
}

pub(super) fn unconfigured() -> Response {
    EdgeError::new(
        EdgeCode::AuthUnconfigured,
        "this deployment has no authentication provider wired",
    )
    .into_response()
}

/// Add a `Set-Cookie` to a response, when there is one.
pub(crate) fn with_cookie(mut response: Response, cookie: Option<String>) -> Response {
    if let Some(c) = cookie.and_then(|c| axum::http::HeaderValue::from_str(&c).ok()) {
        response
            .headers_mut()
            .append(axum::http::header::SET_COOKIE, c);
    }
    response
}

/// The deny list could not be written. Distinct from a refusal on purpose,
/// and it discloses nothing: it does not depend on the token.
pub(super) fn store_unavailable() -> Response {
    EdgeError::new(
        EdgeCode::SessionStoreUnavailable,
        "the logout could not be recorded; this session is still live",
    )
    .into_response()
}

/// The bearer token on a request, if there is one.
pub(super) fn bearer(headers: &axum::http::HeaderMap) -> Option<String> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string)
}

/// `303` to `return_to` with one parameter added. `no-store`, and no
/// referrer, so the handoff code does not travel on from the page it lands
/// on.
pub(super) fn back_to(return_to: &str, key: &str, value: &str) -> Response {
    let joiner = if return_to.contains('?') { '&' } else { '?' };
    let location = format!(
        "{return_to}{joiner}{key}={}",
        ordo_identity::federation::percent(value)
    );
    (
        StatusCode::SEE_OTHER,
        [
            (header::LOCATION, location),
            (header::CACHE_CONTROL, "no-store".to_string()),
            (header::REFERRER_POLICY, "no-referrer".to_string()),
        ],
    )
        .into_response()
}
