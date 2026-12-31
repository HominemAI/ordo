//! `std.space.reap` — release what a failed provision left behind
//! (`bootstrap.md` §4.5, checklist 11-15).
//!
//! # Why this is a different op from `std.space.delete`
//!
//! §4.5 is explicit, and the distinction is the whole design: *"Reaping an
//! `active` space is not this op; that is `space.delete`, which is
//! owner-only, step-up gated, and the crypto-erasure path with a
//! confirmation window. **The two are deliberately different ops with
//! different callers**, because 'clean up a failed provision' and 'destroy
//! a customer's world' must never be one button."*
//!
//! So this one refuses any space that is `active`, and it is the
//! deployment operator's rather than a space owner's — a failed provision
//! has no owner to ask, which is the situation that makes it necessary.
//!
//! # What it undoes, and in what order
//!
//! §4.3's compensation table, read backwards from the phase the registry
//! row records. Creation goes registry, target, custody, database, attach,
//! found; reaping goes attach, database, custody, registry.
//!
//! **Each step is idempotent and none of them is fatal to the next.** A
//! reap exists because something already went wrong, so a compensation
//! that refused to continue past its first problem would be a cleanup that
//! needs a cleanup. Every step records what it did, the outcomes land on
//! the registry row, and a step that could not finish leaves the space in
//! `failed` with the reason rather than in `reaped` with a lie.
//!
//! # What it does not do
//!
//! **It does not touch a BYO database's contents.** §4.3: *"a BYO schema
//! that cannot be cleaned is left alone and reported — the platform never
//! issues an unattended `DROP SCHEMA` against a customer's database."* A
//! tenant on `OwnPerimeter` custody gets its attachment and its keys
//! released; its database is reported and left standing, because the
//! platform did not create it and does not own it.

use std::sync::Arc;

use ordo_api::{
    BoundParams, ErrorCode, ExecError, ExecResult, FieldSpec, NotSyncable, OpCost, OpKind, OpSpec,
    ParamSpec, ParamTy, RefineTier, Syncability, PLATFORM_VERSION,
};
use ordo_crypto::{KeyProvider, SpaceId};
use ordo_exec::spacedb::{self, DbCustody};
use ordo_exec::{Pool, PoolConfig};
use serde_json::json;

use crate::tenants::{self, State};

/// `std.space.reap` — deployment-scoped, operator-only, step-up gated.
pub const REAP: &str = "std.space.reap";

pub struct ReapOps {
    pub pool: Pool,
    pub keys: Arc<dyn KeyProvider>,
    /// The deployment's own space. Reaping is an act **on the deployment**,
    /// so the op answers only when bound to it, for `TenantOps::create`'s
    /// reason: owning a space you were given is not owning the deployment
    /// that serves it.
    pub home: String,
    /// Credentials and pool shape for dialling a target to drop its
    /// database. The same pair `provision::Target` carries.
    pub credentials: Arc<dyn ordo_exec::route::DbCredentials>,
    pub template: PoolConfig,
    pub stream: Option<Arc<ordo_secevent::Recorder>>,
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl ReapOps {
    /// `std.space.reap($space)`.
    pub async fn reap(
        &self,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        let target = self.reap_target(space, bound)?;
        let tenant = self.registered(target).await?;
        refuse_unreapable(&tenant)?;
        if tenant.state == State::Reaped {
            // Idempotent: the work is already done and saying so is the
            // honest answer, not an error.
            return Ok(self.answer(&tenant.id, "already reaped", vec![]));
        }

        let sid = SpaceId(tenant.id.clone());
        let mut did: Vec<serde_json::Value> = Vec::new();

        // ── the attachment, first, so nothing resolves to the database
        // while it is being dropped ──────────────────────────────────────
        let attachment = self.detach(&sid, &mut did).await?;

        // ── the database ────────────────────────────────────────────────
        self.release_database(&tenant, &attachment, &mut did).await;

        // ── the fleet view's cached row ─────────────────────────────────
        self.forget_fleet_row(&tenant, &mut did).await;

        // ── custody ─────────────────────────────────────────────────────
        self.destroy_custody(&sid, &mut did);

        // ── the registry row, last ──────────────────────────────────────
        let settled = self.settle_registry(&tenant, &did).await?;

        self.record_reap(&tenant, caller, &settled);

        Ok(self.answer(
            &tenant.id,
            if settled.clean {
                "reaped"
            } else {
                "incomplete"
            },
            did,
        ))
    }

    /// The tenant named to reap, refused unless this op is bound to the
    /// deployment's own space and a tenant is named.
    fn reap_target<'b>(&self, space: &str, bound: &'b BoundParams) -> Result<&'b str, ExecError> {
        if space != self.home {
            return Err(ExecError::new(
                ErrorCode::NotFound,
                "reaping a tenant is the deployment's act rather than a space's: this op \
                 answers only when it is bound to the deployment's own space",
            ));
        }
        let target = bound
            .0
            .get("tenant")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ExecError::new(
                    ErrorCode::TenantRefused,
                    "`tenant` names the space to reap, and reaping without naming one is not \
                     a thing this op does",
                )
            })?;
        Ok(target)
    }

    /// The tenant's registry row, refused when there is none.
    async fn registered(&self, target: &str) -> Result<tenants::Tenant, ExecError> {
        let tenant = tenants::lookup(&self.pool, target)
            .await
            .map_err(crate::op_store_unavailable)?
            .ok_or_else(|| {
                ExecError::new(
                    ErrorCode::NotFound,
                    "this deployment has no record of that tenant, so there is nothing of \
                     its making to release",
                )
            })?;
        Ok(tenant)
    }

    /// The attachment as it was recorded, then released.
    async fn detach(
        &self,
        sid: &SpaceId,
        did: &mut Vec<serde_json::Value>,
    ) -> Result<Option<spacedb::DbAttachment>, ExecError> {
        let attachment = spacedb::lookup(&self.pool, sid)
            .await
            .map_err(crate::op_store_unavailable)?;
        match spacedb::detach(&self.pool, sid).await {
            Ok(true) => did.push(json!({"step": "detach", "outcome": "released"})),
            Ok(false) => did.push(json!({"step": "detach", "outcome": "nothing to release"})),
            Err(e) => did.push(json!({"step": "detach", "outcome": format!("failed: {e}")})),
        }
        Ok(attachment)
    }

    /// The tenant's database, dropped when this deployment made it.
    ///
    /// Only one this deployment made. A tenant whose custody says the
    /// perimeter is theirs has a database the platform did not create,
    /// and §4.3 forbids an unattended drop against it.
    async fn release_database(
        &self,
        tenant: &tenants::Tenant,
        attachment: &Option<spacedb::DbAttachment>,
        did: &mut Vec<serde_json::Value>,
    ) {
        match attachment {
            Some(a) if a.custody == DbCustody::OwnPerimeter => {
                did.push(json!({
                    "step": "database",
                    "outcome": "left standing",
                    "why": "the tenant's own perimeter; the platform did not create it and \
                            does not drop it",
                    "where": format!("{}:{}/{}", a.host, a.port, a.db),
                }));
            }
            Some(a) => {
                let cfg = match ordo_exec::route::target_config(
                    a,
                    self.credentials.as_ref(),
                    &self.template,
                ) {
                    Ok(cfg) => Some(cfg),
                    Err(e) => {
                        did.push(json!({
                            "step": "database",
                            "outcome": format!("not reached: {e}"),
                            "where": format!("{}:{}/{}", a.host, a.port, a.db),
                        }));
                        None
                    }
                };
                if let Some(cfg) = cfg {
                    match ordo_exec::drop_database(&cfg, &a.db).await {
                        Ok(true) => did
                            .push(json!({"step": "database", "outcome": "dropped", "where": a.db})),
                        Ok(false) => did.push(
                            json!({"step": "database", "outcome": "was not there", "where": a.db}),
                        ),
                        Err(e) => did.push(json!({
                            "step": "database",
                            "outcome": format!("failed: {e}"),
                            "where": a.db,
                        })),
                    }
                }
            }
            None => did.push(json!({
                "step": "database",
                "outcome": "no attachment recorded",
                // The registry's own `target` field, which is written
                // before the database is made precisely so this case can
                // still name a place to look.
                "recorded_target": tenant.target,
            })),
        }
    }

    /// The fleet view's cached row for the tenant's target, forgotten.
    async fn forget_fleet_row(&self, tenant: &tenants::Tenant, did: &mut Vec<serde_json::Value>) {
        if !tenant.target.is_empty() {
            match ordo_exec::fleet::forget(&self.pool, &tenant.target).await {
                Ok(()) => did.push(json!({"step": "fleet", "outcome": "forgotten"})),
                Err(e) => did.push(json!({"step": "fleet", "outcome": format!("failed: {e}")})),
            }
        }
    }

    /// The tenant's keys, destroyed.
    ///
    /// Last of the resources, and deliberately after the database: keys
    /// destroyed before the rows they seal would leave unreadable data
    /// standing, which is a worse residue than a database with no keys.
    fn destroy_custody(&self, sid: &SpaceId, did: &mut Vec<serde_json::Value>) {
        match self.keys.destroy_space(sid) {
            Ok(()) => did.push(json!({"step": "custody", "outcome": "destroyed"})),
            Err(e) => did.push(json!({"step": "custody", "outcome": format!("failed: {e}")})),
        }
    }

    /// The registry row, released only when every step above was.
    ///
    /// The row is what names everything above, so it is released only
    /// once they are. A step that failed leaves the space `failed` with
    /// what happened on it, rather than `reaped`, which would be a
    /// claim that nothing is left.
    async fn settle_registry(
        &self,
        tenant: &tenants::Tenant,
        did: &[serde_json::Value],
    ) -> Result<Settled, ExecError> {
        let clean = did.iter().all(|d| {
            !d["outcome"]
                .as_str()
                .unwrap_or_default()
                .starts_with("failed")
        });
        let at = (self.now)();
        if clean {
            tenants::reaped(&self.pool, &tenant.id, at)
                .await
                .map_err(crate::op_store_unavailable)?;
        } else {
            let note = format!(
                "reap incomplete: {}",
                serde_json::Value::Array(did.to_vec())
            );
            let _ = tenants::fail(&self.pool, &tenant.id, &note, at).await;
        }
        Ok(Settled { clean, at })
    }

    /// The reap, on the security stream.
    fn record_reap(&self, tenant: &tenants::Tenant, caller: &str, settled: &Settled) {
        let Settled { clean, at } = *settled;
        if let Some(stream) = &self.stream {
            stream.observe(
                ordo_secevent::Observation {
                    space: Some(ordo_commandlog::SpaceId(tenant.id.clone())),
                    subject: ordo_secevent::Subject::platform("provisioning"),
                    op: "reap".to_string(),
                    kind: ordo_secevent::EventKind::CustodyAction {
                        action: format!(
                            "space_reaped by={caller} phase={} outcome={}",
                            tenant.phase.as_str(),
                            if clean { "reaped" } else { "incomplete" }
                        ),
                    },
                    at: ordo_commandlog::Timestamp(at),
                    correlation: ordo_secevent::correlation::adopt(&format!("reap_{}", tenant.id)),
                },
                ordo_secevent::Relationship::None,
            );
        }
    }

    fn answer(&self, id: &str, outcome: &str, did: Vec<serde_json::Value>) -> ExecResult {
        ExecResult {
            position: None,
            rows: vec![json!({ "space": id, "outcome": outcome, "released": did })],
            next_cursor: None,
        }
    }
}

/// How the registry row was left: `reaped` when every step was clean,
/// `failed` otherwise, and when.
#[derive(Clone, Copy)]
struct Settled {
    clean: bool,
    at: u64,
}

/// Refuses a tenant that is somebody's world or was ended by its owner.
fn refuse_unreapable(tenant: &tenants::Tenant) -> Result<(), ExecError> {
    // **An active tenant is somebody's world.** §4.5 puts the whole
    // weight of the design on this line: cleaning up a failed
    // provision and destroying a customer's data must never be one
    // button, and the button is chosen here.
    // A paused tenant is held still on purpose and is somebody's world
    // as much as an active one (27ar).
    if matches!(tenant.state, State::Active | State::Paused) {
        return Err(ExecError::new(
            ErrorCode::TenantRefused,
            "that tenant is active or paused, and reaping is for a provision that failed. \
                 Destroying an active space is `std.space.delete`, which is the owner's \
                 and goes through crypto-erasure with a confirmation window",
        ));
    }
    // **A deleted tenant was ended by its owner**, through erasure, and
    // its row is the record of that. Reaping it would drop its database
    // and free the row, which nobody has ruled on (`std.space.delete`
    // keeps the database). Refused by name until that is decided.
    if tenant.state == State::Deleted {
        return Err(ExecError::new(
            ErrorCode::TenantRefused,
            "that tenant was deleted by `std.space.delete`, and reaping is for a provision \
                 that failed. Its keys and rows are already gone; its row stays as the record \
                 that it was deleted",
        ));
    }
    Ok(())
}

/// `std.space.reap`.
pub fn specs() -> Vec<OpSpec> {
    vec![
        // `std.space.reap` — release what a failed provision left behind
        // (`bootstrap.md` §4.5). **Deliberately not `std.space.delete`**:
        // that one is the owner's and destroys a live space through
        // crypto-erasure with a confirmation window. This one is the
        // deployment operator's and refuses anything `active`, because a
        // failed provision has no owner to ask and "clean up a mess" must
        // never be the same button as "destroy a customer's world".
        OpSpec {
            name: REAP.to_string(),
            version_hash: PLATFORM_VERSION.to_string(),
            kind: OpKind::Write,
            params: vec![ParamSpec {
                // The tenant's minted id. Named rather than bound as
                // `$space`, because the op is bound to the **deployment's**
                // space: it is the deployment acting on one of its tenants.
                name: "tenant".to_string(),
                ty: ParamTy::Text { max_len: Some(128) },
                required: true,
                bounds: None,
            }],
            output_fields: vec![
                FieldSpec::new("space"),
                FieldSpec::new("outcome"),
                FieldSpec::new("released"),
            ],
            live_capable: false,
            reads_external: false,
            sync: Syncability::NotSyncable(NotSyncable::NotARead),
            requires_idempotency_key: false,
            public: Default::default(),
            refinable: RefineTier::None,
            aggregate_only: false,
            mode_label: None,
            cost: OpCost::default(),
        },
    ]
}
