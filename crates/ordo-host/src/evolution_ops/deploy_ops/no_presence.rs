//! The version moves that ask no passkey touch, and the move ops' names. A
//! leaf: the presence policy reads [`NO_PRESENCE`] without reaching the
//! deploy door.

/// **Move one tenant to a stored version, now** (`plan-versions.md` §1.3,
/// increment 3): the move on demand (owner, 2026-11-05). A door op, so the
/// app developer's own system can drive moves as well as a person.
pub const PIN: &str = "std.deployment.pin";
/// **Move one tenant off a revoked version, now** (ruled 2026-11-05): the
/// move on demand, by the deployment owner or the app developer's own
/// system, to the target the developer chose.
pub const MOVE_OFF_REVOKED: &str = "std.deployment.moveOffRevoked";
/// Where one tenant goes off a revoked version, set or cleared.
pub const SET_MOVE_TARGET: &str = "std.deployment.setMoveTarget";

/// The ops that move tenants between versions and ask no passkey touch, of
/// a person or a system, strict deployment or not. The owner, 2026-11-05:
/// *"They could be moving many at a time, It would be ridiculous to ask for
/// each one. If they are logged in they proved their access."* A system
/// caller is never asked either (same day). The role gate is unchanged:
/// deployment owner only, on the deployment's own space, and a delegated
/// token stays refused (`delegable.rs`: platform writes are not delegable).
///
/// The moves off a revoked version and their target are moves too
/// (2026-11-05), and so is the tenant's own move when the app developer
/// grants it: the grant is the control.
///
/// A rollout's controls are moves too: no reauth (§3.7, owner 2026-11-05).
pub const NO_PRESENCE: [&str; 11] = [
    PIN,
    MOVE_OFF_REVOKED,
    SET_MOVE_TARGET,
    crate::revoked_moves::MOVE_SELF,
    crate::rollouts::START,
    crate::rollouts::RESUME,
    crate::rollouts::SKIP,
    crate::rollouts::RETRY,
    crate::rollouts::ABORT,
    crate::rollouts::FINISH,
    crate::rollouts::HOLD,
];
