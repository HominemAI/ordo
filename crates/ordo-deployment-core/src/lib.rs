//! What a replica holds of its deployment.
//!
//! A deployment is logical: one database, one program, one master key and
//! one space of its own, served by one or more replicas
//! (`docs/glossary.md`, **deployment**). This crate is what a replica holds
//! of it: the loaded versions of the deployment's program (`deploy`), the
//! load gate that checks them (`shape`), which space is on which version
//! and the routing of a call to its space, database and version
//! (`spaces`), each paused tenant (`pause_state`), and the invalidation
//! index derived from the loaded program (`invalidation`).
//!
//! It does not run ops: the engine is `ordo-exec`, and the door's adapter
//! stays in `ordo-host`, which re-exports each module here at its old path
//! (`docs/plan-host-split.md`, "The crate `ordo-deployment-core`").

pub mod deploy;
pub mod invalidation;
pub mod pause_state;
pub mod shape;
pub mod spaces;
