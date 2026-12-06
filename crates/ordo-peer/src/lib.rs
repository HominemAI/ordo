//! Federation: calls between Ordo deployments (`plan-federation-grants.md`).
//!
//! The consumer's side, the client to another deployment's door and the
//! key it signs with, and what both sides keep: the grants a holder gives
//! and what a consumer learns of each holder. The holder's door (`peer_door`) and the
//! peer ops stay in `ordo-host`, which re-exports each module here at its
//! old path (`docs/plan-host-split.md`, "Federation").

pub mod consumer_grants;
pub mod peer_client;
pub mod peer_key;
pub mod peer_reads;
pub mod peer_settings;
pub mod peer_uses;
pub mod peer_watch;
