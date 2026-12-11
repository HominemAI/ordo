//! The write protocol's failure, typed (AGENTS.md rule 9; owner,
//! 2026-12-05, `rule-9-the-database-error-loses` ask 1).
//!
//! A write fails in one of two ways, and they are told apart by type:
//!
//! - **The protocol refused it.** A guard, a missing row, a cycle, a value
//!   of the wrong type. The text is `class: message`, the class one of the
//!   wire inventory's (`ordo_api::ErrorCode`), and the edge reads it there.
//! - **The database under it failed.** The connection's own typed error is
//!   kept whole in a [`StoreFault`]: its [`ordo_fault::FaultClass`] (busy,
//!   retryable, refused, broken) and, as its `source()`, the client error
//!   itself. The edge answers from those, never from the words.
//!
//! Before this type the protocol's error channel was `String`, so a busy
//! pool, a serialization conflict and a check violation all reached the
//! edge as prose and had their class read back from it.

use ordo_fault::{FaultClass, StoreFault};

/// Why a write did not land.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteFail {
    /// The protocol refused the write: `class: message`.
    Refused(String),
    /// The database failed under the write. Class and cause are kept.
    Store(StoreFault),
}

impl WriteFail {
    /// The store's fault, when the database is what failed.
    pub fn store(&self) -> Option<&StoreFault> {
        match self {
            WriteFail::Store(f) => Some(f),
            WriteFail::Refused(_) => None,
        }
    }

    /// The store's class when the database failed; `None` for a refusal.
    pub fn store_class(&self) -> Option<FaultClass> {
        self.store().map(StoreFault::class)
    }
}

/// A refusal the protocol built as `class: message`.
impl From<String> for WriteFail {
    fn from(text: String) -> WriteFail {
        WriteFail::Refused(text)
    }
}

impl From<&str> for WriteFail {
    fn from(text: &str) -> WriteFail {
        WriteFail::Refused(text.to_string())
    }
}

impl From<StoreFault> for WriteFail {
    fn from(f: StoreFault) -> WriteFail {
        WriteFail::Store(f)
    }
}

impl std::fmt::Display for WriteFail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteFail::Refused(m) => f.write_str(m),
            WriteFail::Store(s) => std::fmt::Display::fmt(s, f),
        }
    }
}

impl std::error::Error for WriteFail {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            WriteFail::Store(s) => Some(s),
            WriteFail::Refused(_) => None,
        }
    }
}

impl ordo_fault::Faulty for WriteFail {
    /// A store failure answers its own class. A refusal is the request's
    /// and is answered by its `class:` at the edge, so it has no store
    /// class; here it reads as broken, the default.
    fn fault_class(&self) -> FaultClass {
        self.store_class().unwrap_or_default()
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
    fn a_refusal_has_no_store_class() {
        let f: WriteFail = refuse!("tree_cycle: `{}` is inside", "a");
        assert_eq!(f.store_class(), None);
        assert_eq!(f.to_string(), "tree_cycle: `a` is inside");
    }
}
