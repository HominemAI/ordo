//! The tenant lifecycle op surfaces: creating, provisioning, setting up,
//! forwarding, releasing, exiting and reaping a tenant.
//!
//! Each module is re-exported at the crate root, so its old path keeps
//! resolving. `create` is re-exported here, so `crate::tenant_ops::X` does
//! too.

pub mod create;
pub mod exit_ops;
pub mod provision;
pub mod reap_op;
pub mod release_check;
pub mod release_ops;
pub mod tenant_forward;
pub mod tenant_setup;

pub use create::*;
