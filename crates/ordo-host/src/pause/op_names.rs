//! The pause ops' names, and the settings that grant the tenant's two. A leaf: the op families read these without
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

/// The tenant roles that hold `std.space.pause`. Unset or empty: none.
pub const PAUSE_ROLES_ENV: &str = "ORDO_TENANT_PAUSE_ROLES";
/// The tenant roles that hold `std.space.resume`. Unset: the pause roles.
pub const RESUME_ROLES_ENV: &str = "ORDO_TENANT_RESUME_ROLES";
