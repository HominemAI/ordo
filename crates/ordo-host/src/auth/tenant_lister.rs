//! Where a person's own list of tenants is read from ([`super::spaces`] is
//! the route): the door's live engine, and the control database for names.
//!
//! A leaf of `auth`: it names no route, so the state that holds it does not
//! reach one.

use std::sync::Arc;

use ordo_exec::Pool;
use ordo_identity::{AccessEngine, MembershipStatus, PrincipalId};

/// Where the list is read from: the door's live engine, and the control
/// database for a tenant's name.
pub struct TenantLister {
    /// The engine the door decides with, read on every call, because a
    /// program swap or a membership change installs a new one.
    pub engine: Arc<dyn Fn() -> Arc<AccessEngine> + Send + Sync>,
    /// The tenant registry, for names. `None` names nobody.
    pub pool: Option<Pool>,
}

/// One tenant a person belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub space: String,
    pub name: Option<String>,
    pub role: Option<String>,
    pub via: &'static str,
    /// The tenant's registry row, for its pause (27ar). `None` for a tenant
    /// the registry does not hold, which reads as active.
    pub tenant: Option<crate::tenants::Tenant>,
}

/// One seat a person holds: what `GET /auth/spaces` and
/// `std.person.tenants` both list, read once here so the two cannot
/// disagree about which seats or which role.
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

impl TenantLister {
    /// The active tenants `principal` belongs to, by tenant id.
    pub async fn list(&self, principal: &PrincipalId) -> Vec<Listed> {
        let engine = (self.engine)();
        seats(&engine, self.pool.as_ref(), principal)
            .await
            .into_iter()
            .filter(|s| s.status == MembershipStatus::Active)
            .map(|s| Listed {
                name: s.tenant.as_ref().map(|t| t.name.clone()),
                role: s.role.map(str::to_string),
                via: if s.role.is_some() { "member" } else { "guest" },
                space: s.space,
                tenant: s.tenant,
            })
            .collect()
    }
}
