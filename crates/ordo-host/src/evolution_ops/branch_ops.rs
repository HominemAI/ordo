//! **The branch ops** (`plan-versions.md` §3.3; `plan-environments.md`
//! §2.2): `ordo apply --branch`, `ordo branches delete`, the list and the
//! idle setting at the door. They call the apply, make and reap tenants;
//! the record they keep is `ordo_evolution::branches`, which says what a
//! branch is.

use ordo_api::{
    BoundParams, ErrorCode, ExecError, ExecResult, FieldSpec, NotSyncable, OpCost, OpKind, OpSpec,
    ParamSpec, ParamTy, RefineTier, Syncability,
};
use ordo_crypto::SpaceId;
use ordo_exec::{sql_lit, Pool, PoolError};
use serde_json::{json, Value};

use crate::apply_op::{self, DeploymentOps};
use crate::environments::Environments;
use ordo_evolution::branches::{
    get, idle_setting, list, set_idle, tenant_name, Branch, BranchRefusal, IDLE_DEFAULT_SECS,
    IDLE_SETTING, MAX_BRANCH_CHARS,
};

/// The branches this deployment holds, with which are idle.
pub const BRANCHES: &str = "std.deployment.branches";
/// Remove one branch's tenant: its database and its keys.
pub const DELETE_BRANCH: &str = "std.deployment.deleteBranch";
/// Set `branch.idle_list_after`, with a reason.
pub const SET_SETTING: &str = "std.deployment.setBranchSetting";

ordo_api::op_enum! {
    /// Every branch op.
    enum BranchOp {
        List => BRANCHES,
        Delete => DELETE_BRANCH,
        SetSetting => SET_SETTING,
    }
}

/// Every op of this module. `std.deployment.apply` with `branch` is the
/// apply's own op.
pub const OPS: [&str; 3] = BranchOp::NAMES;

/// The apply's parameter that names a branch.
pub const BRANCH_PARAM: &str = "branch";

/// What `$migrations` and the stream record for a branch's apply.
pub const BRANCH_OP_LABEL: &str = "std.deployment.apply --branch";

const DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$branches\" ( \
  \"branch\" text PRIMARY KEY, \
  \"tenant\" text NOT NULL UNIQUE, \
  \"space\" text NOT NULL, \
  \"version\" text NOT NULL, \
  \"actor\" text NOT NULL, \
  \"created_at\" bigint NOT NULL, \
  \"applied_at\" bigint NOT NULL \
)";

/// `$branch_versions`: each version a branch apply stored first. Kept when
/// the branch is deleted, because the version stays stored.
const VERSIONS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$branch_versions\" ( \
  \"version\" text PRIMARY KEY, \
  \"branch\" text NOT NULL, \
  \"at\" bigint NOT NULL \
)";

async fn ensure(pool: &Pool) -> Result<(), PoolError> {
    if pool.rows(DDL).await.is_err() {
        pool.rows(DDL).await?;
    }
    Ok(())
}

/// The checks that need no write, in order: the name, the chain, tenant
/// databases, and who holds the name. Answers the tenant name and the
/// branch already recorded, if any.
async fn check(
    ops: &DeploymentOps,
    gives_databases: bool,
    branch: &str,
) -> Result<(String, Option<Branch>), BranchRefusal> {
    let tenant = tenant_name(branch)?;
    let chain = Environments::on(&ops.pool)
        .chain()
        .await
        .map_err(BranchRefusal::NotDev)?;
    crate::environments::check_apply_target(&chain).map_err(BranchRefusal::NotDev)?;
    if !gives_databases {
        return Err(BranchRefusal::NoDatabases);
    }
    let all = list(&ops.pool).await?;
    if let Some(b) = all.iter().find(|b| b.branch == branch.trim()) {
        return Ok((tenant, Some(b.clone())));
    }
    if let Some(other) = all.iter().find(|b| b.tenant == tenant) {
        return Err(BranchRefusal::Collision {
            branch: branch.trim().to_string(),
            other: other.branch.clone(),
            tenant,
        });
    }
    crate::tenants::ensure_table(&ops.pool).await?;
    // A deleted tenant keeps its name taken, as its id: only a provision
    // that failed, or one reaped, frees it.
    let taken = crate::tenants::all(&ops.pool).await?.into_iter().any(|t| {
        t.name == tenant
            && !matches!(
                t.state,
                crate::tenants::State::Failed | crate::tenants::State::Reaped
            )
    });
    if taken {
        return Err(BranchRefusal::TenantTaken {
            tenant,
            branch: branch.trim().to_string(),
        });
    }
    Ok((tenant, None))
}

/// What one branch apply did.
#[derive(Debug)]
pub struct Applied {
    pub report: apply_op::Report,
    pub branch: Branch,
    /// The tenant was made by this apply, so the seed step runs.
    pub created: bool,
    /// The version the tenant was on before, when it was moved.
    pub from: Option<String>,
}

impl Applied {
    pub fn to_json(&self) -> Value {
        let mut row = self.report.to_json();
        row["branch"] = json!({
            "branch": self.branch.branch,
            "tenant": self.branch.tenant,
            "space": self.branch.space,
            "version": self.branch.version,
            "created": self.created,
            "from": self.from,
        });
        row
    }
}

/// **`ordo apply --branch`**: store the version without activating it,
/// make the branch's tenant the first time, bring its database to the
/// version and pin it there.
#[allow(clippy::too_many_arguments)]
pub async fn apply(
    ops: &DeploymentOps,
    peers: Option<&crate::peer_client::PeerClient>,
    tenants: &crate::tenant_ops::TenantOps,
    branch: &str,
    source: &str,
    code: &apply_op::CodeFiles,
    provenance: &crate::versions::Provenance,
    caller: &str,
    at: u64,
) -> Result<Applied, BranchRefusal> {
    let (tenant, existing) = check(ops, tenants.gives_databases(), branch).await?;
    let branch = branch.trim();
    let report = apply_op::run_with(
        &ops.pool,
        ops.pools.as_ref(),
        source,
        code,
        caller,
        BRANCH_OP_LABEL,
        false,
        provenance,
        peers,
    )
    .await
    .map_err(BranchRefusal::Apply)?;
    let version = report.version.clone();
    let versions = crate::versions::Versions::on(&ops.pool);
    let artifact = versions
        .get(&version)
        .await
        .map_err(|e| BranchRefusal::Tenant(e.to_string()))?
        .ok_or_else(|| BranchRefusal::Tenant(format!("{version} was not stored")))?;
    let mut program = crate::schema_apply::Program::compile(&artifact.source)
        .map_err(|e| BranchRefusal::Tenant(format!("{version} does not compile here: {e}")))?;
    program.version = version.clone();

    ensure(&ops.pool).await?;
    // A version this branch stored first stays off main's number line until
    // main activates it.
    if matches!(report.stored, apply_op::Stored::Written) {
        ops.pool.rows(VERSIONS_DDL).await?;
        ops.pool
            .rows(&format!(
                "INSERT INTO \"$branch_versions\" (\"version\", \"branch\", \"at\") \
                 VALUES ({}, {}, {at}) ON CONFLICT DO NOTHING",
                sql_lit(&version),
                sql_lit(branch)
            ))
            .await?;
    }
    let (space, created) = match existing {
        Some(b) => (b.space, false),
        None => {
            // The one way a tenant is made, with the person applying as its
            // founding owner. Its database is made at the version serving.
            let mut bound = BoundParams::default();
            bound.0.insert("name".into(), json!(tenant));
            bound.0.insert("owner".into(), json!(caller));
            let made = tenants
                .create(&ops.home, &bound, caller)
                .await
                .map_err(|e| {
                    BranchRefusal::Tenant(format!("the branch's tenant: {}", e.message))
                })?;
            let space = made
                .rows
                .first()
                .and_then(|r| r["space"].as_str())
                .map(str::to_string)
                .ok_or_else(|| BranchRefusal::Tenant("no tenant was made".into()))?;
            // Recorded before its database moves, so an apply again finds
            // it and finishes the move.
            ops.pool
                .rows(&format!(
                    "INSERT INTO \"$branches\" ({}) VALUES ({}, {}, {}, {}, {}, {at}, {at})",
                    "\"branch\", \"tenant\", \"space\", \"version\", \"actor\", \
                     \"created_at\", \"applied_at\"",
                    sql_lit(branch),
                    sql_lit(&tenant),
                    sql_lit(&space),
                    sql_lit(""),
                    sql_lit(caller),
                ))
                .await?;
            (space, true)
        }
    };

    let sid = SpaceId(space.clone());
    let space_pool = ops
        .pools
        .resolve(&sid)
        .await
        .map_err(|e| BranchRefusal::Tenant(format!("the branch's database: {e}")))?;
    crate::schema_apply::bring_forward_from(
        &space_pool,
        Some(&ops.pool),
        &program,
        caller,
        BRANCH_OP_LABEL,
    )
    .await
    .map_err(|e| {
        BranchRefusal::Tenant(format!(
            "the branch's database could not be brought to {version}: {e}. Start the branch \
             again: `ordo branches delete {branch} --reason \"...\"`, then apply"
        ))
    })?;
    let moved = versions
        .reaching(ops.pools.as_ref())
        .pin(&space, &version, caller, at)
        .await
        .map_err(|e| BranchRefusal::Tenant(format!("pinning the branch to {version}: {e}")))?;
    ops.pool
        .rows(&format!(
            "UPDATE \"$branches\" SET \"version\" = {}, \"applied_at\" = {at} \
             WHERE \"branch\" = {}",
            sql_lit(&version),
            sql_lit(branch)
        ))
        .await?;
    ops.record(
        caller,
        apply_op::APPLY,
        "branch-applied",
        format!(
            "branch={branch} tenant={tenant} space={space} version={version} created={created} \
             by={caller}"
        ),
    );
    let branch = get(&ops.pool, branch)
        .await?
        .ok_or_else(|| BranchRefusal::Missing {
            branch: branch.to_string(),
        })?;
    Ok(Applied {
        report,
        branch,
        created,
        from: moved.from.filter(|f| *f != version),
    })
}

/// **Delete a branch**: its tenant is retired and reaped, so its database
/// is dropped and its keys destroyed, and the name is free again.
pub async fn delete(
    ops: &DeploymentOps,
    reap: &crate::reap_op::ReapOps,
    branch: &str,
    reason: &str,
    caller: &str,
    at: u64,
) -> Result<(Branch, Value), BranchRefusal> {
    let reason =
        crate::versions::check_reason(reason).map_err(|e| BranchRefusal::Reason(e.to_string()))?;
    let Some(b) = get(&ops.pool, branch).await? else {
        return Err(BranchRefusal::Missing {
            branch: branch.trim().to_string(),
        });
    };
    crate::tenants::retire(
        &ops.pool,
        &b.space,
        &format!("branch {} deleted by {caller}: {reason}", b.branch),
        at,
    )
    .await?;
    let mut bound = BoundParams::default();
    bound.0.insert("tenant".into(), json!(b.space));
    let reaped = reap
        .reap(&ops.home, &bound, caller)
        .await
        .map_err(|e| BranchRefusal::Tenant(format!("the branch's tenant: {}", e.message)))?;
    ops.pool
        .rows(&format!(
            "DELETE FROM \"$branches\" WHERE \"branch\" = {}",
            sql_lit(&b.branch)
        ))
        .await?;
    // Every replica's door forgets the tenant's members.
    let _ = crate::deploy::announce_members(&ops.pool, &b.space).await;
    ops.record(
        caller,
        DELETE_BRANCH,
        "branch-deleted",
        format!(
            "branch={} tenant={} space={} by={caller} reason={reason}",
            b.branch, b.tenant, b.space
        ),
    );
    Ok((b, reaped.rows.into_iter().next().unwrap_or(Value::Null)))
}

/// Whether an apply names a branch.
pub fn names_branch(bound: &BoundParams) -> bool {
    bound
        .0
        .get(BRANCH_PARAM)
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty())
}

/// `std.deployment.apply` with `branch`. Bound to the deployment's own
/// space, on the apply's terms.
pub async fn apply_op(
    ops: &DeploymentOps,
    peers: Option<&crate::peer_client::PeerClient>,
    tenants: &crate::tenant_ops::TenantOps,
    space: &str,
    bound: &BoundParams,
    caller: &str,
) -> Result<ExecResult, ExecError> {
    ops.home_only(space)?;
    let text = |k: &str| bound.0.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let source = text("program")
        .ok_or_else(|| ExecError::internal("`$program` did not reach the platform op"))?;
    if bound.0.get("activate").and_then(|v| v.as_bool()) == Some(true) {
        return Err(ExecError::new(
            ErrorCode::InvalidParam,
            "a branch's version is never activated: it serves the branch's tenant alone. \
             Drop `activate`, or drop `--branch` to apply to the deployment",
        ));
    }
    let code = apply_op::parse_code(text("code").as_deref())
        .map_err(|refusal| ExecError::new(refusal.code(), refusal.to_string()))?;
    let provenance = crate::versions::Provenance {
        label: text("label"),
        git_commit: text("gitCommit"),
    };
    let branch = text(BRANCH_PARAM).unwrap_or_default();
    let done = apply(
        ops,
        peers,
        tenants,
        &branch,
        &source,
        &code,
        &provenance,
        caller,
        ordo_exec::clock::now_secs(),
    )
    .await
    .map_err(|e| e.to_exec_error("the branch was not applied"))?;
    Ok(ExecResult {
        position: None,
        rows: vec![done.to_json()],
        next_cursor: None,
    })
}

/// Run one branch op. Bound to the deployment's own space.
pub async fn execute(
    ops: &DeploymentOps,
    reap: Option<&crate::reap_op::ReapOps>,
    name: &str,
    space: &str,
    bound: &BoundParams,
    caller: &str,
) -> Result<ExecResult, ExecError> {
    ops.home_only(space)?;
    let now = ordo_exec::clock::now_secs();
    let text = |k: &str| bound.0.get(k).and_then(|v| v.as_str()).unwrap_or_default();
    let op = BranchOp::named(name)
        .ok_or_else(|| ExecError::internal(format!("`{name}` is not a branch op")))?;
    let row = match op {
        BranchOp::List => {
            let (idle_after, problem) = idle_setting(&ops.pool).await.map_err(|e| {
                BranchRefusal::Store(e).to_exec_error("the idle setting could not be read")
            })?;
            let all = list(&ops.pool)
                .await
                .map_err(|e| e.to_exec_error("the branches could not be read"))?;
            json!({
                "branches": all.iter().map(|b| b.to_json(now, idle_after)).collect::<Vec<_>>(),
                "idleAfter": idle_after,
                "idleSetting": IDLE_SETTING,
                "idleProblem": problem,
            })
        }
        BranchOp::SetSetting => {
            let (idle_after, problem) =
                set_idle(&ops.pool, text("value"), caller, text("reason"), now)
                    .await
                    .map_err(|e| e.to_exec_error("the branch setting was not set"))?;
            ops.record(
                caller,
                SET_SETTING,
                "branch-setting",
                format!(
                    "setting={IDLE_SETTING} value={} by={caller} reason={}",
                    text("value").trim(),
                    text("reason").trim()
                ),
            );
            json!({
                "setting": IDLE_SETTING, "idleAfter": idle_after, "idleProblem": problem,
            })
        }
        BranchOp::Delete => {
            let reap = reap.ok_or_else(|| {
                ExecError::internal(
                    "this deployment registered the branch ops and wired no reap for them",
                )
            })?;
            let (b, reaped) = delete(ops, reap, text("branch"), text("reason"), caller, now)
                .await
                .map_err(|e| e.to_exec_error("the branch was not deleted"))?;
            let (idle_after, _) = idle_setting(&ops.pool)
                .await
                .unwrap_or((IDLE_DEFAULT_SECS, None));
            json!({ "branch": b.to_json(now, idle_after), "reaped": reaped })
        }
    };
    Ok(ExecResult {
        position: None,
        rows: vec![row],
        next_cursor: None,
    })
}

fn param(name: &str, max: u32, required: bool) -> ParamSpec {
    ParamSpec {
        name: name.to_string(),
        ty: ParamTy::Text { max_len: Some(max) },
        required,
        bounds: None,
    }
}

/// The branch ops' specs. Owner only, on the deployment's own space.
pub fn specs() -> Vec<OpSpec> {
    let spec = |name: &str, kind: OpKind, params: Vec<ParamSpec>, fields: &[&str]| OpSpec {
        name: name.to_string(),
        version_hash: crate::platform_ops::PLATFORM_VERSION.to_string(),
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
    BranchOp::ALL
        .into_iter()
        .map(|op| match op {
            BranchOp::List => spec(
                op.name(),
                OpKind::Read,
                vec![],
                &["branches", "idleAfter", "idleSetting", "idleProblem"],
            ),
            BranchOp::Delete => spec(
                op.name(),
                OpKind::Write,
                vec![
                    param("branch", MAX_BRANCH_CHARS as u32 * 4, true),
                    param("reason", 4096, true),
                ],
                &["branch", "reaped"],
            ),
            BranchOp::SetSetting => spec(
                op.name(),
                OpKind::Write,
                vec![param("value", 64, true), param("reason", 4096, true)],
                &["setting", "idleAfter", "idleProblem"],
            ),
        })
        .collect()
}
