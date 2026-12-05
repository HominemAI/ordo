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
        let mut held: Vec<_> = engine
            .spaces_of(principal)
            .into_iter()
            .filter(|(_, _, status)| *status == MembershipStatus::Active)
            .collect();
        held.sort_by(|a, b| a.0 .0.cmp(&b.0 .0));
        let mut out = Vec::new();
        for (space, role, _) in held {
            let tenant = match &self.pool {
                Some(pool) => crate::tenants::lookup(pool, &space.0).await.ok().flatten(),
                None => None,
            };
            let name = tenant.as_ref().map(|t| t.name.clone());
            let word = match role {
                Some(ordo_identity::Role::Owner) => Some("owner"),
                Some(ordo_identity::Role::Manager) => Some("manager"),
                Some(ordo_identity::Role::Editor) => Some("editor"),
                Some(ordo_identity::Role::Viewer) => Some("viewer"),
                None => None,
            };
            out.push(Listed {
                name,
                role: word.map(str::to_string),
                via: if role.is_some() { "member" } else { "guest" },
                space: space.0,
                tenant,
            });
        }
        out
    }
}
