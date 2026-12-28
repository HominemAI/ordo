//! The deployment owner's ops over one tenant's command log: what `ordo
//! prune` and `ordo triggers` call (owner, 2026-11-05: the CLI goes through
//! the door).
//!
//! | Op | Does | CLI |
//! |---|---|---|
//! | [`PRUNE_FLOOR`] | says where a prune would cut, and what holds it there | `ordo prune --dry-run` |
//! | [`PRUNE_LOG`] | cuts the log back to that floor | `ordo prune` |
//! | [`LOG_CONSUMERS`] | lists the cursors that hold the floor | `ordo triggers ls` |
//! | [`RETIRE_LISTENER`] | retires one listener's cursor | `ordo triggers deregister` |
//! | [`ROUTINE_RUN`] | says whether one routine run committed | `ordo triggers show` |
//!
//! All five answer in the deployment's own space alone and name the tenant
//! in `$tenant`. The rules about the log are `ordo_exec`'s (`prune`,
//! `triggers`), which the workers call too.
//!
//! A prune destroys audit evidence for good, so it asks a reauth where
//! deleting a tenant does (`security_level::situation_of`). Retiring a
//! listener asks where a deploy does.

use std::collections::HashSet;
use std::sync::Arc;

use ordo_api::{
    BoundParams, ErrorCode, ExecError, ExecResult, FieldSpec, NotSyncable, OpCost, OpKind, OpSpec,
    ParamSpec, ParamTy, RefineTier, Syncability,
};
use ordo_commandlog::{CheckpointVerifier, SpaceId};
use ordo_exec::cadence::LogPolicy;
use ordo_exec::commandlog::EntryPlace;
use ordo_exec::prune::{self, ConsumerKind, Floor, PruneRefusal, Pruned};
use ordo_exec::route::PoolResolver;
use ordo_exec::triggers::{self, RunStanding};
use ordo_exec::Pool;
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
/// Every op this module serves.
pub const OPS: [&str; 5] = [
    PRUNE_FLOOR,
    PRUNE_LOG,
    LOG_CONSUMERS,
    RETIRE_LISTENER,
    ROUTINE_RUN,
];

/// The op name on the record of a listener a person retired. Alerting keys
/// off it, so it stays what it was when `ordo triggers` wrote it.
pub const RETIRE_RECORD: &str = "ordo.triggers.deregister";
/// The act on the record of a prune.
pub const PRUNE_ACT: &str = "command-log-pruned";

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

/// The five ops' specs.
pub fn specs() -> Vec<OpSpec> {
    let param = |name: &str, ty: ParamTy, required: bool| ParamSpec {
        name: name.to_string(),
        ty,
        required,
        bounds: None,
    };
    let text = |max: u32| ParamTy::Text { max_len: Some(max) };
    let tenant = || param("tenant", text(128), true);
    let spec = |name: &str, kind: OpKind, params: Vec<ParamSpec>, fields: &[&str]| OpSpec {
        name: name.to_string(),
        version_hash: crate::deployment_ops::PLATFORM_VERSION.to_string(),
        kind,
        params,
        output_fields: fields.iter().map(|f| FieldSpec::new(*f)).collect(),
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
    };
    let mut pruned = FLOOR_FIELDS.to_vec();
    pruned.extend(["pruned", "entries", "payloads", "verifiableFrom", "reason"]);
    vec![
        spec(PRUNE_FLOOR, OpKind::Read, vec![tenant()], &FLOOR_FIELDS),
        spec(
            PRUNE_LOG,
            OpKind::Write,
            vec![
                tenant(),
                param("keyId", text(128), false),
                param("publicKey", text(64), false),
            ],
            &pruned,
        ),
        spec(
            LOG_CONSUMERS,
            OpKind::Read,
            vec![tenant()],
            &["consumer", "kind", "position", "idleSecs", "standing"],
        ),
        spec(
            RETIRE_LISTENER,
            OpKind::Write,
            vec![
                tenant(),
                param("listener", text(512), true),
                param("force", ParamTy::Bool, false),
            ],
            &["tenant", "listener", "position", "standing", "forced", "by"],
        ),
        spec(
            ROUTINE_RUN,
            OpKind::Read,
            vec![tenant(), param("run", text(512), true)],
            &[
                "tenant", "run", "group", "standing", "entry", "reverted", "attempts", "rounds",
                "at", "reason", "logFrom",
            ],
        ),
    ]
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

/// What the five ops need.
pub struct CommandLogOps {
    /// The deployment's own database: the tenants, and the queued runs.
    pub control: Pool,
    /// Where each tenant's log is.
    pub pools: Arc<dyn PoolResolver>,
    /// The deployment's own space, the only one the ops answer in.
    pub home: String,
    pub served: Served,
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
    /// Run one of the five for `caller`, the principal the door proved.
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
        let tenant = SpaceId(given(bound, "tenant").to_string());
        let pool = self.log_of(&tenant).await?;
        let rows = match name {
            PRUNE_FLOOR => vec![self.floor(&pool, &tenant).await?],
            PRUNE_LOG => vec![self.prune(&pool, &tenant, bound, caller).await?],
            LOG_CONSUMERS => self.consumers(&pool, &tenant).await?,
            RETIRE_LISTENER => vec![self.retire(&pool, &tenant, bound, caller).await?],
            ROUTINE_RUN => vec![self.run(&pool, &tenant, bound).await?],
            other => {
                return Err(ExecError::internal(format!(
                    "`{other}` is not a command log op"
                )))
            }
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
        if let Some(stream) = self.stream.as_deref() {
            let result = match &done {
                Ok(Pruned::Removed { floor, entries, .. }) => {
                    format!("entries={entries} below={} result=pruned", floor.position)
                }
                Ok(Pruned::NothingToPrune { .. }) => "result=unchanged".to_string(),
                Err(PruneRefusal::Store(_)) => "result=failed".to_string(),
                Err(_) => "result=refused".to_string(),
            };
            crate::enrolment::record(
                stream,
                &crate::enrolment::Act {
                    act: PRUNE_ACT,
                    detail: format!("space={tenant} key={} {result}", key.key_id()),
                    by: Some(caller),
                    tenant: (tenant.0 != self.home).then_some(tenant.0.as_str()),
                    deployment: true,
                    at: now,
                },
            );
        }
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
            RunStanding::NotFound { log_from } => json!({
                "standing": "not-found",
                "logFrom": log_from,
            }),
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

/// Where an entry is. One a newer Ordo wrote has an index alone.
fn entry_json(e: &EntryPlace) -> Value {
    json!({
        "index": e.index,
        "at": e.at.map(|t| t.0),
        "actor": e.actor.as_ref().map(ToString::to_string),
    })
}
