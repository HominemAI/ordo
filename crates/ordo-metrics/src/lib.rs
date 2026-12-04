//! **Observability**: the counter substrate behind `/metrics` and the two
//! mandatory security alerts ([`metrics`]), the observed op cost table
//! ([`observed_cost`]), this node's row in `$nodes` ([`node_status`]) and
//! the decrypt ledger ([`decrypt_seen`]).
//!
//! Its own crate since 2026-12-04, lifted out of `ordo-host`
//! (`docs/plan-host-split.md`, "Observability"), layer `service`. It never
//! depends on the host. The host re-exports each module at its old path, so
//! `ordo_host::metrics::...` still names the same items.

pub mod decrypt_seen;
pub mod metrics;
pub mod node_status;
pub mod observed_cost;
