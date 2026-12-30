//! **Every tenant** (`plan-versions.md` increment 11b, part 1;
//! `plan-backfill-dual-writes.md` step B5; §2.5 of `plan-versions.md`).
//!
//! Increment 11a moved one tenant at a time, by hand (`ordo evolve
//! --tenant`). This moves every tenant with a database of its own through
//! the stored path, and brings them back:
//!
//! - **A rollout** moves each tenant through its stored path to the
//!   rollout's target ([`forward_tenant`]). A step that rewrites data by a
//!   per-row mapping is a move with dual writes and a soak
//!   (`crate::dual_writes`); every other step, a seal included, is
//!   replayed and the tenant pinned. A backfill takes `backfill.budget`
//!   chunks per turn, so the rollout's turn stays short and the tenant
//!   says `moving` until its switch.
//! - **An activation's catch-up** replays the stored path on each tenant
//!   database ([`forward_database`]) rather than the apply path, which
//!   refuses what only a stored plan makes (a seal, a fill).
//! - **`ordo rollback` to X** puts every tenant soaking on a move from X
//!   back on X ([`revert_soaks_from`]). It is a pin switch: Y wrote X's
//!   columns too, so every write is kept.
//! - **`ordo rollback --dry-run`** lists each tenant the rollback moves and
//!   what it keeps or loses ([`rollback_tenants`]).
//!
//! # Part 2
//!
//! - A tenant on the deployment's own database moves with `ordo evolve
//!   --tenant`, and the soaks of one step there close together
//!   (`crate::dual_writes`, §4). A rollout still pins such a tenant once
//!   that database holds the target.
//! - A seal on a database several tenants share fences each of them in its
//!   end's transaction ([`pin_fences`]), and the catch-up pins them together.
//! - A rollout's turn moves up to `backfill.concurrency` tenants at once, at
//!   most `backfill.per_database` in one database (`crate::rollouts`).
//! - A grant a move's switch killed stays killed after a revert
//!   (`crate::grant_kills`).

use std::collections::{BTreeMap, BTreeSet};

use ordo_exec::route::PoolResolver;
use ordo_exec::Pool;
use serde_json::{json, Value};

use crate::dual_writes::{MoveContext, Moved};
use crate::evolve::{EvolveRefusal, Plans, StepContext, StoredPlan};
use crate::schema_apply as sa;
use crate::versions::{MovePhase, PinCause, VersionRefusal, Versions};

/// Where one tenant stands after [`forward_tenant`].
#[derive(Debug)]
pub enum Forward {
    /// No stored step leads from its database's version to the target: the
    /// apply path brings it forward, as before.
    NoPath,
    /// Its database holds the target and passed the gate. The caller pins
    /// the tenant.
    Ready,
    /// A backfill stopped at its budget. The tenant serves its version, and
    /// the next try resumes from the cursor. Says how far it got.
    Backfilling(String),
    /// A move with dual writes switched the tenant: it serves the target in
    /// its soak, or the soak closed at once (`soak` 0).
    Switched(Box<Moved>),
}

/// A backfill's progress, in words, from a step's reports.
pub(crate) fn progress_line(reports: &[Value]) -> String {
    progress_with(reports, "")
}

/// [`progress_line`] of a path that stopped at a backfill's budget: a path
/// that converted values first says where it left the tenant.
fn progress_of(done: &crate::evolve::Replayed) -> String {
    let reports = done
        .steps
        .last()
        .map(|(_, r)| r.backfills())
        .unwrap_or_default();
    progress_with(reports, &done.note)
}

fn progress_with(reports: &[Value], note: &str) -> String {
    let parts: Vec<String> = reports
        .iter()
        .map(|r| {
            let p = &r["progress"];
            format!(
                "{}.{} {} of {} rows",
                r["entity"].as_str().unwrap_or("?"),
                r["field"].as_str().unwrap_or("?"),
                p["rowsDone"].as_i64().unwrap_or(0),
                p["rowsTotal"].as_i64().unwrap_or(0),
            )
        })
        .collect();
    let done = if parts.is_empty() {
        "started".to_string()
    } else {
        parts.join(", ")
    };
    if !note.is_empty() {
        return format!("backfilling ({done}); the next turn resumes from the cursor. {note}");
    }
    format!(
        "backfilling ({done}); it serves its version, every write keeps both shapes, and the \
         next turn resumes from the cursor"
    )
}

/// **Whether the tenants on the deployment's own database reach `to` by
/// moves with dual writes** (increment 11b part 3): that database records
/// a version from which the stored path to `to` is one step that rewrites
/// data, so a rollout may start with the database still on it. Each
/// tenant's move runs the expand; the soaks there close together.
pub async fn moves_there(control: &Pool, to: &str) -> bool {
    let Ok(ordo_exec::spacedb::TargetVersion::At(from)) =
        ordo_exec::spacedb::recorded_version(control).await
    else {
        return false;
    };
    let one_move = match crate::evolve::path(control, &from, to).await {
        // A function step there too: each tenant's move walks its own
        // rows, and the deployment's own space fills its rows at its step
        // ([`own_space_step`]).
        Ok(steps) => steps.len() == 1 && crate::evolve::dual_writes_step(&steps[0]),
        Err(_) => false,
    };
    // A tenant there to move, whose move runs the expand.
    one_move
        && crate::dual_writes::shared_spaces(control)
            .await
            .is_ok_and(|s| s.iter().any(|(_, v)| v == &from))
}

/// **The step the deployment's own space fills its rows for** before it
/// serves `to` (board task `evolution-3-refusals-still-in-place`, ask 4):
/// the deployment's own database records a version from which the stored
/// path to `to` is one step with dual writes that fills a field, or gives
/// a split's old field back, by a backend function. A rollout's step for
/// the own space runs it (`crate::dual_writes::move_own_space`). `None`
/// for every other path: the own space is pinned as before.
pub async fn own_space_step(control: &Pool, to: &str) -> Option<StoredPlan> {
    let Ok(ordo_exec::spacedb::TargetVersion::At(from)) =
        ordo_exec::spacedb::recorded_version(control).await
    else {
        return None;
    };
    match crate::evolve::path(control, &from, to).await {
        Ok(mut steps)
            if steps.len() == 1
                && crate::evolve::dual_writes_step(&steps[0])
                && crate::evolve::function_step(&steps[0]) =>
        {
            steps.pop()
        }
        _ => None,
    }
}

/// Whether a move to `to` on the deployment's own database has copied its
/// rows, so the deployment's own space may serve `to` there.
pub async fn copied_there(control: &Pool, to: &str) -> bool {
    let shared: BTreeSet<String> = match crate::dual_writes::shared_spaces(control).await {
        Ok(s) => s.into_iter().map(|(s, _)| s).collect(),
        Err(_) => return false,
    };
    Versions::on(control).dual_moves().await.is_ok_and(|m| {
        m.iter().any(|m| {
            m.to == to
                && shared.contains(&m.space)
                && matches!(m.phase, MovePhase::Gated | MovePhase::Soaking)
        })
    })
}

/// The refusal for a stored path whose rewriting step is not alone: a
/// move with dual writes switches one step's pin, so the steps around it
/// run first, each on its own.
pub fn runs_alone(
    tenant: &str,
    from: &str,
    to: &str,
    steps: &[StoredPlan],
    i: usize,
) -> EvolveRefusal {
    let stop = if i == 0 { &steps[0].to } else { &steps[i].from };
    EvolveRefusal::Options(format!(
        "the stored path from `{from}` to `{to}` holds {} steps, and the step from `{}` to `{}` \
         rewrites data with live writes beside it, so it runs alone. Replay the tenant to \
         `{stop}` first (`ordo evolve --tenant {tenant} --to {stop}`), then on to `{to}`",
        steps.len(),
        steps[i].from,
        steps[i].to,
    ))
}

/// **Move one tenant with a database of its own toward `to`** through the
/// stored path, as far as this try goes. The caller holds the apply lock.
///
/// - A tenant already in a move with dual writes continues it, when the
///   move goes to `to`.
/// - Its database's recorded version is where the path starts. No stored
///   path from there answers [`Forward::NoPath`].
/// - A path of one rewriting step is a move with dual writes, its soak
///   `soak` seconds long. A rewriting step among others is refused, naming
///   the version to replay to first.
/// - Any other path is replayed on the database, step by step, and checked
///   against `to` before [`Forward::Ready`].
pub async fn forward_tenant(
    cx: &MoveContext<'_>,
    ctx: &StepContext,
    tenant: &str,
    to: &str,
    soak: u64,
    actor: &str,
) -> Result<Forward, EvolveRefusal> {
    let v = Versions::on(cx.control);
    if let Some(m) = v.dual_move(tenant).await? {
        if m.to != to {
            return Err(VersionRefusal::Moving {
                space: m.space,
                from: m.from,
                to: m.to,
                phase: m.phase.as_str().to_string(),
            }
            .into());
        }
        let plan = Plans::on(cx.control)
            .all()
            .await?
            .into_iter()
            .find(|p| p.digest == m.step)
            .ok_or_else(|| {
                EvolveRefusal::Store(
                    format!(
                        "the stored plan {} of tenant `{tenant}`'s move is gone",
                        m.step
                    )
                    .into(),
                )
            })?;
        return run_move(cx, ctx, tenant, &plan, soak, actor).await;
    }
    let space = ordo_crypto::SpaceId(tenant.to_string());
    let target = cx
        .pools
        .resolve(&space)
        .await
        .map_err(|e| EvolveRefusal::Run {
            database: tenant.to_string(),
            from: String::new(),
            to: to.to_string(),
            class: "unreachable",
            why: e.to_string(),
            transient: true,
        })?;
    let from = match ordo_exec::spacedb::recorded_version(&target).await {
        Ok(ordo_exec::spacedb::TargetVersion::At(v)) => v,
        Ok(ordo_exec::spacedb::TargetVersion::Unknown) => return Ok(Forward::NoPath),
        Err(e) => {
            return Err(EvolveRefusal::Run {
                database: tenant.to_string(),
                from: String::new(),
                to: to.to_string(),
                class: "unreachable",
                why: e.to_string(),
                transient: true,
            })
        }
    };
    if from == to {
        if crate::evolve::finish_started(cx.control, &target, tenant, to, actor).await? {
            gate(cx.control, &target, tenant, &from, to).await?;
            return Ok(Forward::Ready);
        }
        return Ok(Forward::NoPath);
    }
    let steps = match crate::evolve::path(cx.control, &from, to).await {
        Ok(s) if !s.is_empty() => s,
        Ok(_) | Err(EvolveRefusal::NoPath { .. }) => return Ok(Forward::NoPath),
        Err(e) => return Err(e),
    };
    match steps.iter().position(crate::evolve::dual_writes_step) {
        Some(0) if steps.len() == 1 => run_move(cx, ctx, tenant, &steps[0], soak, actor).await,
        Some(i) => Err(runs_alone(tenant, &from, to, &steps, i)),
        None => {
            let done = Box::pin(walk(
                cx.control,
                &target,
                tenant,
                &[tenant.to_string()],
                to,
                actor,
                ctx,
            ))
            .await?;
            if done.backfilling() {
                return Ok(Forward::Backfilling(progress_of(&done)));
            }
            gate(cx.control, &target, tenant, &done.from, to).await?;
            Ok(Forward::Ready)
        }
    }
}

/// **Replay one database to `to`, fenced.** The steps run one after the
/// other, and a step that seals a field or converts amounts raises the pin
/// fence of each of `tenants` ([`pin_fences`]), so the version before writes
/// nothing at the old places while the steps after it run. The caller pins
/// the tenants when the path ended.
///
/// A path that stops after such a step leaves each tenant on the version
/// its database is at, which reads and writes the converted values
/// ([`stopped`]). So does a path that starts past it: a process that went
/// away in between left the tenant there, and this run opens it.
pub(crate) async fn walk(
    control: &Pool,
    target: &Pool,
    label: &str,
    tenants: &[String],
    to: &str,
    actor: &str,
    ctx: &StepContext,
) -> Result<crate::evolve::Replayed, EvolveRefusal> {
    let done = Box::pin(fenced_replay(
        control, target, label, tenants, to, actor, ctx,
    ))
    .await;
    if done.as_ref().is_ok_and(|d| !d.backfilling()) {
        return done;
    }
    // The path's own refusal is the one to answer: a fault while the
    // tenants are read is added to it, never in its place.
    let now = stopped(control, target, tenants, to, actor)
        .await
        .unwrap_or_else(|e| {
            format!(
                "Whether its tenants are open could not be read ({e}). Run {} again",
                tenants
                    .iter()
                    .map(|t| replay_command(t, to))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        });
    if now.is_empty() {
        return done;
    }
    match done {
        Ok(d) => Ok(crate::evolve::Replayed { note: now, ..d }),
        Err(cause) => Err(EvolveRefusal::Stopped {
            cause: Box::new(cause),
            now,
        }),
    }
}

/// The replay of [`walk`], with the fences its path raises. A path that
/// raises one is refused before anything is converted when a tenant could
/// not be pinned to `to` after it: it would stay closed.
async fn fenced_replay(
    control: &Pool,
    target: &Pool,
    label: &str,
    tenants: &[String],
    to: &str,
    actor: &str,
    ctx: &StepContext,
) -> Result<crate::evolve::Replayed, EvolveRefusal> {
    let mut ctx = ctx.clone();
    // A database that does not answer, or records nothing, is refused by
    // the replay below, in its words.
    if let Ok(ordo_exec::spacedb::TargetVersion::At(from)) =
        ordo_exec::spacedb::recorded_version(target).await
    {
        let steps = crate::evolve::path(control, &from, to).await?;
        let fences = pin_fences(control, &steps, tenants, &from, to).await?;
        if !fences.is_empty() {
            Versions::on(control).takes_pins(to).await?;
        }
        fence_with(&mut ctx, fences);
    }
    crate::evolve::replay_with(control, target, label, to, actor, &ctx).await
}

/// The command that replays `tenant` to `to`.
pub(crate) fn replay_command(tenant: &str, to: &str) -> String {
    format!("`ordo evolve --tenant {tenant} --to {to}`")
}

/// What a tenant whose stored values moved past its pin may do.
pub(crate) fn closed(tenant: &str) -> String {
    format!(
        "Its stored values are converted, so until it is pinned to a version that reads them, \
         every read and write of `{tenant}` is refused."
    )
}

/// `tenant`'s pin, when a step on `target` has converted its values past
/// it: the fence there is above the pin's epoch.
pub(crate) async fn left_behind(
    v: &Versions<'_>,
    target: &Pool,
    tenant: &str,
) -> Result<Option<crate::versions::Pin>, EvolveRefusal> {
    let Some(pin) = v.pin_of(tenant).await? else {
        return Ok(None);
    };
    let fence = target.pin_fence(tenant).await?;
    Ok(fence.is_some_and(|f| f > pin.epoch).then_some(pin))
}

/// Whether a tenant may be served `at` on `target`: it holds all of it, or
/// lacks only an index, which makes a read slow and none wrong. The next
/// run builds it ([`crate::evolve::finish_started`]).
async fn serves(target: &Pool, control: &Pool, at: &str) -> bool {
    match sa::holds(target, control, at).await {
        Ok(()) => true,
        Err(sa::NotHeld::Behind(missing)) => missing
            .iter()
            .all(|c| matches!(c, ordo_schema::Change::AddIndex { .. })),
        Err(_) => false,
    }
}

/// Where a path that stopped leaves its tenants, in words: nothing for one
/// whose values are not converted past its pin. A tenant whose database is
/// at another version than its pin is pinned there, so it is served what
/// its stored values are. One whose converting step itself did not end
/// waits for it.
async fn stopped(
    control: &Pool,
    target: &Pool,
    tenants: &[String],
    to: &str,
    actor: &str,
) -> Result<String, EvolveRefusal> {
    let v = Versions::on(control);
    let mut said = Vec::new();
    for tenant in tenants {
        let Some(pin) = left_behind(&v, target, tenant).await? else {
            continue;
        };
        let again = replay_command(tenant, to);
        let at = match ordo_exec::spacedb::recorded_version(target).await? {
            ordo_exec::spacedb::TargetVersion::At(at)
                if pin.version.as_ref() != Some(&at) && serves(target, control, &at).await =>
            {
                at
            }
            _ => {
                said.push(format!(
                    "{} The step has not ended. Fix the cause, then run {again}",
                    closed(tenant)
                ));
                continue;
            }
        };
        let now = ordo_exec::clock::now_secs();
        said.push(
            match v.pin_as(tenant, &at, actor, now, PinCause::Move).await {
                Ok(_) => format!(
                    "The steps before it ran, and `{tenant}` is served `{at}`. Fix the cause, \
                     then run {again}"
                ),
                Err(e) => format!(
                    "The steps before it ran and left the database of `{tenant}` at `{at}`. {} \
                     It was not pinned to `{at}`: {e}. Once that is allowed, {} opens it on \
                     `{at}`. Once the cause is fixed, {again} opens it on `{to}`",
                    closed(tenant),
                    replay_command(tenant, &at),
                ),
            },
        );
    }
    Ok(said.join(". "))
}

/// **The fences a path raises**, each with the epoch the version before
/// may write under no more. Empty when no step on it seals a field or
/// converts amounts. A tenant that is to be pinned to `to` is fenced at the
/// epoch of that pin, and one already pinned there at the epoch it has.
///
/// **A seal** (increment 13 under live writes) drops the plaintext at its
/// end, and is the last step before the pin. On a database several tenants
/// share, every one of them is fenced in the end's transaction and pinned
/// together after it (increment 11b part 2). A step that converts amounts
/// ([`crate::evolve::places_step`]) may have steps after it: each runs on
/// the converted values ([`walk`]).
async fn pin_fences(
    control: &Pool,
    steps: &[StoredPlan],
    tenants: &[String],
    from: &str,
    to: &str,
) -> Result<Vec<(String, i64)>, EvolveRefusal> {
    let v = Versions::on(control);
    let mut out = Vec::new();
    let mut following = Vec::new();
    for tenant in tenants {
        let pin = v.pin_of(tenant).await?;
        let epoch = pin.as_ref().map(|p| p.epoch).unwrap_or(0);
        if pin.is_some_and(|p| p.version.as_deref() == Some(to)) {
            out.push((tenant.clone(), epoch));
        } else {
            out.push((tenant.clone(), epoch + 1));
            following.push(tenant);
        }
    }
    let mut fenced = false;
    for (i, p) in steps.iter().enumerate() {
        if crate::evolve::sealing_step(p) {
            fenced = true;
            if i + 1 < steps.len() && !following.is_empty() {
                let stop = &p.to;
                let first: Vec<String> = following
                    .iter()
                    .map(|t| format!("`ordo evolve --tenant {t} --to {stop}`"))
                    .collect();
                return Err(EvolveRefusal::Options(format!(
                    "the stored path from `{from}` to `{to}` seals a field in the step from \
                     `{}` to `{stop}`, and a seal ends with the tenant's pin. Replay the tenant \
                     to `{stop}` first ({}), then on to `{to}`",
                    p.from,
                    first.join(", "),
                )));
            }
        } else if !fenced {
            fenced = crate::evolve::places_step(control, p).await?;
        }
    }
    Ok(if fenced { out } else { Vec::new() })
}

/// Put [`pin_fences`]'s fences in a step's context.
fn fence_with(ctx: &mut StepContext, fences: Vec<(String, i64)>) {
    let mut it = fences.into_iter();
    ctx.fence = it.next();
    ctx.fences = it.collect();
}

/// One move with dual writes, as far as this try goes.
async fn run_move(
    cx: &MoveContext<'_>,
    ctx: &StepContext,
    tenant: &str,
    plan: &StoredPlan,
    soak: u64,
    actor: &str,
) -> Result<Forward, EvolveRefusal> {
    let moved = Box::pin(crate::dual_writes::run(cx, tenant, plan, ctx, soak, actor)).await?;
    if moved.phase == MovePhase::Backfilling && !moved.closed {
        return Ok(Forward::Backfilling(progress_line(&moved.backfills)));
    }
    Ok(Forward::Switched(Box::new(moved)))
}

/// The move's own check before a pin: the database holds all of `to`.
async fn gate(
    control: &Pool,
    target: &Pool,
    tenant: &str,
    from: &str,
    to: &str,
) -> Result<(), EvolveRefusal> {
    let Some(a) = Versions::on(control).get(to).await? else {
        return Err(VersionRefusal::UnknownVersion(to.to_string()).into());
    };
    let program = crate::evolve::compiled(&a)?;
    match sa::state_of(target, control, to, None, &program.schema).await {
        Ok(sa::SchemaState::Matches { .. }) => Ok(()),
        Ok(other) => Err(EvolveRefusal::Run {
            database: tenant.to_string(),
            from: from.to_string(),
            to: to.to_string(),
            class: "still_behind",
            why: format!("the tenant's database lacks part of `{to}`: {other:?}"),
            transient: false,
        }),
        Err(e) => Err(EvolveRefusal::Store(e)),
    }
}

/// **Bring one tenant database to `program` by its stored path**, for an
/// activation's catch-up. `None` when no stored path leads there, and the
/// apply path does it as before. A rewriting step is replayed as `ordo
/// evolve --run` runs it on the deployment's own database: `$renames` keeps
/// both columns of a rename current for every version writing there. A
/// seal or a change of places raises the pin fence of `tenants`: those
/// moving on this database, or already pinned to `program` ([`walk`]).
pub async fn forward_database(
    control: &Pool,
    target: &Pool,
    label: &str,
    tenants: &[String],
    program: &sa::Program,
    actor: &str,
    ctx: &StepContext,
) -> Option<Result<sa::Forward, sa::ForwardRefused>> {
    let from = match ordo_exec::spacedb::recorded_version(target).await {
        Ok(ordo_exec::spacedb::TargetVersion::At(v)) if v != program.version => v,
        _ => return None,
    };
    match crate::evolve::path(control, &from, &program.version).await {
        Ok(s) if !s.is_empty() => {}
        _ => return None,
    }
    let refused = |e: EvolveRefusal| sa::ForwardRefused {
        class: e.class(),
        why: e.to_string(),
        transient: e.transient(),
    };
    let done = match Box::pin(walk(
        control,
        target,
        label,
        tenants,
        &program.version,
        actor,
        ctx,
    ))
    .await
    {
        Ok(d) => d,
        Err(e) => return Some(Err(refused(e))),
    };
    if done.backfilling() {
        return Some(Err(sa::ForwardRefused {
            class: "backfilling",
            why: progress_of(&done),
            transient: true,
        }));
    }
    if let Err(e) = gate(control, target, label, &from, &program.version).await {
        return Some(Err(refused(e)));
    }
    Some(Ok(sa::Forward::Advanced {
        statements: done
            .steps
            .iter()
            .map(|(_, r)| r.statements())
            .sum::<usize>(),
    }))
}

// ── rollback ─────────────────────────────────────────────────────────────

/// What [`revert_soaks_from`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SoaksBack {
    /// Put back now, each a pin switch.
    pub back: Vec<String>,
    /// Left soaking: their step has a reverse function, and a rollback's
    /// turns revert them (`crate::rollouts::roll_back_soaks`).
    pub by_function: Vec<String>,
}

/// **Put every tenant soaking on a move from `version` back on it**
/// (§2.5): each is a revert in its soak, a pin switch, and every write
/// made since the switch is kept. With `pools`, each tenant database's pin
/// fence rises too (`crate::dual_writes::revert`); without (`ordo rollback
/// --direct`), the pin epoch rises and every node reads it on the pin
/// stream, and both overlays keep both shapes meanwhile. The caller holds
/// the apply lock.
///
/// **A step whose reverse is a backend function** (board task
/// `evolution-3-refusals-still-in-place`, ask 3, ruled "yes, but also this
/// can exist per individual tenant"): each such tenant's revert runs the
/// function over its rows, which may take long with many tenants. They are
/// not reverted here but named ([`SoaksBack::by_function`]), and
/// `crate::rollouts::roll_back_soaks` opens a rollback for them, whose
/// turns revert them through the checks a tenant's own revert runs
/// ([`back_tenant`]). One tenant still reverts on its own (`ordo evolve
/// --tenant <id> --revert`). Without `pools`, a step with a fill its
/// catch-ups make is left to those turns too: its revert writes in the
/// tenant's database (`crate::dual_writes::has_catch_up`).
pub async fn revert_soaks_from(
    control: &Pool,
    pools: Option<&dyn PoolResolver>,
    spaces: Option<&dyn crate::deployment_ops::ServingNode>,
    version: &str,
    actor: &str,
) -> Result<SoaksBack, EvolveRefusal> {
    let v = Versions::on(control);
    let soaking: Vec<_> = match v.dual_moves().await {
        Ok(m) => m
            .into_iter()
            .filter(|m| m.phase == MovePhase::Soaking && m.from == version)
            .collect(),
        Err(e) if e.is_missing_table() => return Ok(SoaksBack::default()),
        Err(e) => return Err(e.into()),
    };
    // A one way split or merge (15b) cannot be put back: refused before
    // any tenant moves, naming each.
    let one_way: Vec<String> = soaking
        .iter()
        .filter(|m| crate::dual_writes::is_one_way(m))
        .map(|m| m.space.clone())
        .collect();
    if !one_way.is_empty() {
        return Err(EvolveRefusal::Run {
            database: one_way.join(", "),
            from: version.to_string(),
            to: soaking[0].to.clone(),
            class: "one_way_step",
            why: format!(
                "{} soak(s) on a split or merge accepted as one way (`--one-way`): `{version}` \
                 would not read what the new version wrote to the old field. Close those soaks \
                 (`ordo evolve --tenant <id> --close-soak`), or render the step again with a \
                 `--reverse` for each old field; revert requires this or manual intervention",
                one_way.len()
            ),
            transient: false,
        });
    }
    // A reverse function (D16) runs over each tenant's rows before its pin
    // moves back, with the node's functions: by the rollback's turns,
    // never inside the activation.
    let (by_function, soaking): (Vec<_>, Vec<_>) = soaking.into_iter().partition(|m| {
        crate::dual_writes::has_reverse_function(m)
            || (pools.is_none() && crate::dual_writes::has_catch_up(m))
    });
    let by_function: Vec<String> = by_function.into_iter().map(|m| m.space).collect();
    let mut back = Vec::new();
    for m in soaking {
        match pools {
            Some(pools) => {
                let cx = MoveContext {
                    control,
                    pools,
                    spaces,
                };
                crate::dual_writes::revert(&cx, &m.space, actor).await?;
            }
            None => {
                v.revert_dual_move(&m.space, actor, ordo_exec::clock::now_secs())
                    .await?;
            }
        }
        back.push(m.space);
    }
    Ok(SoaksBack { back, by_function })
}

/// Where one tenant stands after [`back_tenant`].
#[derive(Debug, PartialEq, Eq)]
pub enum Back {
    /// It serves `version`, its revert ended.
    Back,
    /// It has no move from `version` and does not serve it: the rollback
    /// leaves it, saying why.
    Left(String),
}

/// **One tenant of a rollback to `version`** (board task
/// `evolution-3-refusals-still-in-place`, ask 3): the revert its own
/// command runs (`crate::dual_writes::revert_with`, its checks with it),
/// with the node's functions. Run again after a stopped turn, it never
/// reverts twice: a tenant whose pin is back has only the end of its revert
/// run ([`crate::dual_writes::finish_revert`]), and one already on
/// `version` with no move is back.
pub async fn back_tenant(
    cx: &MoveContext<'_>,
    ctx: &StepContext,
    tenant: &str,
    version: &str,
    actor: &str,
) -> Result<Back, EvolveRefusal> {
    let v = Versions::on(cx.control);
    let on = v.pin_of(tenant).await?.and_then(|p| p.version);
    match v.dual_move(tenant).await? {
        None if on.as_deref() == Some(version) => Ok(Back::Back),
        None => Ok(Back::Left(format!(
            "it has no move from {version} and serves {}",
            on.unwrap_or_default()
        ))),
        Some(m) if m.from != version => Ok(Back::Left(format!(
            "its move goes from {} to {}, not from {version}",
            m.from, m.to
        ))),
        Some(m) if m.phase == MovePhase::Soaking => {
            Box::pin(crate::dual_writes::revert_with(
                cx,
                tenant,
                actor,
                Some(ctx),
            ))
            .await?;
            Ok(Back::Back)
        }
        Some(m) if m.phase == MovePhase::Gated && on.as_deref() == Some(m.from.as_str()) => {
            Box::pin(crate::dual_writes::finish_revert(cx, tenant, ctx)).await?;
            Ok(Back::Back)
        }
        Some(m) => Ok(Back::Left(format!(
            "its move to {} is {}, not in its soak",
            m.to,
            m.phase.as_str()
        ))),
    }
}

/// How many tenants a rollback's dry run names.
pub const DRY_RUN_LISTED: usize = 1_000;

/// What a rollback to a version does to one tenant not on it.
#[derive(Debug, Clone)]
struct RollbackEntry {
    space: String,
    on: String,
    /// Every write is kept.
    kept: bool,
    note: String,
    /// The aborted rollout that pinned it with no soak, when the rollback
    /// moves it back (ruled 2026-11-25).
    back_from: Option<i64>,
}

/// **Each tenant an aborted rollout from `version` pinned itself**: the
/// tenant, and the rollout its newest `$pins` row names. A pin set by hand
/// since is newer, and leaves the tenant out. Reads.
async fn rollout_pinned(
    control: &Pool,
    version: &str,
) -> Result<BTreeMap<String, i64>, EvolveRefusal> {
    let sql = format!(
        "SELECT p.\"space\", p.\"rollout\"::text FROM ( \
           SELECT DISTINCT ON (\"space\") \"space\", \"rollout\" FROM \"$pins\" \
           ORDER BY \"space\", \"seq\" DESC) p \
         JOIN \"$rollouts\" r ON r.\"id\" = p.\"rollout\" \
         WHERE r.\"state\" = 'aborted' AND r.\"from\" = {v} AND r.\"target\" <> {v}",
        v = ordo_exec::sql_lit(version),
    );
    match control.rows(&sql).await {
        Ok(rows) => Ok(rows
            .into_iter()
            .filter_map(|r| {
                let mut it = r.into_iter();
                Some((it.next()??, it.next()??.parse().ok()?))
            })
            .collect()),
        Err(e) if e.is_missing_table() || e.is_missing_column() => Ok(BTreeMap::new()),
        Err(e) => Err(EvolveRefusal::Store(ordo_exec::store_fault(e))),
    }
}

/// **What a rollback to `version` does to each tenant not on it**, at
/// most `limit`. Reads; changes nothing. See [`rollback_tenants`].
async fn rollback_plan(
    control: &Pool,
    pools: Option<&dyn PoolResolver>,
    version: &str,
    limit: usize,
) -> Result<Vec<RollbackEntry>, EvolveRefusal> {
    let v = Versions::on(control);
    let moves = match v.dual_moves().await {
        Ok(m) => m,
        Err(e) if e.is_missing_table() => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    let open: BTreeSet<String> = match v.moves().await {
        Ok(m) => m.into_iter().map(|m| m.space).collect(),
        Err(e) if e.is_missing_table() => BTreeSet::new(),
        Err(e) => return Err(e.into()),
    };
    let active = v.active_version().await?;
    let own: BTreeSet<String> = match ordo_exec::spacedb::all(control).await {
        Ok(a) => a.into_iter().map(|(s, _)| s.0).collect(),
        Err(e) if e.is_missing_table() => BTreeSet::new(),
        Err(e) => return Err(EvolveRefusal::Store(ordo_exec::store_fault(e))),
    };
    let built: BTreeSet<String> = pairs(
        control,
        "SELECT \"space\", '' FROM \"$tenant_build_members\"",
    )
    .await?
    .into_iter()
    .map(|(s, _)| s)
    .collect();
    let shared_renames = pairs(control, "SELECT \"entity\", \"field\" FROM \"$renames\"").await?;
    let by_rollout = if active.as_deref() == Some(version) {
        rollout_pinned(control, version).await?
    } else {
        BTreeMap::new()
    };
    let (pins, _) = v.all_pins().await?;
    let mut out = Vec::new();
    let mut renamed_by: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let schema = match v.get(version).await? {
        Some(a) => Some(crate::evolve::compiled(&a)?.schema),
        None => None,
    };
    for (space, on, _) in pins {
        if on == version || out.len() >= limit {
            continue;
        }
        let row = |kept: bool, note: String| RollbackEntry {
            space: space.clone(),
            on: on.clone(),
            kept,
            note,
            back_from: None,
        };
        if let Some(m) = moves
            .iter()
            .find(|m| m.space == space && m.phase == MovePhase::Soaking && m.from == version)
        {
            out.push(row(
                true,
                format!(
                    "in its soak until {}: back on {version}, every write kept",
                    crate::versions::utc_minute(m.soak_until)
                ),
            ));
            continue;
        }
        if built.contains(&space) {
            out.push(row(
                true,
                format!("stays on {on}: it is in a tenant build, which moves it"),
            ));
            continue;
        }
        let rollout = by_rollout.get(&space).copied();
        if active.as_deref() == Some(version) && (rollout.is_none() || open.contains(&space)) {
            out.push(row(
                true,
                if rollout.is_some() {
                    format!(
                        "stays on {on}: its move is open. `ordo evolve --tenant {space} \
                         --revert` puts it back"
                    )
                } else {
                    format!(
                        "stays on {on}: {version} is already active, and its pin was set by \
                         hand, so a rollback leaves it. `ordo evolve --tenant {space} --to \
                         {version}` moves this one"
                    )
                },
            ));
            continue;
        }
        if !renamed_by.contains_key(&on) {
            let renamed = match crate::evolve::path(control, version, &on).await {
                Ok(steps) => steps
                    .iter()
                    .flat_map(|p| renamed_fields(&p.receipt))
                    .collect(),
                Err(_) => Vec::new(),
            };
            renamed_by.insert(on.clone(), renamed);
        }
        let lost: Vec<String> = renamed_by[&on]
            .iter()
            .filter(|r| own.contains(&space) || !shared_renames.contains(*r))
            .map(|(e, f)| {
                if f.is_empty() {
                    e.clone()
                } else {
                    format!("{e}.{f}")
                }
            })
            .collect();
        // A row with no value in a field `version` requires (B6; owner,
        // 2026-12-29): the tenant does not go back while it holds one.
        // Asked of each tenant for its own rows.
        if let Some(schema) = &schema {
            let stays = match (own.contains(&space), pools) {
                (false, _) => no_value(control, version, schema, &space).await?,
                (true, Some(pools)) => {
                    match pools.resolve(&ordo_crypto::SpaceId(space.clone())).await {
                        Ok(p) => no_value(&p, version, schema, &space).await?,
                        Err(e) => Some(format!("its database cannot be reached ({e})")),
                    }
                }
                (true, None) => match rollout {
                    Some(_) if relaxes(control, version, &on).await => Some(format!(
                        "a field {on} made optional may hold no value in its own database, \
                         which this command does not ask: roll back through the door \
                         (`--host <h>`)"
                    )),
                    _ => None,
                },
            };
            if let Some(why) = stays {
                out.push(row(true, format!("stays on {on}: {why}")));
                continue;
            }
        }
        // **After an aborted rollout** (ruled 2026-11-25): a tenant that
        // rollout pinned with no soak goes back too, when every write is
        // kept. One that would lose a write stays.
        if let Some(id) = rollout {
            out.push(if lost.is_empty() {
                RollbackEntry {
                    back_from: Some(id),
                    ..row(
                        true,
                        format!(
                            "rollout {id} pinned it with no soak: moves back to {version}; \
                             every field it reads is current"
                        ),
                    )
                }
            } else {
                row(
                    true,
                    format!(
                        "stays on {on}: rollout {id} pinned it, and moving it back would lose \
                         what {on} wrote to {} since its soak closed. `ordo evolve --tenant \
                         {space} --to {version}` moves it anyway",
                        lost.join(", ")
                    ),
                )
            });
            continue;
        }
        out.push(if lost.is_empty() {
            row(
                true,
                format!("moves back to {version}; every field it reads is current"),
            )
        } else {
            row(
                false,
                format!(
                    "past its soak, or never in one: moves back to {version}, and what {on} \
                     wrote to {} since its soak closed is not in {version}'s columns",
                    lost.join(", ")
                ),
            )
        });
    }
    Ok(out)
}

/// The rows that keep `space` from going back to `version`, in words
/// ([`sa::no_value_in`]). `None`: nothing does.
async fn no_value(
    pool: &Pool,
    version: &str,
    schema: &ordo_schema::Schema,
    space: &str,
) -> Result<Option<String>, EvolveRefusal> {
    let rows = sa::no_value_in(pool, version, schema, Some(space))
        .await
        .map_err(EvolveRefusal::Store)?;
    Ok((!rows.is_empty()).then(|| {
        rows.iter()
            .map(|r| r.to_string())
            .collect::<Vec<_>>()
            .join("; ")
    }))
}

/// Whether a stored step between the two versions makes a field optional.
/// A path that cannot be read counts as one that does.
async fn relaxes(control: &Pool, from: &str, to: &str) -> bool {
    match crate::evolve::path(control, from, to).await {
        Ok(steps) => steps.iter().any(|p| {
            serde_json::from_str::<Value>(&p.receipt).is_ok_and(|r| {
                r["changes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|c| c["code"] == "B6")
            })
        }),
        Err(_) => true,
    }
}

/// **What `ordo rollback --dry-run` to `version` says of each tenant** not
/// on it (§2.5). Reads; changes nothing.
///
/// - One soaking on a move from `version` goes back, every write kept.
/// - One in a tenant build stays: the build moves it.
/// - When `version` is already active (a rollout to another was aborted):
///   a tenant that rollout pinned with no soak goes back when every field
///   it reads is current (ruled 2026-11-25). A pin set by hand stays, and
///   so does one whose move is open or that would lose a write.
/// - Otherwise it moves back. A field its version renamed is read from the
///   old column again. On a tenant's own database that column stopped
///   being written when its soak closed, so what was written since is lost
///   to `version`. On the deployment's own database, `$renames` keeps both
///   columns current until a version drops the `prev` mark.
pub async fn rollback_tenants(
    control: &Pool,
    pools: Option<&dyn PoolResolver>,
    version: &str,
) -> Result<Vec<Value>, EvolveRefusal> {
    Ok(rollback_plan(control, pools, version, DRY_RUN_LISTED)
        .await?
        .into_iter()
        .map(|e| {
            json!({
                "tenant": e.space, "on": e.on, "kept": e.kept, "note": e.note,
                "back": e.back_from.is_some(), "rollout": e.back_from,
            })
        })
        .collect())
}

/// **`ordo rollback` to `version`, already active after an aborted
/// rollout** (ruled 2026-11-25): each tenant that rollout pinned itself
/// with no soak is pinned back to `version`, cause `rollback`, when every
/// field it reads is current ([`rollback_plan`]). Pins set by hand stay, a
/// one-tenant hotfix among them. Nothing while a rollout is open. The
/// tenants moved back. The caller holds the apply lock.
pub async fn rollout_pins_back(
    control: &Pool,
    pools: Option<&dyn PoolResolver>,
    version: &str,
    actor: &str,
) -> Result<Vec<String>, EvolveRefusal> {
    let back: Vec<String> = rollback_plan(control, pools, version, usize::MAX)
        .await?
        .into_iter()
        .filter(|e| e.back_from.is_some())
        .map(|e| e.space)
        .collect();
    if back.is_empty() {
        return Ok(back);
    }
    let v = Versions::on(control);
    let v = match pools {
        Some(pools) => v.reaching(pools),
        None => v,
    };
    Ok(
        v.pin_back_from_rollout(&back, version, actor, ordo_exec::clock::now_secs())
            .await?,
    )
}

/// Each field a stored step renamed, `(entity, field)` by its new name,
/// and each entity it renamed, `(entity, "")`, as `$renames` records them.
fn renamed_fields(receipt: &str) -> Vec<(String, String)> {
    let Ok(r) = serde_json::from_str::<Value>(receipt) else {
        return Vec::new();
    };
    let mut out: Vec<(String, String)> = r["backfills"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["code"] == "B4" && b["copyFrom"].is_null())
        .filter_map(|b| {
            Some((
                b["entity"].as_str()?.to_string(),
                b["field"].as_str()?.to_string(),
            ))
        })
        .collect();
    out.extend(
        crate::creator_lineage::entity_renames(&r)
            .into_iter()
            .map(|(entity, _)| (entity, String::new())),
    );
    // An entity split: the part, kept current with the whole until the
    // split's soak closes.
    out.extend(
        crate::evolve::entity_splits(&r)
            .into_iter()
            .map(|(part, _)| (part, String::new())),
    );
    // A move or a merge: each moved field of the entity it moved into.
    out.extend(
        r["backfills"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| {
                let entity = b["entity"].as_str()?.to_string();
                let columns = b["mergeFrom"]["columns"].as_array()?;
                Some(
                    columns
                        .iter()
                        .filter_map(|c| Some((entity.clone(), c.as_str()?.to_string())))
                        .collect::<Vec<_>>(),
                )
            })
            .flatten(),
    );
    out
}

/// Two columns of each row `sql` reads, as a set. A table not made yet
/// reads empty.
async fn pairs(control: &Pool, sql: &str) -> Result<BTreeSet<(String, String)>, EvolveRefusal> {
    match control.rows(sql).await {
        Ok(rows) => Ok(rows
            .into_iter()
            .filter_map(|r| {
                let mut it = r.into_iter();
                Some((it.next()??, it.next().flatten().unwrap_or_default()))
            })
            .collect()),
        Err(e) if e.is_missing_table() => Ok(BTreeSet::new()),
        Err(e) => Err(EvolveRefusal::Store(ordo_exec::store_fault(e))),
    }
}
