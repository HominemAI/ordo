//! Running an op of a declared family ([`super::families`]): one arm per
//! family, and no catch-all, so a family with no arm does not compile.

use futures::future::BoxFuture;
use ordo_api::{BoundParams, ExecError, ExecResult};
use ordo_identity::principal::SpaceId;
use ordo_identity::AccessEngine;

use super::dispatch::person;
use super::families::Family;
use super::handles::{configured, wired};
use super::PlatformOps;

/// One call of a platform op. `caller` is the member id the door proved, in
/// `space`.
#[derive(Clone, Copy)]
pub(super) struct Call<'a> {
    pub name: &'a str,
    pub space: &'a str,
    pub bound: &'a BoundParams,
    pub caller: &'a str,
}

impl PlatformOps {
    /// Each arm is its own boxed future, so one family's state is never a
    /// stack slot of another's poll ([`PlatformOps::execute`]).
    pub(super) fn run_family<'a>(
        &'a self,
        family: Family,
        call: Call<'a>,
    ) -> BoxFuture<'a, Result<ExecResult, ExecError>> {
        match family {
            Family::Admission => Box::pin(self.admission_family(call)),
            Family::Origins => Box::pin(self.origins_family(call)),
            Family::Grantees => Box::pin(self.space_grantees(call)),
            Family::Credentials => Box::pin(self.credentials_family(call)),
            Family::Identity => Box::pin(self.identity_family(call)),
            Family::Shares => Box::pin(self.shares_family(call)),
            Family::Invites => Box::pin(self.invites_family(call)),
            Family::SelfServe => Box::pin(self.self_serve_family(call)),
            Family::Guest => Box::pin(self.guest_family(call)),
            Family::SessionPolicy => Box::pin(self.session_policy_family(call)),
            Family::GuessLimits => Box::pin(self.guess_limits_family(call)),
            Family::Touches => Box::pin(self.touches_family(call)),
            Family::EmailPolicy => Box::pin(self.email_policy_family(call)),
            Family::ShareLinks => Box::pin(self.share_links_family(call)),
            Family::ObservedCost => Box::pin(self.observed_cost_family(call)),
            Family::GrantKeys => Box::pin(self.grant_keys_family(call)),
            Family::Secrets => Box::pin(self.secrets_family(call)),
            Family::FnRuns => Box::pin(self.fn_runs_family(call)),
            Family::CommandLog => Box::pin(self.command_log_family(call)),
            Family::TenantList => Box::pin(self.tenant_list_family(call)),
            Family::Settings => Box::pin(self.settings_family(call)),
            Family::Quotas => Box::pin(self.quotas_family(call)),
            Family::SecurityRecord => Box::pin(self.security_record_family(call)),
        }
    }

    async fn admission_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        self.admission_ops()?
            .execute(c.name, c.space, c.bound, c.caller)
            .await
    }

    async fn origins_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        let origins = wired(&self.origins, "the origins ops", "for them")?;
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        origins
            .execute(c.name, c.space, c.bound, c.caller, at)
            .await
    }

    /// `std.space.setGrantee` and `std.space.grantees`
    /// (`crate::space_grantees`). The door has already let only the
    /// space's owner (or, for the list, a manager) through. Here:
    ///
    /// - a call through a grantee carries the grantee and calling space its
    ///   token names (`$agent`, `$peerFrom`), and the row must be theirs;
    /// - on a paused space, turning a row off answers, letting one in does
    ///   not (`plan-federation-service-spaces.md` 3);
    /// - a change is announced on `ordo.members`, as a membership change
    ///   is, for the replicas that will hold the list (I3).
    async fn space_grantees(
        &self,
        Call {
            name,
            space,
            bound,
            caller,
        }: Call<'_>,
    ) -> Result<ExecResult, ExecError> {
        use crate::space_grantees::{Outcome, Via, SET_GRANTEE};
        let list = wired(&self.grantees, "the grantee list ops", "for them")?;
        let text = |k: &str| bound.0.get(k).and_then(|v| v.as_str());
        let via = text(ordo_api::AGENT_PARAM)
            .and_then(crate::peer_door::grantee_of)
            .map(|grantee| Via {
                grantee,
                from: text(ordo_api::PEER_FROM_PARAM),
            });
        let on = bound.0.get("on").and_then(|v| v.as_bool()) == Some(true);
        if name == SET_GRANTEE && on {
            if let Some(pause) = &self.pause {
                crate::pause::held(&pause.spaces, space)?;
            }
        }
        let (out, outcome) = list
            .execute(name, space, bound, caller, via, (self.now)())
            .await?;
        if outcome == Outcome::Changed {
            if let Err(e) = crate::deploy::announce_members(list.pool(), space).await {
                eprintln!(
                    "space {space}: its grantee list changed, and the announcement to the other \
                     replicas failed ({e}); they follow at their next access refresh"
                );
            }
        }
        Ok(out)
    }

    /// A credential reset takes a member's passwords away, so with the
    /// tenant's own providers on it runs under the check that the tenant keeps
    /// an owner who signs in without them.
    async fn credentials_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        let ops = self.credential_ops()?;
        let run = || ops.execute(c.name, c.space, c.bound, c.caller);
        match self.tenant_connections.get().filter(|t| t.enabled) {
            Some(tc) if c.name == crate::credential_ops::RESET_CREDENTIAL => {
                let member = c
                    .bound
                    .0
                    .get("member")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or_default();
                let without = crate::tenant_providers::Without::MemberPasswords(member);
                tc.guarded(c.space, without, false, run).await
            }
            _ => run().await,
        }
    }

    async fn identity_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        self.identity_ops()?
            .execute(c.name, c.space, c.bound, c.caller)
            .await
    }

    async fn shares_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        let engine = self.engine();
        self.share_ops()?
            .execute(&engine, c.name, c.space, c.bound, c.caller)
            .await
    }

    async fn invites_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        let engine = self.engine();
        self.invite_ops()?
            .execute(&engine, c.name, c.space, c.bound, c.caller)
    }

    async fn self_serve_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        wired(&self.self_serve, "std.deployment.setSelfServe", "for it")?
            .execute(c.space, c.bound, c.caller)
            .await
    }

    async fn guest_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        wired(&self.guest, "std.deployment.setGuest", "for it")?
            .execute(c.space, c.bound, c.caller)
            .await
    }

    async fn session_policy_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        let ops = configured(
            &self.session_policy,
            "session settings need sign-in: this deployment has no ORDO_AUTH_METHODS",
        )?;
        if c.name == crate::session_policy::SET_TENANT {
            closed_to_tenant(&self.engine(), c.name, c.space, c.caller)?;
        }
        ops.execute(c.name, c.space, c.bound, c.caller).await
    }

    async fn guess_limits_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        let ops = configured(
            &self.guess_limits,
            "the password slowdown needs sign-in: this deployment has no \
             ORDO_AUTH_METHODS",
        )?;
        if c.name == crate::guess_limits::SET_TENANT {
            closed_to_tenant(&self.engine(), c.name, c.space, c.caller)?;
        }
        ops.execute(c.name, c.space, c.bound, c.caller).await
    }

    async fn touches_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        wired(&self.touches, "the touch ops", "for them")?
            .execute(c.name, c.space, c.bound, c.caller, self.members.as_deref())
            .await
    }

    async fn email_policy_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        configured(
            &self.contact,
            "an email requirement needs sign-in: this deployment has no \
             ORDO_AUTH_METHODS",
        )?
        .execute(c.name, c.space, c.bound, c.caller)
        .await
    }

    async fn share_links_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        let engine = self.engine();
        if c.name == crate::share_links::SET_PASSWORD_LIMITS {
            closed_to_tenant(&engine, c.name, c.space, c.caller)?;
        }
        self.link_ops()?
            .execute(&engine, c.name, c.space, c.bound, c.caller)
            .await
    }

    async fn observed_cost_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        wired(&self.observed_cost, "std.deployment.observedCost", "for it")?
            .execute(c.space, c.bound)
    }

    async fn grant_keys_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        let ops = wired(&self.grant_keys, "the API key ops", "for them")?;
        // The row and the record name the principal, as console keys do.
        let principal = person(&self.engine(), c.space, c.caller).0;
        let out = ops.execute(c.name, c.space, c.bound, &principal).await?;
        // Each replica proves keys from memory: the others read them again
        // now, and at the latest at their next access refresh.
        if c.name != crate::grant_keys::KEYS {
            if let Err(e) = crate::deploy::announce_members(ops.keys.pool(), c.space).await {
                eprintln!(
                    "an API key changed, and the announcement to the other replicas \
                     failed ({e}); they follow at their next access refresh"
                );
            }
        }
        Ok(out)
    }

    async fn secrets_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        let ops = wired(&self.secrets, "the secret ops", "for them")?;
        // The record names the principal, as console keys do.
        let principal = person(&self.engine(), c.space, c.caller).0;
        ops.execute(c.name, c.space, c.bound, &principal).await
    }

    async fn fn_runs_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        wired(&self.fn_runs, "the function-run ops", "for them")?
            .execute(c.name, c.space, c.bound)
            .await
    }

    async fn command_log_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        let ops = wired(&self.command_log, "the command log ops", "for them")?;
        // The record names the principal, as console keys do.
        let principal = person(&self.engine(), c.space, c.caller).0;
        ops.execute(c.name, c.space, c.bound, &principal).await
    }

    async fn tenant_list_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        let ops = wired(&self.tenant_list, "std.deployment.tenants", "for it")?;
        let engine = self.engine();
        ops.execute(&engine, c.space, c.bound, c.caller).await
    }

    async fn settings_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        wired(&self.settings, "std.deployment.settings", "for it")?
            .execute(c.space, c.bound)
            .await
    }

    async fn quotas_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        wired(&self.quotas, "the quota ops", "for them")?
            .execute(c.name, c.space, c.bound, c.caller)
            .await
    }

    async fn security_record_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        wired(
            &self.security_record,
            "std.deployment.securityEvents",
            "for it",
        )?
        .execute(c.space, c.bound)
        .await
    }
}

/// Refuse a tenant setter the app developer has closed to the caller's role
/// (`session_policy::closed_by_template_for`). One check for every setter a
/// tenant may be refused, read from the engine the op answers from.
fn closed_to_tenant(
    engine: &AccessEngine,
    name: &str,
    space: &str,
    caller: &str,
) -> Result<(), ExecError> {
    let who = person(engine, space, caller);
    let role = engine
        .standing(&SpaceId(space.to_string()), &who)
        .and_then(|(r, _)| r);
    match crate::session_policy::closed_by_template_for(
        name,
        &crate::access_template::current(),
        role,
    ) {
        Some(why) => Err(ExecError::new(ordo_api::ErrorCode::TenantRefused, why)),
        None => Ok(()),
    }
}
