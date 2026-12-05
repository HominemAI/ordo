//! The session a bearer token proves, checked before a step-up or any route
//! that needs a live person's session.
//!
//! A leaf: it names the state and the shared answers, and no route.

use axum::response::Response;
use ordo_identity::Timestamp;

use super::reply::{bearer, refused, unconfigured};
use super::state::AuthState;

/// What a step-up needs from the bearer token before any ceremony runs: it
/// verifies, it names a session, that session has not been ended, and it is
/// neither a capability nor a delegation (presence is not delegable). The
/// revocation list is consulted first, as `refresh` does, so a logged-out
/// session cannot step up.
pub(super) fn step_up_claims(
    auth: &AuthState,
    headers: &axum::http::HeaderMap,
    op: &str,
    now: Timestamp,
) -> Result<ordo_identity::TokenClaims, Box<Response>> {
    let Some(bearer) = bearer(headers) else {
        auth.record_refusal(op, "no-token", now);
        return Err(Box::new(refused()));
    };
    let Ok(claims) = ordo_identity::verify(&auth.token_key, &bearer, now) else {
        auth.record_refusal(op, "token-unverified", now);
        return Err(Box::new(refused()));
    };
    if claims.capability.is_some() || claims.delegation.is_some() {
        auth.record_refusal_of(&claims.principal, op, "presence-not-delegable", now);
        return Err(Box::new(refused()));
    }
    let Some(session) = claims.session.as_ref() else {
        auth.record_refusal_of(&claims.principal, op, "not-a-session", now);
        return Err(Box::new(refused()));
    };
    let Some(revocations) = auth.revocations.as_ref() else {
        return Err(Box::new(unconfigured()));
    };
    if revocations.is_revoked(&session.id)
        || revocations.principal_ended(&claims.principal, session.started_at)
    {
        auth.record_refusal_of(&claims.principal, op, "session-ended", now);
        return Err(Box::new(refused()));
    }
    Ok(claims)
}

/// Whether the session holds presence proved inside the step-up window: a
/// passkey's, or a fresh sign-in's for a person with no passkey
/// (`second_step::step_up_by_reauth`). A quarantined passkey's session holds
/// none.
pub(super) fn fresh_presence(claims: &ordo_identity::TokenClaims, now: Timestamp) -> bool {
    claims.user_presence_at.is_some_and(|p| {
        now.0
            .checked_sub(p.0)
            .is_some_and(|age| age <= ordo_identity::access::DEFAULT_STEP_UP_MAX_AGE_SECS)
    })
}
