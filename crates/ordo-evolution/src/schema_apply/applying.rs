use super::assessed::Assessed;
use super::choices::Choices;
use super::execution::{execute, ExecFailure, Executed};
use super::fail::SchemaFail;
use super::naming::name_version;
use super::planning::{plan_with, plan_with_external, Plan};
use super::program::Program;
use super::recording::{record, Record};
use super::state::{create_schema, Created};
use super::statement::{fences_first, Step};
use super::steps::BackfillStep;
use super::triaging::{triage_with, Triaged};
use crate::name_refusal::NameRefusal;
use ordo_exec::migrate;
use ordo_exec::Pool;
use ordo_schema::diff::{Change, Class, PlacesChoice};

// ── the whole apply, as one call ────────────────────────────────────────

/// What an apply did.
#[derive(Debug, Clone)]
pub enum Applied {
    /// The target was empty; the whole schema was created.
    Created(Created),
    /// The live schema already held everything the program declares.
    Nothing,
    /// Class-A statements landed.
    Additive {
        steps: Vec<Step>,
        executed: Executed,
        /// The `$migrations` row and the event note, or why recording
        /// failed (the DDL still landed).
        recorded: Result<(i64, String), SchemaFail>,
        /// The backfills still to run, and what lands after them (10b).
        /// Empty unless a stored plan's fills were stated.
        backfills: Vec<BackfillStep>,
        after: Vec<Step>,
    },
}

/// Why an apply did not happen, or did not finish.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ApplyRefusal {
    /// The registry names a serving version and none of its tables exist.
    Ghost { serving: String },
    /// The plan refused: a ruling, a deploy-order violation, or a
    /// non-empty probe. `Plan::refusals` names each.
    Plan,
    /// The database does not hold what the serving version declares. The
    /// deployment is refusing to load it, and this program's changes are
    /// measured against a baseline that is not there.
    ServingDrifted { serving: String, drift: Vec<Change> },
    /// The triage refused some change; nothing was sent.
    NotApplied(Box<Triaged>),
    /// Creating the schema failed. A busy database stays busy.
    CreateFailed(SchemaFail),
    /// Executing failed. `recorded` says whether the failure was written.
    ///
    /// Boxed: this is the one variant carrying the steps, the failure and
    /// the record of it, and an unboxed 128-byte `Err` would be paid by
    /// every caller of every function in this module that returns one.
    ExecFailed(Box<ExecFailed>),
    /// Something before execution failed: a count, a DDL rendering, the
    /// database under the plan. A busy database stays busy.
    Internal(SchemaFail),
    /// The declared `@` version is already applied with different content
    /// ([`NameRefusal::Taken`], rendered).
    VersionTaken(String),
}

/// What [`ApplyRefusal::ExecFailed`] carries: the statements that were
/// sent, how execution failed, and whether that failure reached
/// `$migrations`.
#[derive(Debug, Clone)]
pub struct ExecFailed {
    pub steps: Vec<Step>,
    pub failure: ExecFailure,
    pub recorded: Result<(i64, String), SchemaFail>,
}

/// Plan, then apply. The plan comes back either way, because what was
/// applied or refused is what it says.
pub async fn apply(
    pool: &Pool,
    program: &Program,
    actor: &str,
    op: &str,
) -> (Result<Plan, SchemaFail>, Result<Applied, ApplyRefusal>) {
    apply_with(pool, program, actor, op, &Choices::default()).await
}

/// [`apply`], with what the developer stated.
pub async fn apply_with(
    pool: &Pool,
    program: &Program,
    actor: &str,
    op: &str,
    choices: &Choices,
) -> (Result<Plan, SchemaFail>, Result<Applied, ApplyRefusal>) {
    // The name `ordo apply` will store it under, so the `$migrations` row
    // written here names the same version (`name_version`). A real change
    // under a used `@` number is refused here as it is there (ask 13). A
    // database with no registry, or one no apply has touched since
    // 2026-11-03, keeps the declared name, and the next apply's own record
    // settles it.
    let named;
    let program = match name_version(pool, program).await {
        Ok(n) if n.version != program.version => {
            let mut p = program.clone();
            p.version = n.version;
            named = p;
            &named
        }
        Err(e @ (NameRefusal::Taken { .. } | NameRefusal::Behind { .. })) => {
            let e = e.to_string();
            return (
                Err(SchemaFail::Refused(e.clone())),
                Err(ApplyRefusal::VersionTaken(e)),
            );
        }
        _ => program,
    };
    let plan = match self::plan_with(pool, program, choices, None).await {
        Ok(p) => p,
        Err(e) => return (Err(e.clone()), Err(ApplyRefusal::Internal(e))),
    };
    let outcome = apply_planned(pool, &plan, actor, op).await;
    (Ok(plan), outcome)
}

/// The setting that lets `ordo apply` make safe additive changes itself.
pub const SAFE_CHANGES_SETTING: &str = "ORDO_APPLY_SAFE_CHANGES";

/// Whether [`SAFE_CHANGES_SETTING`] is on. On by default. `off`, `0`,
/// `false` and `no` turn it off. A value this does not know reads as on;
/// the boot refuses such a value (`runtime.rs`).
pub fn safe_changes_enabled() -> bool {
    safe_changes_value(std::env::var(SAFE_CHANGES_SETTING).ok().as_deref()).unwrap_or(true)
}

/// Parse the setting. `None` when the text is not a switch.
pub fn safe_changes_value(v: Option<&str>) -> Option<bool> {
    // The one on/off reader (AGENTS.md rule 9).
    ordo_env::switch_from(v, true).ok()
}

/// A change that cannot lose or reject data: class A, a foreign key
/// that arrives on a table this same plan creates (so it holds no rows), or
/// a field rename the program declares with `prev` (§5 B4,
/// `plan-syntax-additions.md` §5): the values are copied and the old column
/// is kept, so nothing is lost and a revert reads it again.
pub(super) fn is_safe_change(c: &Change, all: &[&Change]) -> bool {
    match c {
        // A required field that becomes optional loses nothing and refuses
        // no row.
        Change::RenameField { .. } | Change::RelaxField { .. } => true,
        // A value set that only grows (an `acl` gains a level): no row
        // can fall outside it.
        Change::AddEnum {
            from: Some(from),
            values,
            ..
        } => from.iter().all(|v| values.contains(v)),
        Change::AddForeignKey { entity, .. } => all
            .iter()
            .any(|o| matches!(o, Change::AddEntity { entity: e } if e == entity)),
        _ => c.class() == Class::A,
    }
}

/// Would [`apply_safe`] make this plan's changes itself, the setting
/// aside? True when the target holds the program's tables, nothing is
/// refused, and every change is safe. `std.deployment.plan` asks the same
/// question [`apply_safe`] does, so a preview and an apply cannot disagree.
pub fn all_safe(plan: &Plan) -> bool {
    let plan = without_drops(plan);
    let all: Vec<&Change> = plan.changes().collect();
    plan.present() > 0
        && plan.refusals.is_empty()
        && !all.is_empty()
        && all.iter().all(|c| is_safe_change(c, &all))
}

/// The plan without its dropped fields and entities, and without the
/// refusals they raised.
///
/// A drop is never executed by an apply: its column or table stays, and the
/// gate tolerates it (§8.2, "A dropped field"). A program that only drops
/// applies as `Matches { pending }`. Before 2026-11-23 a program that added
/// a field and dropped another was refused whole, because the drop's
/// `drop_read_by_active_op` (the serving version still reads it) counted
/// against the addition. Found by notes v3 (`plan-versions.md`, increment
/// 7a). The safe additions are judged and applied alone now, and the drop
/// stays pending as a drop alone does.
pub(super) fn without_drops(plan: &Plan) -> std::borrow::Cow<'_, Plan> {
    let is_drop = |c: &Change| matches!(c, Change::DropField { .. } | Change::DropEntity { .. });
    if !plan.assessed.iter().any(|a| is_drop(&a.change)) {
        return std::borrow::Cow::Borrowed(plan);
    }
    let mut out = plan.clone();
    let (drops, kept): (Vec<Assessed>, Vec<Assessed>) =
        out.assessed.into_iter().partition(|a| is_drop(&a.change));
    out.assessed = kept;
    for a in &drops {
        if a.change.refusal().is_none() && a.change.class() == Class::D {
            out.destructive = out.destructive.saturating_sub(1);
        }
        for r in &a.refused {
            let class = r.split(" — ").next().unwrap_or(r);
            let line = format!("{class} on `{}`", a.change.entity());
            if let Some(at) = out.refusals.iter().position(|x| *x == line) {
                out.refusals.remove(at);
            }
        }
    }
    std::borrow::Cow::Owned(out)
}

/// What [`apply_safe`] did.
#[derive(Debug)]
pub enum SafeApply {
    /// Nothing was done: the setting is off, or a change needs more than
    /// class A. The caller refuses as it always did.
    NotSafe,
    /// The safe changes landed. The `$migrations` row and event note, and
    /// each change as `(code, text)`.
    Applied {
        changes: Vec<(String, String)>,
        migration: i64,
        event: String,
    },
}

/// Apply the program's changes over a database that is behind, when every
/// one of them is safe (see [`is_safe_change`]) and the setting is on.
/// The same path as `ordo evolve --run`: plan, triage, execute, record.
pub async fn apply_safe(
    pool: &Pool,
    program: &Program,
    actor: &str,
    op: &str,
    external: Option<crate::external_check::ExternalReport>,
) -> Result<SafeApply, SchemaFail> {
    if !safe_changes_enabled() {
        return Ok(SafeApply::NotSafe);
    }
    let plan = plan_with_external(pool, program, &Choices::default(), None, external).await?;
    if !all_safe(&plan) {
        return Ok(SafeApply::NotSafe);
    }
    // A drop beside the additions is left pending, as a drop alone is.
    let plan = without_drops(&plan).into_owned();
    let all: Vec<&Change> = plan.changes().collect();
    let changes: Vec<(String, String)> = all
        .iter()
        .map(|c| (c.code().to_string(), c.to_string()))
        .collect();
    match apply_planned(pool, &plan, actor, op).await {
        Ok(Applied::Additive { recorded, .. }) => {
            let (migration, event) = recorded.unwrap_or((0, String::new()));
            Ok(SafeApply::Applied {
                changes,
                migration,
                event,
            })
        }
        Ok(_) => Ok(SafeApply::NotSafe),
        Err(ApplyRefusal::ExecFailed(f)) => Err(SchemaFail::Refused(format!(
            "the safe schema changes did not finish: {}",
            f.failure
        ))),
        Err(ApplyRefusal::Internal(e)) => Err(e),
        Err(_) => Ok(SafeApply::NotSafe),
    }
}

/// Apply a plan's tables to `pool`, as `actor`, under the op `op`.
pub async fn apply_planned(
    pool: &Pool,
    plan: &Plan,
    actor: &str,
    op: &str,
) -> Result<Applied, ApplyRefusal> {
    // An external whose table is gone, changed or unreadable refuses the
    // apply first, on a first apply too: a program that reads a table that is
    // not there is not one to create a schema for.
    if !plan.external.problems.is_empty() {
        return Err(ApplyRefusal::Plan);
    }
    // The target's state first: a first apply is a create, and a registry
    // over no tables is a refusal, before any change is weighed.
    if plan.present() == 0 {
        if let Some(a) = &plan.deployed {
            return Err(ApplyRefusal::Ghost {
                serving: a.version.clone(),
            });
        }
        return create_schema(pool, &plan.program, actor, op)
            .await
            .map(Applied::Created)
            .map_err(ApplyRefusal::CreateFailed);
    }
    if !plan.refusals.is_empty() {
        return Err(ApplyRefusal::Plan);
    }
    // The serving version's own schema must be what the database holds:
    // every column, constraint and index it asserts, present. Extra live
    // objects are not drift (a staged expand); missing ones are, and a
    // class-A apply over a database the deployment is already refusing to
    // load would make a second problem out of the first.
    if let (Some(prior), Some(a)) = (&plan.prior, &plan.deployed) {
        // A change of places is not drift here: once applied, the amounts
        // are at the new program's places until it is activated, and the
        // load gate is what refuses the serving one meanwhile.
        let drift: Vec<Change> = ordo_schema::diff(&plan.live, None, prior)
            .into_iter()
            .filter(|c| !matches!(c, Change::ChangePlaces { .. }))
            // Nor is a field a step made optional (B6): the serving version
            // is held to it by the host.
            .filter(|c| !plan.live.gave_up(c))
            .collect();
        if !drift.is_empty() {
            return Err(ApplyRefusal::ServingDrifted {
                serving: a.version.clone(),
                drift,
            });
        }
    }
    if plan.assessed.is_empty() {
        return Ok(Applied::Nothing);
    }
    let mut triaged = triage_with(
        pool,
        &plan.program.schema,
        &plan.live,
        &plan.assessed,
        &plan.choices,
        &plan.program.version,
    )
    .await
    .map_err(|e| ApplyRefusal::Internal(e.into()))?;
    if !triaged.refused.is_empty() {
        return Err(ApplyRefusal::NotApplied(Box::new(triaged)));
    }
    triaged
        .steps
        .splice(0..0, fences_first(&plan.choices.fences));

    let changes = plan
        .changes()
        .map(|c| match c {
            Change::ChangePlaces { entity, field, .. } => format!(
                "{} — {c} · stated: {}",
                c.code(),
                plan.choices
                    .places_for(entity, field)
                    .map(PlacesChoice::as_str)
                    .unwrap_or("nothing")
            ),
            _ => format!("{} — {c}", c.code()),
        })
        .collect::<Vec<_>>()
        .join("\n");
    let ddl: String = triaged.steps.iter().map(|s| s.sql.as_str()).collect();
    let from = plan.deployed.as_ref().map(|a| a.version.as_str());
    let (outcome, phase, note) = match execute(pool, &triaged.steps).await {
        Ok(executed) => (Ok(executed), migrate::phase::APPLIED, String::new()),
        Err(failure) => {
            let phase = failure.phase();
            let note = failure.to_string();
            (Err(failure), phase, note)
        }
    };
    // A step with backfills (10b) has only expanded here: the database
    // still holds the version before it until each backfill verifies and
    // its `NOT NULL` lands, so the record names that version, and the stale
    // check of a run again finds the step still to finish.
    let expanded_only = !triaged.backfills.is_empty();
    let note = if expanded_only && note.is_empty() {
        format!(
            "expand of {}; {} backfill(s) to run before it is recorded",
            plan.program.version,
            triaged.backfills.len()
        )
    } else {
        note
    };
    let recorded = record(
        pool,
        &Record {
            kind: migrate::kind::ADDITIVE,
            from,
            to: match (expanded_only, from) {
                (true, Some(f)) => f,
                _ => &plan.program.version,
            },
            actor,
            op,
            changes: &changes,
            ddl: &ddl,
            phase,
            note: &note,
        },
    )
    .await;
    match outcome {
        Ok(executed) => Ok(Applied::Additive {
            steps: triaged.steps,
            executed,
            recorded,
            backfills: triaged.backfills,
            after: triaged.after,
        }),
        Err(failure) => Err(ApplyRefusal::ExecFailed(Box::new(ExecFailed {
            steps: triaged.steps,
            failure,
            recorded,
        }))),
    }
}

impl ApplyRefusal {
    /// The greppable class, on `apply_op::ApplyRefused::class`'s
    /// precedent and for its reason: an operator reading a per-target
    /// summary needs one word per target that they can search for, and a
    /// `Debug` dump of a rich enum is not that. This is the lower-level
    /// refusal; the wire-facing one is `apply_op`'s.
    pub fn class(&self) -> &'static str {
        match self {
            ApplyRefusal::Ghost { .. } => "registry_over_no_tables",
            ApplyRefusal::Plan => "plan_refused",
            ApplyRefusal::ServingDrifted { .. } => "serving_schema_drifted",
            ApplyRefusal::NotApplied(_) => "not_class_a",
            ApplyRefusal::CreateFailed(_) => "create_failed",
            ApplyRefusal::ExecFailed(_) => "execute_failed",
            ApplyRefusal::Internal(_) => "internal",
            ApplyRefusal::VersionTaken(_) => "version_taken",
        }
    }
}
