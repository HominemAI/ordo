//! **Sign-in**: who a person is and how they prove it. Sign-in tickets and
//! sessions, passkeys, second factors and recovery, outside providers
//! (OIDC and federation), admission and enrolment, and the directory of
//! principals.
//!
//! Stage 1 of taking sign-in out of the host (`docs/plan-host-split.md`,
//! "Auth"): the files moved here and nothing else changed. `lib.rs`
//! re-exports each module at its old path, so `crate::auth::...` and
//! `ordo_host::tickets::...` still name the same items. The op surfaces
//! (`identity_ops`, `credential_ops` and the like) stay in the host.

pub mod access_template;
pub mod admission;
pub mod auth;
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
pub mod tickets;
