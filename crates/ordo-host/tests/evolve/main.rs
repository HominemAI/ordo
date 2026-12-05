//! Schema evolution tests: renames, merges, splits, field maps, prechecks.
//!
//! Each module was its own test program until 2026-12-04 (owner ruling:
//! group the small ones). A test is named `<module>::<test>`.

mod entity_merge;
mod entity_split;
mod field_maps;
mod kept_index_tenants;
mod move_rules;
mod prechecks;
mod prev_rename;
mod sealed_backfill;
