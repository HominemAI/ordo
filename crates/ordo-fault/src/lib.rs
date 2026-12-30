//! What kind of failure a service had, typed once and shared by every layer
//! above it (AGENTS.md rule 9, owner 2026-10-23).
//!
//! The database client (`ordo_exec::PoolError::class`) and every store built
//! on it (`ordo_identity`'s store errors, through [`StoreFault`]) answer the
//! same question with the same type: what can a caller do about this? The
//! answer is read from the error's type, never from its words. One place at
//! the server's edge turns it into an HTTP answer.

mod fail;
mod store_fault;
mod words;

pub use fail::{Element, Fail};
pub use store_fault::StoreFault;
pub use words::Words;

/// What a caller can do about a failure.
///
/// `#[non_exhaustive]`: a class added later must be decided by every
/// caller outside this crate, through its wildcard arm.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FaultClass {
    /// Every connection the deployment holds was in use. Nothing ran, and
    /// the same request can be sent again shortly. Answered `server_busy`.
    Busy,
    /// This attempt did not happen and nothing it did landed: a
    /// serialization conflict, a deadlock, a lock wait that ran out, a
    /// retry budget spent. Sending the same work again later is correct.
    Retryable,
    /// The request, not the server: a declared check refused the data, the
    /// arithmetic failed, a statement ran past the deployment's time bound,
    /// a constraint or a value was refused. Sending it again unchanged
    /// gets the same answer; the caller fixes the input.
    Refused,
    /// A stored value failed to authenticate or decrypt while its key was
    /// present: unreadable, possibly tampered (owner, 2026-10-23). Never
    /// retryable, and never "destroyed", which means only a key someone
    /// erased on purpose. The deployment owner is alerted.
    Unreadable,
    /// Anything else: a missing table, a dead database, a protocol fault.
    #[default]
    Broken,
}

impl FaultClass {
    pub fn is_busy(self) -> bool {
        self == FaultClass::Busy
    }

    /// Busy or retryable: the same work, sent again later, may land.
    pub fn may_retry(self) -> bool {
        matches!(self, FaultClass::Busy | FaultClass::Retryable)
    }

    /// The class in one word, for a log line or a metric label.
    pub fn as_str(self) -> &'static str {
        match self {
            FaultClass::Busy => "busy",
            FaultClass::Retryable => "retryable",
            FaultClass::Refused => "refused",
            FaultClass::Unreadable => "unreadable",
            FaultClass::Broken => "broken",
        }
    }
}

/// A failure that knows its [`FaultClass`], so an op that meets it answers
/// by type: a busy one is `server_busy`, anything else the op's own class
/// (`ordo_api::ExecError::of_fault`). A sentence knows no class, so it is
/// broken. The door never reads the words to find a busy pool (fix order
/// step 6, `docs/audit-service-interfaces.md`).
///
/// Each failure type implements it where the type is defined:
/// `ordo_exec::PoolError` in `ordo-pool`, `ordo_exec::ExecFail` in
/// `ordo-exec`, [`StoreFault`] and the fixed sentences here.
pub trait Faulty: std::fmt::Display {
    fn fault_class(&self) -> FaultClass {
        FaultClass::Broken
    }

    /// Whose words this failure reads as, for the edge to keep the
    /// database's from a caller. Said by the type that met the database.
    fn words(&self) -> Words {
        Words::Unmarked
    }
}

impl Faulty for StoreFault {
    fn fault_class(&self) -> FaultClass {
        self.class()
    }

    fn words(&self) -> Words {
        StoreFault::words(self)
    }
}

/// A sentence a call site wrote itself ("the directory could not be
/// read") is broken: it has no client error under it to have a class.
///
/// There is no `impl Faulty for String` (removed 2026-12-10, owner ruling
/// 2026-12-05 `rule-9-the-database-error-loses`): an owned string was
/// almost always a store error flattened by `to_string()`, which passed
/// here as broken and lost a busy pool's `server_busy`. Keep the error, or
/// make a [`StoreFault`] with its class.
impl Faulty for &str {}

impl std::fmt::Display for FaultClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_busy_and_retryable_may_retry() {
        assert!(FaultClass::Busy.may_retry());
        assert!(FaultClass::Retryable.may_retry());
        assert!(!FaultClass::Refused.may_retry());
        assert!(!FaultClass::Unreadable.may_retry());
        assert!(!FaultClass::Broken.may_retry());
        assert_eq!(FaultClass::default(), FaultClass::Broken);
    }

    #[test]
    fn a_fault_keeps_its_class_and_its_cause() {
        let cause = std::io::Error::other("socket closed");
        let f = StoreFault::caused_by(FaultClass::Busy, "busy", cause);
        assert!(f.is_busy());
        let source = std::error::Error::source(&f).expect("the cause is kept");
        assert_eq!(source.to_string(), "socket closed");
        assert_eq!(StoreFault::unavailable("gone").class(), FaultClass::Broken);
    }

    #[test]
    fn context_keeps_the_class_and_the_cause() {
        let cause = std::io::Error::other("socket closed");
        let f = StoreFault::caused_by(FaultClass::Busy, "busy", cause).within("`members`");
        assert!(f.is_busy());
        assert_eq!(f.to_string(), "`members`: busy");
        assert!(std::error::Error::source(&f).is_some(), "the cause is kept");
    }
}
