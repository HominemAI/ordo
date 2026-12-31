//! The branch ops' names. A leaf: the op families read these without
//! reaching the branches.

/// The branches this deployment holds, with which are idle.
pub const BRANCHES: &str = "std.deployment.branches";
/// Remove one branch's tenant: its database and its keys.
pub const DELETE_BRANCH: &str = "std.deployment.deleteBranch";
/// Set `branch.idle_list_after`, with a reason.
pub const SET_SETTING: &str = "std.deployment.setBranchSetting";
