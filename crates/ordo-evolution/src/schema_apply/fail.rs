//! **Why a schema step did not happen**, typed (AGENTS.md rule 9).
//!
//! A step fails in one of two ways, and they are told apart by type:
//!
//! - **The module refused or could not build it.** A program that does not
//!   compile here, a change the triage cannot render, a check a step holds
//!   that the rows break. Text, as it was before this type.
//! - **The database under it failed.** The client's typed error is kept
//!   whole in a [`StoreFault`]: its [`FaultClass`] and, as its `source()`,
//!   the `PoolError` itself. A busy pool stays busy, so an apply or a
//!   rollout answers `server_busy` with `Retry-After`, never a 500.
//!
//! Before this type the module's error channel was `String`, so a busy
//! pool reached `apply_op` and the rollouts as prose and was answered
//! `internal`. The shape is the write protocol's
//! (`ordo_conformance::write::WriteFail`).

use ordo_exec::PoolError;
use ordo_fault::{FaultClass, StoreFault};

/// Why a schema step did not happen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SchemaFail {
    /// The module's own refusal, or a step it could not build. Its words
    /// are the answer; it has no store class.
    Refused(String),
    /// The database failed under the step. Class and cause are kept.
    Store(StoreFault),
}

impl SchemaFail {
    /// A database failure, with what was being done leading its words
    /// (`$migrations: …`), as the text said before.
    pub fn store_in(context: &str, e: PoolError) -> SchemaFail {
        SchemaFail::Store(ordo_exec::store_fault_in(context, e))
    }

    /// The same failure with `context` leading its words. A store failure
    /// keeps its class and its `PoolError`.
    pub fn within(self, context: &str) -> SchemaFail {
        match self {
            SchemaFail::Refused(why) => SchemaFail::Refused(format!("{context}: {why}")),
            SchemaFail::Store(f) => match ordo_exec::pool_cause(&f) {
                Some(p) => SchemaFail::Store(StoreFault::caused_by(
                    f.class(),
                    format!("{context}: {f}"),
                    p.clone(),
                )),
                None => SchemaFail::Store(StoreFault::caused_by(
                    f.class(),
                    format!("{context}: {f}"),
                    f,
                )),
            },
        }
    }

    /// The store's fault, when the database is what failed.
    pub fn store(&self) -> Option<&StoreFault> {
        match self {
            SchemaFail::Store(f) => Some(f),
            SchemaFail::Refused(_) => None,
        }
    }
}

/// A refusal the module wrote itself.
impl From<String> for SchemaFail {
    fn from(text: String) -> SchemaFail {
        SchemaFail::Refused(text)
    }
}

impl From<&str> for SchemaFail {
    fn from(text: &str) -> SchemaFail {
        SchemaFail::Refused(text.to_string())
    }
}

impl From<StoreFault> for SchemaFail {
    fn from(f: StoreFault) -> SchemaFail {
        SchemaFail::Store(f)
    }
}

impl From<PoolError> for SchemaFail {
    fn from(e: PoolError) -> SchemaFail {
        SchemaFail::Store(ordo_exec::store_fault(e))
    }
}

/// What the stored versions refused: the database's fault keeps its class;
/// any other refusal is its words.
impl From<crate::versions::VersionRefusal> for SchemaFail {
    fn from(e: crate::versions::VersionRefusal) -> SchemaFail {
        match e {
            crate::versions::VersionRefusal::Store(p) => SchemaFail::from(p),
            other => SchemaFail::Refused(other.to_string()),
        }
    }
}

impl std::fmt::Display for SchemaFail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SchemaFail::Refused(m) => f.write_str(m),
            SchemaFail::Store(s) => std::fmt::Display::fmt(s, f),
        }
    }
}

impl std::error::Error for SchemaFail {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SchemaFail::Store(s) => Some(s),
            SchemaFail::Refused(_) => None,
        }
    }
}

impl ordo_fault::Faulty for SchemaFail {
    /// A store failure answers its own class. A refusal has none, and reads
    /// as broken, the default: an apply answers it `internal`, as before.
    fn fault_class(&self) -> FaultClass {
        self.store().map(StoreFault::class).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ordo_fault::Faulty;

    #[test]
    fn a_busy_pool_stays_busy_through_context() {
        let f = SchemaFail::store_in("$migrations", PoolError::Saturated).within("creating");
        assert_eq!(f.fault_class(), FaultClass::Busy);
        assert!(f.to_string().starts_with("creating: $migrations: "), "{f}");
        let pool = f.store().and_then(ordo_exec::pool_cause);
        assert!(
            pool.is_some_and(PoolError::is_busy),
            "the PoolError is kept"
        );
        let refused = SchemaFail::from("`x` is not declared").within("triage");
        assert_eq!(refused.fault_class(), FaultClass::Broken);
        assert_eq!(refused.to_string(), "triage: `x` is not declared");
    }
}
