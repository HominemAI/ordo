//! The apply op's name. A leaf: the op families read it without reaching
//! the apply.

/// `std.deployment.apply` — apply a program to this deployment.
///
/// `std.deployment.*` rather than `std.space.*`, and the namespace is the
/// gate restated in the name. Every other platform op acts on the space it
/// is bound to; this one acts on the deployment that holds every space, and
/// a name that read as a space's would invite exactly the reading the
/// apply's own home-space check exists to refuse.
pub const APPLY: &str = "std.deployment.apply";
