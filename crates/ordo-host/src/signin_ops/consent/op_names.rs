//! The consent ceremony's op names. A leaf: the op families read these without
//! reaching the ceremony.

/// The disclosure, for the person the request names.
pub const REVIEW: &str = "std.delegation.review";
/// Yes. Asks for presence unless the app developer exempted it.
pub const APPROVE: &str = "std.delegation.approve";
/// No.
pub const DECLINE: &str = "std.delegation.decline";
/// The caller's requests and delegations in this tenant.
pub const MINE: &str = "std.delegation.mine";
/// End one of the caller's delegations.
pub const REVOKE: &str = "std.delegation.revoke";

/// Every op of this module, for registration.
pub const OPS: [&str; 5] = [REVIEW, APPROVE, DECLINE, MINE, REVOKE];
