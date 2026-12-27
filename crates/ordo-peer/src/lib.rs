//! Federation: calls between Ordo deployments (`plan-federation-grants.md`).
//!
//! The grantee's side, the client to another deployment's door and the
//! key it signs with, and what both sides keep: the grants a granter gives
//! and what a grantee learns of each granter. The granter's door (`peer_door`) and the
//! peer ops stay in `ordo-host`, which re-exports each module here at its
//! old path (`docs/plan-host-split.md`, "Federation").

pub mod grant_keys;
pub mod grantee_grants;
pub mod peer_client;
pub mod peer_key;
pub mod peer_reads;
pub mod peer_settings;
pub mod peer_uses;
pub mod peer_watch;
pub mod renamed_table;
pub mod space_grantees;
