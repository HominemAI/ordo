//! Running an op of a declared family ([`super::families`]): one arm per
//! family, and no catch-all, so a family with no arm does not compile.

use futures::future::BoxFuture;
use ordo_api::{BoundParams, ExecError, ExecResult};
use ordo_identity::principal::SpaceId;
use ordo_identity::AccessEngine;
use serde_json::json;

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
            Family::CallersOf => Box::pin(self.callers_of_family(call)),
            Family::Exit => Box::pin(self.exit_family(call)),
            Family::Attest => Box::pin(self.attest_family(call)),
            Family::Bucket => Box::pin(self.bucket_family(call)),
            Family::Leave => Box::pin(self.leave_family(call)),
            Family::OwnTenants => Box::pin(self.own_tenants_family(call)),
            Family::Consent => Box::pin(self.consent_family(call)),
            Family::Pause => Box::pin(self.pause_family(call)),
            Family::RevokedMoves => Box::pin(self.revoked_moves_family(call)),
            Family::Deploy => self.deploy_family(call),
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
            Family::Apply => Box::pin(self.apply_family(call)),
            Family::Clones => Box::pin(self.clones_family(call)),
            Family::Branches => Box::pin(self.branches_family(call)),
            Family::Reap => Box::pin(self.reap_family(call)),
            Family::TenantCreate => Box::pin(self.tenant_create_family(call)),
            Family::Members => Box::pin(self.members_family(call)),
            Family::TenantProviders => Box::pin(self.tenant_providers_family(call)),
            Family::Profiles => Box::pin(self.profiles_family(call)),
            Family::People => Box::pin(self.people_family(call)),
            Family::Peers => Box::pin(self.peers_family(call)),
            Family::Rehearsals => Box::pin(self.rehearsals_family(call)),
            Family::Windows => Box::pin(self.windows_family(call)),
            Family::TenantBuilds => Box::pin(self.tenant_builds_family(call)),
        }
    }

    async fn callers_of_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        self.callers_of(c.space, c.bound, c.caller).await
    }

    async fn own_tenants_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        self.my_tenants(c.space, c.caller).await
    }

    /// E7: with the identity settlement wired, a deletion is followed by
    /// what it does to the people the tenant made. The erasure has already
    /// happened by then, so a settlement that fails is reported in the
    /// answer and never turns a completed erasure into a refusal.
    async fn exit_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        let exit = self.exit()?;
        let mut out = exit.execute(c.name, c.space, c.bound, c.caller).await?;
        let Some(ids) = self
            .identities
            .as_ref()
            .filter(|_| c.name == crate::exit_ops::DELETE)
        else {
            return Ok(out);
        };
        let settled = match ids.after_delete(c.space, c.caller).await {
            Ok(o) => json!({
                "released": o.released,
                "removed": o.removed,
                "retired": o.retired,
            }),
            Err(e) => json!({ "error": e.to_string() }),
        };
        if let Some(row) = out.rows.first_mut() {
            row["identities"] = settled;
        }
        Ok(out)
    }

    async fn attest_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        self.attest()?
            .execute(c.name, c.space, c.bound, c.caller)
            .await
    }

    async fn bucket_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        self.buckets()?
            .execute(c.name, c.space, c.bound, c.caller)
            .await
    }

    /// A tenant keeps an owner who signs in without its own providers
    /// (`plan-tenant-providers.md` §8). The check and the write share the
    /// tenant's lock.
    async fn leave_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        let ops = self.release_ops()?;
        let run = || ops.execute(c.name, c.space, c.bound, c.caller);
        match self.tenant_connections.get().filter(|t| t.enabled) {
            Some(tc) => {
                let without = crate::tenant_providers::Without::Principal(c.caller);
                tc.guarded(c.space, without, false, run).await
            }
            None => run().await,
        }
    }

    async fn pause_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        self.pause_ops()?
            .execute(c.name, c.space, c.bound, c.caller)
            .await
    }

    /// Bound to the tenant: its own move off a revoked version, and its own
    /// version and label.
    async fn revoked_moves_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        let ops = self.apply_ops()?;
        crate::revoked_moves::execute(ops, c.name, c.space, c.caller).await
    }

    /// A plain function, not an `async fn`: a stored step's door op is deep
    /// enough without another poll frame around it
    /// (`crate::deploy_ops::execute_boxed`; Reported fix, 2026-11-25:
    /// `ordo evolve --run` overflowed a door task's 2 MiB worker stack).
    fn deploy_family<'a>(&'a self, c: Call<'a>) -> BoxFuture<'a, Result<ExecResult, ExecError>> {
        match self.apply_ops() {
            Ok(ops) => {
                let peers = self.peers();
                crate::deploy_ops::execute_boxed(ops, peers, c.name, c.space, c.bound, c.caller)
            }
            Err(e) => Box::pin(async move { Err(e) }),
        }
    }

    async fn consent_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        wired(&self.consent, "the delegation ops", "for them")?
            .execute(c.name, c.space, c.bound, c.caller)
            .await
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
        // The row and the record name the principal.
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
        // The record names the principal.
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
        // The record names the principal.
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

    /// Put the stored input caps (`limits.*`, 2026-11-25) in force before an
    /// evolution op checks a reason or a name. A deployment with no apply
    /// state holds the defaults.
    async fn refresh_input_caps(&self) {
        if let Ok(ops) = self.apply_ops() {
            let _ = crate::input_caps::refresh(&ops.pool).await;
        }
    }

    /// `std.deployment.apply`. With a branch named (`ordo apply --branch`,
    /// `plan-versions.md` §3.3) it takes the tenant ops too, to make the
    /// branch's tenant.
    async fn apply_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        if !crate::branches::names_branch(c.bound) {
            return crate::apply_op::apply(
                self.apply_ops()?,
                self.peers(),
                c.space,
                c.bound,
                c.caller,
            )
            .await;
        }
        let out = crate::branches::apply_op(
            self.apply_ops()?,
            self.peers(),
            self.tenant_ops()?,
            c.space,
            c.bound,
            c.caller,
        )
        .await;
        self.refresh_branch_access().await;
        out
    }

    async fn clones_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        self.refresh_input_caps().await;
        let clones = wired(&self.clones, "the clone ops", "for them")?;
        let peers = self.peers();
        clones
            .execute(peers, c.name, c.space, c.bound, c.caller)
            .await
    }

    async fn branches_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        let apply = self.apply_ops()?;
        let reap = self.reap.as_deref();
        let out = crate::branches::execute(apply, reap, c.name, c.space, c.bound, c.caller).await;
        self.refresh_branch_access().await;
        out
    }

    async fn reap_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        self.reap_ops()?.reap(c.space, c.bound, c.caller).await
    }

    async fn tenant_create_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        self.tenant_ops()?.create(c.space, c.bound, c.caller).await
    }

    /// A removal, a suspension or a demotion takes an owner away, so with
    /// the tenant's own providers on it runs under the check that the tenant
    /// keeps an owner who signs in without them.
    async fn members_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        let ops = self.member_ops()?;
        let run = || ops.execute(c.name, c.space, c.bound, c.caller);
        let tc = self.tenant_connections.get().filter(|t| t.enabled);
        let change = crate::tenant_providers::TenantConnections::member_change(c.name, c.bound);
        match (tc, change) {
            (Some(tc), Some(without)) => tc.guarded(c.space, without, false, run).await,
            _ => run().await,
        }
    }

    async fn tenant_providers_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        match self.tenant_connections.get() {
            Some(tc) => tc.execute(c.name, c.space, c.bound, c.caller).await,
            None => Err(ExecError::new(
                ordo_api::ErrorCode::TenantRefused,
                crate::tenant_providers::off_message(),
            )),
        }
    }

    async fn profiles_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        wired(&self.profiles, "the profile ops", "for them")?
            .execute(c.name, c.space, c.bound, c.caller)
            .await
    }

    async fn people_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        let state = crate::people_ops::PeopleState {
            members: &self.members,
            grants: self.grants.as_ref(),
            delegations: &self.delegations,
            now: self.now.as_ref(),
            engine: &|| self.engine(),
        };
        crate::people_ops::execute(&state, c.name, c.space, c.bound, c.caller).await
    }

    /// `std.peer.setGrantee` asks the granter and has its own path.
    async fn peers_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        if c.name == crate::peer_ops::SET_GRANTEE {
            return self.peer_set_grantee(c.space, c.bound, c.caller).await;
        }
        wired(&self.peer, "the ops between deployments", "for them")?
            .execute(c.name, c.space, c.bound, c.caller)
            .await
    }

    async fn rehearsals_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        self.refresh_input_caps().await;
        let clones = wired(&self.clones, "the rehearsal ops", "for them")?;
        let keys = clones.keys.as_ref();
        crate::rehearsals::execute(&clones.apply, keys, c.name, c.space, c.bound, c.caller).await
    }

    async fn windows_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        self.refresh_input_caps().await;
        let apply = self.apply_ops()?;
        crate::window_ops::execute(apply, c.name, c.space, c.bound, c.caller).await
    }

    async fn tenant_builds_family(&self, c: Call<'_>) -> Result<ExecResult, ExecError> {
        self.refresh_input_caps().await;
        let apply = self.apply_ops()?;
        crate::tenant_builds::execute(apply, c.name, c.space, c.bound, c.caller).await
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

/// The ratchet on op names that reach no arm (SOLID finding 5, part 2).
#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::Family;

    /// The crates whose `src` holds an op family.
    const CRATES: [&str; 5] = [
        "ordo-evolution",
        "ordo-host",
        "ordo-peer",
        "ordo-secstream",
        "ordo-signin",
    ];

    /// The files that still answer an unknown name in a fallback, as found
    /// on 2026-12-30. **It only shrinks**: never add a file. An entry whose
    /// file is converted may stay until the last slice empties the list.
    const FROZEN: [&str; 28] = [
        "ordo-evolution/src/evolve.rs",
        "ordo-evolution/src/orphan_ops.rs",
        "ordo-evolution/src/rehearsals.rs",
        "ordo-evolution/src/rollouts.rs",
        "ordo-evolution/src/tenant_builds.rs",
        "ordo-evolution/src/window_ops.rs",
        "ordo-host/src/evolution_ops/branch_ops.rs",
        "ordo-host/src/evolution_ops/clone_ops.rs",
        "ordo-host/src/evolution_ops/deploy_ops.rs",
        "ordo-host/src/fn_runs.rs",
        "ordo-host/src/secrets.rs",
        "ordo-host/src/share_ops.rs",
        "ordo-host/src/signin_ops/admission_ops.rs",
        "ordo-host/src/signin_ops/consent.rs",
        "ordo-host/src/signin_ops/credential_ops.rs",
        "ordo-host/src/signin_ops/identity_ops.rs",
        "ordo-host/src/signin_ops/invite_ops.rs",
        "ordo-host/src/signin_ops/member_ops.rs",
        "ordo-host/src/signin_ops/people_ops.rs",
        "ordo-host/src/signin_ops/profile_ops.rs",
        "ordo-host/src/signin_ops/tenant_provider_ops.rs",
        "ordo-host/src/tenant_ops/release_ops.rs",
        "ordo-host/src/tenant_touches.rs",
        "ordo-peer/src/space_grantees.rs",
        "ordo-signin/src/contact_email.rs",
        "ordo-signin/src/guess_limits.rs",
        "ordo-signin/src/session_policy.rs",
        "ordo-signin/src/tenant_origins.rs",
    ];

    /// The refusals in `source` that say a name "is not a(n) ... op",
    /// "command" or "read" from anywhere but an `ok_or_else`, which is where
    /// the one lookup by name (`ordo_api::op_enum!`) refuses. Comments are
    /// left out.
    fn fallbacks(source: &str) -> Vec<String> {
        const SAYS: &str = "is not a";
        let code: Vec<&str> = source
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect();
        let code = code.join("\n");
        code.match_indices(SAYS)
            .filter_map(|(at, _)| {
                let what = code[at + SAYS.len()..].split('"').next()?;
                let last = what.split_whitespace().last()?;
                let before = &code[..at];
                let looked_up = before.rfind("ok_or_else(") > before.rfind("=>");
                (["op", "command", "read"].contains(&last) && !looked_up)
                    .then(|| format!("{SAYS}{what}"))
            })
            .collect()
    }

    fn rust_files(dir: &Path, into: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("a source folder") {
            let path = entry.expect("a folder entry").path();
            if path.is_dir() {
                rust_files(&path, into);
            } else if path.extension().is_some_and(|e| e == "rs") {
                into.push(path);
            }
        }
    }

    /// An op with a row and a spec and no arm reaches a fallback, and fails
    /// at run time. With an op enum it does not compile.
    ///
    /// **What this cannot see.** It reads text. A bare `_ =>` that runs
    /// another op's code says nothing, so it passes here (`quotas.rs` and
    /// `peer_ops.rs` do that today). So does a refusal in other words
    /// (`pause.rs`). Those are for the reader of a change.
    #[test]
    fn no_new_family_answers_an_unknown_op_in_a_fallback() {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut found = Vec::new();
        for name in CRATES {
            let mut files = Vec::new();
            rust_files(&crates.join(name).join("src"), &mut files);
            for path in files {
                let source = std::fs::read_to_string(&path).expect("a source file");
                let file = path.strip_prefix(&crates).expect("under crates/");
                let file = file.to_string_lossy().replace('\\', "/");
                if !FROZEN.contains(&file.as_str()) {
                    found.extend(fallbacks(&source).into_iter().map(|f| (file.clone(), f)));
                }
            }
        }
        assert!(
            found.is_empty(),
            "{found:#?}\nmake the family's ops an `ordo_api::op_enum!`, refuse an unknown name \
             once with `named(name).ok_or_else(..)`, and match on the enum with no catch-all"
        );
    }

    /// The scan finds a fallback and passes the lookup, so an empty answer
    /// above is not a scan that finds nothing. (The words are filled in, so
    /// this file does not hold what it looks for.)
    #[test]
    fn the_scan_tells_a_fallback_from_the_lookup() {
        for (kind, article) in [
            ("op", "a door"),
            ("command", "an entry"),
            ("read", "a door"),
        ] {
            let refusal = format!("format!(\"`{{x}}` is not {article} {kind}\")");
            let fallback = format!("A => a(),\nother => Err(internal({refusal})),");
            let lookup = format!("A => a(),\nDoorOp::named(x).ok_or_else(|| {refusal})?");
            assert_eq!(fallbacks(&fallback).len(), 1, "{fallback}");
            assert_eq!(fallbacks(&lookup).len(), 0, "{lookup}");
        }
    }

    /// Does each `execute(` call in `family`'s arm hand the op's name on?
    fn hands_the_name_on(source: &str, family: Family) -> Vec<bool> {
        let method = source
            .split_once(&format!("Family::{family:?} => "))
            .and_then(|(_, arm)| arm.split_once("self."))
            .and_then(|(_, call)| call.split_once('('))
            .map(|(method, _)| method)
            .unwrap_or_else(|| panic!("{family:?} has an arm that calls its method"));
        let body = source
            .split_once(&format!("fn {method}"))
            .and_then(|(_, rest)| rest.split_once("\n    }\n"))
            .map(|(body, _)| body)
            .unwrap_or_else(|| panic!("`{method}` is in this file"));
        body.replace("execute_boxed(", "execute(")
            .split("execute(")
            .skip(1)
            .filter_map(|call| call.split_once(')'))
            .map(|(args, _)| {
                args.split(',')
                    .any(|a| matches!(a.trim(), "name" | "c.name"))
            })
            .collect()
    }

    /// An `execute` that takes no name, or a method that calls its op by
    /// another word (`reap`, `create`), runs one op, whatever was called. A
    /// second row would run the first op's code.
    #[test]
    fn a_family_whose_execute_takes_no_name_has_one_row() {
        let source = include_str!("run_family.rs");
        for family in Family::ALL {
            let calls = hands_the_name_on(source, family);
            if calls.is_empty() || calls.contains(&false) {
                assert_eq!(
                    family.ops().len(),
                    1,
                    "{family:?}: its `execute` takes no op name, so it runs one op. Give it the \
                     name before the family gets a second row"
                );
            }
        }
        // Both kinds are told apart.
        assert_eq!(hands_the_name_on(source, Family::Settings), [false]);
        assert_eq!(hands_the_name_on(source, Family::Quotas), [true]);
    }
}
