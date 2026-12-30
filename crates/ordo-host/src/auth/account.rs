//! Deleting one's own account: `POST /auth/account/delete` (checklist 27aq
//! R6, `plan-member-release.md` §5, owner rulings of 2026-10-05).
//!
//! # Why a route and not an op
//!
//! An op is bound to a tenant. The account is the deployment's directory,
//! and the person's own routes live under `/auth`.
//!
//! # What it asks for, in order
//!
//! 1. The bearer token is a live session's, not a capability or a delegation.
//! 2. Fresh presence (a passkey step-up), and `{"confirm": "<principal id>"}`.
//! 3. **No membership remains.** The person holds no seat in any tenant, as a
//!    member or a guest, and no tenant of their own. Otherwise the answer is
//!    `409 memberships_remain` with one row per tenant and what stands in the
//!    way: `own`, `last_owner`, `guest`, `locked`, `held` (with the release
//!    rule's conditions as written), or `open` (the rule clears: leave first).
//!    Ordo produces no client app, so this body is the list the owner ruled
//!    the person is given (ask 8).
//!
//! # What it does (owner ruling 2026-10-06)
//!
//! *"account should be marked deleted but not removed ... and then dev can
//! decide if they get removed automatically."*
//!
//! 1. Every session ends.
//! 2. The identity is **marked deleted**. It never signs in again, and its
//!    sign-in identifiers stay linked to it, so none can be used again.
//! 3. `identity-deleted` is recorded on the deployment's stream. The answer
//!    is a receipt naming that record.
//! 4. The person's `left` seats in every tenant become `deleted`, through
//!    the write protocol. The name stays; the app decides how it reads.
//! 5. The data is **kept**, unless the app developer's
//!    `ORDO_ACCOUNT_REMOVAL` says otherwise ([`crate::account_removal`]):
//!    `now` removes it in this request, and under `<n>d` the removal worker
//!    removes it once `deleted_at + n days` has passed, worked out at each pass
//!    from the setting in force.
//!    Removal is [`crate::identity_removal::remove`], recorded as
//!    `identity-removed`. The chain keeps the random `usr_…` id either way;
//!    it is never rewritten.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use ordo_api::{ApiError, EdgeCode, EdgeError, ErrorCode};
use ordo_identity::Timestamp;
use serde_json::{json, Value};

use super::{refused, unconfigured, SharedAuth};

/// What the route reads lives in a leaf the state can hold without naming
/// this route.
pub use super::accounts::Accounts;

const OP: &str = "auth.account.delete";

/// A refusal from the edge's own inventories; the status is the code's.
fn edge(code: EdgeCode, message: &str) -> Response {
    EdgeError::new(code, message).into_response()
}

fn op_error(code: ErrorCode, message: &str) -> Response {
    ApiError::new(code, message).into_response()
}

/// A store that did not answer: busy is `server_busy` with `Retry-After`,
/// the one retryable answer (rule 9); anything else `space_unavailable`
/// with `message`, as before.
fn store_error(f: &ordo_fault::StoreFault, message: &str) -> Response {
    let e = crate::store_failure::StoreFailure::from(f.clone()).exec_error(message);
    op_error(e.code, &e.message)
}

/// `POST /auth/account/delete {"confirm": "<principal id>"}`.
pub async fn delete(
    State(auth): State<Option<SharedAuth>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let Some(auth) = auth else {
        return unconfigured();
    };
    let now = Timestamp((auth.now)());
    let claims = match super::step_up_claims(&auth, &headers, OP, now) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    if !super::session_claims::fresh_presence(&claims, now) {
        auth.record_refusal(OP, "presence-required", now);
        return super::presence_refusal("deleting your account");
    }
    let principal = claims.principal.clone();
    if body.get("confirm").and_then(|c| c.as_str()) != Some(principal.0.as_str()) {
        auth.record_refusal(OP, "not-confirmed", now);
        return op_error(
            ErrorCode::NotConfirmed,
            "say which account: `confirm` repeats your principal id",
        );
    }
    let Some(accounts) = auth.account().cloned() else {
        auth.record_refusal(OP, "not-wired", now);
        return refused();
    };
    let standing = match accounts.standing(&principal).await {
        Ok(s) => s,
        Err(f) => {
            auth.record_refusal(OP, "memberships-unreadable", now);
            return store_error(
                &f,
                "your memberships could not be read; nothing was deleted",
            );
        }
    };
    if !standing.is_empty() {
        auth.record_refusal(OP, "memberships-remain", now);
        return EdgeError::new(
            EdgeCode::MembershipsRemain,
            "you still belong to these tenants; leave each one first. \
             `bar` says what stands in the way",
        )
        .beside("tenants", json!(standing))
        .into_response();
    }
    let control = accounts.release.members.control.clone();
    if crate::identity_removal::end_sessions(
        auth.revocations.clone(),
        &principal.0,
        now.0,
        auth.session_max_secs,
    )
    .await
    .is_err()
    {
        auth.record_refusal(OP, "session-store-unavailable", now);
        return edge(
            EdgeCode::SessionStoreUnavailable,
            "your sessions could not be ended; nothing was deleted",
        );
    }
    // The mark, through the directory every sign-in asks.
    let marked = {
        let auth2 = auth.clone();
        let who = principal.clone();
        tokio::task::spawn_blocking(move || {
            auth2
                .directory
                .lock()
                .expect("directory mutex poisoned")
                .mark_deleted(&who, now)
        })
        .await
    };
    if !matches!(marked, Ok(Ok(()))) {
        auth.record_refusal(OP, "directory-unavailable", now);
        return op_error(
            ErrorCode::SpaceUnavailable,
            "your sessions ended and the account could not be marked deleted; ask again",
        );
    }
    let correlation = crate::identity_removal::record(
        auth.recorder.as_deref(),
        "identity-deleted",
        &principal.0,
        "self",
        None,
        &principal.0,
        now.0,
    );
    // The seats first, while the person can still be named: each left seat
    // becomes `deleted`. A tenant that could not be reached is named in the
    // answer and on the record, and the `accounts.seats` job tries it again;
    // the account is deleted either way.
    let seats =
        crate::account_removal::mark_seats_owed(&accounts.release, &principal.0, now.0).await;
    if !seats.unreached.is_empty() {
        auth.record_refusal(OP, "seats-unreached", now);
    }
    let removal = accounts.removal;
    let due = removal.due(now.0);
    let mut removed = false;
    match removal {
        crate::account_removal::Removal::Never => {}
        crate::account_removal::Removal::Now => {
            if let Err(f) = crate::account_removal::remove_now(
                &control,
                auth.recorder.as_deref(),
                &principal.0,
                "self",
                now.0,
            )
            .await
            {
                auth.record_refusal(OP, "directory-unavailable", now);
                return store_error(
                    &f,
                    "your account is deleted and its data could not be removed; ask the \
                     deployment owner",
                );
            }
            removed = true;
        }
        // The worker works the due time out from `deleted_at` at each pass.
        crate::account_removal::Removal::AfterDays(_) => {}
    }
    (
        StatusCode::OK,
        Json(json!({
            "deleted": principal.0,
            "at": now.0,
            "removal": {
                "setting": removal.word(),
                "removeAt": due,
                "removed": removed,
            },
            "seats": {
                "marked": seats.marked,
                "unreached": seats.unreached,
            },
            "receipt": {
                "stream": "deployment",
                "act": "identity-deleted",
                "reason": "self",
                "correlation": correlation,
            },
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ordo_fault::{FaultClass, StoreFault};

    /// A busy store answers the one retryable answer; a broken one the
    /// route's own `space_unavailable`, as before (rule 9).
    #[test]
    fn a_busy_store_answers_server_busy_with_retry_after() {
        let busy = store_error(&StoreFault::of_class(FaultClass::Busy, "full"), "x");
        assert_eq!(busy.status().as_u16(), 503);
        assert!(busy.headers().get("retry-after").is_some());
        let broken = store_error(&StoreFault::unavailable("gone"), "x");
        assert_eq!(broken.status().as_u16(), 503);
        assert!(broken.headers().get("retry-after").is_none());
    }
}
