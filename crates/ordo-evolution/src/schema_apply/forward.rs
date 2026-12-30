use super::applying::{apply, apply_planned, without_drops, Applied, ApplyRefusal};
use super::choices::Choices;
use super::fail::{store_in, SchemaFail};
use super::naming::{recompile, record_orphans};
use super::planning::{plan_with, Plan};
use super::program::Program;
use super::recording::{record, Record};
use super::seal::{as_kept, kept_indexes_due};
use super::state::SchemaState;
use ordo_exec::migrate;
use ordo_exec::Pool;
use ordo_schema::diff::PlacesChoice;

// ── bringing one tenant's database to the serving version ───────────────

/// What bringing one database to the serving version did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Forward {
    /// The database already records this version. Nothing was written.
    Current,
    /// The database now records this version. `statements` is how many DDL
    /// steps ran to get there: none when it already held everything and only
    /// its record moved, which is what a program that stopped declaring a
    /// field asks of it.
    Advanced { statements: usize },
}

/// Why a database was not brought to the serving version.
#[derive(Debug, Clone)]
pub struct ForwardRefused {
    /// The greppable class: `plan_refused`, `not_class_a`, `unreachable`.
    pub class: &'static str,
    /// What was refused and why, for `/health/ready`, the log and the
    /// apply's report. Never shown to the person calling the tenant.
    pub why: String,
    /// The database could not be asked, or an error came back that says
    /// nothing about the change. Asking again may succeed. A refusal by name
    /// (`not_class_a`, a non-empty probe) says the same thing every time.
    pub transient: bool,
}

impl std::fmt::Display for ForwardRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.why)
    }
}

pub(super) fn forward_refusal(r: ApplyRefusal, plan: &Plan) -> ForwardRefused {
    let (class, why, transient) = match r {
        ApplyRefusal::Ghost { serving } => (
            "registry_over_no_tables",
            format!("the registry says {serving} is serving and none of its tables exist"),
            false,
        ),
        ApplyRefusal::Plan => (
            "plan_refused",
            plan.refusals.join("; "),
            plan.assessed
                .iter()
                .flat_map(|a| a.refused.iter())
                .any(|r| r.starts_with("probe_unavailable")),
        ),
        ApplyRefusal::ServingDrifted { serving, drift } => (
            "serving_schema_drifted",
            format!(
                "the database lacks {} thing(s) version {serving} declares",
                drift.len()
            ),
            false,
        ),
        ApplyRefusal::NotApplied(t) => (
            "not_class_a",
            t.refused
                .iter()
                .map(|r| format!("{} ({}): {}", r.class, r.change, r.why))
                .collect::<Vec<_>>()
                .join("; "),
            false,
        ),
        ApplyRefusal::CreateFailed(e) => ("create_failed", e.to_string(), true),
        ApplyRefusal::ExecFailed(f) => ("execute_failed", f.failure.to_string(), false),
        ApplyRefusal::Internal(e) => ("internal", e.to_string(), true),
        ApplyRefusal::VersionTaken(e) => ("version_taken", e, false),
    };
    ForwardRefused {
        class,
        why,
        transient,
    }
}

/// **Bring one database, a tenant's, to the version this deployment
/// serves.**
///
/// The same plan and triage the deployment's own apply uses, so a safe
/// additive change lands and anything else is refused by name with nothing
/// sent. Two things differ from [`apply`], and both come from a tenant's
/// database holding no registry to compare against:
///
/// - **A field the program stopped declaring is left where it is.** That is
///   what the deployment's own database does with a drop
///   ([`SchemaState::Matches`]'s `pending`: the gate tolerates the extra
///   column and the contract phase that removes it is not built), so a
///   tenant is treated the same way. Nothing here deletes a column.
/// - **The version is recorded when there was nothing to run.** Without it a
///   database that already holds everything would keep saying it is at the
///   old version and stay closed for ever. It is written only after the live
///   schema is checked to hold everything the version declares.
///
/// A database already at the version is answered without a write, so the
/// walk can be repeated freely.
pub async fn bring_forward(
    pool: &Pool,
    program: &Program,
    actor: &str,
    op: &str,
) -> Result<Forward, ForwardRefused> {
    bring_forward_from(pool, None, program, actor, op).await
}

/// [`bring_forward`], reading what a tenant's database cannot say from the
/// deployment's own (`registry`): the program its stored amounts were
/// written under (the artifact of the version it records), and the places
/// choices stated when the deployment's own database made the same change
/// (`$places`). Without `registry`, a change of places on a tenant's money
/// field is invisible, which is what 25aa found.
pub async fn bring_forward_from(
    pool: &Pool,
    registry: Option<&Pool>,
    program: &Program,
    actor: &str,
    op: &str,
) -> Result<Forward, ForwardRefused> {
    let internal = |e: String| ForwardRefused {
        class: "internal",
        why: e,
        transient: true,
    };
    let before = match ordo_exec::spacedb::recorded_version(pool).await {
        Ok(ordo_exec::spacedb::TargetVersion::At(v)) if v == program.version => {
            return Ok(Forward::Current)
        }
        Ok(ordo_exec::spacedb::TargetVersion::At(v)) => Some(v),
        Ok(ordo_exec::spacedb::TargetVersion::Unknown) => None,
        Err(e) => return Err(internal(e.to_string())),
    };
    let (written, choices) = match registry {
        None => (None, Choices::default()),
        Some(registry) => {
            let written = match &before {
                Some(v) => crate::versions::Versions::on(registry)
                    .get(v)
                    .await
                    .ok()
                    .flatten()
                    .as_ref()
                    .and_then(recompile),
                None => None,
            };
            let stated = migrate::stated_places(registry)
                .await
                .map_err(|e| internal(e.to_string()))?;
            let mut choices = Choices::default();
            for e in &program.schema.entities {
                for f in e.declared() {
                    let Some((_, places)) = ordo_schema::diff::declared_places(f) else {
                        continue;
                    };
                    let key = (e.name.clone(), f.name.clone(), places);
                    if let Some(c) = stated.get(&key).and_then(|c| PlacesChoice::parse(c)) {
                        choices.places.insert((e.name.clone(), f.name.clone()), c);
                    }
                }
            }
            (written, choices)
        }
    };
    // **Back across B10, or forward again** (increment 13): a blind index
    // this database keeps under the normalization `program` declares is
    // whole, so the change of `normalize` needs no reindex. The diff reads
    // it as declared already; the node trades the index in before it
    // serves the tenant on `program` ([`restore_kept_indexes`]), under the
    // epoch of the pin that follows, so nothing written before the pin
    // moves reads or writes the other one.
    let written = match written {
        Some(w) => {
            let kept = kept_indexes_due(pool, &program.schema)
                .await
                .map_err(|e| internal(e.to_string()))?;
            Some(as_kept(&w, &program.schema, &kept))
        }
        None => None,
    };
    let plan = self::plan_with(pool, program, &choices, written.as_ref())
        .await
        .map_err(|e| internal(e.to_string()))?;
    // A drop is left pending here as on the deployment's own database.
    let mut plan = without_drops(&plan).into_owned();
    // **Back over a field a later version made optional** (B6): refused
    // while a row here holds no value, naming the rows' tenant and the fix.
    // With none, the version is what the database holds already.
    if let Some(registry) = registry {
        let stored = |e: ordo_fault::StoreFault| internal(e.to_string());
        let asked: Vec<_> = plan
            .changes()
            .filter(|c| plan.live.gave_up(c))
            .cloned()
            .collect();
        let left = super::still_missing(pool, registry, &program.version, None, asked.clone())
            .await
            .map_err(stored)?;
        if left.is_empty() {
            plan.assessed.retain(|a| !asked.contains(&a.change));
        } else {
            let rows = super::no_value_in(pool, &program.version, &program.schema, None)
                .await
                .map_err(stored)?;
            if !rows.is_empty() {
                return Err(ForwardRefused {
                    class: "rows_without_a_value",
                    why: rows
                        .iter()
                        .map(|r| r.to_string())
                        .collect::<Vec<_>>()
                        .join("; "),
                    transient: false,
                });
            }
        }
    }
    let statements = match apply_planned(pool, &plan, actor, op).await {
        Ok(Applied::Additive { steps, .. }) => steps.len(),
        Ok(Applied::Created(c)) => c.tables,
        Ok(Applied::Nothing) => 0,
        Err(r) => return Err(forward_refusal(r, &plan)),
    };
    // What was just applied is checked rather than assumed, because the
    // record written below says the database holds this version.
    match super::state_of(
        pool,
        registry.unwrap_or(pool),
        &program.version,
        None,
        &program.schema,
    )
    .await
    {
        Ok(SchemaState::Matches { .. }) => {}
        Ok(other) => {
            return Err(ForwardRefused {
                class: "still_behind",
                why: format!(
                    "the database still lacks part of this version after the apply: {other:?}"
                ),
                transient: false,
            })
        }
        Err(e) => return Err(internal(e.to_string())),
    }
    match ordo_exec::spacedb::recorded_version(pool).await {
        Ok(ordo_exec::spacedb::TargetVersion::At(v)) if v == program.version => {}
        Ok(_) => {
            record(
                pool,
                &Record {
                    kind: migrate::kind::VERSION,
                    from: before.as_deref(),
                    to: &program.version,
                    actor,
                    op,
                    changes: "no change to run: this database already held everything \
                              this version declares",
                    ddl: "",
                    phase: migrate::phase::APPLIED,
                    note: "",
                },
            )
            .await
            .map_err(|e| internal(e.to_string()))?;
        }
        Err(e) => return Err(internal(e.to_string())),
    }
    // What the version left behind here (§2.7). Read against the version
    // this database held, when the deployment's own database could say it.
    if let Some(prior) = &written {
        record_orphans(pool, prior, program, before.as_deref(), actor)
            .await
            .map_err(|e| internal(e.to_string()))?;
    }
    Ok(Forward::Advanced { statements })
}

/// Record that the deployment's own database is at this version when it
/// already held everything the program declares and no row says so.
///
/// The control database's half of [`bring_forward`]'s second rule. A program
/// that only stops declaring a field applies no DDL, so no `$migrations` row
/// moves, and a space routed to this database would read as behind the
/// serving version for ever.
pub async fn record_version_if_behind(
    pool: &Pool,
    program: &Program,
    actor: &str,
    op: &str,
) -> Result<bool, SchemaFail> {
    let before = match ordo_exec::spacedb::recorded_version(pool).await? {
        ordo_exec::spacedb::TargetVersion::At(v) if v == program.version => return Ok(false),
        ordo_exec::spacedb::TargetVersion::At(v) => Some(v),
        // Version unknown is not behind, and is not written over: a row
        // written now would be a guess about tables some earlier artifact
        // made.
        ordo_exec::spacedb::TargetVersion::Unknown => return Ok(false),
    };
    record(
        pool,
        &Record {
            kind: migrate::kind::VERSION,
            from: before.as_deref(),
            to: &program.version,
            actor,
            op,
            changes: "no change to run: this database already held everything this version \
                      declares",
            ddl: "",
            phase: migrate::phase::APPLIED,
            note: "",
        },
    )
    .await
    .map(|_| true)
}

// ── every target, not just the one we were handed (18d T7, R-S3) ────────

/// One target's outcome from an [`apply_everywhere`] walk.
#[derive(Debug)]
pub struct TargetApply {
    /// Where it is, as [`ordo_exec::route::Target::label`] renders it:
    /// `default`, or `host:port/db`. Never a credential.
    pub label: String,
    /// Whether this database took the program. A target that could not be
    /// **reached** lands here too, as a refusal rather than an absence,
    /// for the reason `targets()` names an unreachable target rather than
    /// leaving it out: a target silently missing from an apply is a tenant
    /// whose database is a version behind and nobody knows.
    pub outcome: Result<Applied, ApplyRefusal>,
    /// **What this target's own `$migrations` said after the apply**, which
    /// is what the fleet view caches (R-S2).
    ///
    /// Read from the target rather than assumed to be the program's
    /// version, because R-S2 makes the target's row the authority and the
    /// control database's row a copy of it. Asserting the program's version
    /// here would make `$fleet` a second claim about the target rather than
    /// a cache of the target's own, and the two could then disagree with
    /// nothing to arbitrate them.
    ///
    /// `None` for a target that was not reached, or whose row could not be
    /// read: the fleet view records observations and there was none.
    pub confirmed: Option<String>,
}

/// What an apply across every database did.
#[derive(Debug)]
pub struct Everywhere {
    /// Per target, **in the order they were applied**: every attached
    /// target first, then the control database.
    pub applied: Vec<TargetApply>,
}

impl Everywhere {
    /// Did every target take it?
    ///
    /// **This is what the activation is gated on** (R-S3). `$artifacts`
    /// and `$activations` are deployment-wide, so a program activated
    /// while one target is behind is a program whose tables that tenant's
    /// database does not have, and every request in that tenant fails per
    /// statement, late, and differently each time.
    pub fn all_succeeded(&self) -> bool {
        self.applied.iter().all(|t| t.outcome.is_ok())
    }

    /// The targets that did not take it, for the caller that has to say so.
    pub fn failures(&self) -> Vec<&TargetApply> {
        self.applied.iter().filter(|t| t.outcome.is_err()).collect()
    }

    /// One line per target, for the operator surface and the event.
    pub fn summary(&self) -> String {
        self.applied
            .iter()
            .map(|t| match &t.outcome {
                Ok(a) => format!("{}: {}", t.label, applied_word(a)),
                Err(e) => format!("{}: refused ({})", t.label, e.class()),
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
}

pub(super) fn applied_word(a: &Applied) -> &'static str {
    match a {
        Applied::Created(_) => "created",
        Applied::Nothing => "already held it",
        Applied::Additive { .. } => "applied",
    }
}

/// **Apply a program to every database this deployment serves from**, in
/// the order R-S3 requires.
///
/// # The order, and why the control database is last
///
/// `PoolResolver::targets` lists the default **first**, which is the right
/// order for a reader and the wrong one for an apply. The control database
/// holds `$artifacts`, `$activations` and the fleet's own record, so
/// applying it first would mean the database that records the fleet's
/// state is ahead of the fleet for the duration of the walk. If the
/// process died in that window, recovery would read a control database
/// claiming a version that some tenant's database had never received.
/// Attached targets first, control last, so the record is never ahead of
/// the thing it records.
///
/// The default is identified by its label, which is the contract
/// [`ordo_exec::route::Target`] states in its own doc. A resolver that
/// emits no target by that name is applied in the order it gave, because
/// the alternative is guessing which of its databases is the control one.
///
/// # What a failure does, and does not do
///
/// Nothing is rolled back, and nothing can be: no transaction spans N+1
/// databases, which is the fact this whole design is arranged around. So
/// a target that refuses leaves the targets before it holding the new
/// schema, and the caller's remedy is that **the activation does not
/// land** ([`Everywhere::all_succeeded`]). A deployment in that state is
/// serving the old program against databases that have the new schema,
/// which every class-A change tolerates by construction: additive
/// statements leave the old program's reads working.
///
/// The walk continues past a failure rather than stopping at it. An
/// operator repairing this needs to know whether one target is broken or
/// all of them, and a walk that stopped at the first would make them find
/// that out one deploy at a time.
/// One tenant database's outcome from [`apply_everywhere_except_default`].
#[derive(Debug)]
pub struct TenantApply {
    /// Where it is: `host:port/db`. Never a credential.
    pub label: String,
    pub outcome: Result<Forward, ForwardRefused>,
    /// What the target's own `$migrations` said after the walk (R-S2).
    /// `None` for a target that was not reached or would not answer.
    pub confirmed: Option<String>,
}

/// What the walk over the tenant databases did.
#[derive(Debug, Default)]
pub struct Forwarded {
    pub applied: Vec<TenantApply>,
}

impl Forwarded {
    /// The databases that were not brought forward.
    pub fn failures(&self) -> Vec<&TenantApply> {
        self.applied.iter().filter(|t| t.outcome.is_err()).collect()
    }

    /// The databases that were behind and now are not.
    pub fn advanced(&self) -> usize {
        self.applied
            .iter()
            .filter(|t| matches!(t.outcome, Ok(Forward::Advanced { .. })))
            .count()
    }

    /// The databases that were already at the version.
    pub fn current(&self) -> usize {
        self.applied
            .iter()
            .filter(|t| matches!(t.outcome, Ok(Forward::Current)))
            .count()
    }

    /// Did any database fail in a way that asking again may fix?
    pub fn any_transient(&self) -> bool {
        self.applied
            .iter()
            .any(|t| matches!(&t.outcome, Err(r) if r.transient))
    }
}

/// Bring one target forward, bounded, and read back what it says it is at.
///
/// One database gets `evolve.forward_timeout_secs` before the walk leaves
/// it and moves on; what it did not finish is retried by the catch-up
/// (`crate::tenant_forward`). A walk works on
/// `evolve.forward_concurrency` databases at once, so a slow one holds one
/// of these, not the walk ([`crate::evolve_settings`]).
pub async fn forward_target(
    target: ordo_exec::route::Target,
    registry: &Pool,
    program: &Program,
    actor: &str,
    op: &str,
) -> TenantApply {
    let outcome = match &target.pool {
        Ok(pool) => {
            let settings = crate::evolve_settings::EvolveSettings::current();
            match tokio::time::timeout(
                settings.forward_timeout(),
                bring_forward_from(pool, Some(registry), program, actor, op),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => Err(ForwardRefused {
                    class: "timed_out",
                    why: format!(
                        "no answer within {}s, so the walk moved on; it is retried. A database \
                         that needs longer: `ordo versions set {} <secs> --reason \"...\"`",
                        settings.forward_timeout_secs,
                        crate::evolve_settings::FORWARD_TIMEOUT_SETTING,
                    ),
                    transient: true,
                }),
            }
        }
        Err(why) => Err(ForwardRefused {
            class: "unreachable",
            why: format!("target `{}` could not be reached: {why}", target.label),
            transient: true,
        }),
    };
    let confirmed = match (&target.pool, outcome.is_ok()) {
        (Ok(pool), true) => match ordo_exec::spacedb::recorded_version(pool).await {
            Ok(ordo_exec::spacedb::TargetVersion::At(v)) => Some(v),
            Ok(ordo_exec::spacedb::TargetVersion::Unknown) => {
                Some(ordo_exec::fleet::UNKNOWN.to_string())
            }
            Err(_) => None,
        },
        _ => None,
    };
    TenantApply {
        label: target.label,
        outcome,
        confirmed,
    }
}

/// **Every target except the control database**, for the caller that has
/// already applied to it.
///
/// `apply_op::sequence` applies the deployment's own database through the
/// schema step, because that is where `$artifacts` and `$activations`
/// live and it has to be reachable before anything else is attempted.
/// This brings the rest to the same version ([`bring_forward`]), a few at a
/// time, each bounded, so one slow or unreachable database costs the walk
/// its own timeout and nothing else. The outcome per database is the
/// answer; nothing is rolled back and nothing here decides whether the
/// activation lands.
///
/// Separate from [`apply_everywhere`] rather than a flag on it: applying
/// the control database twice would write a second `$migrations` row for
/// one apply.
pub async fn apply_everywhere_except_default(
    resolver: &dyn ordo_exec::route::PoolResolver,
    // The deployment's own database: where a tenant's database finds the
    // artifact of the version it records and the places choices stated
    // there ([`bring_forward_from`]).
    registry: &Pool,
    program: &Program,
    actor: &str,
    op: &str,
    // **Proof the caller holds the apply lock** (18d R-S5), not a thing
    // this function uses. A parameter rather than something taken here,
    // for a reason the type then enforces: `ChangeLock` is
    // `pg_advisory_xact_lock` on a dedicated connection, so taking it
    // inside a caller that already holds it would block on itself.
    _lock: &crate::change_lock::ChangeLock,
) -> Result<Forwarded, SchemaFail> {
    use futures::StreamExt;
    let targets = resolver
        .targets()
        .await
        .map_err(|e| store_in("could not list the deployment's databases", e))?;
    let applied = futures::stream::iter(
        targets
            .into_iter()
            .filter(|t| t.label != ordo_exec::route::DEFAULT_LABEL),
    )
    .map(|t| forward_target(t, registry, program, actor, op))
    .buffer_unordered(crate::evolve_settings::EvolveSettings::current().forward_concurrency)
    .collect::<Vec<_>>()
    .await;
    Ok(Forwarded { applied })
}

pub async fn apply_everywhere(
    resolver: &dyn ordo_exec::route::PoolResolver,
    program: &Program,
    actor: &str,
    op: &str,
    // **Proof the caller holds the apply lock** (18d R-S5), not a thing
    // this function uses. A parameter rather than something taken here,
    // for a reason the type then enforces: `ChangeLock` is
    // `pg_advisory_xact_lock` on a dedicated connection, so taking it
    // inside a caller that already holds it would block on itself. And
    // `DeploymentOps::sequence` must hold it wider than this walk — across the
    // activation too — so it could not live in here even if it were
    // re-entrant. As an argument, no caller can forget it.
    _lock: &crate::change_lock::ChangeLock,
) -> Result<Everywhere, SchemaFail> {
    let targets = resolver
        .targets()
        .await
        .map_err(|e| store_in("could not list the deployment's databases", e))?;

    // Attached first, control last. Stable within each group, so the order
    // is the resolver's beyond the one move this makes.
    let (control, attached): (Vec<_>, Vec<_>) =
        targets.into_iter().partition(|t| t.label == "default");
    let ordered: Vec<ordo_exec::route::Target> = attached.into_iter().chain(control).collect();

    let mut applied = Vec::with_capacity(ordered.len());
    for target in ordered {
        let outcome = match &target.pool {
            // Reached: the ordinary per-target sequence, unchanged. Each
            // target writes its own `$migrations` row, because that row
            // describes that database's shape (R-S2).
            Ok(pool) => self::apply(pool, program, actor, op).await.1,
            // Not reached. An outcome, not a panic.
            Err(why) => Err(ApplyRefusal::Internal(
                format!("target `{}` could not be reached: {why}", target.label).into(),
            )),
        };
        // Observed after the apply, from the target itself. Failure to read
        // it is not a failure of the apply: the DDL either landed or it did
        // not, and that is `outcome`'s business.
        let confirmed = match (&target.pool, outcome.is_ok()) {
            (Ok(pool), true) => match ordo_exec::spacedb::recorded_version(pool).await {
                Ok(ordo_exec::spacedb::TargetVersion::At(v)) => Some(v),
                Ok(ordo_exec::spacedb::TargetVersion::Unknown) => {
                    Some(ordo_exec::fleet::UNKNOWN.to_string())
                }
                Err(_) => None,
            },
            _ => None,
        };
        applied.push(TargetApply {
            label: target.label,
            outcome,
            confirmed,
        });
    }
    Ok(Everywhere { applied })
}
