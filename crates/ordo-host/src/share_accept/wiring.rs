//! What accepting a share needs beyond what issuing needs: the engine and
//! the acl runner the runtime wires. A leaf: the share ops hold it without
//! reaching the accept path.

use std::sync::Arc;

use futures::future::BoxFuture;
use ordo_identity::AccessEngine;

/// Writes and takes back the acl rows of a share, as the sharer.
///
/// A trait so the runtime gives it the real executor and a test can give it
/// the fixture's. `caller` is the sharer's member id. A failure is the op's
/// own [`ordo_api::ExecError`], so a busy database stays `server_busy`
/// (AGENTS.md rule 9) where any other refusal refuses the row.
pub trait AclRunner: Send + Sync {
    /// `grant<Entity>Access($<back>: row, $member: member, $level: level)`.
    fn grant<'a>(
        &'a self,
        space: &'a str,
        entity: &'a str,
        row: &'a str,
        member: &'a str,
        level: &'a str,
        caller: &'a str,
    ) -> BoxFuture<'a, Result<(), ordo_api::ExecError>>;

    /// `revoke<Entity>Access($<back>: row, $member: member)`.
    fn revoke<'a>(
        &'a self,
        space: &'a str,
        entity: &'a str,
        row: &'a str,
        member: &'a str,
        caller: &'a str,
    ) -> BoxFuture<'a, Result<(), ordo_api::ExecError>>;
}

/// What accepting needs beyond what issuing needs.
pub struct AcceptWiring {
    /// The engine the door decides with, read on every call.
    pub engine: Arc<dyn Fn() -> Arc<AccessEngine> + Send + Sync>,
    pub acl: Arc<dyn AclRunner>,
}
