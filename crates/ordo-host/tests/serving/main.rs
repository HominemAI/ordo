//! The serving path: HTTP, the door, limits, routes and the security drain.
//!
//! Each module was its own test program until 2026-12-04 (owner ruling:
//! group the small ones). A test is named `<module>::<test>`.

#[path = "../refine_support/mod.rs"]
mod refine_support;

mod arithmetic_class;
mod assistant_app;
mod door_behind;
mod door_stale_grace;
mod health;
mod http;
mod input_caps;
mod noisy_neighbour;
mod one_resolver;
mod opslog_d2;
mod public_name_collision;
mod public_path;
mod refine_paging;
mod sealed_reads;
mod secdrain_checkpoint;
mod secdrain_routing;
mod secdrain_shutdown;
mod served_routes;
mod share_contract;
mod store_busy;
mod text_params;
mod upload_seam;
