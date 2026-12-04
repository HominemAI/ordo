//! **Sign-in**: who a person is and how they prove it. Sign-in tickets and
//! sessions, passkeys, second factors and recovery, outside providers
//! (OIDC and federation), admission and enrolment, and the directory of
//! principals.
//!
//! Stage 1 of taking sign-in out of the host (`docs/plan-host-split.md`,
//! "Auth"): the files moved here and nothing else changed. `lib.rs`
//! re-exports each module at its old path, so `ordo_host::tickets::...`
//! still names the same items. The op surfaces (`identity_ops`,
//! `credential_ops` and the like) and the HTTP sign-in app (`auth`, stage 2)
//! stay in the host; `store_failure` is the part of the app kept here.

pub mod access_template;
pub mod admission;
pub mod ceremonies;
pub mod contact_email;
pub mod credentials;
pub mod email_code;
pub mod enrolment;
pub mod federation;
pub mod guess_limits;
pub mod identity_keys;
pub mod layered_limits;
pub mod oidc;
pub mod passkeys;
pub mod pgsync;
pub mod principal_directory;
pub mod recovery;
pub mod recovery_codes;
pub mod recovery_settings;
pub mod renewal;
pub mod second_factor_store;
pub mod second_factors;
pub mod security_level;
pub mod session_policy;
pub mod sessions;
pub mod store_failure;
pub mod tickets;
