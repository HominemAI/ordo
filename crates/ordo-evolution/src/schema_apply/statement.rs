use ordo_schema::diff::Change;

// ── the additive apply ──────────────────────────────────────────────────

/// Where a statement runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    /// `CREATE TABLE`, first, so everything after may reference it.
    Table,
    /// `ALTER TABLE … ADD`: columns and constraints, in the same
    /// transaction as the tables. A constraint onto a table that exists
    /// is added `NOT VALID` here and validated in [`Phase::Validate`].
    Alter,
    /// `ALTER TABLE … VALIDATE CONSTRAINT`: after the transaction commits,
    /// one statement on its own, so the rows are scanned under a lock that
    /// lets writes continue instead of the `ACCESS EXCLUSIVE` the
    /// transaction held.
    Validate,
    /// `CREATE INDEX CONCURRENTLY`: after the transaction commits, one
    /// statement at a time, because it cannot run inside one.
    ConcurrentIndex,
}

/// One statement the apply will send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub code: &'static str,
    pub phase: Phase,
    pub sql: String,
    /// The index a `ConcurrentIndex` step creates, read back for validity.
    pub index: Option<String>,
    /// The constraint a `Validate` step validates, dropped again when the
    /// validation fails ([`ExecFailure::Validate`](super::ExecFailure::Validate)).
    pub constraint: Option<String>,
    /// The table the statement takes its lock on, named when the lock
    /// cannot be had ([`ExecFailure::LockTimeout`](super::ExecFailure::LockTimeout)).
    pub table: String,
}

/// A change this increment does not apply, and what a caller can do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub change: Change,
    /// A greppable class: `plan_refused`, `not_class_a`, `artifact_first`,
    /// `blind_index_backfill_required`, `constraint_over_existing_rows`.
    pub class: &'static str,
    pub why: String,
    /// The statement this increment would have sent, for an operator who
    /// has read the probe to run by hand. `None` when hand SQL would be
    /// guessing at a transform.
    pub run: Option<String>,
}

/// The two steps a foreign key, an enum pin or a check takes onto a table
/// that exists (§3.7): `ADD CONSTRAINT … NOT VALID` in the transaction,
/// a moment's lock and no scan, then `VALIDATE CONSTRAINT` on its own,
/// scanning the rows under a lock that lets writes continue.
///
/// The change reaches the triage only for a table the live shape holds: a
/// constraint on a new table rides inside its `CREATE TABLE`
/// ([`Change::AddEntity`]), so the row count does not enter here. An
/// empty table pays an empty scan.
pub(super) fn not_valid_then_validate(
    c: &Change,
    e: &ordo_schema::Entity,
    object: &str,
    sql: &str,
) -> [Step; 2] {
    let table = ordo_schema::ddl::q(&e.name);
    let name = ordo_schema::ddl::q(object);
    [
        Step {
            code: c.code(),
            phase: Phase::Alter,
            sql: format!("{} NOT VALID;\n", sql.trim_end().trim_end_matches(';')),
            index: None,
            constraint: None,
            table: e.name.clone(),
        },
        Step {
            code: c.code(),
            phase: Phase::Validate,
            sql: format!("ALTER TABLE {table} VALIDATE CONSTRAINT {name};\n"),
            index: None,
            constraint: Some(object.to_string()),
            table: e.name.clone(),
        },
    ]
}

/// **Raise the pin fence of `space` to `epoch`** inside a step's own
/// transaction: a node still on the version before is told the pin moved,
/// and writes nothing.
pub(crate) fn fence_step(code: &'static str, space: &str, epoch: i64) -> Step {
    Step {
        code,
        phase: Phase::Alter,
        sql: format!(
            "{};\nINSERT INTO \"$pin_fence\" (\"space\", \"epoch\") VALUES ({}, {epoch}) \
             ON CONFLICT (\"space\") DO UPDATE \
             SET \"epoch\" = GREATEST(\"$pin_fence\".\"epoch\", EXCLUDED.\"epoch\");\n",
            ordo_exec::PIN_FENCE_DDL,
            ordo_exec::sql_lit(space)
        ),
        index: None,
        constraint: None,
        table: String::new(),
    }
}

/// **The fences of a step that converts stored values in place**, ahead of
/// the conversion in its transaction. Every write takes `"$renames"` in
/// `ROW SHARE` mode first, before its snapshot. So with the table held in
/// `EXCLUSIVE` mode the writes in flight have landed and are converted, and
/// each write after reads the fence. Empty with no space to fence.
pub(super) fn fences_first(fences: &[(String, i64)]) -> Vec<Step> {
    if fences.is_empty() {
        return Vec::new();
    }
    let mut out = vec![Step {
        code: "B11",
        phase: Phase::Alter,
        sql: format!(
            "{};\nLOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n",
            ordo_exec::overlay::RENAMES_DDL
        ),
        index: None,
        constraint: None,
        table: "$renames".into(),
    }];
    out.extend(fences.iter().map(|(s, epoch)| fence_step("B11", s, *epoch)));
    out
}
