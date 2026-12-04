//! Running a platform op: `execute`, the per-op arms, `my_tenants` and `callers_of`.

use ordo_api::{BoundParams, ExecError, ExecResult, OpSpec};
use ordo_identity::principal::{PrincipalId, SpaceId, Timestamp};
use serde_json::json;

use super::PlatformOps;
use super::{CALLERS_OF, MY_TENANTS};

impl PlatformOps {
    /// Run a platform op. `caller` is the principal the door proved.
    ///
    /// A deploy op goes straight to `crate::deploy_ops::execute_boxed`,
    /// past [`Self::execute_all`]'s poll: an unoptimized build gives that
    /// poll a stack slot for every arm's future, hundreds of KiB, and a
    /// stored step's door op is deep enough without it (Reported fix,
    /// 2026-11-25: `ordo evolve --run` overflowed a door task's 2 MiB worker
    /// stack on CI).
    pub fn execute<'a>(
        &'a self,
        op: &'a OpSpec,
        space: &'a str,
        bound: &'a BoundParams,
        caller: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<ExecResult, ExecError>> {
        let name = op.name.as_str();
        if crate::deploy_ops::OPS.contains(&name)
            && name != crate::apply_op::APPLY
            && !crate::branches::OPS.contains(&name)
        {
            return match self.apply_ops() {
                Ok(ops) => crate::deploy_ops::execute_boxed(ops, name, space, bound, caller),
                Err(e) => Box::pin(async move { Err(e) }),
            };
        }
        Box::pin(self.execute_all(op, space, bound, caller))
    }

    /// Put the stored input caps (`limits.*`, 2026-11-25) in force before an
    /// evolution op checks a reason or a name. A deployment with no apply
    /// state holds the defaults.
    async fn refresh_input_caps(&self) {
        if let Ok(ops) = self.apply_ops() {
            let _ = crate::input_caps::refresh(&ops.pool).await;
        }
    }

    /// Every platform op but the deploy ops [`Self::execute`] sends on.
    async fn execute_all(
        &self,
        op: &OpSpec,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        match op.name.as_str() {
            CALLERS_OF => self.callers_of(space, bound, caller).await,
            MY_TENANTS => self.my_tenants(space, caller).await,
            crate::exit_ops::EXPORT => self.exit()?.export(space, bound, caller).await,
            crate::exit_ops::IMPORT => self.exit()?.import(space, bound, caller).await,
            // E7: with the identity settlement wired, a deletion is followed
            // by what it does to the people the tenant made. The erasure has
            // already happened by then, so a settlement that fails is
            // reported in the answer and never turns a completed erasure into
            // a refusal.
            crate::exit_ops::DELETE if self.identities.is_some() => {
                let mut out = self.exit()?.delete(space, bound, caller).await?;
                let settled = match &self.identities {
                    Some(ids) => match ids.after_delete(space, caller).await {
                        Ok(o) => json!({
                            "released": o.released,
                            "removed": o.removed,
                            "retired": o.retired,
                        }),
                        Err(e) => json!({ "error": e }),
                    },
                    None => serde_json::Value::Null,
                };
                if let Some(row) = out.rows.first_mut() {
                    row["identities"] = settled;
                }
                Ok(out)
            }
            crate::exit_ops::DELETE => self.exit()?.delete(space, bound, caller).await,
            crate::attest_ops::ATTEST_TO => self.attest()?.attest_to(space, bound, caller).await,
            crate::attest_ops::ATTESTATION => self.attest()?.attestation(space).await,
            crate::attest_ops::ATTESTATION_DEAD_LETTERS => self.attest()?.dead_letters(space).await,
            crate::attest_ops::CHAIN_PROOF => {
                self.attest()?.chain_proof(space, bound, caller).await
            }
            crate::bucket_ops::ATTACH_BUCKET => self.buckets()?.attach(space, bound, caller).await,
            crate::bucket_ops::DETACH_BUCKET => self.buckets()?.detach(space, caller).await,
            // `ordo apply --branch` (`plan-versions.md` §3.3): the apply's
            // own op, with the tenant ops to make the branch's tenant.
            crate::apply_op::APPLY if crate::branches::names_branch(bound) => {
                let out = crate::branches::apply_op(
                    self.apply_ops()?,
                    self.tenant_ops()?,
                    space,
                    bound,
                    caller,
                )
                .await;
                self.refresh_branch_access().await;
                out
            }
            crate::apply_op::APPLY => {
                crate::apply_op::apply(self.apply_ops()?, space, bound, caller).await
            }
            name if crate::peer_ops::OPS.contains(&name) => {
                let peer = self.peer.as_deref().ok_or_else(|| {
                    ExecError::internal(
                        "this deployment registered the ops between deployments and wired no \
                         state for them",
                    )
                })?;
                peer.execute(name, space, bound, caller).await
            }
            name if crate::branches::OPS.contains(&name) => {
                let out = crate::branches::execute(
                    self.apply_ops()?,
                    self.reap.as_deref(),
                    name,
                    space,
                    bound,
                    caller,
                )
                .await;
                self.refresh_branch_access().await;
                out
            }
            name if crate::deploy_ops::OPS.contains(&name) => {
                crate::deploy_ops::execute_boxed(self.apply_ops()?, name, space, bound, caller)
                    .await
            }
            name if crate::clones::OPS.contains(&name) => {
                self.refresh_input_caps().await;
                let clones = self.clones.as_deref().ok_or_else(|| {
                    ExecError::internal(
                        "this deployment registered the clone ops and wired no state for them",
                    )
                })?;
                clones.execute(name, space, bound, caller).await
            }
            name if crate::rehearsals::OPS.contains(&name) => {
                self.refresh_input_caps().await;
                let clones = self.clones.as_deref().ok_or_else(|| {
                    ExecError::internal(
                        "this deployment registered the rehearsal ops and wired no state for them",
                    )
                })?;
                crate::rehearsals::execute(
                    &clones.apply,
                    clones.keys.as_ref(),
                    name,
                    space,
                    bound,
                    caller,
                )
                .await
            }
            name if crate::tenant_builds::OPS.contains(&name) => {
                self.refresh_input_caps().await;
                crate::tenant_builds::execute(self.apply_ops()?, name, space, bound, caller).await
            }
            name if crate::window_ops::OPS.contains(&name) => {
                self.refresh_input_caps().await;
                crate::window_ops::execute(self.apply_ops()?, name, space, bound, caller).await
            }
            // The tenant moves itself off a revoked version: bound to the
            // tenant, granted to the roles the app developer names.
            crate::revoked_moves::MOVE_SELF => {
                crate::revoked_moves::execute(self.apply_ops()?, space, bound, caller).await
            }
            // The tenant admin reads its own version and label (§1.9).
            crate::revoked_moves::VERSION_SELF => {
                crate::revoked_moves::version(self.apply_ops()?, space).await
            }
            crate::tenant_ops::CREATE => self.tenant_ops()?.create(space, bound, caller).await,
            crate::reap_op::REAP => self.reap_ops()?.reap(space, bound, caller).await,
            name if crate::pause::OPS.contains(&name) => {
                self.pause_ops()?.execute(name, space, bound, caller).await
            }
            // G5: who is in a tenant and what they may do.
            name if crate::people_ops::OPS.contains(&name) => {
                crate::people_ops::execute(self, name, space, bound, caller).await
            }
            name if crate::profile_ops::OPS.contains(&name) => {
                let ops = self.profiles.as_deref().ok_or_else(|| {
                    ExecError::internal(
                        "this deployment registered the profile ops and wired no state for them",
                    )
                })?;
                ops.execute(name, space, bound, caller).await
            }
            name if crate::release_ops::OPS.contains(&name) => {
                // A tenant keeps an owner who signs in without its own
                // providers (`plan-tenant-providers.md` §8).
                // The check and the write share the tenant's lock.
                let ops = self.release_ops()?;
                match self.tenant_connections.get().filter(|t| t.enabled) {
                    Some(tc) => {
                        let without = crate::tenant_providers::Without::Principal(caller);
                        tc.guarded(space, without, false, || {
                            ops.execute(name, space, bound, caller)
                        })
                        .await
                    }
                    None => ops.execute(name, space, bound, caller).await,
                }
            }
            name if crate::member_ops::OPS.contains(&name) => {
                let ops = self.member_ops()?;
                let tc = self.tenant_connections.get().filter(|t| t.enabled);
                let change = crate::tenant_providers::TenantConnections::member_change(name, bound);
                match (tc, change) {
                    (Some(tc), Some(without)) => {
                        tc.guarded(space, without, false, || {
                            ops.execute(name, space, bound, caller)
                        })
                        .await
                    }
                    _ => ops.execute(name, space, bound, caller).await,
                }
            }
            // A credential reset takes a member's passwords away.
            crate::credential_ops::RESET_CREDENTIAL
                if self.tenant_connections.get().is_some_and(|t| t.enabled) =>
            {
                let ops = self.credential_ops()?;
                let tc = self.tenant_connections.get().expect("checked just above");
                let member = bound
                    .0
                    .get("member")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or_default();
                let without = crate::tenant_providers::Without::MemberPasswords(member);
                tc.guarded(space, without, false, || {
                    ops.execute(op.name.as_str(), space, bound, caller)
                })
                .await
            }
            name if crate::tenant_providers::OPS.contains(&name) => {
                match self.tenant_connections.get() {
                    Some(tc) => tc.execute(name, space, bound, caller).await,
                    None => Err(ExecError::new(
                        ordo_api::ErrorCode::TenantRefused,
                        crate::tenant_providers::off_message(),
                    )),
                }
            }
            name if crate::consent::OPS.contains(&name) => {
                let ops = self.consent.as_deref().ok_or_else(|| {
                    ExecError::internal(
                        "this deployment registered the delegation ops and wired no state for them",
                    )
                })?;
                ops.execute(name, space, bound, caller).await
            }
            name if crate::share_ops::OPS.contains(&name) => {
                let engine = self.engine();
                self.share_ops()?
                    .execute(&engine, name, space, bound, caller)
                    .await
            }
            name if crate::share_links::OPS.contains(&name) => {
                let engine = self.engine();
                if name == crate::share_links::SET_PASSWORD_LIMITS {
                    // The app developer may have closed this to tenants.
                    let ispace = ordo_identity::principal::SpaceId(space.to_string());
                    let who = engine
                        .principal_of_member(&ispace, caller)
                        .cloned()
                        .unwrap_or_else(|| ordo_identity::PrincipalId(caller.to_string()));
                    let role = engine.standing(&ispace, &who).and_then(|(r, _)| r);
                    if let Some(why) = crate::session_policy::closed_by_template_for(
                        name,
                        &crate::access_template::current(),
                        role,
                    ) {
                        return Err(ExecError::new(ordo_api::ErrorCode::TenantRefused, why));
                    }
                }
                self.link_ops()?
                    .execute(&engine, name, space, bound, caller)
                    .await
            }
            name if crate::auth::guest::OPS.contains(&name) => {
                let ops = self.guest.as_deref().ok_or_else(|| {
                    ExecError::internal(
                        "this deployment registered std.deployment.setGuest and wired no state \
                         for it",
                    )
                })?;
                ops.execute(space, bound, caller).await
            }
            name if crate::contact_email::OPS.contains(&name) => {
                let ops = self.contact.as_deref().ok_or_else(|| {
                    ExecError::new(
                        ordo_api::ErrorCode::TenantRefused,
                        "an email requirement needs sign-in: this deployment has no \
                         ORDO_AUTH_METHODS",
                    )
                })?;
                ops.execute(name, space, bound, caller).await
            }
            name if crate::tenant_touches::OPS.contains(&name) => {
                let ops = self.touches.as_deref().ok_or_else(|| {
                    ExecError::internal(
                        "this deployment registered the touch ops and wired no state for them",
                    )
                })?;
                ops.execute(name, space, bound, caller, self.members.as_deref())
                    .await
            }
            name if crate::session_policy::OPS.contains(&name) => {
                let ops = self.session_policy.as_deref().ok_or_else(|| {
                    ExecError::new(
                        ordo_api::ErrorCode::TenantRefused,
                        "session settings need sign-in: this deployment has no ORDO_AUTH_METHODS",
                    )
                })?;
                if name == crate::session_policy::SET_TENANT {
                    // The app developer may have closed this to tenants.
                    let engine = self.engine();
                    let ispace = ordo_identity::principal::SpaceId(space.to_string());
                    let who = engine
                        .principal_of_member(&ispace, caller)
                        .cloned()
                        .unwrap_or_else(|| ordo_identity::PrincipalId(caller.to_string()));
                    let role = engine.standing(&ispace, &who).and_then(|(r, _)| r);
                    if let Some(why) = crate::session_policy::closed_by_template(
                        &crate::access_template::current(),
                        role,
                    ) {
                        return Err(ExecError::new(ordo_api::ErrorCode::TenantRefused, why));
                    }
                }
                ops.execute(name, space, bound, caller).await
            }
            name if crate::guess_limits::OPS.contains(&name) => {
                let ops = self.guess_limits.as_deref().ok_or_else(|| {
                    ExecError::new(
                        ordo_api::ErrorCode::TenantRefused,
                        "the password slowdown needs sign-in: this deployment has no \
                         ORDO_AUTH_METHODS",
                    )
                })?;
                if name == crate::guess_limits::SET_TENANT {
                    // The app developer may have closed this to tenants.
                    let engine = self.engine();
                    let ispace = ordo_identity::principal::SpaceId(space.to_string());
                    let who = engine
                        .principal_of_member(&ispace, caller)
                        .cloned()
                        .unwrap_or_else(|| ordo_identity::PrincipalId(caller.to_string()));
                    let role = engine.standing(&ispace, &who).and_then(|(r, _)| r);
                    if let Some(why) = crate::session_policy::closed_by_template_for(
                        name,
                        &crate::access_template::current(),
                        role,
                    ) {
                        return Err(ExecError::new(ordo_api::ErrorCode::TenantRefused, why));
                    }
                }
                ops.execute(name, space, bound, caller).await
            }
            name if crate::observed_cost::OPS.contains(&name) => {
                let ops = self.observed_cost.as_deref().ok_or_else(|| {
                    ExecError::internal(
                        "this deployment registered std.deployment.observedCost and wired no \
                         state for it",
                    )
                })?;
                ops.execute(space, bound)
            }
            name if crate::settings::OPS.contains(&name) => {
                let ops = self.settings.as_deref().ok_or_else(|| {
                    ExecError::internal(
                        "this deployment registered std.deployment.settings and wired no state \
                         for it",
                    )
                })?;
                ops.execute(space, bound).await
            }
            name if crate::security_record::OPS.contains(&name) => {
                let ops = self.security_record.as_deref().ok_or_else(|| {
                    ExecError::internal(
                        "this deployment registered std.deployment.securityEvents and wired no \
                         state for it",
                    )
                })?;
                ops.execute(space, bound).await
            }
            name if crate::fleet::OPS.contains(&name) => {
                let ops = self.tenant_list.as_deref().ok_or_else(|| {
                    ExecError::internal(
                        "this deployment registered std.deployment.tenants and wired no state \
                         for it",
                    )
                })?;
                let engine = self.engine();
                ops.execute(&engine, space, bound, caller).await
            }
            name if crate::quotas::OPS.contains(&name) => {
                let ops = self.quotas.as_deref().ok_or_else(|| {
                    ExecError::internal(
                        "this deployment registered the quota ops and wired no state for them",
                    )
                })?;
                ops.execute(name, space, bound, caller).await
            }
            name if crate::console_keys::OPS.contains(&name) => {
                let ops = self.console_keys.as_deref().ok_or_else(|| {
                    ExecError::new(
                        ordo_api::ErrorCode::TenantRefused,
                        "console keys need sign-in: this deployment has no ORDO_AUTH_METHODS",
                    )
                })?;
                // The door hands `$caller` as the member id in this space.
                // A key's owner is the principal: the console session it
                // mints names the principal, and every op and step-up
                // matches on that.
                let engine = self.engine();
                let principal = engine
                    .principal_of_member(&SpaceId(space.to_string()), caller)
                    .map(|p| p.0.clone())
                    .unwrap_or_else(|| caller.to_string());
                ops.execute(name, space, bound, &principal).await
            }
            name if crate::secrets::OPS.contains(&name) => {
                let ops = self.secrets.as_deref().ok_or_else(|| {
                    ExecError::internal(
                        "this deployment registered the secret ops and wired no state for them",
                    )
                })?;
                // `$caller` is the member id in this space; the record
                // names the principal, as console keys do.
                let engine = self.engine();
                let principal = engine
                    .principal_of_member(&SpaceId(space.to_string()), caller)
                    .map(|p| p.0.clone())
                    .unwrap_or_else(|| caller.to_string());
                ops.execute(name, space, bound, &principal).await
            }
            name if crate::fn_runs::OPS.contains(&name) => {
                let ops = self.fn_runs.as_deref().ok_or_else(|| {
                    ExecError::internal(
                        "this deployment registered the function-run ops and wired no state for \
                         them",
                    )
                })?;
                ops.execute(name, space, bound).await
            }
            name if crate::self_serve::OPS.contains(&name) => {
                let ops = self.self_serve.as_deref().ok_or_else(|| {
                    ExecError::internal(
                        "this deployment registered std.deployment.setSelfServe and wired no state \
                         for it",
                    )
                })?;
                ops.execute(space, bound, caller).await
            }
            name if crate::invite_ops::OPS.contains(&name) => {
                let engine = self.engine();
                self.invite_ops()?
                    .execute(&engine, name, space, bound, caller)
            }
            name if crate::credential_ops::OPS.contains(&name) => {
                self.credential_ops()?
                    .execute(name, space, bound, caller)
                    .await
            }
            name if crate::identity_ops::OPS.contains(&name) => {
                self.identity_ops()?
                    .execute(name, space, bound, caller)
                    .await
            }
            name if name == crate::admission::SET_ADMISSION
                || name == crate::admission::ADMISSION =>
            {
                self.admission_ops()?
                    .execute(name, space, bound, caller)
                    .await
            }
            name if crate::tenant_origins::OPS.contains(&name) => {
                let origins = self.origins.as_deref().ok_or_else(|| {
                    ExecError::internal(
                        "this deployment registered the origins ops and wired no state for them",
                    )
                })?;
                let at = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                origins.execute(name, space, bound, caller, at).await
            }
            other => Err(ExecError::internal(format!(
                "`{other}` is registered as a platform op and has no handler"
            ))),
        }
    }

    /// `std.person.tenants`. The person is the caller the door proved; there
    /// is no parameter, so no other person can be asked about. Read from the
    /// engine the door decides with, so a suspended or removed membership is
    /// as fresh here as it is at the door.
    async fn my_tenants(&self, space: &str, caller: &str) -> Result<ExecResult, ExecError> {
        let engine = self.engine();
        let asked_in = SpaceId(space.to_string());
        let person = engine
            .principal_of_member(&asked_in, caller)
            .cloned()
            .unwrap_or_else(|| PrincipalId(caller.to_string()));
        let mut rows = Vec::new();
        for (member_of, role, status) in engine.spaces_of(&person) {
            // A tenant's name is the creator's label and lives in the
            // control database. A deployment wired without it, and a space
            // the deployment did not mint (its own home), answer null.
            let tenant = match &self.tenants {
                Some(t) => crate::tenants::lookup(&t.pool, &member_of.0)
                    .await
                    .ok()
                    .flatten(),
                None => None,
            };
            let role = match role {
                Some(ordo_identity::principal::Role::Owner) => Some("owner"),
                Some(ordo_identity::principal::Role::Manager) => Some("manager"),
                Some(ordo_identity::principal::Role::Editor) => Some("editor"),
                Some(ordo_identity::principal::Role::Viewer) => Some("viewer"),
                // A guest seat: no role (`plan-sharing.md` §3.1, G6).
                None => None,
            };
            let status = match status {
                ordo_identity::principal::MembershipStatus::Active => "active",
                ordo_identity::principal::MembershipStatus::Suspended => "suspended",
            };
            let mut row = json!({
                "space": member_of.0,
                "name": tenant.as_ref().map(|t| t.name.clone()),
                "role": role,
                "status": status,
            });
            // 27ar: whether the tenant itself is paused, and how. The layer
            // outside a paused tenant is where a person learns it.
            crate::pause::list_state(&mut row, tenant.as_ref());
            rows.push(row);
        }
        Ok(ExecResult {
            position: None,
            rows,
            next_cursor: None,
        })
    }

    async fn callers_of(
        &self,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        let target = bound
            .0
            .get("op")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ExecError::internal("`$op` did not reach the platform op"))?;
        let space = SpaceId(space.to_string());
        // `caller` is the asker's member id in this space (E1); the engine
        // is asked about the person. A caller with no membership here (a
        // capability token) is asked about as it arrived.
        // One snapshot for the resolution, the gate and the answer, so a
        // swap landing between them cannot have them read different engines.
        let engine = self.engine();
        let asker = engine
            .principal_of_member(&space, caller)
            .cloned()
            .unwrap_or_else(|| PrincipalId(caller.to_string()));

        // The enumeration rule. An op outside the asker's own scoped catalog
        // and an op nobody registered are ONE answer, so the parameter
        // enumerates nothing — the door's non-enumerability rule, applied to
        // an argument instead of a path. `membership_reaches` is the same
        // predicate `callers_of` reports with, so the gate and the answer
        // cannot come to disagree about who is included.
        if !engine.membership_reaches(&space, &asker, target) {
            return Err(ExecError::new(
                ordo_api::ErrorCode::NotFound,
                "no such op, or one you may not call — which answer this is, \
                 is deliberately not disclosed",
            ));
        }

        let now = Timestamp((self.now)());
        // The token column. A registry that cannot answer is a REFUSAL, not
        // an empty column: rule 4's exhaustiveness is the property, and an
        // answer missing its tokens while looking complete is what kept this
        // op unbuilt.
        let records = self
            .grants
            .callers_of(&space, target, now)
            .await
            .map_err(|e| {
                ExecError::internal(format!(
                    "the grant registry could not answer, so `callersOf` would have been \
                     exhaustive only in the role columns; refusing rather than answering \
                     partially: {e}"
                ))
            })?;

        // The delegation column, on the same terms as the token one: a
        // registry that cannot answer is a REFUSAL, not an empty column. An
        // answer that quietly omitted everyone acting as somebody else while
        // looking complete is the exact failure rule 4 forbids, and it would
        // omit the callers hardest to notice by any other means.
        let delegations = match &self.delegations {
            Some(reg) => reg.live_in(&space, now).await.map_err(|e| {
                ExecError::internal(format!(
                    "the delegation registry could not answer, so `callersOf` would have \
                     omitted every caller acting on somebody else's behalf; refusing rather \
                     than answering partially: {e}"
                ))
            })?,
            None => Vec::new(),
        };

        let rows = engine
            .callers_of(&space, target, &records, &delegations, now)
            .into_iter()
            .map(|c| {
                json!({
                    "principal": c.principal.0,
                    "via": c.via.kind(),
                    "detail": c.via.detail(),
                })
            })
            .collect();
        Ok(ExecResult {
            position: None,
            rows,
            next_cursor: None,
        })
    }
}
