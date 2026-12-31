//! The write protocol's failure, typed (AGENTS.md rule 9; owner,
//! 2026-12-05, `rule-9-the-database-error-loses` ask 1).
//!
//! A write fails in one of two ways, and they are told apart by type:
//!
//! - **The protocol refused it.** A guard, a missing row, a cycle, a value
//!   of the wrong type. The text is `class: message`, the class one of the
//!   wire inventory's (`ordo_api::ErrorCode`), and the edge reads it there.
//! - **The database under it failed.** The connection's own typed error is
//!   kept whole in a [`ordo_fault::StoreFault`]: its
//!   [`ordo_fault::FaultClass`] (busy, retryable, refused, broken) and, as
//!   its `source()`, the client error itself. The edge answers from those,
//!   never from the words.
//!
//! The type is [`ordo_fault::Fail`], the one the schema step uses too.

/// Why a write did not land: [`ordo_fault::Fail`]. `Refused` is the
/// protocol's `class: message`; `Store` the database's fault.
pub type WriteFail = ordo_fault::Fail;

/// The key provider failed under a write, at `what` ("seal").
///
/// Its store's fault (busy, broken) is a [`WriteFail::Store`] with the class
/// and the [`KeyError`](ordo_crypto::KeyError) as its cause, so whoever
/// answers it reads those. What the key or the envelope refused is words.
pub(crate) fn keys_failed(what: &str, e: ordo_crypto::KeyError) -> WriteFail {
    let said = format!("{what}: {e}");
    match e.is_store_fault() {
        true => ordo_fault::StoreFault::caused_by(e.class(), said, e).into(),
        false => WriteFail::Refused(said),
    }
}

/// `format!` for a protocol refusal: `Err(refuse!("not_found: …"))`.
#[macro_export]
macro_rules! refuse {
    ($($t:tt)*) => {
        $crate::write::WriteFail::Refused(format!($($t)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use ordo_fault::{FaultClass, StoreFault};

    #[test]
    fn a_store_fault_keeps_its_class_and_cause_through_the_protocol() {
        let cause = std::io::Error::other("socket closed");
        let f: WriteFail = StoreFault::caused_by(FaultClass::Busy, "busy", cause).into();
        assert_eq!(f.store_class(), Some(FaultClass::Busy));
        let store = std::error::Error::source(&f).expect("the fault");
        let cause = store.source().expect("the client error");
        assert_eq!(cause.to_string(), "socket closed");
    }

    #[test]
    fn a_key_stores_fault_keeps_its_class_and_cause_and_a_refusal_its_words() {
        use ordo_crypto::KeyError;
        for class in [FaultClass::Busy, FaultClass::Broken] {
            let why = KeyError::of_class(class, "read the keys again");
            let f = keys_failed("seal", why.clone());
            assert_eq!(f.store_class(), Some(class));
            assert_eq!(f.to_string(), format!("seal: {why}"));
            let cause = std::error::Error::source(f.store().expect("the store's"));
            let cause = cause.and_then(|c| c.downcast_ref::<KeyError>());
            assert_eq!(cause, Some(&why));
        }
        let f = keys_failed("seal", KeyError::NotLeased);
        assert_eq!(f, refuse!("seal: {}", KeyError::NotLeased));
    }

    #[test]
    fn a_refusal_has_no_store_class() {
        let f: WriteFail = refuse!("tree_cycle: `{}` is inside", "a");
        assert_eq!(f.store_class(), None);
        assert_eq!(f.to_string(), "tree_cycle: `a` is inside");
    }
}
