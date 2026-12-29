//! The deployment owner's ops over one tenant's command log: what `ordo
//! prune`, `ordo triggers` and `ordo revert` call (owner, 2026-11-05: the
//! CLI goes through the door).
//!
//! | Op | Does | CLI |
//! |---|---|---|
//! | [`PRUNE_FLOOR`] | says where a prune would cut, and what holds it there | `ordo prune --dry-run` |
//! | [`PRUNE_LOG`] | cuts the log back to that floor | `ordo prune` |
//! | [`LOG_CONSUMERS`] | lists the cursors that hold the floor | `ordo triggers ls` |
//! | [`RETIRE_LISTENER`] | retires one listener's cursor | `ordo triggers deregister` |
//! | [`ROUTINE_RUN`] | says whether one routine run committed | `ordo triggers show` |
//! | [`PLAN_REVERT`] | shows what undoing one group would write | `ordo revert --dry-run` |
//! | [`REVERT_GROUP`] | undoes one group, as new history | `ordo revert` |
//!
//! All seven answer in the deployment's own space alone and name the tenant
//! in `$tenant`. The rules about the log are `ordo_exec`'s (`prune`,
//! `triggers`, `undo`), which the workers call too.
//!
//! A prune destroys audit evidence for good, so it asks a reauth where
//! deleting a tenant does (`platform_ops::families`). Retiring a
//! listener and a revert ask where a deploy does.
//!
//! **A revert** runs on the version and keys the tenant is served with
//! (owner, 2026-12-29). The tenant's log and the security stream both name
//! the caller. The tenant's write guards are still asked: about `$as`, a
//! member of it, or about the caller when `$as` is absent.

use std::collections::HashSet;
use std::sync::Arc;

use ordo_api::{
    BoundParams, ErrorCode, ExecError, ExecResult, FieldSpec, NotSyncable, OpCost, OpKind, OpSpec,
    ParamSpec, ParamTy, RefineTier, Syncability,
};
use ordo_commandlog::{
    CheckpointVerifier, CommandGroup, CommandKind, CorrelationId, Image, SpaceId, Timestamp,
    Value as Logged,
};
use ordo_exec::cadence::LogPolicy;
use ordo_exec::commandlog::EntryPlace;
use ordo_exec::prune::{self, ConsumerKind, Floor, PruneRefusal, Pruned};
use ordo_exec::route::PoolResolver;
use ordo_exec::triggers::{self, RunStanding};
use ordo_exec::undo::{self, RevertFailure};
use ordo_exec::{Pool, PoolError};
use serde_json::{json, Value};

/// `std.deployment.pruneFloor($tenant)`.
pub const PRUNE_FLOOR: &str = "std.deployment.pruneFloor";
/// `std.deployment.pruneLog($tenant, $keyId?, $publicKey?)`.
pub const PRUNE_LOG: &str = "std.deployment.pruneLog";
/// `std.deployment.logConsumers($tenant)`.
pub const LOG_CONSUMERS: &str = "std.deployment.logConsumers";
/// `std.deployment.retireListener($tenant, $listener, $force?)`.
pub const RETIRE_LISTENER: &str = "std.deployment.retireListener";
/// `std.deployment.routineRun($tenant, $run)`.
pub const ROUTINE_RUN: &str = "std.deployment.routineRun";
/// `std.deployment.planRevert($tenant, $group)`.
pub const PLAN_REVERT: &str = "std.deployment.planRevert";
/// `std.deployment.revertGroup($tenant, $group, $as?)`.
pub const REVERT_GROUP: &str = "std.deployment.revertGroup";

/// The op name on the record of a listener a person retired. Alerting keys
/// off it, so it stays what it was when `ordo triggers` wrote it.
pub const RETIRE_RECORD: &str = "ordo.triggers.deregister";
/// The act on the record of a prune.
pub const PRUNE_ACT: &str = "command-log-pruned";
/// The act on the record of a revert.
pub const REVERT_ACT: &str = "command-group-reverted";

const FLOOR_FIELDS: [&str; 9] = [
    "tenant",
    "undoHorizonSecs",
    "consumerStallSecs",
    "retainedFrom",
    "horizonPosition",
    "bound",
    "heldBy",
    "floor",
    "evicted",
];

/// The seven ops. [`LogOp::spec`] and `execute` match on it with no
/// catch-all, and a test holds [`LogOp::ALL`] equal to the family's rows
/// (`platform_ops::families`), so an op with no spec or no arm is caught.
#[derive(Clone, Copy)]
enum LogOp {
    PruneFloor,
    PruneLog,
    LogConsumers,
    RetireListener,
    RoutineRun,
    PlanRevert,
    RevertGroup,
}

impl LogOp {
    const ALL: [LogOp; 7] = [
        LogOp::PruneFloor,
        LogOp::PruneLog,
        LogOp::LogConsumers,
        LogOp::RetireListener,
        LogOp::RoutineRun,
        LogOp::PlanRevert,
        LogOp::RevertGroup,
    ];

    fn name(self) -> &'static str {
        match self {
            LogOp::PruneFloor => PRUNE_FLOOR,
            LogOp::PruneLog => PRUNE_LOG,
            LogOp::LogConsumers => LOG_CONSUMERS,
            LogOp::RetireListener => RETIRE_LISTENER,
            LogOp::RoutineRun => ROUTINE_RUN,
            LogOp::PlanRevert => PLAN_REVERT,
            LogOp::RevertGroup => REVERT_GROUP,
        }
    }

    fn named(name: &str) -> Result<LogOp, ExecError> {
        LogOp::ALL
            .into_iter()
            .find(|op| op.name() == name)
            .ok_or_else(|| ExecError::internal(format!("`{name}` is not a command log op")))
    }

    fn spec(self) -> OpSpec {
        let param = |name: &str, ty: ParamTy, required: bool| ParamSpec {
            name: name.to_string(),
            ty,
            required,
            bounds: None,
        };
        let text = |max: u32| ParamTy::Text { max_len: Some(max) };
        let mut params = vec![param("tenant", text(128), true)];
        let mut fields: Vec<&str> = Vec::new();
        let kind = match self {
            LogOp::PruneFloor => {
                fields.extend(FLOOR_FIELDS);
                OpKind::Read
            }
            LogOp::PruneLog => {
                params.push(param("keyId", text(128), false));
                params.push(param("publicKey", text(64), false));
                fields.extend(FLOOR_FIELDS);
                fields.extend(["pruned", "entries", "payloads", "verifiableFrom", "reason"]);
                OpKind::Write
            }
            LogOp::LogConsumers => {
                fields.extend(["consumer", "kind", "position", "idleSecs", "standing"]);
                OpKind::Read
            }
            LogOp::RetireListener => {
                params.push(param("listener", text(512), true));
                params.push(param("force", ParamTy::Bool, false));
                fields.extend(["tenant", "listener", "position", "standing", "forced", "by"]);
                OpKind::Write
            }
            LogOp::RoutineRun => {
                params.push(param("run", text(512), true));
                fields.extend([
                    "tenant",
                    "run",
                    "group",
                    "standing",
                    "entry",
                    "reverted",
                    "attempts",
                    "rounds",
                    "at",
                    "reason",
                    "logFrom",
                    "functionRun",
                ]);
                OpKind::Read
            }
            LogOp::PlanRevert => {
                params.push(param("group", text(512), true));
                fields.extend(["tenant", "group", "revert", "changes"]);
                OpKind::Read
            }
            LogOp::RevertGroup => {
                params.push(param("group", text(512), true));
                params.push(param("as", text(128), false));
                fields.extend(["tenant", "group", "revert", "changes"]);
                fields.extend(["entry", "hash", "by", "as", "unverified"]);
                OpKind::Write
            }
        };
        OpSpec {
            name: self.name().to_string(),
            version_hash: crate::deployment_ops::PLATFORM_VERSION.to_string(),
            kind,
            params,
            output_fields: fields.into_iter().map(FieldSpec::new).collect(),
            live_capable: false,
            reads_external: false,
            sync: Syncability::NotSyncable(if kind == OpKind::Read {
                NotSyncable::NoAnchor
            } else {
                NotSyncable::NotARead
            }),
            requires_idempotency_key: false,
            public: Default::default(),
            refinable: RefineTier::None,
            aggregate_only: false,
            mode_label: None,
            cost: OpCost::default(),
        }
    }
}

/// The seven ops' specs.
pub fn specs() -> Vec<OpSpec> {
    LogOp::ALL.into_iter().map(LogOp::spec).collect()
}

/// The listener cursors a tenant's version serves, or `None` when this
/// replica has not loaded that version and so cannot say. The boot wires it
/// (`runtime::door`), so this module names no running deployment.
pub type Served = Arc<dyn Fn(&str) -> Option<HashSet<String>> + Send + Sync>;

/// Does the running deployment still serve a listener's cursor?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    Live,
    Orphaned,
    /// The tenant's version is not loaded on this replica.
    Unknown,
}

impl Standing {
    fn word(self) -> &'static str {
        match self {
            Standing::Live => "live",
            Standing::Orphaned => "orphaned",
            Standing::Unknown => "unknown",
        }
    }
}

/// What the seven ops need.
pub struct CommandLogOps {
    /// The deployment's own database: the tenants, and the queued runs.
    pub control: Pool,
    /// Where each tenant's log is.
    pub pools: Arc<dyn PoolResolver>,
    /// The deployment's own space, the only one the ops answer in.
    pub home: String,
    pub served: Served,
    /// The version, the keys and the database a tenant is served with, which
    /// a revert writes under.
    pub spaces: Arc<crate::spaces::Spaces>,
    /// Checks a restored file against its recorded digest. `None` without a
    /// blob store.
    pub pipeline: Option<Arc<undo::BlobPipeline>>,
    /// The deployment's published checkpoint key, when its settings name one
    /// (`ORDO_CHECKPOINT_KEY_ID`, `ORDO_CHECKPOINT_PUBKEY`).
    pub verifier: Option<CheckpointVerifier>,
    pub stream: Option<Arc<ordo_secevent::Recorder>>,
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
}

fn given<'a>(bound: &'a BoundParams, name: &str) -> &'a str {
    bound
        .0
        .get(name)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
}

fn refused(message: impl Into<String>) -> ExecError {
    ExecError::new(ErrorCode::TenantRefused, message)
}

fn invalid(message: impl Into<String>) -> ExecError {
    ExecError::new(ErrorCode::InvalidParam, message)
}

impl CommandLogOps {
    /// Run one of the seven for `caller`, the principal the door proved.
    pub async fn execute(
        &self,
        name: &str,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        if space != self.home {
            // `not_found`, as every deployment op answers outside its home.
            return Err(ExecError::new(
                ErrorCode::NotFound,
                "a tenant's command log is kept by the deployment: these ops answer only in the \
                 deployment's own space",
            ));
        }
        let op = LogOp::named(name)?;
        let tenant = SpaceId(given(bound, "tenant").to_string());
        let pool = self.log_of(&tenant).await?;
        let rows = match op {
            LogOp::PruneFloor => vec![self.floor(&pool, &tenant).await?],
            LogOp::PruneLog => vec![self.prune(&pool, &tenant, bound, caller).await?],
            LogOp::LogConsumers => self.consumers(&pool, &tenant).await?,
            LogOp::RetireListener => vec![self.retire(&pool, &tenant, bound, caller).await?],
            LogOp::RoutineRun => vec![self.run(&pool, &tenant, bound).await?],
            LogOp::PlanRevert => vec![self.plan_revert(&tenant, bound, caller).await?],
            LogOp::RevertGroup => vec![self.revert(&tenant, bound, caller).await?],
        };
        Ok(ExecResult {
            position: None,
            rows,
            next_cursor: None,
        })
    }

    /// The database `tenant`'s log is in. A name that is no tenant's would
    /// read as an empty log, so it is refused.
    async fn log_of(&self, tenant: &SpaceId) -> Result<Pool, ExecError> {
        if tenant.0 != self.home
            && crate::tenants::present(&self.control, &tenant.0)
                .await
                .map_err(crate::op_store_unavailable)?
                .is_none()
        {
            return Err(ExecError::new(
                ErrorCode::NotFound,
                format!(
                    "no tenant `{tenant}` on this deployment: `$tenant` is a tenant's id, as \
                     std.deployment.tenants lists it, or the deployment's own space"
                ),
            ));
        }
        let pool = self
            .pools
            .resolve(&ordo_crypto::SpaceId(tenant.0.clone()))
            .await
            .map_err(crate::op_store_unavailable)?;
        prune::ensure_tables(&pool)
            .await
            .map_err(crate::op_store_unavailable)?;
        Ok(pool)
    }

    async fn floor(&self, pool: &Pool, tenant: &SpaceId) -> Result<Value, ExecError> {
        let policy = policy()?;
        let floor = prune::floor(pool, tenant, &policy, (self.now)())
            .await
            .map_err(crate::op_store_unavailable)?;
        Ok(floor_json(&floor, &policy))
    }

    /// The key the cut is checked with: the caller's, or the deployment's.
    fn key(&self, bound: &BoundParams) -> Result<CheckpointVerifier, ExecError> {
        match (given(bound, "keyId"), given(bound, "publicKey")) {
            ("", "") => self.verifier.clone().ok_or_else(|| {
                refused(
                    "a prune checks the cut point's signature and the entries it destroys, and \
                     this deployment names no key to check them with. Set ORDO_CHECKPOINT_KEY_ID \
                     and ORDO_CHECKPOINT_PUBKEY on it, or give `$keyId` and `$publicKey`. \
                     std.deployment.pruneFloor (`ordo prune --dry-run`) needs no key",
                )
            }),
            (id, hex) if !id.is_empty() && !hex.is_empty() => {
                CheckpointVerifier::from_public_hex(id, hex).map_err(|e| invalid(e.to_string()))
            }
            _ => Err(invalid(
                "`$keyId` and `$publicKey` are given together, or neither is",
            )),
        }
    }

    async fn prune(
        &self,
        pool: &Pool,
        tenant: &SpaceId,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<Value, ExecError> {
        let key = self.key(bound)?;
        let policy = policy()?;
        let now = (self.now)();
        let done = prune::prune(pool, tenant, &key, &policy, now).await;
        let result = match &done {
            Ok(Pruned::Removed { floor, entries, .. }) => {
                format!("entries={entries} below={} result=pruned", floor.position)
            }
            Ok(Pruned::NothingToPrune { .. }) => "result=unchanged".to_string(),
            Err(PruneRefusal::Store(_)) => "result=failed".to_string(),
            Err(_) => "result=refused".to_string(),
        };
        let detail = format!("space={tenant} key={} {result}", key.key_id());
        self.record(PRUNE_ACT, tenant, caller, detail, now);
        match done {
            Ok(Pruned::Removed {
                floor,
                entries,
                payloads,
                verifiable_from,
            }) => {
                let mut row = floor_json(&floor, &policy);
                row["pruned"] = json!(true);
                row["entries"] = json!(entries);
                row["payloads"] = json!(payloads);
                row["verifiableFrom"] = json!(verifiable_from);
                Ok(row)
            }
            Ok(Pruned::NothingToPrune { floor, reason }) => {
                let mut row = floor_json(&floor, &policy);
                row["pruned"] = json!(false);
                row["reason"] = json!(reason.to_string());
                Ok(row)
            }
            Err(PruneRefusal::Store(e)) => Err(crate::op_store_unavailable(e)),
            Err(refusal) => Err(refused(refusal.to_string())),
        }
    }

    /// One act on `tenant`'s log, on the security stream under the caller's
    /// name.
    fn record(&self, act: &'static str, tenant: &SpaceId, caller: &str, detail: String, at: u64) {
        let Some(stream) = self.stream.as_deref() else {
            return;
        };
        crate::enrolment::record(
            stream,
            &crate::enrolment::Act {
                act,
                detail,
                by: Some(caller),
                tenant: (tenant.0 != self.home).then_some(tenant.0.as_str()),
                deployment: true,
                at,
            },
        );
    }

    /// What undoing `$group` would write. Nothing is written, and nobody's
    /// write access is asked.
    async fn plan_revert(
        &self,
        tenant: &SpaceId,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<Value, ExecError> {
        let group = CorrelationId(given(bound, "group").to_string());
        let at = self
            .spaces
            .resolve_waking(&tenant.0)
            .await
            .map_err(crate::executor::space_refusal)?;
        let now = Timestamp((self.now)());
        let plan = undo::plan_revert_served(&at.view.exec, &group, caller, now)
            .await
            .map_err(revert_refusal)?;
        Ok(reverted_json(tenant, &group, &plan))
    }

    /// Undo `$group` as new history, and record it: done, refused or failed.
    async fn revert(
        &self,
        tenant: &SpaceId,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<Value, ExecError> {
        // A paused tenant's data stands still. Showing the plan still works.
        crate::pause::held(&self.spaces, &tenant.0)?;
        let group = CorrelationId(given(bound, "group").to_string());
        let named = Some(given(bound, "as")).filter(|a| !a.is_empty());
        let guards_as = named.unwrap_or(caller);
        let at = self
            .spaces
            .resolve_waking(&tenant.0)
            .await
            .map_err(crate::executor::space_refusal)?;
        let now = (self.now)();
        let done = undo::revert_served(
            &at.view.exec,
            self.pipeline.as_deref(),
            self.stream.as_deref(),
            &group,
            undo::Reverter {
                by: caller,
                guards_as,
            },
            Timestamp(now),
        )
        .await;
        let result = match &done {
            Ok(r) => format!("entry={} result=reverted", r.index),
            Err(RevertFailure::Store(_)) => "result=failed".to_string(),
            Err(_) => "result=refused".to_string(),
        };
        let detail = format!(
            "space={tenant} group={} as={} {result}",
            crate::direct_uses::clean(&group.0),
            crate::direct_uses::clean(guards_as),
        );
        self.record(REVERT_ACT, tenant, caller, detail, now);
        let r = match done {
            Ok(r) => r,
            Err(e) => {
                // Another node moved the tenant to a newer version. The pin
                // is read again, so the same call lands on that version.
                if matches!(&e, RevertFailure::Store(PoolError::PinMoved { .. })) {
                    self.spaces.reload_pin(&tenant.0).await;
                }
                let mut e = revert_refusal(e);
                if named.is_none() && e.message.starts_with("access_guard") {
                    e.message.push_str(
                        ". The tenant's write rules were asked about you. Name a member whose \
                         write access covers these rows with `$as` (`--as`); the record still \
                         names you",
                    );
                }
                return Err(e);
            }
        };
        let mut row = reverted_json(tenant, &group, &r.group);
        row["entry"] = json!(r.index);
        row["hash"] = json!(r.hash.to_string());
        row["by"] = json!(caller);
        row["as"] = json!(guards_as);
        row["unverified"] = r
            .unverified
            .iter()
            .map(|u| {
                json!({
                    "entity": u.entity,
                    "row": u.row_id,
                    "field": u.field,
                    "reason": u.reason.to_string(),
                })
            })
            .collect();
        Ok(row)
    }

    /// How a cursor of `kind` stands. `None` for one that is no listener's.
    fn standing(&self, tenant: &SpaceId, name: &str, kind: ConsumerKind) -> Option<Standing> {
        (kind == ConsumerKind::Listener).then(|| match (self.served)(&tenant.0) {
            None => Standing::Unknown,
            Some(served) if served.contains(name) => Standing::Live,
            Some(_) => Standing::Orphaned,
        })
    }

    async fn consumers(&self, pool: &Pool, tenant: &SpaceId) -> Result<Vec<Value>, ExecError> {
        let now = (self.now)();
        Ok(prune::consumers(pool, tenant)
            .await
            .map_err(crate::op_store_unavailable)?
            .into_iter()
            .map(|c| {
                json!({
                    "consumer": c.name,
                    "kind": c.kind.as_str(),
                    "position": c.position,
                    "idleSecs": now.saturating_sub(c.advanced_at),
                    "standing": self.standing(tenant, &c.name, c.kind).map(Standing::word),
                })
            })
            .collect())
    }

    async fn retire(
        &self,
        pool: &Pool,
        tenant: &SpaceId,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<Value, ExecError> {
        let name = given(bound, "listener");
        let force = bound.0.get("force").and_then(Value::as_bool) == Some(true);
        let all = prune::consumers(pool, tenant)
            .await
            .map_err(crate::op_store_unavailable)?;
        let Some(found) = all.iter().find(|c| c.name == name) else {
            return Err(ExecError::new(
                ErrorCode::NotFound,
                format!(
                    "no consumer is registered as `{name}`. Nothing was changed. \
                     std.deployment.logConsumers lists the names"
                ),
            ));
        };
        let Some(standing) = self.standing(tenant, name, found.kind) else {
            return Err(refused(format!(
                "`{name}` is a {} cursor, not a trigger listener. Only a listener is retired \
                 here. Nothing was changed",
                found.kind
            )));
        };
        if standing != Standing::Orphaned && !force {
            let why = match standing {
                Standing::Live => "the running deployment still serves this listener",
                _ => {
                    "its standing is unknown (the replica that answered has not loaded the \
                     tenant's version)"
                }
            };
            return Err(refused(format!(
                "`{name}` is not confirmed orphaned: {why}. A listener's cursor holds the log's \
                 floor so that delivery is at-least-once. Removing one that is still served \
                 resets that, and the events it has not read may never reach it. Nothing was \
                 changed. If a rolling deploy is finished and you are sure, force it (`$force`, \
                 or `--force`)"
            )));
        }
        let forced = standing != Standing::Orphaned;
        // The delete and its record commit together.
        let position = triggers::retire_listener(
            pool,
            tenant,
            name,
            caller,
            RETIRE_RECORD,
            forced,
            (self.now)(),
        )
        .await
        .map_err(|e| {
            ExecError::new(
                ErrorCode::SpaceUnavailable,
                format!("the listener was not retired ({e}); nothing was changed or recorded"),
            )
            .with_words(ordo_fault::Words::Database)
        })?
        .ok_or_else(|| {
            refused(format!(
                "`{name}` was removed by someone else first. This call changed nothing"
            ))
        })?;
        Ok(json!({
            "tenant": tenant.0,
            "listener": name,
            "position": position,
            "standing": standing.word(),
            "forced": forced,
            "by": caller,
        }))
    }

    async fn run(
        &self,
        pool: &Pool,
        tenant: &SpaceId,
        bound: &BoundParams,
    ) -> Result<Value, ExecError> {
        let run = given(bound, "run");
        let standing = triggers::run_standing(pool, &self.control, tenant, run)
            .await
            .map_err(crate::op_store_unavailable)?;
        let mut row = match standing {
            RunStanding::Committed { entry, reverted } => json!({
                "standing": "committed",
                "entry": entry_json(&entry),
                "reverted": reverted.as_ref().map(entry_json),
            }),
            RunStanding::Queued { attempts, rounds } => json!({
                "standing": "queued",
                "attempts": attempts,
                "rounds": rounds,
            }),
            RunStanding::DeadLettered(d) => json!({
                "standing": "dead-lettered",
                "attempts": d.attempts,
                "at": d.at,
                "reason": d.reason,
            }),
            // A function's run writes 1 entry for each op it called, each
            // under a correlation of its own, so its record is `$fnruns`.
            RunStanding::NotFound { log_from } => {
                match crate::fn_runs::tables::of_run_key(&self.control, &tenant.0, run)
                    .await
                    .map_err(crate::op_store_unavailable)?
                {
                    Some(ran) => json!({ "standing": "function-ran", "functionRun": ran }),
                    None => json!({ "standing": "not-found", "logFrom": log_from }),
                }
            }
            RunStanding::KeyMayBeShared => json!({ "standing": "key-may-be-shared" }),
        };
        row["tenant"] = json!(tenant.0);
        row["run"] = json!(run);
        row["group"] = json!(triggers::run_correlation(tenant, run).map(|c| c.0));
        Ok(row)
    }
}

/// The policy a prune follows, with the deployment's undo horizon. The boot
/// has already refused a horizon that does not read.
fn policy() -> Result<LogPolicy, ExecError> {
    LogPolicy::for_pruning().map_err(|e| refused(e.to_string()))
}

fn floor_json(f: &Floor, policy: &LogPolicy) -> Value {
    json!({
        "tenant": f.space.0,
        "undoHorizonSecs": policy.undo_horizon.as_secs(),
        "consumerStallSecs": policy.consumer_stall.as_secs(),
        "retainedFrom": f.first_stored,
        "horizonPosition": f.horizon_position,
        "bound": f.live_bound,
        "heldBy": f.holder.to_string(),
        "floor": f.anchor.as_ref().map(|c| json!({ "position": c.upto, "keyId": c.key_id })),
        "evicted": f.evicted.iter().map(|e| json!({
            "name": e.name,
            "position": e.position,
            "idleSecs": e.idle_for,
        })).collect::<Vec<_>>(),
    })
}

fn revert_refusal(e: RevertFailure) -> ExecError {
    use ordo_commandlog::RevertError::UnknownGroup;
    match e {
        RevertFailure::Store(e) => ordo_exec::pool_refusal(&e),
        RevertFailure::Plan(UnknownGroup(_)) => {
            ExecError::new(ErrorCode::NotFound, e.to_string()).with_words(ordo_fault::Words::Own)
        }
        other => refused(other.to_string()).with_words(ordo_fault::Words::Own),
    }
}

/// A revert, planned or done: each row it writes, with the fields that move.
fn reverted_json(tenant: &SpaceId, group: &CorrelationId, inverse: &CommandGroup) -> Value {
    let changes: Vec<Value> = inverse
        .commands
        .iter()
        .map(|c| {
            json!({
                "kind": match c.kind {
                    CommandKind::Create => "create",
                    CommandKind::Converge => "converge",
                    CommandKind::Delete => "delete",
                },
                "entity": c.entity,
                "row": c.row_id,
                "fields": moved(c.before.as_ref(), c.after.as_ref()),
            })
        })
        .collect();
    json!({
        "tenant": tenant.0,
        "group": group.0,
        "revert": inverse.correlation.0,
        "changes": changes,
    })
}

/// The fields two images of a row differ in, as text. A side that does not
/// hold the field is `null`; a stored null is the text `null`.
fn moved(before: Option<&Image>, after: Option<&Image>) -> Vec<Value> {
    let empty = Image::new();
    let (b, a) = (before.unwrap_or(&empty), after.unwrap_or(&empty));
    let names: std::collections::BTreeSet<&String> = b.keys().chain(a.keys()).collect();
    names
        .into_iter()
        .filter(|k| b.get(*k) != a.get(*k))
        .map(|k| {
            json!({
                "field": k,
                "before": b.get(k).map(shown),
                "after": a.get(k).map(shown),
            })
        })
        .collect()
}

/// A logged value as text. A sealed one is never opened to be shown.
fn shown(v: &Logged) -> String {
    match v {
        Logged::Null => "null".into(),
        Logged::Bool(b) => b.to_string(),
        Logged::Int(i) => i.to_string(),
        Logged::Text(s) => format!("{s:?}"),
        Logged::Id(s) => s.clone(),
        Logged::Decimal(d) => d.to_string(),
        Logged::SealedRef(_) => "(sealed)".into(),
    }
}

/// Where an entry is. One a newer Ordo wrote has an index alone.
fn entry_json(e: &EntryPlace) -> Value {
    json!({
        "index": e.index,
        "at": e.at.map(|t| t.0),
        "actor": e.actor.as_ref().map(ToString::to_string),
    })
}
