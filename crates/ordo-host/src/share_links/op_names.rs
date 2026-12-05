//! The share link ops' names. A leaf: the pause policy, the console's
//! reach and the op tables read these without reaching the link ops
//! themselves.

pub const SHARE_LINK: &str = "std.space.shareLink";
pub const REVOKE_LINK: &str = "std.space.revokeLink";
pub const LINKS: &str = "std.space.links";
pub const SET_LINK_LIFETIME: &str = "std.space.setShareLinkLifetime";

pub const SET_LINK_PASSWORD: &str = "std.space.setLinkPassword";
/// A link's maximum number of opens: a number, or `none`.
pub const SET_LINK_MAX_OPENS: &str = "std.space.setLinkMaxOpens";
/// The app developer's password limits, in the deployment's own space.
pub const SET_APP_PASSWORD_LIMITS: &str = "std.deployment.setLinkPasswordLimits";
