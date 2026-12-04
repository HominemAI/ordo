//! The operations over `ordo-evolution`, which sits a layer below.
//!
//! Evolution holds the records and the rules: branches, clones, the
//! promotion gate, deploys and applies. These files are the op surfaces
//! over them: op specs, `execute` dispatch and wiring. Each module is
//! re-exported at the crate root, so its old path keeps resolving.

pub mod apply_op;
pub mod branch_ops;
pub mod clone_ops;
pub mod deploy_ops;
pub mod pin_stream;
pub mod promotion_ops;
