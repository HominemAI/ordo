//! The secret ops' names. A leaf: the op families read these without
//! reaching the secret store.

pub const SET: &str = "std.deployment.setSecret";
pub const LIST: &str = "std.deployment.secrets";
pub const REMOVE: &str = "std.deployment.removeSecret";
