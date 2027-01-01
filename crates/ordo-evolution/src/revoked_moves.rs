//! **Moving tenants off a revoked version** (`plan-versions.md` §1.11,
//! increment 3 session 2; owner rulings of 2026-11-05).
//!
//! # What the owner ruled
//!
//! - No deadline. A tenant on a revoked version moves in its maintenance
//!   window, or on demand. With no window and no demand it stays.
//! - On demand is the deployment owner's act, or the tenant's own when the
//!   app developer grants it. Off by default.
//! - The target is the app developer's choice: the tenant's own, the
//!   revoke's `--move-to`, else the active version. Never a revoked one.
//! - The developer's own system may drive moves through the door, with no
//!   passkey touch. Nor is a person asked for one.
//!
//! # The three paths, one move
//!
//! Each calls [`Versions::move_off_revoked`], which reads the target and
//! moves the pin in one transaction under the pin lock.
//!
//! | Path | Who | Cause on `$pins` |
//! |---|---|---|
//! | [`sweep`], on each node's pin reconcile tick | Ordo, in a window | `window` |
//! | `std.deployment.moveOffRevoked($tenant)` | the deployment owner, or a system's machine key | `demand` |
//! | `std.space.moveOffRevoked`, bound to the tenant | the tenant roles in [`ROLES_ENV`], none by default | `tenant` |
//!
//! Every node sweeps. Two nodes that find the same tenant in its window
//! move it once: the second is told it is no longer on a revoked version,
//! which the sweep counts as nothing to do.

use std::sync::OnceLock;

use ordo_api::{
    ExecError, ExecResult, FieldSpec, NotSyncable, OpCost, OpKind, OpSpec, RefineTier, Syncability,
};
use ordo_exec::Pool;
use ordo_identity::principal::Role;
use serde_json::json;

use crate::deployment_ops::DeploymentOps;
use crate::versions::{MovedOff, PinCause, VersionRefusal, Versions};
use crate::windows::Windows;

/// The tenant moves itself off a revoked version. Granted to the roles
/// [`ROLES_ENV`] names, none by default.
pub const MOVE_SELF: &str = "std.space.moveOffRevoked";

/// **The tenant admin's view of its version** (`plan-versions.md` §1.9):
/// the version serving the tenant, its order number and the app
/// developer's label, and whether it is revoked. A tenant's managers and
/// owner, as the other tenant settings are.
pub const VERSION_SELF: &str = "std.space.version";

ordo_api::op_enum! {
    /// The tenant's own version ops.
    enum MoveOp {
        MoveSelf => MOVE_SELF,
        VersionSelf => VERSION_SELF,
    }
}

pub const OPS: [&str; 2] = MoveOp::NAMES;

/// The setting naming the tenant roles that may move their own tenant off
/// a revoked version.
pub const ROLES_SETTING: &str = "versions.tenant_move_roles";
/// Its environment variable. Unset or empty: no tenant role may.
pub const ROLES_ENV: &str = "ORDO_VERSIONS_TENANT_MOVE_ROLES";

/// How many tenants one sweep moves at most, and how many it reads at a
/// time. The rest move on the next tick while their window holds.
///
/// Only tenants in an open window are read, a page at a time, so tenants
/// with no window, or refused, never hold back one past the first page.
pub const SWEEP_BATCH: usize = 1_000;

/// The actor a window move is recorded under, before the window's id.
pub const WINDOW_ACTOR: &str = "ordo:window";

// ── who may, inside a tenant ─────────────────────────────────────────────

/// **Which tenant roles may move their own tenant off a revoked version**
/// (owner, 2026-11-05: *"optionally on demand which may be triggered by
/// the tenant if the owner provides the means to the tenant"*). The app
/// developer's setting. Nobody by default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MovePolicy {
    roles: Vec<Role>,
}

/// A comma list of roles, as an env var `var` holds it.
pub fn roles(list: &str, var: &str) -> Result<Vec<Role>, String> {
    let mut out = Vec::new();
    for word in list.split(',').map(str::trim).filter(|w| !w.is_empty()) {
        let role = match word {
            "owner" => Role::Owner,
            "manager" => Role::Manager,
            "editor" => Role::Editor,
            "viewer" => Role::Viewer,
            other => {
                return Err(format!(
                    "{var}: `{other}` is not a role. The roles are owner, manager, editor \
                     and viewer"
                ))
            }
        };
        if !out.contains(&role) {
            out.push(role);
        }
    }
    Ok(out)
}

impl MovePolicy {
    /// From a comma list of roles, as [`ROLES_ENV`] holds it.
    pub fn parse(list: Option<&str>) -> Result<MovePolicy, String> {
        Ok(MovePolicy {
            roles: roles(list.unwrap_or(""), ROLES_ENV)?,
        })
    }

    /// From [`ROLES_ENV`].
    pub fn from_env() -> Result<MovePolicy, String> {
        MovePolicy::parse(std::env::var(ROLES_ENV).ok().as_deref())
    }

    /// The roles granted `op`: those named for [`MOVE_SELF`], `None` for
    /// any other op.
    pub fn roles_for(&self, op: &str) -> Option<&[Role]> {
        (op == MOVE_SELF).then_some(self.roles.as_slice())
    }

    /// The census line.
    pub fn describe(&self) -> String {
        if self.roles.is_empty() {
            format!("nobody in a tenant ({ROLES_ENV} unset)")
        } else {
            self.roles
                .iter()
                .map(|r| format!("{r:?}").to_lowercase())
                .collect::<Vec<_>>()
                .join(",")
        }
    }
}

static INSTALLED: OnceLock<MovePolicy> = OnceLock::new();

/// Install the deployment's policy, once, before any engine is built.
pub fn install(policy: MovePolicy) {
    let _ = INSTALLED.set(policy);
}

/// The policy engines are built under: what was installed, or nobody.
pub fn current() -> MovePolicy {
    INSTALLED.get().cloned().unwrap_or_default()
}

// ── the window sweep ─────────────────────────────────────────────────────

/// What one [`sweep`] did.
#[derive(Debug, Default)]
pub struct Swept {
    /// Tenants moved, each with its window's id.
    pub moved: Vec<(MovedOff, String)>,
    /// Tenants in a window that did not move, with why. Each stays where
    /// it is and is tried again on the next tick while the window holds.
    pub refused: Vec<(String, String)>,
}

/// **Move every tenant on a revoked version whose maintenance window holds
/// at `now`.** A tenant no window holds stays. Run on each node's pin
/// reconcile tick (`pins.reconcile_interval`), under the stored
/// `versions.served` and `versions.minimum`.
pub async fn sweep(pool: &Pool, now: u64) -> Result<Swept, VersionRefusal> {
    let policy = Versions::on(pool).settings().await?.policy;
    sweep_under(pool, &policy, now).await
}

/// [`sweep`] under a named `versions.served` and `versions.minimum`: a
/// tenant below the minimum moves in its window too (§1.6).
pub async fn sweep_under(
    pool: &Pool,
    policy: &crate::versions::ServedPolicy,
    now: u64,
) -> Result<Swept, VersionRefusal> {
    sweep_paged(pool, policy, now, SWEEP_BATCH).await
}

/// [`sweep_under`] with the page size named, so a test can show a tenant
/// past the first page still moves.
#[doc(hidden)]
pub async fn sweep_paged(
    pool: &Pool,
    policy: &crate::versions::ServedPolicy,
    now: u64,
    batch: usize,
) -> Result<Swept, VersionRefusal> {
    let mut out = Swept::default();
    let v = Versions::on(pool).with_policy(policy);
    let open = match Windows::on(pool).open_at(now as i64).await {
        Ok(o) => o,
        Err(e) => {
            out.refused
                .push(("*".into(), format!("the windows were not read: {e}")));
            return Ok(out);
        }
    };
    if open.is_empty() {
        return Ok(out);
    }
    // A tenant a tenant build holds moves with its build (increment 16).
    crate::versions::ensure_build_tables(pool).await?;
    let only = format!(
        "{} {}",
        window_filter(open.iter().map(|(w, _, _)| &w.target)),
        crate::versions::NOT_IN_A_BUILD
    );
    let mut after: Option<String> = None;
    while out.moved.len() < batch {
        let page = v.on_revoked(batch, after.as_deref(), Some(&only)).await?;
        let full = page.len() == batch;
        for (space, _) in &page {
            if out.moved.len() >= batch {
                break;
            }
            let Some((w, _, _)) = open.iter().find(|(w, _, _)| w.target.covers(space)) else {
                continue;
            };
            let actor = format!("{WINDOW_ACTOR}:{}", w.id);
            match v
                .move_off_revoked(space, &actor, PinCause::Window, now)
                .await
            {
                Ok(m) => out.moved.push((m, w.id.clone())),
                // Another node moved it first.
                Err(VersionRefusal::NotOnRevoked { .. }) | Err(VersionRefusal::NoTenant { .. }) => {
                }
                Err(e) => out.refused.push((space.clone(), e.to_string())),
            }
        }
        match page.last() {
            Some((last, _)) if full => after = Some(last.clone()),
            _ => break,
        }
    }
    Ok(out)
}

/// `AND (...)` on `"$space"`: the tenants at least one of `targets` covers.
fn window_filter<'w>(targets: impl Iterator<Item = &'w crate::windows::Target>) -> String {
    use crate::windows::Target;
    let list = |t: &std::collections::BTreeSet<String>| {
        t.iter()
            .map(|s| ordo_exec::sql_lit(s))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let clauses: Vec<String> = targets
        .map(|t| match t {
            Target::All => "TRUE".to_string(),
            Target::Only(t) if t.is_empty() => "FALSE".to_string(),
            Target::Only(t) => format!("\"$space\" IN ({})", list(t)),
            Target::Except(t) if t.is_empty() => "TRUE".to_string(),
            Target::Except(t) => format!("\"$space\" NOT IN ({})", list(t)),
        })
        .collect();
    if clauses.is_empty() {
        return "AND FALSE".to_string();
    }
    format!("AND ({})", clauses.join(" OR "))
}

/// Fill each listed tenant's next window start (`RevokedPin::next_window`),
/// so the report says when it will move. Best effort: windows that cannot
/// be read leave every tenant at "no window" and the report still answers.
pub async fn note_next_windows(
    pool: &Pool,
    list: &mut [crate::versions::RevokedVersion],
    now: u64,
) {
    let spaces: Vec<String> = list
        .iter()
        .flat_map(|r| r.tenants.iter().map(|t| t.space.clone()))
        .collect();
    let refs: Vec<&str> = spaces.iter().map(String::as_str).collect();
    let Ok(next) = Windows::on(pool).next_for(&refs, now as i64).await else {
        return;
    };
    for t in list.iter_mut().flat_map(|r| r.tenants.iter_mut()) {
        t.next_window = next.get(&t.space).copied();
    }
}

/// Tenants that must move and are waiting on a window.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Waiting {
    /// Tenants on a revoked version or below `versions.minimum`.
    pub tenants: u64,
    /// Of those, the tenants no window covers in the next 12 months. They
    /// stay where they are until a window is set or they are moved by hand.
    pub no_window: u64,
}

impl Waiting {
    /// The line the CLI and the console print, `None` when nothing waits.
    pub fn line(&self) -> Option<String> {
        if self.tenants == 0 {
            return None;
        }
        Some(format!(
            "{} tenant(s) are on a revoked version or below the minimum; {} have no window and \
             will not move: `ordo windows set` or `ordo versions move <tenant>`",
            self.tenants, self.no_window
        ))
    }
}

/// Count the tenants waiting to move and those no window will move. Read
/// only. A tenant count past 10 000 stops there.
pub async fn waiting(pool: &Pool, now: u64) -> Result<Waiting, VersionRefusal> {
    let v = Versions::on(pool);
    let mut out = Waiting::default();
    let mut after: Option<String> = None;
    for _ in 0..10 {
        let page = v.on_revoked(SWEEP_BATCH, after.as_deref(), None).await?;
        let spaces: Vec<&str> = page.iter().map(|(s, _)| s.as_str()).collect();
        let next = Windows::on(pool)
            .next_for(&spaces, now as i64)
            .await
            .unwrap_or_default();
        out.tenants += page.len() as u64;
        out.no_window += spaces.iter().filter(|s| !next.contains_key(**s)).count() as u64;
        match page.last() {
            Some((last, _)) if page.len() == SWEEP_BATCH => after = Some(last.clone()),
            _ => break,
        }
    }
    Ok(out)
}

/// One line per thing a sweep did, for the node's log.
pub fn log_lines(s: &Swept) -> Vec<String> {
    let mut out = Vec::new();
    for (m, window) in &s.moved {
        out.push(format!(
            "versions: tenant {} moved off revoked {} to {} in window {window} (target: {})",
            m.change.space,
            m.change.from.as_deref().unwrap_or("none"),
            m.change.to,
            m.source.as_str()
        ));
    }
    for (space, why) in &s.refused {
        out.push(format!(
            "versions: tenant {space} is in its window and stays on a revoked version: {why}"
        ));
    }
    out
}

// ── the tenant's own op ──────────────────────────────────────────────────

/// The specs of [`MOVE_SELF`] and [`VERSION_SELF`].
pub fn specs() -> Vec<OpSpec> {
    vec![move_spec(), version_spec()]
}

fn version_spec() -> OpSpec {
    OpSpec {
        name: VERSION_SELF.to_string(),
        version_hash: crate::deployment_ops::PLATFORM_VERSION.to_string(),
        kind: OpKind::Read,
        params: vec![],
        output_fields: ["tenant", "version", "ordinal", "label", "revoked"]
            .iter()
            .map(|f| FieldSpec::new(*f))
            .collect(),
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(NotSyncable::NotARead),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    }
}

/// Run one of [`OPS`] for the tenant `space` the call is bound to.
pub async fn execute(
    ops: &DeploymentOps,
    name: &str,
    space: &str,
    caller: &str,
) -> Result<ExecResult, ExecError> {
    let op = MoveOp::named(name)
        .ok_or_else(|| ExecError::internal(format!("`{name}` is not a tenant version op")))?;
    match op {
        MoveOp::MoveSelf => move_self(ops, space, caller).await,
        MoveOp::VersionSelf => version(ops, space).await,
    }
}

/// Answer [`VERSION_SELF`] for the tenant `space` the call is bound to: its
/// version as pinned, the order number, the label, and whether it is
/// revoked. Nothing about other versions or tenants.
async fn version(ops: &DeploymentOps, space: &str) -> Result<ExecResult, ExecError> {
    let v = Versions::on(&ops.pool);
    let read = |e: VersionRefusal| e.to_exec_error("the tenant's version could not be read");
    let pinned = v.pin_of(space).await.map_err(read)?.and_then(|p| p.version);
    let version = match pinned {
        Some(p) => Some(p),
        None => v.active_version().await.map_err(read)?,
    };
    let (ordinal, label, revoked) = match &version {
        Some(name) => (
            v.ordinal_of(name).await.map_err(read)?,
            v.provenance(name).await.map_err(read)?.label,
            v.revocation_of(name).await.map_err(read)?.is_some(),
        ),
        None => (None, None, false),
    };
    Ok(ExecResult {
        position: None,
        rows: vec![json!({
            "tenant": space,
            "version": version,
            "ordinal": ordinal,
            "label": label,
            "revoked": revoked,
        })],
        next_cursor: None,
    })
}

fn move_spec() -> OpSpec {
    OpSpec {
        name: MOVE_SELF.to_string(),
        version_hash: crate::deployment_ops::PLATFORM_VERSION.to_string(),
        kind: OpKind::Write,
        params: vec![],
        output_fields: ["tenant", "from", "to", "epoch", "ordinal", "chosenBy"]
            .iter()
            .map(|f| FieldSpec::new(*f))
            .collect(),
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(NotSyncable::NotARead),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    }
}

/// Run [`MOVE_SELF`] for the tenant `space` the call is bound to. The door
/// has granted it only to the roles [`ROLES_ENV`] names.
async fn move_self(
    ops: &DeploymentOps,
    space: &str,
    caller: &str,
) -> Result<ExecResult, ExecError> {
    let moved = Versions::on(&ops.pool)
        .reaching(ops.pools.as_ref())
        .move_off_revoked(
            space,
            caller,
            PinCause::Tenant,
            ordo_exec::clock::now_secs(),
        )
        .await
        .map_err(|e| e.to_exec_error("the tenant was not moved"))?;
    ops.record(
        caller,
        MOVE_SELF,
        "moved-off-revoked",
        format!(
            "tenant={space} version={} was={} by={caller}",
            moved.change.to,
            moved.change.from.as_deref().unwrap_or("none")
        ),
    );
    Ok(ExecResult {
        position: None,
        rows: vec![moved_json(&ops.pool, &moved).await?],
        next_cursor: None,
    })
}

/// What a move off a revoked version answers at the door.
pub async fn moved_json(pool: &Pool, m: &MovedOff) -> Result<serde_json::Value, ExecError> {
    let ordinal = Versions::on(pool)
        .ordinal_of(&m.change.to)
        .await
        .map_err(|e| e.to_exec_error("the version's order number could not be read"))?;
    Ok(json!({
        "tenant": m.change.space,
        "from": m.change.from,
        "to": m.change.to,
        "epoch": m.change.epoch,
        "ordinal": ordinal,
        "chosenBy": m.source.as_str(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nobody_in_a_tenant_may_unless_the_developer_names_roles() {
        let p = MovePolicy::default();
        assert_eq!(p.roles_for(MOVE_SELF), Some(&[][..]));
        assert_eq!(p.roles_for("std.space.pause"), None);
        let p = MovePolicy::parse(Some("owner, manager")).expect("parses");
        assert_eq!(
            p.roles_for(MOVE_SELF),
            Some(&[Role::Owner, Role::Manager][..])
        );
        let e = MovePolicy::parse(Some("admin")).unwrap_err();
        assert!(e.contains(ROLES_ENV) && e.contains("admin"), "{e}");
    }
}
