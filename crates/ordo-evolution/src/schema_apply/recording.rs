use super::execution::{execute, ExecFailure, Executed};
use super::fail::{store_in, SchemaFail};
use super::now_ms;
use super::state::{schema_state, SchemaState};
use super::statement::Step;
use super::steps::{BackfillStep, Held};
use ordo_exec::migrate;
use ordo_exec::SecurityLogTx;
use ordo_exec::{Pool, PoolError};
use ordo_schema::Schema;

// ── the record ──────────────────────────────────────────────────────────

/// What one `$migrations` row and its event say.
pub struct Record<'a> {
    pub kind: &'a str,
    pub from: Option<&'a str>,
    pub to: &'a str,
    pub actor: &'a str,
    /// What the caller was: `ordo apply`, `std.deployment.evolve`, or the
    /// platform op that 18l adds.
    pub op: &'a str,
    pub changes: &'a str,
    pub ddl: &'a str,
    pub phase: &'a str,
    pub note: &'a str,
}

/// Write the `$migrations` row and its deployment-scoped security event.
/// Returns the row's `seq` and a one-line note about the event.
///
/// The event is recorded the way `ordo keys` records a custody action:
/// observed into a throwaway recorder, drained, appended in one
/// transaction. `space: None` routes it to `Scope::Deployment`, because
/// one set of tables holds every space and a schema change is nobody's
/// tenant record (§7.1). The row is written on its own connection, never
/// inside the DDL transaction, so a failed apply still leaves a row
/// saying it failed.
pub async fn record(pool: &Pool, r: &Record<'_>) -> Result<(i64, String), SchemaFail> {
    migrate::ensure_migrations_table(pool)
        .await
        .map_err(|e| store_in("$migrations", e))?;
    let seq = migrate::record_migration(
        pool,
        &migrate::MigrationRecord {
            seq: 0,
            kind: r.kind.into(),
            from_version: r.from.map(str::to_string),
            to_version: r.to.into(),
            actor: r.actor.into(),
            at: now_ms(),
            changes: r.changes.into(),
            ddl: r.ddl.into(),
            phase: r.phase.into(),
            note: r.note.into(),
        },
    )
    .await
    .map_err(|e| store_in("$migrations", e))?;

    let recorder = ordo_secevent::Recorder::default();
    recorder.observe(
        ordo_secevent::Observation {
            space: None,
            subject: ordo_secevent::Subject::member(r.actor),
            op: r.op.into(),
            kind: ordo_secevent::EventKind::SchemaMigration {
                migration: format!("{seq}"),
                phase: r.phase.into(),
            },
            at: ordo_commandlog::Timestamp(now_ms()),
            correlation: ordo_secevent::correlation::adopt(&format!("mig_{seq}")),
        },
        ordo_secevent::Relationship::None,
    );
    let entries = recorder.drain_all(ordo_commandlog::Timestamp(now_ms()));
    let event = match pool.begin().await {
        Err(e) => format!("event NOT RECORDED ({e}); the apply still happened"),
        Ok(tx) => match tx.append_security_entries(&entries).await {
            Err(err) => format!("event NOT RECORDED ({err}); the apply still happened"),
            Ok(_) => match tx.commit().await {
                Ok(()) => "event recorded on the deployment stream".into(),
                Err(e) => format!("event NOT RECORDED ({e}); the apply still happened"),
            },
        },
    };
    Ok((seq, event))
}

// ── finishing a step ────────────────────────────────────────────────────

impl ExecFailure {
    /// The `$migrations` phase this failure is recorded under.
    pub fn phase(&self) -> &'static str {
        match self {
            // A lock that never came: every attempt rolled back, and
            // an index attempt dropped what it had started, so the
            // database is as it was.
            ExecFailure::Transaction { .. } | ExecFailure::LockTimeout { .. } => {
                migrate::phase::FAILED
            }
            // The transaction committed; the constraint was dropped
            // again, so the table holds the other changes and nothing
            // of it.
            ExecFailure::Validate { .. } => migrate::phase::VALIDATE_FAILED,
            ExecFailure::Index { .. } => migrate::phase::INDEX_INVALID,
        }
    }
}

/// Who sent a set of steps outside an apply, and what they were for. It is
/// what the `$migrations` row says when they fail.
pub struct Sent<'a> {
    pub actor: &'a str,
    pub op: &'a str,
    /// One line: `end of step 0.1.0 → 0.2.0`.
    pub what: &'a str,
}

/// [`execute`], and a `$migrations` row when it fails. An apply writes its
/// own row ([`apply_planned`](super::apply_planned)); every other sender of steps calls this, so
/// a failure of theirs is on the record too.
///
/// The row's version is the one the database already records: a failed
/// send never moves it, whatever the phase.
pub async fn execute_recorded(
    pool: &Pool,
    steps: &[Step],
    sent: &Sent<'_>,
) -> Result<Executed, ExecFailure> {
    let failure = match execute(pool, steps).await {
        Ok(done) => return Ok(done),
        Err(f) => f,
    };
    // With no recorded version there is nothing a row could keep in place,
    // and a row would give the database one. The failure is returned alone.
    if let Ok(ordo_exec::spacedb::TargetVersion::At(at)) =
        ordo_exec::spacedb::recorded_version(pool).await
    {
        let ddl: String = steps.iter().map(|s| s.sql.as_str()).collect();
        // The failure is what the caller is told. A row that could not be
        // written does not replace it.
        let _ = record(
            pool,
            &Record {
                kind: migrate::kind::ADDITIVE,
                from: Some(&at),
                to: &at,
                actor: sent.actor,
                op: sent.op,
                changes: sent.what,
                ddl: &ddl,
                phase: failure.phase(),
                note: &failure.to_string(),
            },
        )
        .await;
    }
    Err(failure)
}

/// **The rows checked against what a step held**, before the uniques and
/// checks land: one that would not land refuses, naming it and the first
/// rows that break it, `space/id`, with `fix`. Nothing lands then. A
/// database that could not be asked is [`SchemaFail::Store`], its class kept.
pub async fn check_held(pool: &Pool, held: &[Held], to: &str, fix: &str) -> Result<(), SchemaFail> {
    for h in held {
        let rows = h.breaking(pool, 5).await?;
        if rows.is_empty() {
            continue;
        }
        let (rule, asks) = h.rule(to);
        return Err(SchemaFail::Refused(format!(
            "`{}` {rule} ({asks}), and it cannot land: {} break{} it: {}. Nothing \
             landed. Change those rows, then {fix}",
            h.entity,
            if rows.len() >= 5 {
                "these rows and maybe more".to_string()
            } else if rows.len() == 1 {
                "1 row".to_string()
            } else {
                format!("{} rows", rows.len())
            },
            if rows.len() == 1 { "s" } else { "" },
            rows.join(", "),
        )));
    }
    Ok(())
}

/// **A held check leaves `$held`** once it has landed. Nothing when none
/// was recorded.
pub(super) async fn forget_held(pool: &Pool, held: &[Held]) -> Result<(), PoolError> {
    for h in held {
        match pool
            .rows(&format!(
                "DELETE FROM \"$held\" WHERE \"entity\" = {} AND \"name\" = {}",
                ordo_exec::sql_lit(&h.entity),
                ordo_exec::sql_lit(&h.name)
            ))
            .await
        {
            Ok(_) => {}
            Err(e) if e.is_missing_table() => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// **A fill's record leaves `$fills`** once its `NOT NULL` has landed.
/// Nothing when none was recorded. A field required again (B5) is no longer
/// one a version made optional (B6), so that record leaves `$held` too.
pub(super) async fn forget_fills(pool: &Pool, fills: &[BackfillStep]) -> Result<(), PoolError> {
    for b in fills.iter().filter(|b| b.code == "B5") {
        match pool
            .rows(&super::relax::forget_sql(&b.entity, &b.column))
            .await
        {
            Ok(_) => {}
            Err(e) if e.is_missing_table() => break,
            Err(e) => return Err(e),
        }
    }
    for b in fills.iter().filter(|b| b.code != "B4") {
        match pool
            .rows(&format!(
                "DELETE FROM \"$fills\" WHERE \"entity\" = {} AND \"field\" = {}",
                ordo_exec::sql_lit(&b.entity),
                ordo_exec::sql_lit(&b.field)
            ))
            .await
        {
            Ok(_) => {}
            Err(e) if e.is_missing_table() => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// What a step's end lands, for [`land_step`].
pub struct Landing<'a> {
    /// The uniques and checks the step held to its end.
    pub held: &'a [Held],
    /// The statements kept for the end: each `NOT NULL`, each held
    /// constraint, each drop.
    pub after: &'a [Step],
    /// The fills whose `NOT NULL` lands here.
    pub fills: &'a [BackfillStep],
    /// The version the step leads to.
    pub to: &'a str,
    /// What to do after changing the rows that break a held constraint.
    pub fix: &'a str,
    pub sent: Sent<'a>,
}

/// Why a step's end did not land.
#[derive(Debug, Clone)]
pub enum NotLanded {
    /// Rows break a unique or a check the step held, or the database could
    /// not be asked which rows do ([`SchemaFail::Store`]). Nothing landed.
    HeldBroken(SchemaFail),
    /// The statements failed. `$migrations` holds a row saying so.
    ExecFailed(ExecFailure),
    /// The statements landed, and a record of the step could not be
    /// cleared. Running the end again clears it.
    Internal(String),
}

impl NotLanded {
    /// The greppable class, the one both callers always reported.
    pub fn class(&self) -> &'static str {
        match self {
            NotLanded::HeldBroken(_) => "held_constraint_broken",
            NotLanded::ExecFailed(_) => "execute_failed",
            NotLanded::Internal(_) => "internal",
        }
    }

    /// Asking again may succeed with nothing changed.
    pub fn transient(&self) -> bool {
        match self {
            NotLanded::Internal(_) => true,
            NotLanded::HeldBroken(f) => f.store().is_some_and(|f| f.is_busy()),
            NotLanded::ExecFailed(_) => false,
        }
    }
}

impl std::fmt::Display for NotLanded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotLanded::HeldBroken(why) => write!(f, "{why}"),
            NotLanded::Internal(why) => f.write_str(why),
            NotLanded::ExecFailed(failure) => write!(f, "{failure}"),
        }
    }
}

/// **Land a step's end on one database.** The one way a step finishes,
/// for a step run there (`ordo evolve --run`) and for the close of a
/// dual-write move's soak:
///
/// 1. the rows are checked against each held unique and check;
/// 2. the end's statements are sent, and a failure is recorded;
/// 3. each fill and each held check leaves its record, having landed.
///
/// It does not record the version: the caller has its own leavings to
/// record first, then calls [`record_step`].
pub async fn land_step(pool: &Pool, l: &Landing<'_>) -> Result<(), NotLanded> {
    check_held(pool, l.held, l.to, l.fix)
        .await
        .map_err(NotLanded::HeldBroken)?;
    if !l.after.is_empty() {
        execute_recorded(pool, l.after, &l.sent)
            .await
            .map_err(NotLanded::ExecFailed)?;
    }
    forget_fills(pool, l.fills)
        .await
        .map_err(|e| NotLanded::Internal(format!("$fills: {e}")))?;
    forget_held(pool, l.held)
        .await
        .map_err(|e| NotLanded::Internal(format!("$held: {e}")))?;
    Ok(())
}

/// Why a finished step was not recorded.
#[derive(Debug, Clone)]
pub enum NotRecorded {
    /// The database does not hold the version the step leads to.
    StillBehind(SchemaState),
    Internal(String),
}

/// **Record that a database holds `to`**, once a step's end has landed.
/// What was applied is checked, not assumed: the database is read against
/// `schema` first, and one that lacks part of it is refused. Nothing is
/// written when the database already records `to`.
pub async fn record_step(
    pool: &Pool,
    schema: &Schema,
    from: &str,
    to: &str,
    sent: &Sent<'_>,
) -> Result<(), NotRecorded> {
    match schema_state(pool, schema).await {
        Ok(SchemaState::Matches { .. }) => {}
        Ok(other) => return Err(NotRecorded::StillBehind(other)),
        Err(e) => return Err(NotRecorded::Internal(e.to_string())),
    }
    match ordo_exec::spacedb::recorded_version(pool).await {
        Ok(ordo_exec::spacedb::TargetVersion::At(v)) if v == to => return Ok(()),
        Ok(_) => {}
        Err(e) => return Err(NotRecorded::Internal(e.to_string())),
    }
    record(
        pool,
        &Record {
            kind: migrate::kind::VERSION,
            from: Some(from),
            to,
            actor: sent.actor,
            op: sent.op,
            changes: sent.what,
            ddl: "",
            phase: migrate::phase::APPLIED,
            note: "",
        },
    )
    .await
    .map(|_| ())
    .map_err(|e| NotRecorded::Internal(e.to_string()))
}
