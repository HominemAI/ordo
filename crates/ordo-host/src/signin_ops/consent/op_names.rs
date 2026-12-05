//! The consent ceremony's op names and who may call them. A leaf: the
//! delegation setting and the op tables read these without reaching the
//! ceremony.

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

/// Every role may call them: a person lends their own rights, whatever
/// their role, and the delegation never exceeds that role.
pub fn any_member(name: &str) -> bool {
    OPS.contains(&name)
}

/// Only the approval asks for presence. Reading, declining, listing and
/// revoking take nothing away from anyone but the agent.
pub fn asks_presence(name: &str) -> bool {
    name == APPROVE
}
