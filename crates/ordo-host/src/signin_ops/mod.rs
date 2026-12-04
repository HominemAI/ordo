//! The operations over `ordo-signin`, which sits a layer below.
//!
//! Sign-in holds the stores and the policy: identities, credentials,
//! members, invites, admission, recovery and tenant providers. These files
//! are the op surfaces over them: op specs, `execute` dispatch and wiring.
//! Each module is re-exported at the crate root, so its old path keeps
//! resolving. `auth` stays outside this group.

pub mod admission_ops;
pub mod consent;
pub mod console_key_ops;
pub mod credential_ops;
pub mod identity_ops;
pub mod identity_removal;
pub mod invite_ops;
pub mod member_ops;
pub mod people_ops;
pub mod profile_ops;
pub mod recovery_hold;
pub mod self_serve_ops;
pub mod tenant_provider_ops;
