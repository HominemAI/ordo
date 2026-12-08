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

impl TenantLister {
    /// The active tenants `principal` belongs to, by tenant id.
    pub async fn list(&self, principal: &PrincipalId) -> Vec<Listed> {
        let engine = (self.engine)();
        crate::person_seats::seats(&engine, self.pool.as_ref(), principal)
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
