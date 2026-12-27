//! The refusal a deployment with no program gives, in one place.
//!
//! The first apply creates the tables these ops read. Before it there is
//! nothing to read, and a read would fail on a missing table as if the store
//! were unavailable. Whether a program is in force decides it, not the
//! database's error.

use std::sync::Arc;

use ordo_api::{ErrorCode, ExecError};

/// The platform ops that read what the first apply creates.
pub const NEEDS_PROGRAM: &[&str] = &[
    "std.space.members",
    "std.space.groups",
    "std.space.groupMembers",
    "std.space.callableBy",
    "std.space.callersOf",
    "std.space.profile",
    "std.space.invitations",
    "std.space.links",
    "std.space.shares",
    "std.identity.openCases",
    "std.deployment.tenants",
];

/// What the gate asks.
pub struct ProgramGate {
    pub deployment: Arc<crate::deploy::Deployment>,
    pub control: ordo_exec::Pool,
}

impl ProgramGate {
    /// `no_program` for an op in [`NEEDS_PROGRAM`] while no program has been
    /// applied.
    pub async fn check(&self, op: &str) -> Result<(), ExecError> {
        // A loaded program answers from memory. Without one the node may
        // still follow an applied version it cannot load, whose tables are
        // there, so the database is asked.
        if !NEEDS_PROGRAM.contains(&op) || !self.deployment.current().version.is_empty() {
            return Ok(());
        }
        let applied = self
            .control
            .table_exists("members")
            .await
            .map_err(ordo_api::op_store_unavailable)?;
        if applied {
            return Ok(());
        }
        Err(ExecError::new(
            ErrorCode::NoProgram,
            "no program has been applied to this deployment yet, so there is nothing to \
             read. The deployment owner applies one with `ordo apply <dir> --host <h>` \
             (docs/first-deployment.md)",
        )
        .with_words(ordo_fault::Words::Own))
    }
}
