//! Version, pin, rollout, branch, clone and restore tests, one program.
//!
//! Each module was its own test program until 2026-12-04 (owner ruling:
//! group the small ones). A test is named `<module>::<test>`.

mod branches;
mod clones;
mod deploy;
mod dev_loop;
mod editions;
mod pinning;
mod restore_drill;
mod restore_versions;
mod restore_witness;
mod rollout_defaults;
mod rollout_strategies;
mod rollouts;
mod stored_plans;
mod version_identity;
mod version_removal;
mod versions_labels;
mod versions_pins;
mod versions_revoke;
mod versions_serving;
mod windows;
