//! Peer, external entity, grant, delegation and attestation tests.
//!
//! Each module was its own test program until 2026-12-04 (owner ruling:
//! group the small ones). A test is named `<module>::<test>`.

#[path = "../oidc_support/mod.rs"]
mod oidc_support;
#[path = "../refine_support/mod.rs"]
mod refine_support;

mod attest;
mod attest_webhook;
mod consumer_grants;
mod delegation;
mod external_drift;
mod external_entities;
mod external_review;
mod grants;
mod peer_chain;
mod peer_consumer;
mod peer_direct;
mod peer_door;
mod peer_entities;
mod peer_reads;
mod reader_grants;
