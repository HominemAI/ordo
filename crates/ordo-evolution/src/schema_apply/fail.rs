//! **Why a schema step did not happen**, typed (AGENTS.md rule 9).
//!
//! A step fails in one of two ways, and they are told apart by type:
//!
//! - **The module refused or could not build it.** A program that does not
//!   compile here, a change the triage cannot render, a check a step holds
//!   that the rows break. Text, as it was before this type.
//! - **The database under it failed.** The client's typed error is kept
//!   whole in a [`ordo_fault::StoreFault`]: its class and, as its
//!   `source()`, the `PoolError` itself. A busy pool stays busy, so an apply
//!   or a rollout answers `server_busy` with `Retry-After`, never a 500.
//!
//! The type is [`ordo_fault::Fail`], the write protocol's too
//! (`ordo_conformance::write::WriteFail`). A `PoolError` becomes one
//! through its own `From` (in `ordo-pool`).

use ordo_exec::PoolError;

/// Why a schema step did not happen: [`ordo_fault::Fail`].
pub type SchemaFail = ordo_fault::Fail;

/// A database failure, with what was being done leading its words
/// (`$migrations: …`), as the text said before.
pub fn store_in(context: &str, e: PoolError) -> SchemaFail {
    SchemaFail::Store(ordo_exec::store_fault_in(context, e))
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

#[cfg(test)]
mod tests {
    use super::*;
    use ordo_fault::{FaultClass, Faulty};

    #[test]
    fn a_busy_pool_stays_busy_through_context() {
        let f = store_in("$migrations", PoolError::Saturated).within("creating");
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
