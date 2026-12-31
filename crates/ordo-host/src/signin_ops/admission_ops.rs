//! The admission op surface: [`Admission`], which holds the live member
//! ops and answers `std.space.admission` and `std.space.setAdmission` and
//! a person's arrival. The policy it reads (ways, ceiling, the store) is
//! sign-in's (`ordo-signin/src/admission.rs`); this part holds a host op
//! surface and stays in the host (`docs/plan-host-split.md`, "Auth").
//! `crate::admission` names both, so no caller changes.

use std::sync::Arc;

use ordo_api::{
    BoundParams, ErrorCode, ExecError, ExecResult, FieldSpec, NotSyncable, OpCost, OpKind, OpSpec,
    ParamSpec, ParamTy, RefineTier, Syncability, PLATFORM_VERSION,
};
use ordo_exec::sql_lit;
use serde_json::json;

use ordo_identity::second_step::TenantMode;

use crate::member_ops::MemberOps;
use crate::tickets::{Purpose, TicketError, Tickets, Want};
use ordo_signin::admission::*;

ordo_api::op_enum! {
    /// The admission ops.
    enum AdmissionOp { Set => SET_ADMISSION, Get => ADMISSION }
}

pub struct Admission {
    pub members: Arc<MemberOps>,
    pub store: PolicyStore,
    pub tickets: Option<Arc<Tickets>>,
    pub ceiling: Ceiling,
    /// The deployment's own space, the only one the deployment-wide
    /// settings answer in. `None` where nothing is the home. It has no
    /// admission default of its own: first-comer is off there too, until
    /// somebody turns it on (owner, 2026-09-29: *setup belongs on the server
    /// side*).
    pub home: Option<String>,
}

impl Admission {
    /// A person the deployment knows has arrived at a tenant. Admit them if
    /// the tenant's policy says so, under the ceiling, and otherwise refuse.
    pub async fn on_arrival(
        &self,
        principal: &str,
        space: &str,
        arrival: &Arrival<'_>,
    ) -> Result<Outcome, ExecError> {
        if let Some(member) = self.members.member_of(space, principal).await? {
            return Ok(Outcome::AlreadyMember { member });
        }
        // 27ar: a paused tenant admits nobody new. The one refusal, so a
        // person who is not a member learns nothing of the pause, and asked
        // before any ticket is spent, so the invitation still works after a
        // resume.
        if let Ok(Some(t)) = crate::tenants::lookup(&self.members.control, space).await {
            if t.state == crate::tenants::State::Paused {
                return Ok(Outcome::Refused);
            }
        }
        let policy = self.store.get(space).await.map_err(ExecError::from)?;

        // The order is the order of trust. A ticket is somebody deciding
        // about this person; a provider rule is somebody deciding about a
        // provider; open is nobody deciding.
        let mut choice: Option<(Way, String)> = None;

        if let (Some(ticket), Some(tickets)) = (arrival.ticket, &self.tickets) {
            if self.ceiling.allows(Way::Invitation) {
                // The ticket must be an invitation, to this tenant, for
                // this person or for whoever holds it. One that is not is
                // refused **without being spent**.
                let want = Want {
                    purpose: Some(Purpose::Invitation),
                    space: Some(space),
                    holder: Some(principal),
                };
                match tickets.redeem_for(ticket, &want) {
                    Ok(r) => {
                        let role = r
                            .role
                            .filter(|role| ROLES.contains(&role.as_str()))
                            .unwrap_or_else(|| policy.default_role.clone());
                        choice = Some((Way::Invitation, role));
                    }
                    // Spent, unknown, expired, for somebody else or for
                    // another tenant: the one refusal, unless another way
                    // still admits them.
                    Err(TicketError::Refused) => {}
                    Err(TicketError::Unavailable(why)) => {
                        return Err(ExecError::from(why));
                    }
                }
            }
        }
        if choice.is_none() && self.ceiling.allows(Way::Provider) {
            if let Some(via) = &arrival.provider {
                let hit = policy.providers.iter().find(|r| {
                    r.provider == via.provider
                        && r.domain
                            .as_deref()
                            .is_none_or(|d| via.domain.is_some_and(|v| v.eq_ignore_ascii_case(d)))
                });
                if let Some(rule) = hit {
                    choice = Some((Way::Provider, rule.role.clone()));
                }
            }
        }
        if choice.is_none() && policy.open && self.ceiling.allows(Way::Open) {
            choice = Some((Way::Open, policy.default_role.clone()));
        }
        // The deployment's own space never admits a first-comer: deployment
        // people come from the identity service (`plan-identity-service.md`
        // 6, owner 2026-10-30), even where an old policy row says otherwise.
        if choice.is_none()
            && policy.first_comer
            && self.ceiling.allows(Way::FirstComer)
            && self.home.as_deref() != Some(space)
        {
            return self.claim(principal, space).await;
        }
        let Some((way, role)) = choice else {
            return Ok(Outcome::Refused);
        };
        self.admit(principal, space, &role, way).await
    }

    /// Is `ticket` an invitation a newcomer may sign up with at `space`?
    /// The role it admits at when it is, **without spending it**.
    ///
    /// A newcomer has no principal yet, so only an invitation that names
    /// nobody can be theirs. It must also be unspent, unexpired, for this
    /// tenant, under a ceiling that allows invitations, and the tenant must
    /// not be paused. Every "no" is `None`: the caller answers the one
    /// refusal whatever the reason (owner ruling 2026-10-09, federated
    /// ask 9).
    pub async fn newcomer_invitation(
        &self,
        space: &str,
        ticket: &str,
    ) -> Result<Option<String>, ExecError> {
        let Some(tickets) = &self.tickets else {
            return Ok(None);
        };
        if !self.ceiling.allows(Way::Invitation) {
            return Ok(None);
        }
        if let Ok(Some(t)) = crate::tenants::lookup(&self.members.control, space).await {
            if t.state == crate::tenants::State::Paused {
                return Ok(None);
            }
        }
        let rec = match tickets.peek(ticket, &newcomer_want(space)) {
            Ok(rec) => rec,
            Err(TicketError::Refused) => return Ok(None),
            Err(TicketError::Unavailable(why)) => return Err(ExecError::from(why)),
        };
        if rec.principal.is_some() {
            return Ok(None);
        }
        let policy = self.store.get(space).await.map_err(ExecError::from)?;
        Ok(Some(
            rec.role
                .filter(|role| ROLES.contains(&role.as_str()))
                .unwrap_or(policy.default_role),
        ))
    }

    /// Check and **spend** a newcomer's invitation, before they are minted.
    /// The role it admits at, or `None` for the one refusal.
    ///
    /// The spend is one statement in the ticket store, so of two sign-ups
    /// racing with one invitation exactly one gets the role. The other is
    /// refused here, before anything is minted for them.
    pub async fn take_newcomer_invitation(
        &self,
        space: &str,
        ticket: &str,
    ) -> Result<Option<SpentInvitation>, ExecError> {
        let Some(role) = self.newcomer_invitation(space, ticket).await? else {
            return Ok(None);
        };
        let Some(tickets) = &self.tickets else {
            return Ok(None);
        };
        match tickets.spend_for(ticket, &newcomer_want(space)) {
            Ok((_, spent_at)) => Ok(Some(SpentInvitation { role, spent_at })),
            Err(TicketError::Refused) => Ok(None),
            Err(TicketError::Unavailable(why)) => Err(ExecError::from(why)),
        }
    }

    /// Give back an invitation [`Admission::take_newcomer_invitation`] spent,
    /// when the newcomer could not be minted or admitted after all. Only
    /// that spend is undone, so the invitation is usable again and nothing
    /// else changes. `false` when there was nothing to give back.
    pub fn give_back_invitation(
        &self,
        ticket: &str,
        spent: &SpentInvitation,
    ) -> Result<bool, ExecError> {
        let Some(tickets) = &self.tickets else {
            return Ok(false);
        };
        tickets
            .give_back(ticket, spent.spent_at)
            .map_err(crate::auth::store_failure::exec_unavailable)
    }

    /// Admit a newcomer whose invitation [`Admission::take_newcomer_invitation`]
    /// already spent, at the role it named.
    pub async fn admit_invited(
        &self,
        principal: &str,
        space: &str,
        role: &str,
    ) -> Result<Outcome, ExecError> {
        if let Some(member) = self.members.member_of(space, principal).await? {
            return Ok(Outcome::AlreadyMember { member });
        }
        self.admit(principal, space, role, Way::Invitation).await
    }

    /// A person signed in through `space`'s own connection
    /// (`plan-tenant-providers.md` §6): admit them at the connection's role.
    /// It is the provider way, so the ceiling must allow it, and a paused
    /// tenant admits nobody new. Every "no" is the one refusal.
    pub async fn admit_by_connection(
        &self,
        principal: &str,
        space: &str,
        role: &str,
    ) -> Result<Outcome, ExecError> {
        if let Some(member) = self.members.member_of(space, principal).await? {
            return Ok(Outcome::AlreadyMember { member });
        }
        if !self.ceiling.allows(Way::Provider) || !ROLES.contains(&role) {
            return Ok(Outcome::Refused);
        }
        if let Ok(Some(t)) = crate::tenants::lookup(&self.members.control, space).await {
            if t.state == crate::tenants::State::Paused {
                return Ok(Outcome::Refused);
            }
        }
        self.admit(principal, space, role, Way::Provider).await
    }

    /// The first-comer way: the first person to arrive at a tenant with no
    /// members owns it, and the way closes for good.
    ///
    /// **The latch is what makes "first" mean one.** Two people arriving at
    /// the same moment both see an empty tenant. Each tries to insert the
    /// tenant's row in `$firstcomer`, the database lets one succeed, and only
    /// that one goes on to be admitted. The loser is refused like anybody
    /// else. If the winner's admission then fails, the latch is released so
    /// the tenant is not left unclaimable.
    async fn claim(&self, principal: &str, space: &str) -> Result<Outcome, ExecError> {
        if self.members.count_members(space).await? > 0 {
            return Ok(Outcome::Refused);
        }
        let won = self
            .store
            .pool
            .rows(&format!(
                r#"INSERT INTO "$firstcomer" ("space", "claimed_by", "claimed_at")
                   VALUES ({}, {}, {}) ON CONFLICT DO NOTHING RETURNING "space""#,
                sql_lit(space),
                sql_lit(principal),
                self.members.at()
            ))
            .await
            .map_err(|e| {
                ExecError::of_fault(e.class(), ErrorCode::SpaceUnavailable, e.to_string())
            })?;
        if won.is_empty() {
            return Ok(Outcome::Refused);
        }
        let out = self.admit(principal, space, "owner", Way::FirstComer).await;
        if !matches!(out, Ok(Outcome::Admitted { .. })) {
            let _ = self
                .store
                .pool
                .rows(&format!(
                    r#"DELETE FROM "$firstcomer" WHERE "space" = {}"#,
                    sql_lit(space)
                ))
                .await;
        }
        out
    }

    /// Write the membership, record it and rebuild the door.
    async fn admit(
        &self,
        principal: &str,
        space: &str,
        role: &str,
        way: Way,
    ) -> Result<Outcome, ExecError> {
        let pool = self.members.pool_of(space).await?;
        // The name the person gave, from the directory; the id only when the
        // directory holds none.
        let display = self.members.display_name_of(principal);
        match MemberOps::admit_row(&pool, space, principal, role, &display).await? {
            Some(a) => {
                self.members.note(
                    space,
                    principal,
                    "member-admitted",
                    format!(
                        "member={} principal={} role={} way={}",
                        a.member,
                        a.principal,
                        a.role,
                        way.as_str()
                    ),
                );
                self.members.admitted(space, &a.principal).await;
                self.members.rebuilt(space).await;
                Ok(Outcome::Admitted {
                    member: a.member,
                    role: a.role,
                    way,
                })
            }
            // Admitted by somebody else between the read and the write.
            None => match self.members.member_of(space, principal).await? {
                Some(member) => Ok(Outcome::AlreadyMember { member }),
                None => Ok(Outcome::Refused),
            },
        }
    }

    /// Change what a tenant switches on. Only the fields supplied change.
    /// Refused, by name, when the result is wider than the ceiling.
    pub async fn set_policy(
        &self,
        space: &str,
        change: &PolicyChange,
        by: &str,
        at: u64,
    ) -> Result<Policy, ExecError> {
        let mut p = self.store.get(space).await.map_err(ExecError::from)?;
        if let Some(v) = change.open {
            p.open = v;
        }
        if let Some(r) = &change.default_role {
            p.default_role = r.clone();
        }
        if let Some(rules) = &change.providers {
            p.providers = rules.clone();
        }
        if let Some(v) = change.first_comer {
            if v && self.home.as_deref() == Some(space) {
                return Err(ExecError::new(
                    ErrorCode::TenantRefused,
                    HOME_FIRST_COMER_REFUSED,
                ));
            }
            p.first_comer = v;
        }
        if let Some(mode) = change.second_factor {
            // Tightening only, and by name: a tenant cannot require what the
            // app developer turned off or loosen what they require.
            if let Some(levels) = &self.store.levels {
                mode.within(levels.deployment())
                    .map_err(|e| ExecError::new(ErrorCode::TenantRefused, e))?;
            }
            p.second_factor = mode;
        }
        if let Some(list) = &change.presence_from {
            // Any connection of this deployment, whatever the app developer
            // set for it (federated ask 10, owner 2026-10-09: "Open"). A name
            // that is no connection is refused, naming the ones there are, so
            // a misspelling does not leave the tenant believing it accepted
            // something.
            let acceptance = crate::presence::upstream();
            for c in list {
                // A tenant's own connection, by its `key`
                // (`plan-tenant-providers.md` §7). Another tenant's key is
                // refused like any unknown name.
                let own = ordo_identity::upstream::tenant_key_of(
                    c,
                    &ordo_identity::SpaceId(space.to_string()),
                );
                if !own && !acceptance.as_ref().is_some_and(|a| a.knows(c)) {
                    let known: Vec<String> = acceptance
                        .as_ref()
                        .map(|a| a.connections().map(str::to_string).collect())
                        .unwrap_or_default();
                    return Err(ExecError::new(
                        ErrorCode::TenantRefused,
                        format!(
                            "`{c}` in `presenceFrom` is not a sign-in connection of this \
                             deployment; the connections are: {}",
                            if known.is_empty() {
                                "none".to_string()
                            } else {
                                known.join(", ")
                            }
                        ),
                    ));
                }
            }
            p.presence_from = list.clone();
        }
        p.within(&self.ceiling)
            .map_err(|e| ExecError::new(ErrorCode::TenantRefused, e))?;
        self.store
            .put(space, &p, by, at)
            .await
            .map_err(ExecError::from)?;
        if let Some(levels) = &self.store.levels {
            levels.set(space, p.second_factor);
        }
        if let Some(acceptance) = crate::presence::upstream() {
            acceptance.set_tenant(
                &ordo_identity::SpaceId(space.to_string()),
                p.presence_from.iter().cloned().collect(),
            );
        }
        self.members.note(
            space,
            by,
            "admission-policy-set",
            format!(
                "open={} role={} providers={} first_comer={} second_factor={} presence_from={}",
                p.open,
                p.default_role,
                p.providers.len(),
                p.first_comer,
                p.second_factor.as_str(),
                p.presence_from.join(",")
            ),
        );
        Ok(p)
    }

    /// Run one of the two platform ops of this module.
    pub async fn execute(
        &self,
        op: &str,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        let op = AdmissionOp::named(op)
            .ok_or_else(|| ExecError::internal(format!("`{op}` is not an admission op")))?;
        let policy = match op {
            AdmissionOp::Set => {
                let text = |n: &str| bound.0.get(n).and_then(|v| v.as_str());
                let flag = |n: &str| bound.0.get(n).and_then(|v| v.as_bool());
                let change = PolicyChange {
                    open: flag("open"),
                    default_role: match text("role").map(str::trim) {
                        Some(r) if ROLES.contains(&r) => Some(r.to_string()),
                        Some(_) => {
                            return Err(ExecError::new(
                                ErrorCode::TenantRefused,
                                "a default role is one of owner, manager, editor or viewer",
                            ))
                        }
                        None => None,
                    },
                    providers: match text("providers") {
                        Some(t) => Some(
                            parse_providers(t)
                                .map_err(|e| ExecError::new(ErrorCode::TenantRefused, e))?,
                        ),
                        None => None,
                    },
                    first_comer: flag("firstComer"),
                    second_factor: match text("secondFactor").map(str::trim) {
                        Some(w) => Some(TenantMode::parse(w).ok_or_else(|| {
                            ExecError::new(
                                ErrorCode::TenantRefused,
                                "`secondFactor` is inherit, required or required-for-non-passkey",
                            )
                        })?),
                        None => None,
                    },
                    presence_from: match text("presenceFrom") {
                        Some(t) => Some(
                            parse_presence_from(t)
                                .map_err(|e| ExecError::new(ErrorCode::TenantRefused, e))?,
                        ),
                        None => None,
                    },
                };
                self.set_policy(space, &change, caller, self.members.at())
                    .await?
            }
            AdmissionOp::Get => self.store.get(space).await.map_err(ExecError::from)?,
        };
        Ok(ExecResult {
            position: None,
            rows: vec![json!({
                "open": policy.open,
                "role": policy.default_role,
                "providers": render_providers(&policy.providers),
                "firstComer": policy.first_comer,
                "secondFactor": policy.second_factor.as_str(),
                "presenceFrom": policy.presence_from.join(","),
                "ceiling": self.ceiling.words().join(","),
            })],
            next_cursor: None,
        })
    }
}

/// `std.space.setAdmission` and `std.space.admission` (E4, E5). The claim
/// code op was removed (owner, 2026-10-30).
pub fn specs() -> Vec<OpSpec> {
    let param = |name: &str, ty: ParamTy| ParamSpec {
        name: name.to_string(),
        ty,
        required: false,
        bounds: None,
    };
    let base = |name: &str, kind: OpKind, params: Vec<ParamSpec>| OpSpec {
        name: name.to_string(),
        version_hash: PLATFORM_VERSION.to_string(),
        kind,
        params,
        output_fields: vec![
            FieldSpec::new("open"),
            FieldSpec::new("role"),
            FieldSpec::new("providers"),
            FieldSpec::new("firstComer"),
            FieldSpec::new("secondFactor"),
            FieldSpec::new("presenceFrom"),
            FieldSpec::new("ceiling"),
        ],
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(match kind {
            OpKind::Read => NotSyncable::NoAnchor,
            _ => NotSyncable::NotARead,
        }),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    };
    let spec = |op: AdmissionOp| match op {
        AdmissionOp::Set => base(
            op.name(),
            OpKind::Write,
            vec![
                param("open", ParamTy::Bool),
                param("role", ParamTy::Text { max_len: Some(32) }),
                param(
                    "providers",
                    ParamTy::Text {
                        max_len: Some(2048),
                    },
                ),
                param("firstComer", ParamTy::Bool),
                param("secondFactor", ParamTy::Text { max_len: Some(32) }),
                param(
                    "presenceFrom",
                    ParamTy::Text {
                        max_len: Some(1024),
                    },
                ),
            ],
        ),
        AdmissionOp::Get => base(op.name(), OpKind::Read, Vec::new()),
    };
    AdmissionOp::ALL.map(spec).into()
}
