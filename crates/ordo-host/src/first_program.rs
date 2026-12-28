//! **The door before the first program**, on a deployment with no identity
//! service (owner, 2026-12-27: the first apply works through the door).
//!
//! There, a deployment owner is an owner row in `members`, and the first
//! program makes that table. Until it exists the directory reads each person
//! `ORDO_DEPLOYMENT_OWNERS` names as that row ([`NamedOwners::rows`]), so the
//! one access engine decides for them as for any owner: session, role,
//! second step and reauth. Their profile holds [`OPENED`] and nothing else.
//!
//! # How it closes
//!
//! `members` existing closes it, not the door's next rebuild:
//!
//! - [`FirstProgram::closed`] asks the database before each opened op;
//! - an apply asks again under the apply lock
//!   (`apply_op::FIRST_APPLY_OP_LABEL`), so of two first applies one runs;
//! - the rebuild that first finds `members` writes the owners' rows before
//!   it installs the door (`runtime::access`), so no owner is left out,
//!   whether or not anything was activated.

use std::sync::Arc;

use ordo_api::ExecError;
use ordo_exec::{Pool, TextRow};
use ordo_identity::principal::{AccessProfile, Role, SpaceId};
use ordo_identity::AccessEngine;

/// The ops a named owner may call before the first program: the apply, and
/// the read `ordo apply` makes before it to learn which environment this is.
/// Its wait after the apply reads `/health/deploy`, which asks for no token.
pub const OPENED: [&str; 2] = [crate::apply_op::APPLY, crate::deploy_ops::ENVIRONMENTS];

/// The owners `ORDO_DEPLOYMENT_OWNERS` names, and the deployment's own
/// space, which they own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedOwners {
    pub home: String,
    pub principals: Vec<String>,
}

impl NamedOwners {
    /// `None` when the setting names nobody.
    pub fn of(home: &str, principals: &[String]) -> Option<NamedOwners> {
        (!principals.is_empty()).then(|| NamedOwners {
            home: home.to_string(),
            principals: principals.to_vec(),
        })
    }

    /// Each owner as the `members` row they will have, in
    /// [`crate::MEMBERS_SQL`]'s columns. The row id is the principal: the
    /// real id is made with the real row.
    pub fn rows(&self) -> Vec<TextRow> {
        let row = |principal: &String| {
            [
                self.home.as_str(),
                principal.as_str(),
                "owner",
                "active",
                principal.as_str(),
                "principal",
            ]
            .map(|cell| Some(cell.to_string()))
            .to_vec()
        };
        self.principals.iter().map(row).collect()
    }
}

/// Cut the profile of `home` to [`OPENED`], for the owner alone.
pub fn cut_profile(engine: &mut AccessEngine, home: &str) {
    let profile = OPENED
        .iter()
        .fold(AccessProfile::new(), |p, op| p.allow(Role::Owner, op));
    engine.set_profile(&SpaceId(home.to_string()), profile);
}

/// What the platform ops ask before and after an op a named owner calls
/// before the first program.
pub struct FirstProgram {
    pub owners: NamedOwners,
    /// The control database, where the first program makes `members`.
    pub pool: Pool,
    /// Whether the door serving now was built before `members` existed.
    pub before_members: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Rebuilds this replica's door, which writes the owners' rows.
    pub rebuild: crate::member_ops::Refresh,
}

impl FirstProgram {
    /// Did the door let `caller` call `op` as a named owner with no row?
    pub fn admitted(&self, op: &str, caller: &str) -> bool {
        OPENED.contains(&op)
            && self.owners.principals.iter().any(|p| p == caller)
            && (self.before_members)()
    }

    /// Whether `members` exists, asked of the database. When it does the
    /// door is rebuilt, so the caller's next request meets their own row.
    pub async fn closed(&self) -> Result<bool, ExecError> {
        let made = self
            .pool
            .table_exists("members")
            .await
            .map_err(ordo_api::op_store_unavailable)?;
        if made {
            if let Err(e) = (self.rebuild)(&self.owners.home).await {
                eprintln!(
                    "deployment owners: the door was not rebuilt after `members` was made \
                     ({e}); the access refresh tries again"
                );
            }
        }
        Ok(made)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_setting_that_names_nobody_opens_nothing() {
        assert_eq!(NamedOwners::of("system", &[]), None);
    }

    #[test]
    fn a_named_owner_reads_as_an_active_owner_row_of_the_deployments_own_space() {
        let named = NamedOwners::of("system", &["usr_ada".to_string()]).expect("named");
        let row: Vec<String> = named.rows().remove(0).into_iter().flatten().collect();
        assert_eq!(
            row,
            [
                "system",
                "usr_ada",
                "owner",
                "active",
                "usr_ada",
                "principal"
            ]
        );
    }
}
