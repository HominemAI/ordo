//! The ops no presence setting may exempt. A leaf: the presence policy
//! reads it without reaching the console key ops and the tenant ops they
//! open.

use ordo_signin::console_keys::{ADD, REVOKE};

/// The ops `ORDO_STEP_UP_EXEMPT_OPS` can never exempt: who holds a console
/// key is decided with the owner's own touch, always. So is breaking glass
/// on the rehearsal gate (owner, 2026-11-25), which skips the staging
/// check and always asks the deployment owner to reauth.
pub const NEVER_EXEMPT: [&str; 3] = [ADD, REVOKE, crate::rehearsals::BREAK_GLASS];
