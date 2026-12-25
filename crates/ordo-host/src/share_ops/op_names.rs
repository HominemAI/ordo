//! The share ops' names and the share grant's id prefix. A leaf: the pause
//! policy, the console's reach and the op tables read these without
//! reaching the share ops themselves.

pub const SHARE: &str = "std.space.share";
pub const REVOKE_SHARE: &str = "std.space.revokeShare";
/// `std.space.shares`: the tenant's outgoing guest shares, one row per live
/// seat, with its ops and expiry (owner ruling 2026-10-05,
/// `small-readbacks`). The seat id is what `revokeShare` takes.
pub const SHARES: &str = "std.space.shares";

/// Every op of this module, for registration.
pub const OPS: [&str; 3] = [SHARE, REVOKE_SHARE, SHARES];

/// Every share grant's id starts with this
/// ([`ordo_identity::grants::SHARE_GRANT_PREFIX`]).
pub use ordo_identity::grants::SHARE_GRANT_PREFIX as GRANT_PREFIX;
