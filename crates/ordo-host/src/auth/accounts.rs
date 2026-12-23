//! What deleting one's own account reads beyond the authentication state:
//! the release rule and the door's engine, and the tenants that still hold
//! a person ([`super::account`] is the route).
//!
//! A leaf of `auth`: it names no route, so the state that holds it does not
//! reach one.

use std::sync::Arc;

use ordo_identity::{AccessEngine, MembershipStatus, PrincipalId};
use serde_json::{json, Value};

use crate::release_ops::{Bar, ReleaseOps};

/// What the route needs beyond the authentication state.
pub struct Accounts {
    /// Each tenant's release rule, evaluated for the refusal body; and the
    /// control database, which is the membership commands'.
    pub release: Arc<ReleaseOps>,
    /// The engine the door decides with, read on every call.
    pub engine: Arc<dyn Fn() -> Arc<AccessEngine> + Send + Sync>,
    /// The app developer's account removal setting. Default: never.
    pub removal: crate::account_removal::Removal,
}

impl Accounts {
    /// One row per tenant that still holds the person, with what stands in
    /// the way. Empty when nothing does.
    /// A store that did not answer keeps its class: a busy one is busy.
    pub async fn standing(
        &self,
        principal: &PrincipalId,
    ) -> Result<Vec<Value>, ordo_fault::StoreFault> {
        let control = self.release.members.control.clone();
        let mut held: Vec<_> = (self.engine)().spaces_of(principal);
        held.sort_by(|a, b| a.0 .0.cmp(&b.0 .0));
        let mut rows = Vec::new();
        let mut listed: Vec<String> = Vec::new();
        for (space, role, status) in held {
            let bar = self
                .release
                .bar_for(&space.0, &principal.0)
                .await
                .map_err(crate::store_failure::exec_fault)?;
            let Some(bar) = bar else {
                continue;
            };
            let mut row = json!({
                "space": space.0,
                "name": name_of(&control, &space.0).await,
                "role": role.map(role_word),
                "status": match status {
                    MembershipStatus::Active => "active",
                    MembershipStatus::Suspended => "suspended",
                },
                "bar": bar.word(),
            });
            if let Bar::Held(atoms) = &bar {
                row["held"] = json!(atoms);
            }
            listed.push(space.0.clone());
            rows.push(row);
        }
        // A tenant of their own with no seat in it still holds them: it is
        // theirs to delete or hand on.
        if control
            .table_exists("$spaces")
            .await
            .map_err(ordo_exec::store_fault)?
        {
            if let Some(own) = crate::tenants::own_of(&control, &principal.0)
                .await
                .map_err(ordo_exec::store_fault)?
            {
                if !listed.contains(&own.id) {
                    rows.push(json!({
                        "space": own.id,
                        "name": own.name,
                        "role": null,
                        "status": null,
                        "bar": Bar::Own.word(),
                    }));
                }
            }
        }
        Ok(rows)
    }
}

async fn name_of(pool: &ordo_exec::Pool, space: &str) -> Option<String> {
    crate::tenants::lookup(pool, space)
        .await
        .ok()
        .flatten()
        .map(|t| t.name)
}

fn role_word(r: ordo_identity::Role) -> &'static str {
    match r {
        ordo_identity::Role::Owner => "owner",
        ordo_identity::Role::Manager => "manager",
        ordo_identity::Role::Editor => "editor",
        ordo_identity::Role::Viewer => "viewer",
    }
}
