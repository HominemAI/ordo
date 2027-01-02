//! The security stream over Postgres (`security-logging-design.md` §6.1).
//!
//! The drainer that moves entries from `ordo_secevent::Recorder` to the
//! database, the boot record, the deployment's own record read through the
//! door, and client attestation: the signed head, its ops and the webhook
//! delivery. `ordo-secevent` holds the stream itself and stays
//! driver-free. `tightened` and the op wiring stay in `ordo-host`, which
//! re-exports each module here at its old path
//! (`docs/plan-host-split.md`, "Security stream").

pub mod attest;
pub mod attest_ops;
pub mod attestdrain;
pub mod boot_record;
pub mod key_needs;
pub mod secdrain;
pub mod security_record;
