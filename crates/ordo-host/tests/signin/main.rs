//! Sign-in, admission, identity and membership tests, one program.
//!
//! Each module was its own test program until 2026-12-04 (owner ruling:
//! group the small ones). A test is named `<module>::<test>`.

#[path = "../oauth2_support/mod.rs"]
mod oauth2_support;
#[path = "../oidc_support/mod.rs"]
mod oidc_support;
#[path = "../refine_support/mod.rs"]
mod refine_support;

mod admission;
mod auth_ceremony;
mod auth_door;
mod auth_guest;
mod auth_handoff;
mod auth_human;
mod auth_invitation;
mod auth_linking;
mod auth_methods;
mod auth_oauth2;
mod auth_passkey;
mod console_key;
mod enrolment;
mod first_comer;
mod identity_service_oidc;
mod identity_tokens;
mod membership_commands;
mod membership_status;
mod my_tenants;
mod passkey_attacks;
mod presence;
mod signin_enrolment;
