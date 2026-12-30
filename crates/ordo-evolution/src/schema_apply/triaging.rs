use super::acl::{
    acl_needs_stored_plan, acl_steps, acl_with_rename, gained_acl, goes_with_its_row, opens,
};
use super::assessed::Assessed;
use super::choices::{Choices, FillMapping};
use super::conversions::{json_conversion, json_conversion_steps, places_steps, places_unstated};
use super::map::map_step;
use super::migration_value::word_of;
use super::probes::resolve_columns;
use super::relax::relax_steps;
use super::rename::{rename_backfill, rename_entity_steps, rename_field_steps, EntityRenameParts};
use super::seal::{index_step, indexed_by_backfill, reindex_step, reindexes, seal_step, SealStep};
use super::split_move::{move_steps, split_entity_steps};
use super::statement::{not_valid_then_validate, Phase, Refused, Step};
use super::steps::{backfill_step, BackfillStep, Held, HeldKind, MapStep};
use super::tree::{tree_columns, tree_step};
use ordo_exec::migrate;
use ordo_exec::Pool;
use ordo_schema::diff::{Change, Class};
use ordo_schema::{LiveShape, Schema};
use std::collections::{BTreeMap, BTreeSet};

/// What the triage decided: every step to send, or every reason not to.
/// Either `refused` is empty and `steps` is the whole apply, or nothing is
/// sent. An apply that landed half its changes would leave a database
/// that matches no version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Triaged {
    pub steps: Vec<Step>,
    pub refused: Vec<Refused>,
    /// The backfills the step runs after `steps` commit (10b): only a
    /// stored plan's fills make one. Empty on the apply path.
    pub backfills: Vec<BackfillStep>,
    /// What lands once every backfill has verified: the `NOT NULL` each
    /// filled field declares. Never sent by [`execute`](super::execute); the backfill's
    /// caller sends it ([`crate::backfill`]).
    pub after: Vec<Step>,
    /// The uniques and checks the new version adds, held to `after` in a
    /// step with dual writes (increment 11b part 4): the version before
    /// still writes until the step's soaks close, so the database cannot
    /// hold them yet. The host holds them on the moving versions' writes,
    /// and the rows are checked against them before they land.
    pub held: Vec<Held>,
    /// The splits and merges (B12, increment 15b): what keeps each old
    /// column current while the new version writes, and whether the step
    /// is one way.
    pub maps: Vec<MapStep>,
}

/// Decide, for every assessed change, the statements to send or the
/// reason not to. Reads row counts; writes nothing.
pub async fn triage(
    pool: &Pool,
    schema: &Schema,
    live: &LiveShape,
    assessed: &[Assessed],
) -> Result<Triaged, String> {
    triage_with(pool, schema, live, assessed, &Choices::default(), "").await
}

/// [`triage`], with what the developer stated and the version being
/// applied, which a change of places records in `$places`.
pub async fn triage_with(
    pool: &Pool,
    schema: &Schema,
    live: &LiveShape,
    assessed: &[Assessed],
    choices: &Choices,
    version: &str,
) -> Result<Triaged, String> {
    // Rows in each live table a change touches, read once per entity. A
    // table this apply creates holds none.
    let mut rows: BTreeMap<String, i64> = BTreeMap::new();
    for a in assessed.iter().filter(|a| a.refused.is_empty()) {
        let Some(e) = schema.native(a.change.entity()) else {
            continue;
        };
        if live.table(&e.name).is_some() && !rows.contains_key(&e.name) {
            let n = migrate::extent(pool, &e.name)
                .await
                .map_err(|x| format!("counting `{}`: {x}", e.name))?
                .rows;
            rows.insert(e.name.clone(), n);
        }
        // An entity that gains `acl`: the rows are its own, not its new
        // access entity's.
        if let Some(g) = gained_acl(schema, live, &e.name) {
            let n = migrate::extent(pool, &g.entity)
                .await
                .map_err(|x| format!("counting `{}`: {x}", g.entity))?
                .rows;
            rows.insert(g.entity, n);
        }
    }
    triage_counted(schema, live, assessed, choices, version, &rows)
}

/// [`triage_with`], given the rows each live table holds (`rows`; a table
/// not named holds none). Reads nothing. A stored plan renders its step
/// with this against an empty database of the version it starts from
/// (`crate::evolve`), so the rendering is the same in every environment.
pub fn triage_counted(
    schema: &Schema,
    live: &LiveShape,
    assessed: &[Assessed],
    choices: &Choices,
    version: &str,
    rows: &BTreeMap<String, i64>,
) -> Result<Triaged, String> {
    // The columns this apply brings into existence, `(entity, column)`.
    // A constraint over only these constrains no existing data.
    let arriving = arriving_columns(schema, assessed, choices);
    // The sealed fields whose blind index a stored step computes (B8) or
    // computes again (B10): a `unique` they gain lands at that backfill's
    // end, over the indexes it computed (C1 over blind indexes).
    let indexing = indexed_by_backfill(schema, live, assessed, choices);
    let cx = TriageCx {
        schema,
        live,
        choices,
        version,
        arriving: &arriving,
        indexing: &indexing,
        renamed: assessed
            .iter()
            .filter_map(|a| match &a.change {
                Change::RenameEntity { entity, .. } => Some(entity.clone()),
                _ => None,
            })
            .collect(),
    };
    let mut out = TriageOut::default();
    for a in assessed {
        triage_change(&cx, a, rows, &mut out)?;
    }
    let TriageOut {
        mut steps,
        refused,
        mut backfills,
        mut after,
        maps,
    } = out;
    // An entity rename's copy runs first: a part split off the renamed
    // entity links to its new table, so its rows need theirs there.
    backfills.sort_by_key(|b| b.copy_from().is_none());
    let held = hold_to_close(
        schema, assessed, choices, &backfills, &mut steps, &mut after,
    );
    steps.sort_by_key(|s| s.phase);
    after.sort_by_key(|s| s.phase);
    Ok(Triaged {
        steps,
        refused,
        backfills,
        after,
        held,
        maps,
    })
}

/// What every change's triage reads: the program, the live shape, the
/// developer's choices, the version, and the two sets worked out first.
pub(super) struct TriageCx<'a> {
    schema: &'a Schema,
    live: &'a LiveShape,
    choices: &'a Choices,
    version: &'a str,
    arriving: &'a BTreeSet<(String, String)>,
    indexing: &'a BTreeSet<(String, String)>,
    /// The entities this step renames, by their new names.
    renamed: BTreeSet<String>,
}

/// What the triage gathers, change by change, before the close is held.
#[derive(Default)]
pub(super) struct TriageOut {
    steps: Vec<Step>,
    refused: Vec<Refused>,
    backfills: Vec<BackfillStep>,
    after: Vec<Step>,
    maps: Vec<MapStep>,
}

/// A schema error as the triage reports it.
pub(super) fn ddl_err(x: ordo_schema::SchemaError) -> String {
    format!("{}: {}", x.code, x.message)
}

/// One statement of change `c` on `e`, in the alter phase.
pub(super) fn alter_step(c: &Change, e: &ordo_schema::Entity, sql: String) -> Step {
    Step {
        code: c.code(),
        phase: Phase::Alter,
        sql,
        index: None,
        constraint: None,
        table: e.name.clone(),
    }
}

/// The columns this apply brings into existence, `(entity, column)`.
pub(super) fn arriving_columns(
    schema: &Schema,
    assessed: &[Assessed],
    choices: &Choices,
) -> BTreeSet<(String, String)> {
    let mut arriving: BTreeSet<(String, String)> = BTreeSet::new();
    for a in assessed {
        match &a.change {
            Change::AddEntity { entity }
            | Change::RenameEntity { entity, .. }
            | Change::SplitEntity { entity, .. } => {
                if let Some(e) = schema.native(entity) {
                    for pc in ordo_schema::ddl::physical_columns(e) {
                        arriving.insert((entity.clone(), pc.name));
                    }
                }
            }
            Change::AddOptionalField { entity, field }
            | Change::AddConstantField { entity, field, .. }
            | Change::RenameField { entity, field, .. } => {
                if let Some(f) = schema.native(entity).and_then(|e| e.field(field)) {
                    arriving.insert((entity.clone(), f.column()));
                    if f.indexed {
                        arriving.insert((entity.clone(), f.index_column()));
                    }
                }
            }
            // A new required field a stored step fills by an expression:
            // its column arrives empty, and a unique over it is held to the
            // close and checked against the filled rows then (11b part 4).
            // A split's or a merge's new columns arrive empty too.
            Change::MoveFields { entity, fields, .. } => {
                if let Some(e) = schema.native(entity) {
                    for f in fields {
                        if let Some(f) = e.field(&f.name) {
                            arriving.insert((entity.clone(), f.column()));
                        }
                    }
                }
            }
            Change::MapFields { entity, to, .. } => {
                if let Some(e) = schema.native(entity) {
                    for t in to {
                        if let Some(f) = e.field(t) {
                            arriving.insert((entity.clone(), f.column()));
                        }
                    }
                }
            }
            Change::AddRequiredField { entity, field }
            | Change::AddExecutionTimeField { entity, field, .. }
                if matches!(
                    choices.fill_for(entity, field).map(|f| &f.mapping),
                    Some(FillMapping::Expr(_))
                ) =>
            {
                if let Some(f) = schema.native(entity).and_then(|e| e.field(field)) {
                    arriving.insert((entity.clone(), f.column()));
                }
            }
            // The same field on a run again of the step, which finds the
            // column there, open to nulls. The step's receipt holds its
            // unique to the end, where the filled rows are checked.
            Change::RequireField { entity, field }
                if matches!(
                    choices.fill_for(entity, field).map(|f| &f.mapping),
                    Some(FillMapping::Expr(_))
                ) && choices
                    .held
                    .contains(&ordo_schema::diff::unique_name(entity, field)) =>
            {
                if let Some(f) = schema.native(entity).and_then(|e| e.field(field)) {
                    arriving.insert((entity.clone(), f.column()));
                }
            }
            _ => {}
        }
    }
    arriving
}

/// The statements, or the refusal, for one assessed change.
pub(super) fn triage_change(
    cx: &TriageCx,
    a: &Assessed,
    rows: &BTreeMap<String, i64>,
    out: &mut TriageOut,
) -> Result<(), String> {
    let (schema, live, choices, version) = (cx.schema, cx.live, cx.choices, cx.version);
    let c = &a.change;
    if !a.refused.is_empty() {
        out.refused.push(Refused {
            change: c.clone(),
            class: "plan_refused",
            why: a.refused.join("; "),
            run: None,
        });
        return Ok(());
    }
    let Some(e) = schema.native(c.entity()) else {
        // A drop names an entity the program no longer declares. It is
        // refused by class; nothing here needs its declaration.
        out.refused.push(not_built(c));
        return Ok(());
    };
    // Rows in the live table. A table this apply creates holds none.
    let live_rows = if live.table(&e.name).is_some() {
        rows.get(&e.name).copied().unwrap_or(0)
    } else {
        0
    };
    let alter = |sql: String| alter_step(c, e, sql);
    match c {
        Change::AddEntity { entity } => {
            let root = ordo_schema::acl_link_root(schema, entity);
            if let Some(root) = root.filter(|r| cx.renamed.contains(r)) {
                out.refused.push(acl_with_rename(c, &root));
                return Ok(());
            }
            let gains = gained_acl(schema, live, entity);
            let held = gains
                .as_ref()
                .and_then(|g| rows.get(&g.entity).copied())
                .unwrap_or(0);
            match gains {
                Some(g) if !choices.stored && held > 0 => {
                    out.refused.push(acl_needs_stored_plan(c, &g.entity, held));
                }
                Some(g) if choices.stored => {
                    add_entity_steps(schema, c, e, out)?;
                    let (open, backfill, close) = acl_steps(c, schema, e, g);
                    out.steps.extend(open);
                    out.backfills.push(backfill);
                    out.after.extend(close);
                }
                // No row to give out. The version before may serve again.
                Some(g) => {
                    add_entity_steps(schema, c, e, out)?;
                    out.steps.extend(goes_with_its_row(c, schema, e, &g));
                }
                None => add_entity_steps(schema, c, e, out)?,
            }
        }
        // The same step run again after its expand: its stored receipt
        // holds the backfill and the end ([`crate::evolve`]).
        Change::RequireField { field, .. } if opens(schema, e, field) => {
            if let (false, Some(g)) = (choices.stored, gained_acl(schema, live, &e.name)) {
                let held = rows.get(&g.entity).copied().unwrap_or(0);
                out.refused.push(acl_needs_stored_plan(c, &g.entity, held));
            }
        }
        Change::AddOptionalField { field, .. } | Change::AddConstantField { field, .. } => {
            add_field_steps(c, e, field, live_rows, out)?
        }
        Change::AddIndex { object, .. } => add_index_step(c, e, object, out)?,
        Change::DropIndex { object, .. } => out.refused.push(drop_index_refused(c, object)),
        // Folded into the backfill's end that computes its indexes.
        Change::AddUnique { field, .. }
            if cx.indexing.contains(&(e.name.clone(), field.clone())) => {}
        Change::AddUnique { field, column, .. } => {
            add_unique_steps(cx, c, e, field, column, live_rows, out)?
        }
        Change::AddCompositeUnique { key, .. } => {
            add_composite_unique_steps(cx, c, e, key, live_rows, out)?
        }
        Change::AddEnum { field, object, .. } => add_enum_steps(c, e, field, object, out)?,
        Change::AddForeignKey { field, object, .. } => {
            add_foreign_key_steps(schema, c, e, field, object, out)?
        }
        Change::ChangeType {
            field,
            live,
            declared,
            ..
        } if json_conversion(live, declared).is_some() => {
            let way = json_conversion(live, declared).expect("matched just above");
            out.steps
                .extend(json_conversion_steps(e, field, way)?.into_iter().map(alter));
        }
        Change::ChangePlaces { field, .. } => places_change(c, e, field, choices, version, out)?,
        Change::RenameField { from, field, .. } if choices.renames_backfill => {
            rename_backfill_change(c, e, live, from, field, version, out)
        }
        Change::RenameField { from, field, .. } => {
            out.steps.extend(
                rename_field_steps(e, live, from, field, version)?
                    .into_iter()
                    .map(alter),
            );
        }
        Change::MapFields { from, to, .. } => map_fields_change(c, e, live, from, to, choices, out),
        Change::RenameEntity { from, .. } => take_entity_parts(
            rename_entity_steps(c, schema, e, live, from, version, choices),
            out,
        ),
        Change::SplitEntity { from, fields, .. } => take_entity_parts(
            split_entity_steps(c, schema, e, from, fields, version, choices),
            out,
        ),
        Change::MoveFields {
            fields,
            merge,
            source,
            ..
        } => take_entity_parts(
            move_steps(c, schema, e, live, source, fields, *merge, version, choices),
            out,
        ),
        Change::AddCheck { object, .. } => add_check_steps(c, e, object, out)?,
        // A required field a stored plan fills (10b): expand with the
        // column nullable, backfill, then `SET NOT NULL` once verified.
        Change::AddRequiredField { field, .. }
        | Change::AddExecutionTimeField { field, .. }
        | Change::RequireField { field, .. }
            if choices.fill_for(&e.name, field).is_some() =>
        {
            fill_change(c, e, field, choices, out)
        }
        // A required field that becomes optional: the constraint goes, and
        // what it held is recorded for the version before.
        Change::RelaxField { field, .. } => out
            .steps
            .extend(relax_steps(e, field, version)?.into_iter().map(alter)),
        // A default worked out when a row is written says nothing about the
        // rows already there (`forward-gaps` ask 3): the developer does.
        Change::AddExecutionTimeField { field, default, .. } => {
            out.refused.push(fill_required(c, e, field, default))
        }
        Change::MakeTree { .. } => tree_change(c, e, live, choices.stored, out),
        // A field that becomes sealed, in a stored plan (increment 13):
        // expand with a `bytea` beside the plaintext, seal every row
        // through the worker, then drop the plaintext once it verifies
        // (D9). No plaintext dual write.
        Change::SealField { field, .. } if choices.stored => {
            let keep = choices.keeps_plaintext(&e.name, field);
            take_seal_step(c, e, seal_step(c, e, live, field, version, keep), out)
        }
        // A sealed field that gains its blind index, in a stored plan
        // (B8, increment 13): expand the index column open to nulls,
        // compute every row's index through the worker, then make it
        // required once it verifies.
        Change::IndexSealedField { field, .. } if choices.stored => {
            take_seal_step(c, e, index_step(c, e, live, field, version), out)
        }
        // B10 in a stored plan (increment 13): every row's blind index
        // is computed again under the new normalization.
        Change::Normalize { field, from, .. } if choices.stored && reindexes(e, live, field) => {
            take_seal_step(
                c,
                e,
                reindex_step(c, e, field, version, from.as_deref()),
                out,
            )
        }
        // No blind index is stored under the old normalization (a field
        // with none, or one a B8 in this step computes under the new):
        // nothing to compute again.
        Change::Normalize { field, .. } if !reindexes(e, live, field) => {}
        Change::Normalize { entity, field, .. } => out
            .refused
            .push(reindex_needs_stored_plan(c, entity, field)),
        Change::IndexSealedField { entity, field } => {
            out.refused.push(index_needs_stored_plan(c, entity, field))
        }
        Change::SealField { entity, field } => {
            out.refused.push(seal_needs_stored_plan(c, entity, field))
        }
        _ => out.refused.push(not_built(c)),
    }
    Ok(())
}

/// A brand-new table: its constraints ride inline, in the transaction.
pub(super) fn add_entity_steps(
    schema: &Schema,
    c: &Change,
    e: &ordo_schema::Entity,
    out: &mut TriageOut,
) -> Result<(), String> {
    let alter = |sql: String| alter_step(c, e, sql);
    let steps = &mut out.steps;
    // A brand-new table: its constraints ride inline, in the
    // transaction. Nothing exists to scan or to lock out.
    steps.push(Step {
        code: c.code(),
        phase: Phase::Table,
        sql: ordo_schema::ddl::create_table(e).map_err(ddl_err)?,
        index: None,
        constraint: None,
        table: e.name.clone(),
    });
    for f in &e.fields {
        steps.extend(ordo_schema::ddl::foreign_key(schema, e, f).map(alter));
        steps.extend(ordo_schema::ddl::unique(e, f).map(alter));
    }
    for key in &e.unique_keys {
        steps.extend(
            ordo_schema::ddl::composite_unique(e, key)
                .map_err(ddl_err)?
                .map(alter),
        );
    }
    // Plain `CREATE INDEX`, inside the transaction: the table
    // is new and empty, so there is no write to avoid blocking
    // and no invalid-index window to surface.
    for key in &e.all_indexes() {
        steps.extend(
            ordo_schema::ddl::index(e, key, false)
                .map_err(ddl_err)?
                .map(alter),
        );
    }
    Ok(())
}

/// An optional or constant field added to `e`, or its refusal when its
/// blind index cannot land on the rows already there.
pub(super) fn add_field_steps(
    c: &Change,
    e: &ordo_schema::Entity,
    field: &str,
    live_rows: i64,
    out: &mut TriageOut,
) -> Result<(), String> {
    let alter = |sql: String| alter_step(c, e, sql);
    let Some(f) = e.field(field) else {
        return Err(format!("`{}.{field}` is not declared", e.name));
    };
    if f.indexed && live_rows > 0 {
        out.refused.push(Refused {
            change: c.clone(),
            class: "blind_index_backfill_required",
            why: format!(
                "`{}` is `bytea NOT NULL` with no default (a null HMACs the null \
                 sentinel), so it cannot land on the {live_rows} row(s) `{}` \
                 holds without a digest for every one of them under every \
                 space's key (§7.3). Add the field without `indexed` in this version, \
                 give the rows their values, then add `indexed` in the next version: \
                 its stored plan computes every digest.",
                f.index_column(),
                e.name
            ),
            run: None,
        });
        return Ok(());
    }
    out.steps.extend(
        ordo_schema::ddl::add_column(e, f)
            .map_err(ddl_err)?
            .into_iter()
            .map(alter),
    );
    Ok(())
}

/// A declared index, built concurrently.
pub(super) fn add_index_step(
    c: &Change,
    e: &ordo_schema::Entity,
    object: &str,
    out: &mut TriageOut,
) -> Result<(), String> {
    let key = e
        .all_indexes()
        .into_iter()
        .find(|k| ordo_schema::diff::index_name(&e.name, k) == *object)
        .ok_or_else(|| format!("`{object}` is not an index `{}` declares", e.name))?;
    if let Some(sql) = ordo_schema::ddl::index(e, &key, true).map_err(ddl_err)? {
        out.steps.push(Step {
            code: c.code(),
            phase: Phase::ConcurrentIndex,
            sql,
            index: Some(object.to_string()),
            constraint: None,
            table: e.name.clone(),
        });
    }
    Ok(())
}

/// A dropped index waits for the artifact that no longer declares it.
pub(super) fn drop_index_refused(c: &Change, object: &str) -> Refused {
    Refused {
        change: c.clone(),
        class: "artifact_first",
        why: "the SERVING artifact still declares this index, and the gate compares \
              index definitions: dropping it now makes the serving artifact drift \
              on its next load (§8.1). Activate the artifact that no longer declares \
              it, then drop it."
            .into(),
        run: Some(format!(
            "DROP INDEX CONCURRENTLY {};",
            ordo_schema::ddl::q(object)
        )),
    }
}

/// A unique on one field.
pub(super) fn add_unique_steps(
    cx: &TriageCx,
    c: &Change,
    e: &ordo_schema::Entity,
    field: &str,
    column: &String,
    live_rows: i64,
    out: &mut TriageOut,
) -> Result<(), String> {
    let Some(f) = e.field(field) else {
        return Err(format!("`{}.{field}` is not declared", e.name));
    };
    let sql = ordo_schema::ddl::unique(e, f).unwrap_or_default();
    constraint(
        c,
        e,
        std::slice::from_ref(column),
        live_rows,
        cx.arriving,
        sql,
        &mut out.steps,
        &mut out.refused,
    );
    Ok(())
}

/// A unique over several fields.
pub(super) fn add_composite_unique_steps(
    cx: &TriageCx,
    c: &Change,
    e: &ordo_schema::Entity,
    key: &[String],
    live_rows: i64,
    out: &mut TriageOut,
) -> Result<(), String> {
    let cols = resolve_columns(cx.schema, &e.name, key);
    let sql = ordo_schema::ddl::composite_unique(e, key)
        .map_err(ddl_err)?
        .unwrap_or_default();
    constraint(
        c,
        e,
        &cols,
        live_rows,
        cx.arriving,
        sql,
        &mut out.steps,
        &mut out.refused,
    );
    Ok(())
}

/// A value set, added not valid and then validated.
pub(super) fn add_enum_steps(
    c: &Change,
    e: &ordo_schema::Entity,
    field: &str,
    object: &str,
    out: &mut TriageOut,
) -> Result<(), String> {
    let Some(f) = e.field(field) else {
        return Err(format!("`{}.{field}` is not declared", e.name));
    };
    let clause = ordo_schema::ddl::enum_constraint(e, f).unwrap_or_default();
    // A set that moves drops the constraint on the old set and adds the
    // new one in one statement, so no write lands between them unpinned.
    let drop = match c {
        Change::AddEnum { from: Some(_), .. } => {
            format!("DROP CONSTRAINT {}, ", ordo_schema::ddl::q(object))
        }
        _ => String::new(),
    };
    let sql = format!(
        "ALTER TABLE {} {drop}ADD {clause};\n",
        ordo_schema::ddl::q(&e.name)
    );
    out.steps
        .extend(not_valid_then_validate(c, e, object, &sql));
    Ok(())
}

/// A reference, added not valid and then validated.
pub(super) fn add_foreign_key_steps(
    schema: &Schema,
    c: &Change,
    e: &ordo_schema::Entity,
    field: &str,
    object: &str,
    out: &mut TriageOut,
) -> Result<(), String> {
    let Some(f) = e.field(field) else {
        return Err(format!("`{}.{field}` is not declared", e.name));
    };
    let sql = ordo_schema::ddl::foreign_key(schema, e, f).unwrap_or_default();
    out.steps
        .extend(not_valid_then_validate(c, e, object, &sql));
    Ok(())
}

/// A change of places: its statements, or a refusal until the developer
/// states how.
pub(super) fn places_change(
    c: &Change,
    e: &ordo_schema::Entity,
    field: &str,
    choices: &Choices,
    version: &str,
    out: &mut TriageOut,
) -> Result<(), String> {
    let alter = |sql: String| alter_step(c, e, sql);
    match choices.places_for(&e.name, field) {
        None => out.refused.push(Refused {
            change: c.clone(),
            class: "places_choice_required",
            why: places_unstated(c),
            run: None,
        }),
        Some(choice) => {
            out.steps
                .extend(places_steps(c, e, choice, version)?.into_iter().map(alter));
        }
    }
    Ok(())
}

/// A field rename copied by a backfill.
pub(super) fn rename_backfill_change(
    c: &Change,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    from: &str,
    field: &str,
    version: &str,
    out: &mut TriageOut,
) {
    let alter = |sql: String| alter_step(c, e, sql);
    match rename_backfill(c, e, live, from, field, version) {
        Err(r) => out.refused.push(*r),
        Ok((expand, b, close)) => {
            out.steps.extend(expand.into_iter().map(alter));
            if let Some(sql) = close {
                out.after.push(Step {
                    code: c.code(),
                    phase: Phase::Alter,
                    sql,
                    index: None,
                    constraint: None,
                    table: e.name.clone(),
                });
            }
            out.backfills.push(b);
        }
    }
}

/// A split or merge of fields (`map`).
pub(super) fn map_fields_change(
    c: &Change,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    from: &[ordo_schema::Field],
    to: &[String],
    choices: &Choices,
    out: &mut TriageOut,
) {
    let alter = |sql: String| alter_step(c, e, sql);
    match map_step(c, e, live, from, to, choices) {
        Err(r) => out.refused.push(*r),
        Ok((expand, bfs, close, m)) => {
            out.steps.extend(expand.into_iter().map(alter));
            for sql in close {
                out.after.push(Step {
                    code: c.code(),
                    phase: Phase::Alter,
                    sql,
                    index: None,
                    constraint: None,
                    table: e.name.clone(),
                });
            }
            out.backfills.extend(bfs);
            out.maps.push(m);
        }
    }
}

/// The parts of an entity rename, split or move, or its refusal. One
/// helper for 3 arms that were the same.
pub(super) fn take_entity_parts(
    parts: Result<EntityRenameParts, Box<Refused>>,
    out: &mut TriageOut,
) {
    match parts {
        Err(r) => out.refused.push(*r),
        Ok((s, b, a)) => {
            out.steps.extend(s);
            out.backfills.extend(b);
            out.after.extend(a);
        }
    }
}

/// A declared check, added not valid and then validated.
pub(super) fn add_check_steps(
    c: &Change,
    e: &ordo_schema::Entity,
    object: &str,
    out: &mut TriageOut,
) -> Result<(), String> {
    let Some(chk) = e.checks.iter().find(|k| k.name == *object) else {
        return Err(format!("`{object}` is not a check `{}` declares", e.name));
    };
    let clause = ordo_schema::ddl::check_constraint(chk);
    let sql = format!(
        "ALTER TABLE {} ADD {clause};\n",
        ordo_schema::ddl::q(&e.name)
    );
    out.steps
        .extend(not_valid_then_validate(c, e, object, &sql));
    Ok(())
}

/// A required field a stored plan fills.
pub(super) fn fill_change(
    c: &Change,
    e: &ordo_schema::Entity,
    field: &str,
    choices: &Choices,
    out: &mut TriageOut,
) {
    let alter = |sql: String| alter_step(c, e, sql);
    let fill = choices
        .fill_for(&e.name, field)
        .expect("matched just above");
    match backfill_step(c, e, field, fill) {
        Err(r) => out.refused.push(*r),
        Ok(b) => {
            if matches!(
                c,
                Change::AddRequiredField { .. } | Change::AddExecutionTimeField { .. }
            ) {
                out.steps.push(alter(format!(
                    "ALTER TABLE {} ADD COLUMN {} {};\n",
                    ordo_schema::ddl::q(&e.name),
                    ordo_schema::ddl::q(&b.column),
                    b.column_ty
                )));
            }
            out.after.push(Step {
                code: c.code(),
                phase: Phase::Alter,
                sql: format!(
                    "ALTER TABLE {} ALTER COLUMN {} SET NOT NULL;\n",
                    ordo_schema::ddl::q(&e.name),
                    ordo_schema::ddl::q(&b.column)
                ),
                index: None,
                constraint: None,
                table: e.name.clone(),
            });
            out.backfills.push(b);
        }
    }
}

/// An entity that becomes a tree: its path and depth added open to nulls,
/// worked out by the backfill, then required.
fn tree_change(
    c: &Change,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    stored: bool,
    out: &mut TriageOut,
) {
    let backfill = match tree_step(c, e, live, stored) {
        Ok(b) => b,
        Err(r) => return out.refused.push(*r),
    };
    let t = ordo_schema::ddl::q(&e.name);
    for (column, ty) in tree_columns(e) {
        let column = ordo_schema::ddl::q(&column);
        out.steps.push(alter_step(
            c,
            e,
            format!("ALTER TABLE {t} ADD COLUMN {column} {ty};\n"),
        ));
        out.after.push(alter_step(
            c,
            e,
            format!("ALTER TABLE {t} ALTER COLUMN {column} SET NOT NULL;\n"),
        ));
    }
    out.backfills.push(backfill);
}

/// A new field whose default is worked out when a row is written, with no
/// choice stated for the rows already there. A sealed field's default is
/// one: it is sealed at the write, and only a function fills it.
fn fill_required(c: &Change, e: &ordo_schema::Entity, field: &str, default: &str) -> Refused {
    let fill = format!("--fill {}.{field}", e.name);
    let sealed = e.field(field).is_some_and(|f| f.sealed);
    let choice = match word_of(default) {
        _ if sealed => {
            format!("`{fill}=fn <function>` seals the value a backend function gives each of them")
        }
        Some(w) => {
            let gives = match w {
                "today" => "the migration day",
                "now" => "the time of the migration",
                _ => "a fresh id each",
            };
            format!(
                "`{fill}={w}` gives them {gives}, and `{fill}=<expression>` gives them the value \
                 you state"
            )
        }
        None => format!("`{fill}=<expression>` gives them the value you state"),
    };
    Refused {
        change: c.clone(),
        class: "fill_required",
        why: format!(
            "`{}.{field}` is required, and its default `{default}` is worked out when a row is \
             written, so the rows already there have no value. Ordo does not choose one for \
             them. State it in the stored plan: {choice}",
            e.name
        ),
        run: None,
    }
}

/// A seal, a blind index or a reindex in a stored plan, or its refusal.
/// One helper for 3 arms that were the same.
pub(super) fn take_seal_step(
    c: &Change,
    e: &ordo_schema::Entity,
    step: Result<SealStep, Box<Refused>>,
    out: &mut TriageOut,
) {
    let alter = |sql: String| alter_step(c, e, sql);
    match step {
        Err(r) => out.refused.push(*r),
        Ok(SealStep {
            backfill: b,
            record,
            after: contract,
        }) => {
            out.steps.extend(record.into_iter().map(alter));
            out.steps.push(alter(format!(
                "ALTER TABLE {} ADD COLUMN IF NOT EXISTS {} bytea;\n",
                ordo_schema::ddl::q(&e.name),
                ordo_schema::ddl::q(&b.column),
            )));
            out.after.extend(contract.into_iter().map(|sql| Step {
                code: c.code(),
                phase: Phase::Alter,
                sql,
                index: None,
                constraint: None,
                table: e.name.clone(),
            }));
            out.backfills.push(b);
        }
    }
}

/// A new normalization outside a stored plan.
pub(super) fn reindex_needs_stored_plan(c: &Change, entity: &str, field: &str) -> Refused {
    Refused {
        change: c.clone(),
        class: "reindex_needs_stored_plan",
        why: format!(
            "sealed `{entity}.{field}` changes its `normalize`. Every row's blind \
                 index is computed again under it by the backfill worker, with a key \
                 lease per space (plan-versions.md increment 13, B10). `ordo apply` does \
                 not run that. Store the version with `ordo apply --no-activate`, then \
                 run the step with `ordo evolve --from <version> --to <version> --run`"
        ),
        run: None,
    }
}

/// A new blind index outside a stored plan.
pub(super) fn index_needs_stored_plan(c: &Change, entity: &str, field: &str) -> Refused {
    Refused {
        change: c.clone(),
        class: "index_needs_stored_plan",
        why: format!(
            "sealed `{entity}.{field}` gains a blind index. Every row's sealed value is \
             opened under its space's key and its index written by the backfill worker \
             (plan-versions.md increment 13). `ordo apply` does not run that. Store the \
             version with `ordo apply --no-activate`, then run the step with \
             `ordo evolve --from <version> --to <version> --run`"
        ),
        run: None,
    }
}

/// A field sealed outside a stored plan.
pub(super) fn seal_needs_stored_plan(c: &Change, entity: &str, field: &str) -> Refused {
    Refused {
        change: c.clone(),
        class: "seal_needs_stored_plan",
        why: format!(
            "`{entity}.{field}` becomes sealed. Every row's plaintext is sealed under its \
             space's key by the backfill worker, then the plaintext column is dropped \
             (plan-versions.md increment 13). `ordo apply` does not run that. Store the \
             version with `ordo apply --no-activate`, then run the step with \
             `ordo evolve --from <version> --to <version> --run`"
        ),
        run: None,
    }
}

/// **Held to the close** (increment 11b part 4, `plan-backfill-dual-
/// writes.md` §4): in a step with dual writes the version before keeps
/// writing until the soaks close, so a unique or a check the new version
/// adds lands then, once the rows are checked against it.
pub(super) fn hold_to_close(
    schema: &Schema,
    assessed: &[Assessed],
    choices: &Choices,
    backfills: &[BackfillStep],
    steps: &mut Vec<Step>,
    after: &mut Vec<Step>,
) -> Vec<Held> {
    let mut held = Vec::new();
    let dual = backfills
        .iter()
        .any(|b| b.sql.is_some() && b.sealing_from.is_none() && b.indexing_from.is_none());
    for a in assessed.iter().filter(|a| a.refused.is_empty()) {
        let Some(e) = schema.native(a.change.entity()) else {
            continue;
        };
        let stated = match &a.change {
            Change::AddUnique { object, .. }
            | Change::AddCompositeUnique { object, .. }
            | Change::AddCheck { object, .. } => choices.held.contains(object),
            _ => false,
        };
        if !dual && !stated {
            continue;
        }
        let h = match &a.change {
            Change::AddUnique {
                field,
                object,
                column,
                ..
            } => Held {
                entity: e.name.clone(),
                name: object.clone(),
                kind: HeldKind::Unique {
                    fields: vec![field.clone()],
                    columns: vec![column.clone()],
                    distinct_nulls: e.field(field).is_some_and(|f| f.indexed),
                },
            },
            Change::AddCompositeUnique { key, object, .. } => Held {
                entity: e.name.clone(),
                name: object.clone(),
                kind: HeldKind::Unique {
                    fields: key.clone(),
                    columns: resolve_columns(schema, &e.name, key),
                    distinct_nulls: false,
                },
            },
            Change::AddCheck {
                object,
                source,
                sql,
                ..
            } => Held {
                entity: e.name.clone(),
                name: object.clone(),
                kind: HeldKind::Check {
                    source: source.clone(),
                    sql: sql.clone(),
                },
            },
            _ => continue,
        };
        // Its statements, when the triage made them, wait for the close.
        let code = a.change.code();
        let named = ordo_schema::ddl::q(&h.name);
        let mine = |s: &Step| s.code == code && s.table == e.name && s.sql.contains(&named);
        if !steps.iter().any(mine) {
            continue;
        }
        let (moved, kept): (Vec<Step>, Vec<Step>) =
            std::mem::take(steps).into_iter().partition(mine);
        *steps = kept;
        after.extend(moved);
        held.push(h);
    }
    held
}

/// The class-C rule for a unique: apply when it constrains no existing
/// data, refuse with the statement otherwise.
///
/// A unique has no `NOT VALID` form. Its index is built under the lock,
/// so over rows it is refused with the plain statement carried, until
/// §3.7's online form (an index built `CONCURRENTLY`, then
/// `ADD CONSTRAINT … USING INDEX`) is built.
#[allow(clippy::too_many_arguments)]
pub(super) fn constraint(
    c: &Change,
    e: &ordo_schema::Entity,
    columns: &[String],
    live_rows: i64,
    arriving: &BTreeSet<(String, String)>,
    sql: String,
    steps: &mut Vec<Step>,
    refused: &mut Vec<Refused>,
) {
    let free = live_rows == 0
        || columns
            .iter()
            .all(|col| arriving.contains(&(e.name.clone(), col.clone())));
    if free {
        steps.push(Step {
            code: c.code(),
            phase: Phase::Alter,
            sql,
            index: None,
            constraint: None,
            table: e.name.clone(),
        });
        return;
    }
    refused.push(Refused {
        change: c.clone(),
        class: "constraint_over_existing_rows",
        why: format!(
            "`{}` holds {live_rows} row(s) and this unique names a column they already have. \
             A unique has no `NOT VALID` form, so it would scan every row under an ACCESS \
             EXCLUSIVE lock; its online form (§3.7) is not built yet. The probe is clean, so \
             the statement will succeed, and it is carried for the deployment owner who has \
             read the probe rather than run unasked.",
            e.name
        ),
        run: Some(sql.trim_end().to_string()),
    });
}

/// A change no arm above makes, and what to do instead.
pub(super) fn not_built(c: &Change) -> Refused {
    let why = match c {
        Change::AddRequiredField { entity, field } | Change::RequireField { entity, field } => {
            format!(
                "`{entity}.{field}` is required, and nothing says what a row with no value gets. \
                 Ordo does not choose one. Store the version with `ordo apply --no-activate`, then \
                 state the value in the stored plan: `ordo evolve --from <version> --to <version> \
                 --fill {entity}.{field}=<expression> --run`"
            )
        }
        Change::ChangeType {
            entity,
            field,
            live,
            declared,
        } => format!(
            "`{entity}.{field}` keeps its name and changes from `{live}` to `{declared}` in the \
             database. Under one name only `text` to `json` and `json` to `text` convert"
        ),
        c => match c.class() {
            Class::B => "it changes what existing rows hold, and no stored plan makes this change \
                         yet"
            .into(),
            Class::C => "it removes a rule, and rows that break the rule can be written from then \
                         on. Activate the version that no longer declares it first; the serving \
                         version still relies on it (§5 C6)"
                .into(),
            Class::D => "it removes what the rows hold, which no later step brings back (§5 D, \
                         §7.2), so it is not part of an apply. The column or table is kept, and \
                         nothing writes it"
                .into(),
            Class::A => "this apply does not make it".into(),
        },
    };
    Refused {
        change: c.clone(),
        class: "not_class_a",
        why,
        run: None,
    }
}
