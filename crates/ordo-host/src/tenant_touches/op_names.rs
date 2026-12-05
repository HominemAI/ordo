//! The tenant-touch op names. A leaf: the op tables read these without
//! reaching the ops.

/// The app developer's exposure, and its history.
pub const TOUCHES: &str = "std.deployment.tenantTouches";
/// Change the exposure of one situation, with a reason.
pub const EXPOSE: &str = "std.deployment.exposeTouch";
/// What a tenant may choose, what it chose, and what is in force.
pub const SPACE_TOUCHES: &str = "std.space.touches";
/// A tenant's owner turns one exposed touch on or off, or back to the
/// deployment's.
pub const SET_TOUCH: &str = "std.space.setTouch";

/// Every op of this module.
pub const OPS: [&str; 4] = [TOUCHES, EXPOSE, SPACE_TOUCHES, SET_TOUCH];
