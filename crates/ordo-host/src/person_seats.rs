//! **A person's seats**: every space a principal holds a seat in, with the
//! role's word, the seat's status and the tenant's registry row. Read from
//! the engine the door decides with, so a removed or suspended seat is as
//! fresh here as at the door.
//!
//! One source for the two lists a person reads: `GET /auth/spaces`
//! (`auth::spaces`, active seats with `via`) and `std.person.tenants`
//! (`platform_ops`, every seat with its `status`). Each shapes its own rows
//! from these, so the two cannot disagree about which seats or which role.

use ordo_exec::Pool;
use ordo_identity::{AccessEngine, MembershipStatus, PrincipalId};

/// One seat a person holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seat {
    pub space: String,
    /// The role's word, or `None` for a guest seat.
    pub role: Option<&'static str>,
    pub status: MembershipStatus,
    /// The tenant's registry row, for its name and its pause. `None` for a
    /// space the registry does not hold, such as the deployment's own.
    pub tenant: Option<crate::tenants::Tenant>,
}

/// Every seat `principal` holds, suspended ones included, in space id
/// order, from `engine` (the one the door decides with) and `pool` (the
/// tenant registry, for names; `None` names nobody).
pub async fn seats(
    engine: &AccessEngine,
    pool: Option<&Pool>,
    principal: &PrincipalId,
) -> Vec<Seat> {
    let mut held = engine.spaces_of(principal);
    held.sort_by(|a, b| a.0 .0.cmp(&b.0 .0));
    let mut out = Vec::with_capacity(held.len());
    for (space, role, status) in held {
        let tenant = match pool {
            Some(pool) => crate::tenants::lookup(pool, &space.0).await.ok().flatten(),
            None => None,
        };
        out.push(Seat {
            space: space.0,
            role: role.map(ordo_identity::Role::as_str),
            status,
            tenant,
        });
    }
    out
}
