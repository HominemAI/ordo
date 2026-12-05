//! The people reads' names. A leaf: the pause policy, the console's reach
//! and the op tables read these without reaching the reads themselves.

pub const MEMBERS: &str = "std.space.members";
pub const GRANTS: &str = "std.space.grants";
pub const GROUP_MEMBERS: &str = "std.space.groupMembers";
pub const CALLABLE_BY: &str = "std.space.callableBy";

/// Every op of this module.
pub const OPS: [&str; 4] = [MEMBERS, GRANTS, GROUP_MEMBERS, CALLABLE_BY];
