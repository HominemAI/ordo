//! **Evolution**: how a deployment moves from one program version to the
//! next. Stored versions and the pins, activation, stored plans and their
//! pre-checks, backfill and dual writes, moving tenants, rollouts, branches,
//! tenant builds, clones, rehearsals and promotion along the chain of
//! environments.
//!
//! Stages 1 to 3 of taking it out of the host (`docs/plan-host-split.md`,
//! "Evolution"): the files moved here and nothing else changed. `lib.rs`
//! re-exports each module at its old path, so `crate::backfill::...` and
//! `ordo_host::versions::...` still name the same items.

pub mod apply_refused;
pub mod backfill;
pub mod backups;
pub mod branches;
pub mod change_lock;
pub mod clones;
pub mod deployment_ops;
pub mod dual_writes;
pub mod environments;
pub mod every_tenant;
pub mod evolve;
pub mod evolve_settings;
pub mod external_check;
pub mod grant_kills;
pub mod input_caps;
pub mod op_catalog;
pub mod orphan_ops;
pub mod precheck;
pub mod prev_offer;
pub mod promotion;
pub mod rehearsals;
pub mod revoked_moves;
pub mod rollout_strategies;
pub mod rollouts;
pub mod schema_apply;
pub mod step_door;
pub mod tenant_builds;
pub mod tenants;
pub mod version_removal;
pub mod versions;
pub mod versions_diff;
pub mod window_ops;
pub mod windows;
