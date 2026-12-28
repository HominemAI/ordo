//! Running a platform op: `execute`, the per-op arms, `my_tenants` and `callers_of`.

use ordo_api::{BoundParams, ExecError, ExecResult, OpSpec};
use ordo_identity::principal::{PrincipalId, SpaceId, Timestamp};
use ordo_identity::AccessEngine;
use serde_json::json;

use super::families::declared;
use super::handles::{configured, wired};
use super::run_family::Call;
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
        match &self.first_program {
            Some(first) if first.admitted(&op.name, caller) => {
                Box::pin(self.execute_before_members(first, op, space, bound, caller))
            }
            _ => self.execute_admitted(op, space, bound, caller),
        }
    }

    /// An op a named owner calls before the first program
    /// ([`crate::first_program`]). Once `members` exists the owner has a row,
    /// so the call is answered `server_busy` and the next one meets the
    /// ordinary door. An apply that made `members` rebuilds the door before
    /// it answers, whatever its outcome.
    async fn execute_before_members(
        &self,
        first: &crate::first_program::FirstProgram,
        op: &OpSpec,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        if first.closed().await? {
            return Err(ExecError::server_busy());
        }
        if op.name != crate::apply_op::APPLY {
            return self.execute_admitted(op, space, bound, caller).await;
        }
        if crate::branches::names_branch(bound) {
            return Err(ExecError::new(
                ordo_api::ErrorCode::ApplyRefused,
                "this deployment has no program yet, and a branch starts from one. Fix: apply \
                 the first program without `--branch`",
            ));
        }
        let done = Box::pin(crate::apply_op::apply_first(
            self.apply_ops()?,
            self.peers(),
            space,
            bound,
            caller,
        ))
        .await;
        if let Err(e) = first.closed().await {
            eprintln!(
                "deployment owners: `members` was not looked for after the first apply ({e}); \
                 the access refresh tries again"
            );
        }
        done
    }

    /// [`Self::execute`] for a caller the ordinary door let in.
    fn execute_admitted<'a>(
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
                Ok(ops) => {
                    crate::deploy_ops::execute_boxed(ops, self.peers(), name, space, bound, caller)
                }
                Err(e) => Box::pin(async move { Err(e) }),
            };
        }
        if let Some((family, _)) = declared(name) {
            return self.run_family(
                family,
                Call {
                    name,
                    space,
                    bound,
                    caller,
                },
            );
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

    /// The platform ops no family declares ([`super::families`]), but the
    /// deploy ops [`Self::execute`] sends on.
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
                self.delete_settled(space, bound, caller).await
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
                    self.peers(),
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
                crate::apply_op::apply(self.apply_ops()?, self.peers(), space, bound, caller).await
            }
            _ => self.execute_versions(op, space, bound, caller).await,
        }
    }

    /// The settlement half of [`Self::execute_all`]'s guarded delete.
    async fn delete_settled(
        &self,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        let mut out = self.exit()?.delete(space, bound, caller).await?;
        let settled = match &self.identities {
            Some(ids) => match ids.after_delete(space, caller).await {
                Ok(o) => json!({
                    "released": o.released,
                    "removed": o.removed,
                    "retired": o.retired,
                }),
                Err(e) => json!({ "error": e.to_string() }),
            },
            None => serde_json::Value::Null,
        };
        if let Some(row) = out.rows.first_mut() {
            row["identities"] = settled;
        }
        Ok(out)
    }

    /// [`Self::execute_all`]'s next arms: peers, branches, versions, clones, tenants and pausing.
    async fn execute_versions(
        &self,
        op: &OpSpec,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        match op.name.as_str() {
            crate::peer_ops::SET_GRANTEE => self.peer_set_grantee(space, bound, caller).await,
            name if crate::peer_ops::OPS.contains(&name) => {
                wired(&self.peer, "the ops between deployments", "for them")?
                    .execute(name, space, bound, caller)
                    .await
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
                crate::deploy_ops::execute_boxed(
                    self.apply_ops()?,
                    self.peers(),
                    name,
                    space,
                    bound,
                    caller,
                )
                .await
            }
            name if crate::clones::OPS.contains(&name) => {
                self.refresh_input_caps().await;
                wired(&self.clones, "the clone ops", "for them")?
                    .execute(self.peers(), name, space, bound, caller)
                    .await
            }
            name if crate::rehearsals::OPS.contains(&name) => {
                self.refresh_input_caps().await;
                let clones = wired(&self.clones, "the rehearsal ops", "for them")?;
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
            _ => self.execute_people(op, space, bound, caller).await,
        }
    }

    /// [`Self::execute_all`]'s last arms: people, profiles, membership, providers, consent and console keys.
    async fn execute_people(
        &self,
        op: &OpSpec,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        match op.name.as_str() {
            // G5: who is in a tenant and what they may do.
            name if crate::people_ops::OPS.contains(&name) => {
                let state = crate::people_ops::PeopleState {
                    members: &self.members,
                    grants: self.grants.as_ref(),
                    delegations: &self.delegations,
                    now: self.now.as_ref(),
                    engine: &|| self.engine(),
                };
                crate::people_ops::execute(&state, name, space, bound, caller).await
            }
            name if crate::profile_ops::OPS.contains(&name) => {
                wired(&self.profiles, "the profile ops", "for them")?
                    .execute(name, space, bound, caller)
                    .await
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
                wired(&self.consent, "the delegation ops", "for them")?
                    .execute(name, space, bound, caller)
                    .await
            }
            name if crate::console_keys::OPS.contains(&name) => {
                let ops = configured(
                    &self.console_keys,
                    "console keys need sign-in: this deployment has no ORDO_AUTH_METHODS",
                )?;
                // The door hands `$caller` as the member id in this space.
                // A key's owner is the principal: the console session it
                // mints names the principal, and every op and step-up
                // matches on that.
                let principal = person(&self.engine(), space, caller).0;
                ops.execute(name, space, bound, &principal).await
            }
            other => Err(ExecError::internal(format!(
                "`{other}` is registered as a platform op and has no handler"
            ))),
        }
    }

    /// `std.peer.setGrantee` (`plan-federation-service-spaces.md` I5). The
    /// door has already let only an owner of `space` through (`owner_only`).
    /// The granter is asked once, for that person, from `space`: it checks
    /// they own the space they name there and writes its row. Nothing is
    /// written here, and the granter's refusal is the answer.
    async fn peer_set_grantee(
        &self,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        let peer = wired(&self.peer, "the ops between deployments", "for them")?;
        let reads = peer.reads.get().ok_or_else(|| {
            ordo_peer::peer_client::PeerClientError::Setting {
                setting: crate::identity_keys::URL_ENV.into(),
                why: "is unset, or the grantee key could not be derived, so this deployment \
                      has no client for another deployment's door"
                    .into(),
            }
            .to_exec_error()
        })?;
        let text = |k: &str| {
            bound
                .0
                .get(k)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim()
        };
        let on = bound.0.get("on").and_then(|v| v.as_bool()) == Some(true);
        if !ordo_identity::principal::well_formed_space(text("space")) {
            return Err(ExecError::new(
                ordo_api::ErrorCode::InvalidParam,
                format!(
                    "`$space` `{}` is not a space id (letters, digits, `_` and `-`, at most {}). \
                     Fix: pass the id of the space at the granter, from its `std.person.tenants`",
                    text("space"),
                    ordo_identity::principal::MAX_SPACE_LEN
                ),
            ));
        }
        let principal = person(&self.engine(), space, caller);
        let answer = reads
            .set_grantee(
                &peer.pool,
                &principal.0,
                space,
                text("peer"),
                text("space"),
                on,
            )
            .await?;
        Ok(ExecResult {
            position: None,
            rows: answer["rows"].as_array().cloned().unwrap_or_default(),
            next_cursor: None,
        })
    }

    /// `std.person.tenants`. The person is the caller the door proved; there
    /// is no parameter, so no other person can be asked about. Read from the
    /// engine the door decides with, so a suspended or removed membership is
    /// as fresh here as it is at the door.
    ///
    /// In the deployment's own space the door also lets in a person with no
    /// seat there (ask 37). `caller` is then their principal id, and the
    /// engine opened the call only if no member here holds that string as
    /// a member id, so [`person`] cannot read it as somebody else.
    async fn my_tenants(&self, space: &str, caller: &str) -> Result<ExecResult, ExecError> {
        let engine = self.engine();
        let person = person(&engine, space, caller);
        let mut rows = Vec::new();
        // The seats and their roles are read where `GET /auth/spaces` reads
        // them. A tenant's name is the creator's label in the control
        // database; a deployment wired without it, and a space the
        // deployment did not mint (its own home), answer null. A guest
        // seat has a null role (`plan-sharing.md` §3.1, G6).
        let pool = self.tenants.as_ref().map(|t| &t.pool);
        for seat in crate::person_seats::seats(&engine, pool, &person).await {
            let status = match seat.status {
                ordo_identity::principal::MembershipStatus::Active => "active",
                ordo_identity::principal::MembershipStatus::Suspended => "suspended",
            };
            let mut row = json!({
                "space": seat.space,
                "name": seat.tenant.as_ref().map(|t| t.name.clone()),
                "role": seat.role,
                "status": status,
            });
            // 27ar: whether the tenant itself is paused, and how. The layer
            // outside a paused tenant is where a person learns it.
            crate::pause::list_state(&mut row, seat.tenant.as_ref());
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
        let asker = person(&engine, &space.0, caller);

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

        let mut rows: Vec<serde_json::Value> = engine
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
        // The grantees this space let in that may call the op as themselves
        // (`plan-federation-service-spaces.md` I3), read where the door
        // reads them.
        if let Some(door) = self.peer.as_ref().and_then(|p| p.door.get()) {
            let reads = engine.reads_in(&space, target);
            for (grantee, from) in door.let_in_callers(&space.0, target, reads) {
                rows.push(json!({
                    "principal": crate::peer_door::agent(&grantee),
                    "via": "let-in",
                    "detail": format!("calling space {from}"),
                }));
            }
        }
        Ok(ExecResult {
            position: None,
            rows,
            next_cursor: None,
        })
    }
}

/// The person behind `caller`, the member id the door proved in `space`. A
/// caller with no membership there (a capability token, or a person the
/// own space's opening let in) is the person as it arrived.
pub(super) fn person(engine: &AccessEngine, space: &str, caller: &str) -> PrincipalId {
    engine
        .principal_of_member(&SpaceId(space.to_string()), caller)
        .cloned()
        .unwrap_or_else(|| PrincipalId(caller.to_string()))
}
