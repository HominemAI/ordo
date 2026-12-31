//! The pause ops' names. A leaf: the op families read these without
//! reaching the pause policy.

/// The tenant pauses itself. Granted to no role until the app developer
/// names some ([`PAUSE_ROLES_ENV`]).
pub const PAUSE: &str = "std.space.pause";
/// The tenant lifts its own pause. Granted as [`RESUME_ROLES_ENV`] says.
pub const RESUME: &str = "std.space.resume";
/// The deployment owner pauses a tenant, from the deployment's own space.
pub const PAUSE_TENANT: &str = "std.deployment.pauseTenant";
/// The deployment owner resumes a tenant, from the deployment's own space.
pub const RESUME_TENANT: &str = "std.deployment.resumeTenant";
