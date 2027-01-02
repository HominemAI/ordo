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
//! | [`REPLAY_DEAD_LETTERS`] | queues runs that gave up again | `ordo triggers replay` |
//! | [`CHECKPOINT_KEYS`] | lists the logs that still need an earlier signing key | `ordo checkpoint --keys` |
//!
//! All nine answer in the deployment's own space alone. All but
//! [`CHECKPOINT_KEYS`], which is about every one, name the tenant in `$tenant`. The rules about the log are `ordo_exec`'s (`prune`,
//! `triggers`, `undo`), which the workers call too.
//!
//! A prune destroys audit evidence for good, so it asks a reauth where
//! deleting a tenant does (`platform_ops::families`). So do the revert and
//! its plan: they change a tenant's data and show its values. Retiring a
//! listener asks where a deploy does, and so does a replay.
//!
//! **A replay** makes runs of a tenant's dead letters. A run keeps its key, so
//! whatever happens it commits once, and a letter two callers replay is
//! replayed by one of them. The letter goes, the run is queued and the
//! deployment's record of who did it is stored in one transaction. The
//! tenant's own stream has the record too. A letter whose run would be skipped
//! stays, or it would be lost: one whose routine the tenant's version does not
//! declare, and one of a paused tenant whose routine does not say `nopause`.
//!
//! **A revert** runs on the version and keys the tenant is served with
//! (owner, 2026-12-29). Its plan is the same revert, rolled back, so a plan
//! is never shown for a revert that would be refused. The plan is no read,
//! though it changes nothing: it shows a tenant's values, so it is a POST
//! that asks as the revert does.
//!
//! Both are recorded, done or refused. The tenant's write guards are asked
//! about `$as`, a current member of it, or about the caller when `$as` is
//! absent; the tenant's log names both.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use crate::key_needs::{kept, look, Finding, Log, Page, Reach, Why};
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
use ordo_exec::{Pool, SecurityLogTx};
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
/// `std.deployment.planRevert($tenant, $group, $as?)`.
pub const PLAN_REVERT: &str = "std.deployment.planRevert";
/// `std.deployment.revertGroup($tenant, $group, $as?)`.
pub const REVERT_GROUP: &str = "std.deployment.revertGroup";

/// `std.deployment.replayDeadLetters($tenant, $run?, $routine?)`.
pub const REPLAY_DEAD_LETTERS: &str = "std.deployment.replayDeadLetters";
/// `std.deployment.checkpointKeys()`.
pub const CHECKPOINT_KEYS: &str = "std.deployment.checkpointKeys";

/// The op name on the record of a listener a person retired. Alerting keys
/// off it, so it stays what it was when `ordo triggers` wrote it.
pub const RETIRE_RECORD: &str = "ordo.triggers.deregister";
/// The act on the record of a prune.
pub const PRUNE_ACT: &str = "command-log-pruned";
/// The act on the record of a plan, which showed a tenant's row values.
pub const PLAN_REVERT_ACT: &str = "command-group-revert-shown";
/// The act on the record of a revert.
pub const REVERT_ACT: &str = "command-group-reverted";

/// The act on the record of a dead letter that was replayed.
pub const REPLAY_ACT: &str = "dead-letter-replayed";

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

ordo_api::op_enum! {
    /// The nine ops. [`LogOp::spec`] and `execute` match on it with no
    /// catch-all, and a test holds [`LogOp::ALL`] equal to the family's rows
    /// (`platform_ops::families`), so an op with no spec or no arm is caught.
    enum LogOp {
        PruneFloor => PRUNE_FLOOR,
        PruneLog => PRUNE_LOG,
        LogConsumers => LOG_CONSUMERS,
        RetireListener => RETIRE_LISTENER,
        RoutineRun => ROUTINE_RUN,
        PlanRevert => PLAN_REVERT,
        RevertGroup => REVERT_GROUP,
        ReplayDeadLetters => REPLAY_DEAD_LETTERS,
        CheckpointKeys => CHECKPOINT_KEYS,
    }
}

impl LogOp {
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
                params.push(param("as", text(128), false));
                fields.extend(["tenant", "group", "revert", "changes", "by", "as"]);
                OpKind::Write
            }
            LogOp::RevertGroup => {
                params.push(param("group", text(512), true));
                params.push(param("as", text(128), false));
                fields.extend(["tenant", "group", "revert", "changes"]);
                fields.extend(["entry", "hash", "by", "as", "unverified"]);
                OpKind::Write
            }
            LogOp::ReplayDeadLetters => {
                params.push(param("run", text(512), false));
                params.push(param("routine", text(128), false));
                fields.extend(["tenant", "replayed", "left", "otherTrigger", "by"]);
                OpKind::Write
            }
            LogOp::CheckpointKeys => {
                params.clear();
                params.push(param("tenant", text(128), false));
                params.push(param("fresh", ParamTy::Bool, false));
                params.push(param("after", text(20), false));
                fields.extend(["log", "state", "lookedAt", "setting"]);
                fields.extend(["space", "keyId", "position", "failed", "unread", "refused"]);
                fields.push("after");
                OpKind::Read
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

/// The nine ops' specs.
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

/// The checkpoint keys besides the one a prune is checked with.
#[derive(Debug, Clone)]
pub struct LogKeys {
    /// The command log's earlier keys, which a caller's own key is joined
    /// with (`ORDO_CHECKPOINT_EARLIER_PUBKEYS`).
    pub earlier: Vec<CheckpointVerifier>,
    /// Whether the security log has earlier keys listed, also where no current
    /// one is named (`ORDO_SECURITY_CHECKPOINT_EARLIER_PUBKEYS`).
    pub security_earlier: bool,
    /// How long [`CHECKPOINT_KEYS`] may take with `$fresh` (`ORDO_CHECKPOINT_KEYS_SECS`).
    pub within: Duration,
    /// The key that signs the command logs now, with the earlier ones.
    pub command: Option<CheckpointVerifier>,
    /// The key that signs the security streams now, with the earlier ones.
    pub security: Option<CheckpointVerifier>,
}

impl Default for LogKeys {
    /// No keys, and the setting's own default.
    fn default() -> LogKeys {
        let keys = crate::settings_declared::CHECKPOINT_KEYS;
        LogKeys {
            earlier: Vec::new(),
            security_earlier: false,
            within: keys.duration(keys.default()),
            command: None,
            security: None,
        }
    }
}

/// The most findings one answer of [`CHECKPOINT_KEYS`] holds.
const KEYS_PAGE: u32 = 500;

/// One finding, as [`CHECKPOINT_KEYS`] answers it.
fn finding(f: Finding) -> Value {
    let mut row = json!({ "log": f.log.word(), "space": f.space });
    match f.why {
        Why::Needs {
            key_id,
            position,
            failed,
        } => {
            row["keyId"] = json!(key_id);
            row["position"] = json!(position);
            if let Some(why) = failed {
                row["failed"] = json!(why);
            }
        }
        Why::Refused(why) => row["refused"] = json!(why),
        Why::Unread(why) => row["unread"] = json!(why),
    }
    row
}

/// What the nine ops need.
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
    pub log_keys: LogKeys,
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
    /// Run one of the nine for `caller`, the principal the door proved.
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
        let op = LogOp::named(name)
            .ok_or_else(|| ExecError::internal(format!("`{name}` is not a command log op")))?;
        if let LogOp::CheckpointKeys = op {
            return Ok(ExecResult {
                position: None,
                rows: self.checkpoint_keys(bound).await?,
                next_cursor: None,
            });
        }
        let tenant = SpaceId(given(bound, "tenant").to_string());
        let pool = match self.log_of(&tenant).await {
            Ok(pool) => pool,
            Err(e) => {
                // No tenant's stream to write to: the deployment's has it.
                if let LogOp::PlanRevert | LogOp::RevertGroup = op {
                    let act = match op {
                        LogOp::RevertGroup => REVERT_ACT,
                        _ => PLAN_REVERT_ACT,
                    };
                    let words = RevertCall::of(bound, caller).words(&tenant, "result=refused");
                    self.record_here(act, caller, words, (self.now)());
                }
                if let LogOp::ReplayDeadLetters = op {
                    let words = unreplayed(&tenant, bound, &e);
                    self.record_here(REPLAY_ACT, caller, words, (self.now)());
                }
                return Err(e);
            }
        };
        let rows = match op {
            LogOp::PruneFloor => vec![self.floor(&pool, &tenant).await?],
            LogOp::PruneLog => vec![self.prune(&pool, &tenant, bound, caller).await?],
            LogOp::LogConsumers => self.consumers(&pool, &tenant).await?,
            LogOp::RetireListener => vec![self.retire(&pool, &tenant, bound, caller).await?],
            LogOp::RoutineRun => vec![self.run(&pool, &tenant, bound).await?],
            LogOp::PlanRevert => vec![self.plan_revert(&pool, &tenant, bound, caller).await?],
            LogOp::RevertGroup => vec![self.revert(&tenant, bound, caller).await?],
            LogOp::ReplayDeadLetters => vec![self.replay(&tenant, bound, caller).await?],
            LogOp::CheckpointKeys => unreachable!("answered above"),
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

    /// What the server still needs an earlier key for: on the first page 1 row
    /// with `state` for each log, then a page of what was found, each row with the `after` that
    /// asks for the next page.
    ///
    /// It answers with what the looks kept ([`key_needs`](crate::key_needs)),
    /// and opens no tenant's database. The first page counts the databases
    /// that were not looked at, which reads the list of them. A later page
    /// costs its rows, and has a `state` only where the keys changed since.
    /// `$fresh` looks now, at 1 tenant.
    async fn checkpoint_keys(&self, bound: &BoundParams) -> Result<Vec<Value>, ExecError> {
        let tenant = Some(given(bound, "tenant")).filter(|t| !t.is_empty());
        let fresh = bound.0.get("fresh").and_then(Value::as_bool) == Some(true);
        let after = match given(bound, "after") {
            "" => 0,
            n => n
                .parse::<i64>()
                .map_err(|_| invalid("`$after` is the `after` of a row of the last answer"))?,
        };
        let logs = [
            (Log::Command, self.log_keys.command.as_ref()),
            (Log::Security, self.log_keys.security.as_ref()),
        ];
        if fresh {
            let tenant = tenant.ok_or_else(|| {
                invalid("`$fresh` looks at 1 tenant's database now: name it in `$tenant`")
            })?;
            return self.fresh_keys(tenant, logs).await;
        }
        let (mut states, mut rows) = (Vec::new(), Vec::new());
        for (log, keys) in logs {
            let listed = match log {
                Log::Command => !self.log_keys.earlier.is_empty(),
                Log::Security => self.log_keys.security_earlier,
            };
            let page = Page {
                after,
                limit: KEYS_PAGE,
                space: tenant,
            };
            let (reach, found) = kept(&self.control, log, keys, page)
                .await
                .map_err(crate::op_store_unavailable)?;
            rows.extend(found);
            let Some(reach) = reach else {
                continue;
            };
            let (state, looked, left) = match reach {
                Reach::NothingListed if !listed => ("nothingListed", None, None),
                // No current key is named, so nobody looks.
                Reach::NothingListed | Reach::Never => ("never", None, None),
                Reach::Underway { left } => ("underway", None, Some(left)),
                Reach::Stopped { left } => ("stopped", None, Some(left)),
                Reach::Complete { since } => ("complete", Some(since), None),
            };
            states.push(json!({
                "log": log.word(), "state": state, "lookedAt": looked, "left": left,
                "setting": log.setting(),
            }));
        }
        // Both logs in one order, so that one `after` stands for the page.
        rows.sort_by_key(|(seq, _)| *seq);
        rows.truncate(KEYS_PAGE as usize);
        let found = rows.into_iter().map(|(seq, f)| {
            let mut row = finding(f);
            row["after"] = json!(seq.to_string());
            row
        });
        Ok(states.into_iter().chain(found).collect())
    }

    /// [`checkpoint_keys`](Self::checkpoint_keys) of `tenant`, from its own
    /// database and now.
    async fn fresh_keys(
        &self,
        tenant: &str,
        logs: [(Log, Option<&CheckpointVerifier>); 2],
    ) -> Result<Vec<Value>, ExecError> {
        let pool = self.log_of(&SpaceId(tenant.to_string())).await?;
        let (mut states, mut rows) = (Vec::new(), Vec::new());
        let until = tokio::time::Instant::now() + self.log_keys.within;
        for (log, keys) in logs {
            states.push(json!({
                "log": log.word(), "state": "fresh", "lookedAt": (self.now)(),
                "setting": log.setting(),
            }));
            let unread = |why: String| Finding {
                log,
                space: tenant.to_string(),
                why: Why::Unread(why),
            };
            let found = match tokio::time::timeout_at(until, look(&pool, log, keys)).await {
                Ok(Ok(found)) => found,
                Ok(Err(e)) => vec![unread(e.to_string())],
                Err(_) => vec![unread(format!(
                    "it was not read within {} s. Give it longer with {}",
                    self.log_keys.within.as_secs(),
                    crate::settings_declared::CHECKPOINT_KEYS.name
                ))],
            };
            rows.extend(found.into_iter().filter(|f| f.space == tenant).map(finding));
        }
        states.extend(rows);
        Ok(states)
    }

    /// The key the cut is checked with: the caller's, or the deployment's.
    /// Either accepts the deployment's earlier keys, and the caller's accepts
    /// the deployment's: a log can begin at one key's checkpoint and be cut at
    /// another's.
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
                let deployment = self.verifier.iter().chain(&self.log_keys.earlier);
                CheckpointVerifier::from_public_hex(id, hex)
                    .and_then(|v| v.joined(deployment.cloned().collect()))
                    .map_err(|e| invalid(format!("`$keyId` and `$publicKey`: {e}")))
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
        let words = |result: String| format!("space={tenant} key={} {result}", key.key_id());
        let removed = |p: &Pruned| match p {
            Pruned::Removed { floor, entries, .. } => words(format!(
                "entries={entries} below={} result=pruned",
                floor.position
            )),
            Pruned::NothingToPrune { .. } => words("result=unchanged".into()),
        };
        // The delete and the tenant's record of it commit together.
        let entries = |p: &Pruned| in_tenant(PRUNE_ACT, tenant, caller, removed(p), now);
        let done = prune::prune_recorded(pool, tenant, &key, &policy, now, Some(&entries)).await;
        match &done {
            Ok(p @ Pruned::Removed { .. }) => self.record_here(PRUNE_ACT, caller, removed(p), now),
            Ok(p) => self.record(PRUNE_ACT, tenant, caller, removed(p), now),
            Err(PruneRefusal::Store(_)) => self.record(
                PRUNE_ACT,
                tenant,
                caller,
                words("result=failed".into()),
                now,
            ),
            Err(_) => self.record(
                PRUNE_ACT,
                tenant,
                caller,
                words("result=refused".into()),
                now,
            ),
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

    /// One act, on the deployment's own security stream alone.
    fn record_here(&self, act: &'static str, caller: &str, detail: String, at: u64) {
        if let Some(stream) = self.stream.as_deref() {
            observe_here(stream, act, caller, detail, at);
        }
    }

    /// The version `tenant` is served with, for a revert or its plan. A
    /// paused tenant's data stands still, so it answers neither.
    async fn revertible(
        &self,
        tenant: &SpaceId,
        call: &RevertCall<'_>,
    ) -> Result<crate::spaces::Bound, RevertStop> {
        crate::pause::held(&self.spaces, &tenant.0).map_err(RevertStop::Space)?;
        if call.who.for_member == Some(crate::provision::SYSTEM_MEMBER_ID) {
            return Err(RevertStop::Revert(RevertFailure::Refused(format!(
                "not_a_member: `{}` is Ordo's own seat, not a person. Name an active member",
                crate::provision::SYSTEM_MEMBER_ID
            ))));
        }
        self.spaces
            .resolve_waking(&tenant.0)
            .await
            .map_err(|e| RevertStop::Space(crate::executor::space_refusal(e)))
    }

    /// What undoing `$group` would write, from the revert itself, rolled
    /// back. It shows a tenant's row values, so the tenant's record of that
    /// is stored before the answer leaves.
    async fn plan_revert(
        &self,
        pool: &Pool,
        tenant: &SpaceId,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<Value, ExecError> {
        let call = RevertCall::of(bound, caller);
        let now = (self.now)();
        let shown = async {
            let at = self.revertible(tenant, &call).await?;
            undo::plan_revert_served(
                &at.view.exec,
                self.pipeline.as_deref(),
                &call.group,
                call.who,
                Timestamp(now),
            )
            .await
            .map_err(RevertStop::Revert)
        }
        .await;
        let plan = match shown {
            Ok(plan) => plan,
            Err(stop) => {
                return Err(self
                    .stopped(PLAN_REVERT_ACT, tenant, &call, stop, now)
                    .await)
            }
        };
        let words = call.words(tenant, "values=shown result=planned");
        store_entries(
            pool,
            &in_tenant(PLAN_REVERT_ACT, tenant, caller, words.clone(), now),
        )
        .await?;
        self.record_here(PLAN_REVERT_ACT, caller, words, now);
        let mut row = reverted_json(tenant, &call.group, &plan);
        row["by"] = json!(caller);
        row["as"] = json!(call.who.for_member);
        Ok(row)
    }

    /// Undo `$group` as new history, and record it: done, refused or failed.
    async fn revert(
        &self,
        tenant: &SpaceId,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<Value, ExecError> {
        let call = RevertCall::of(bound, caller);
        let now = (self.now)();
        let done = |index: &usize| {
            call.words(
                tenant,
                &format!("entry={index} values=shown result=reverted"),
            )
        };
        // The revert and the tenant's record of it commit together.
        let entries = |index: &usize| in_tenant(REVERT_ACT, tenant, caller, done(index), now);
        let reverted = async {
            let at = self.revertible(tenant, &call).await?;
            undo::revert_served(
                &at.view.exec,
                self.pipeline.as_deref(),
                self.stream.as_deref(),
                &call.group,
                call.who,
                Timestamp(now),
                &entries,
            )
            .await
            .map_err(RevertStop::Revert)
        }
        .await;
        let r = match reverted {
            Ok(r) => r,
            Err(stop) => return Err(self.stopped(REVERT_ACT, tenant, &call, stop, now).await),
        };
        self.record_here(REVERT_ACT, caller, done(&r.index), now);
        let mut row = reverted_json(tenant, &call.group, &r.group);
        row["entry"] = json!(r.index);
        row["hash"] = json!(r.hash.to_string());
        row["by"] = json!(caller);
        row["as"] = json!(call.who.for_member);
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

    /// A revert or a plan that did not run: recorded, then answered.
    async fn stopped(
        &self,
        act: &'static str,
        tenant: &SpaceId,
        call: &RevertCall<'_>,
        stop: RevertStop,
        now: u64,
    ) -> ExecError {
        let result = match &stop {
            RevertStop::Revert(RevertFailure::Store(_)) => "result=failed",
            _ => "result=refused",
        };
        self.record(act, tenant, call.who.by, call.words(tenant, result), now);
        let e = match stop {
            RevertStop::Space(e) => return e,
            RevertStop::Revert(e) => e,
        };
        // Another node moved the tenant to a newer version. The pin is read
        // again, so the same call lands on that version.
        if let RevertFailure::Store(p) = &e {
            self.spaces.hears_pin_moved(&tenant.0, Some(p)).await;
        }
        let mut e = revert_refusal(e);
        if call.who.for_member.is_none() && e.message.starts_with("access_guard") {
            e.message.push_str(
                ". The tenant's write rules were asked about you. Name a member whose write \
                 access covers these rows with `$as` (`--as`); the record still names you",
            );
        }
        e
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

impl CommandLogOps {
    /// Queue `$run`, or every dead letter of `$routine`, again.
    async fn replay(
        &self,
        tenant: &SpaceId,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<Value, ExecError> {
        let (run, routine) = (given(bound, "run"), given(bound, "routine"));
        if run.is_empty() == routine.is_empty() {
            return Err(invalid(
                "give `$run`, the key of one run, or `$routine`, the name of a routine or a \
                 triggered function whose dead letters are all replayed, and not both",
            ));
        }
        let now = (self.now)();
        let done = self.replay_letters(tenant, run, routine, caller, now).await;
        if let Err(e) = &done {
            let words = unreplayed(tenant, bound, e);
            self.record(REPLAY_ACT, tenant, caller, words, now);
        }
        done
    }

    async fn replay_letters(
        &self,
        tenant: &SpaceId,
        run: &str,
        routine: &str,
        caller: &str,
        now: u64,
    ) -> Result<Value, ExecError> {
        let at = self
            .spaces
            .resolve_waking(&tenant.0)
            .await
            .map_err(crate::executor::space_refusal)?;
        let (version, schema) = (&at.live.version, &at.live.fixture.schema);
        let listener = if run.is_empty() {
            match crate::listener_keys::keys_of_name(schema, routine).as_slice() {
                [] => return Err(refused(undeclared(tenant, version, routine))),
                [key, ..] => key.clone(),
            }
        } else {
            let letter = triggers::dead_letter_of(&self.control, tenant, run)
                .await
                .map_err(crate::op_store_unavailable)?
                .ok_or_else(|| not_dead(tenant, run))?;
            letter.listener
        };
        let Some(woken) = crate::listener_keys::woken_by(schema, &listener) else {
            return Err(refused(undeclared(tenant, version, &listener)));
        };
        self.hear_pause(tenant).await?;
        crate::pause::held_run(&self.spaces, &tenant.0, woken)?;
        // Letters of a trigger the routine had before are not replayed, and
        // the answer says that there are some. Counted first: once the replay
        // has committed, nothing may fail the answer.
        let other = match run {
            "" => triggers::dead_letters(&self.control, tenant)
                .await
                .map_err(crate::op_store_unavailable)?
                .iter()
                .filter(|d| d.listener != listener && triggers::name_in_key(&d.listener) == routine)
                .count(),
            _ => 0,
        };
        let which = match run {
            "" => triggers::Letters::Listener(&listener),
            _ => triggers::Letters::Run(run),
        };
        let words = |d: &triggers::DeadLetter| {
            use crate::direct_uses::clean;
            format!(
                "space={} run={} listener={} attempts={} dead_since={}",
                clean(&tenant.0),
                clean(&d.run_key),
                clean(&d.listener),
                d.attempts,
                d.at,
            )
        };
        // The deployment's record is in the database the letters are in, so
        // it commits with the replay.
        let entries = |all: &Vec<triggers::DeadLetter>| {
            let recorder = ordo_secevent::Recorder::default();
            for d in all {
                // The letter goes, and a run that gives up again has another,
                // so the deployment's record keeps its reason.
                let reason = crate::direct_uses::clean(&d.reason);
                let detail = format!("{} reason={reason} result=queued", words(d));
                observe_here(&recorder, REPLAY_ACT, caller, detail, now);
            }
            recorder.drain_all(Timestamp(now))
        };
        let limit = crate::settings_declared::TRIGGERS_REPLAY_ROWS.checked();
        let done = triggers::replay_dead_letters(&self.control, tenant, which, limit, &entries)
            .await
            .map_err(crate::op_store_unavailable)?;
        if done.letters.is_empty() && !run.is_empty() {
            // Another caller was first.
            return Err(not_dead(tenant, run));
        }
        if let Some(stream) = self.stream.as_deref().filter(|_| tenant.0 != self.home) {
            for d in &done.letters {
                crate::enrolment::record(
                    stream,
                    &crate::enrolment::Act {
                        act: REPLAY_ACT,
                        // Without the reason: it may be a lower layer's
                        // text, and this record is the tenant's to read.
                        detail: format!("{} result=queued", words(d)),
                        by: Some(caller),
                        tenant: Some(&tenant.0),
                        deployment: false,
                        at: now,
                    },
                );
            }
        }
        Ok(json!({
            "tenant": tenant.0,
            "replayed": done.letters.iter().map(|d| json!({
                "run": d.run_key,
                "attempts": d.attempts,
                "at": d.at,
                "reason": d.reason,
            })).collect::<Vec<_>>(),
            "left": done.left,
            "otherTrigger": other,
            "by": caller,
        }))
    }

    /// Hear of a pause from the registry: this replica may not have yet.
    async fn hear_pause(&self, tenant: &SpaceId) -> Result<(), ExecError> {
        let row = crate::tenants::present(&self.control, &tenant.0)
            .await
            .map_err(crate::op_store_unavailable)?;
        if let Some(t) = row.filter(|t| t.state == crate::tenants::State::Paused) {
            self.spaces
                .hold_paused(crate::pause_state::PauseRecord::from(&t));
        }
        Ok(())
    }
}

/// The record of a replay that queued nothing.
fn unreplayed(tenant: &SpaceId, bound: &BoundParams, why: &ExecError) -> String {
    use crate::direct_uses::clean;
    let result = match why.code {
        ErrorCode::SpaceUnavailable => "failed",
        _ => "refused",
    };
    let asked = match given(bound, "run") {
        "" => format!("routine={}", clean(given(bound, "routine"))),
        run => format!("run={}", clean(run)),
    };
    format!("space={} {asked} result={result}", clean(&tenant.0))
}

fn not_dead(tenant: &SpaceId, run: &str) -> ExecError {
    ExecError::new(
        ErrorCode::NotFound,
        format!(
            "run `{run}` of `{tenant}` is not in the dead letters. It was never there, or it was \
             replayed already. Nothing was changed. std.deployment.routineRun (`ordo triggers \
             show`) says where the run is"
        ),
    )
}

fn undeclared(tenant: &SpaceId, version: &str, what: &str) -> String {
    format!(
        "`{tenant}` is served version {version}, which declares no routine and no triggered \
         function for `{what}`. It was removed or renamed, or its trigger changed, so a replay \
         would run nothing. Nothing was changed. Deploy a version that declares it, or leave the \
         dead letter as the record"
    )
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

/// What a revert and its plan are asked.
struct RevertCall<'a> {
    group: CorrelationId,
    who: undo::Reverter<'a>,
}

impl<'a> RevertCall<'a> {
    fn of(bound: &'a BoundParams, caller: &'a str) -> RevertCall<'a> {
        RevertCall {
            group: CorrelationId(given(bound, "group").to_string()),
            who: undo::Reverter {
                by: caller,
                for_member: Some(given(bound, "as")).filter(|a| !a.is_empty()),
            },
        }
    }

    /// The line both records carry.
    fn words(&self, tenant: &SpaceId, result: &str) -> String {
        use crate::direct_uses::clean;
        let member = self.who.for_member.map_or("-".to_string(), clean);
        format!(
            "space={} group={} as={member} {result}",
            clean(&tenant.0),
            clean(&self.group.0)
        )
    }
}

/// Why a revert or a plan did not run.
enum RevertStop {
    /// The tenant is paused, or this node cannot serve it.
    Space(ExecError),
    Revert(RevertFailure),
}

/// One act for the deployment's stream, into `stream`.
fn observe_here(
    stream: &ordo_secevent::Recorder,
    act: &'static str,
    caller: &str,
    detail: String,
    at: u64,
) {
    crate::enrolment::record(
        stream,
        &crate::enrolment::Act {
            act,
            detail,
            by: Some(caller),
            tenant: None,
            deployment: true,
            at,
        },
    );
}

/// One act on `tenant`'s log, as the entries of the tenant's own security
/// stream, for a transaction to append.
fn in_tenant(
    act: &'static str,
    tenant: &SpaceId,
    caller: &str,
    detail: String,
    at: u64,
) -> Vec<ordo_secevent::StreamEntry> {
    let recorder = ordo_secevent::Recorder::default();
    crate::enrolment::record(
        &recorder,
        &crate::enrolment::Act {
            act,
            detail,
            by: Some(caller),
            tenant: Some(&tenant.0),
            deployment: false,
            at,
        },
    );
    recorder.drain_all(Timestamp(at))
}

/// Append `entries` in a transaction of their own.
async fn store_entries(
    pool: &Pool,
    entries: &[ordo_secevent::StreamEntry],
) -> Result<(), ExecError> {
    let tx = pool.begin().await.map_err(crate::op_store_unavailable)?;
    tx.append_security_entries(entries).await.map_err(|e| {
        ExecError::new(
            ErrorCode::SpaceUnavailable,
            format!("the record could not be written ({e}), so no values are shown"),
        )
        .with_words(ordo_fault::Words::Database)
    })?;
    tx.commit().await.map_err(crate::op_store_unavailable)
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
