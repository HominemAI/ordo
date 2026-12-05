//! One type for a store that did not answer a sign-in route, and one answer
//! for it (owner ruling 2026-10-23: busy versus broken "through some
//! interface rather than individual spots").
//!
//! Every store the sign-in paths read (directory, ceremonies, credentials,
//! passkeys, tickets, recovery, sessions, the mail outbox) fails with an
//! error of its own type. Each converts into [`StoreFailure`], which keeps
//! the one fact the caller may learn: was the deployment **busy** (every
//! pool connection in use, nothing ran, send it again) or is the store
//! **unavailable** (a missing table, a dead database)?
//!
//! The class is the database client's, typed: `ordo_exec::PoolError::class`
//! decides it once, every store carries it in an `ordo_identity::StoreFault`
//! (with the pool error as `source()` when it is safe to keep), and
//! [`IntoFault`] is the one conversion from a store's error to that fault.
//! Nothing here reads an error's words (fix-order step 2,
//! `docs/audit-service-interfaces.md`).
//! A per-flow error
//! enum carries a `StoreFailure` where it once carried a bare word, and the
//! route answers it with [`StoreFailure::into_response`]:
//!
//! - `Busy` is `503 server_busy` with `Retry-After`, the same typed,
//!   retryable answer the ops give (`ordo_api::ApiError::server_busy`).
//! - `Unavailable` is `503 credential_store_unavailable`.
//!
//! Neither depends on the identifier offered, so neither is an oracle.
//! `tests/auth_store_failure_scan.rs` holds every sign-in source to this:
//! no route builds the 503 itself, and no store error is dropped on the
//! way to it.

use std::fmt;

use axum::response::{IntoResponse, Response};
use ordo_api::{EdgeCode, EdgeError};

/// Why a store did not answer a sign-in route. See the module doc.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum StoreFailure {
    /// Every connection the deployment holds was in use. Nothing ran.
    Busy,
    /// Anything else. The text is for the owner's log and never the caller.
    Unavailable(String),
}

impl StoreFailure {
    /// A typed store fault, by its class.
    pub fn from_fault(f: &ordo_identity::StoreFault, text: String) -> StoreFailure {
        if f.is_busy() {
            StoreFailure::Busy
        } else {
            StoreFailure::Unavailable(text)
        }
    }

    /// The store failure inside a ceremony's error, if it is one: a store
    /// that could not be read, or a mail outbox refused for a full pool.
    /// Anything else is a refusal, and `None`.
    pub fn from_auth(e: &ordo_identity::AuthError) -> Option<StoreFailure> {
        match e {
            ordo_identity::AuthError::StoreUnavailable(c) => Some(c.clone().into()),
            ordo_identity::AuthError::UpstreamUnavailable(crate::into_fault::MAIL_OUTBOX_BUSY) => {
                Some(StoreFailure::Busy)
            }
            _ => None,
        }
    }

    /// A blocking task that did not come back. Not a full pool, so not
    /// retryable as one.
    pub fn task_failed() -> StoreFailure {
        StoreFailure::Unavailable("the store task did not finish".into())
    }

    /// A blocking task's result, with the task's own failure folded in.
    pub fn joined<T, E: Into<StoreFailure>>(
        r: Result<Result<T, E>, tokio::task::JoinError>,
    ) -> Result<T, StoreFailure> {
        match r {
            Ok(Ok(t)) => Ok(t),
            Ok(Err(e)) => Err(e.into()),
            Err(_) => Err(StoreFailure::task_failed()),
        }
    }

    pub fn is_busy(&self) -> bool {
        matches!(self, StoreFailure::Busy)
    }

    /// The same fact for an op: busy is the ops' own `server_busy`, and
    /// anything else is `space_unavailable` with `otherwise` for its text.
    pub fn exec_error(self, otherwise: &str) -> ordo_api::ExecError {
        match self {
            StoreFailure::Busy => ordo_api::ExecError::server_busy(),
            StoreFailure::Unavailable(_) => {
                ordo_api::ExecError::new(ordo_api::ErrorCode::SpaceUnavailable, otherwise)
            }
        }
    }
}

impl fmt::Display for StoreFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreFailure::Busy => f.write_str(ordo_api::SERVER_BUSY_MESSAGE),
            StoreFailure::Unavailable(why) => f.write_str(why),
        }
    }
}

impl StoreFailure {
    /// The answer, for a route whose broken store has a word of its own
    /// (`link_unavailable`, `tickets_unavailable`, ...). Busy is
    /// `server_busy` whatever the route.
    pub fn answer(self, code: EdgeCode, message: &str) -> Response {
        match self {
            StoreFailure::Busy => ordo_api::ApiError::server_busy().into_response(),
            StoreFailure::Unavailable(_) => EdgeError::new(code, message).into_response(),
        }
    }
}

impl IntoResponse for StoreFailure {
    /// The sign-in routes' answer: busy, or `credential_store_unavailable`.
    fn into_response(self) -> Response {
        self.answer(
            EdgeCode::CredentialStoreUnavailable,
            "credentials cannot be checked right now",
        )
    }
}

/// A pool error as a typed store fault: the class from the pool's own type
/// (`PoolError::class`), the pool error kept as the cause when it is busy
/// (it names no statement), and `words` for anything else. What a store
/// built on a pool fails with; `ExecError::from` and `StoreFailure::from`
/// read its class, never its text.
pub fn pool_fault(e: ordo_exec::PoolError, words: &str) -> ordo_identity::StoreFault {
    if e.is_busy() {
        let text = e.to_string();
        return ordo_identity::StoreFault::caused_by(e.class(), text, e);
    }
    ordo_identity::StoreFault::of_class(e.class(), words)
}

pub use crate::into_fault::{auth_fault, exec_fault, IntoFault};

/// Every store error converts by its typed class ([`IntoFault`]).
impl<E: IntoFault> From<E> for StoreFailure {
    fn from(e: E) -> StoreFailure {
        let f = e.fault();
        let text = f.to_string();
        StoreFailure::from_fault(&f, text)
    }
}

/// A store error as an op's error: busy is `server_busy`, anything else
/// `space_unavailable` with the store's sentence (`ExecError::from`).
pub fn exec_unavailable(e: impl IntoFault) -> ordo_api::ExecError {
    ordo_api::ExecError::from(e.fault())
}

/// The trait and the answer moved below sign-in, where the failures they
/// read are defined; these paths stay.
pub use ordo_api::op_store_unavailable;
pub use ordo_fault::Faulty;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;

    #[test]
    fn a_full_pool_is_busy_by_its_type_through_any_wrapper() {
        let busy = || crate::passkeys::scrub_fault("$principal", ordo_exec::PoolError::Saturated);
        assert!(busy().is_busy());
        assert!(
            std::error::Error::source(&busy()).is_some(),
            "the pool error is the cause"
        );
        let wrapped = ordo_identity::DirectoryError::StoreUnavailable(
            ordo_identity::directory::DirectoryStoreError(busy()),
        );
        assert!(StoreFailure::from(wrapped).is_busy());
        let auth =
            ordo_identity::AuthError::StoreUnavailable(ordo_identity::CredentialStoreError(busy()));
        assert_eq!(StoreFailure::from_auth(&auth), Some(StoreFailure::Busy));
        // The class, not the words: a store sentence that happens to quote
        // the pool's message is not busy unless its type says so.
        let words =
            ordo_identity::CredentialStoreError(ordo_exec::PoolError::Saturated.to_string().into());
        assert!(!StoreFailure::from(words).is_busy());
        assert!(StoreFailure::from(ordo_exec::PoolError::Saturated).is_busy());
    }

    #[test]
    fn the_stores_typed_in_step_two_keep_busy_by_their_type() {
        let busy = pool_fault(ordo_exec::PoolError::Saturated, "the ticket table");
        assert!(busy.is_busy());
        let ticket = crate::tickets::TicketError::Unavailable(busy.clone());
        assert!(StoreFailure::from(ticket).is_busy());
        let grant = ordo_identity::grants::GrantError::Unavailable(busy.clone());
        assert!(StoreFailure::from(grant).is_busy());
        let op = ordo_api::ExecError::from(busy.clone());
        assert_eq!(op.code, ordo_api::ErrorCode::ServerBusy);
        assert!(StoreFailure::from(op).is_busy());
        // A broken store stays broken, whatever it is wrapped in.
        let broken = pool_fault(ordo_exec::PoolError::db("gone"), "the ticket table");
        assert!(!StoreFailure::from(crate::tickets::TicketError::Unavailable(broken)).is_busy());
        // The words alone are not busy: only the type says so.
        let words = ordo_exec::PoolError::Saturated.to_string();
        assert!(!StoreFailure::from(words).is_busy());
    }

    #[test]
    fn anything_else_is_unavailable() {
        let f = StoreFailure::from("`$principal` does not exist");
        assert!(!f.is_busy());
        let res = f.into_response();
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(res.headers().get("retry-after").is_none());
        assert_eq!(
            StoreFailure::from_auth(&ordo_identity::AuthError::BadCredentials),
            None
        );
    }

    #[test]
    fn busy_answers_server_busy_with_retry_after() {
        let res = StoreFailure::Busy.into_response();
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(res.headers().get("retry-after").unwrap(), "1");
    }
}
