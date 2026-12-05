//! The names of the access-profile and group ops. The ops themselves are the
//! host's `profile_ops`; these names are here so the pause policy, the
//! console's reach and the op tables can name an op without naming the code
//! that runs it.

pub const PROFILE: &str = "std.space.profile";
pub const SET_OP_ACCESS: &str = "std.space.setOpAccess";
pub const RESET_OP_ACCESS: &str = "std.space.resetOpAccess";
pub const SET_MEMBER_ACCESS: &str = "std.space.setMemberAccess";
pub const CREATE_GROUP: &str = "std.space.createGroup";
pub const ADD_TO_GROUP: &str = "std.space.addToGroup";
pub const REMOVE_FROM_GROUP: &str = "std.space.removeFromGroup";
pub const DELETE_GROUP: &str = "std.space.deleteGroup";
pub const GROUPS: &str = "std.space.groups";

/// Every op of this module.
pub const OPS: [&str; 9] = [
    PROFILE,
    SET_OP_ACCESS,
    RESET_OP_ACCESS,
    SET_MEMBER_ACCESS,
    CREATE_GROUP,
    ADD_TO_GROUP,
    REMOVE_FROM_GROUP,
    DELETE_GROUP,
    GROUPS,
];

/// The two reads.
pub fn is_read(op: &str) -> bool {
    op == PROFILE || op == GROUPS
}
