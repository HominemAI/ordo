//! **Evolution**: how a deployment moves from one program version to the
//! next. Stored versions and the pins, activation, stored plans and their
//! pre-checks, backfill and dual writes, moving tenants, rollouts, branches,
//! tenant builds, clones, rehearsals and promotion along the chain of
//! environments.
//!
//! Its own crate since 2026-12-03, lifted out of `ordo-host`
//! (`docs/plan-host-split.md`, "Evolution"), layer `service`. It never
//! depends on the host; the running node reaches it through
//! [`deployment_ops::ServingNode`]. The host re-exports each module at its
//! old path, so `ordo_host::versions::...` still names the same items.

pub mod apply_refused;
pub mod backfill;
pub mod backups;
pub mod branches;
pub mod caps_in_force;
pub mod catalog;
pub mod change_lock;
pub mod clones;
pub mod creator_grants;
mod creator_lineage;
pub mod data_fix;
pub mod deployment_ops;
pub mod dual_writes;
pub mod environments;
pub mod every_tenant;
pub mod evolve;
pub mod evolve_settings;
pub mod external_check;
pub mod grant_kills;
pub mod grant_names;
mod held_fills;
pub mod input_caps;
pub mod name_refusal;
pub mod op_catalog;
pub mod op_changes;
pub mod orphan_ops;
pub mod pin_tables;
pub mod precheck;
pub mod prev_offer;
pub mod promotion;
pub mod rehearsals;
pub mod revoked_moves;
pub mod rollout_strategies;
pub mod rollouts;
pub mod schema_apply;
pub mod step_context;
pub mod step_door;
pub mod stored_plans;
pub mod tenant_builds;
pub mod tenant_erased;
pub mod tenants;
mod tree_places;
pub mod version_removal;
pub mod versions;
pub mod versions_diff;
pub mod window_ops;
pub mod windows;
