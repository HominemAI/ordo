use super::choices::{Choices, FillMapping};
use super::fail::{store_in, SchemaFail};
use super::statement::{not_valid_then_validate, Phase, Refused, Step};
use super::steps::BackfillStep;
use ordo_exec::{Pool, PoolError};
use ordo_schema::diff::Change;
use ordo_schema::{LiveShape, Schema};

/// The statements of a declared rename (§5 B4, `plan-syntax-additions.md`
/// §5), as `ordo apply` makes it: the new column, open to nulls; the old
/// column's values copied into it; then the new column's `NOT NULL`. The
/// old column is kept with its `NOT NULL`, so the version before still
/// loads over this database and a rollback by `ordo apply` is not refused.
/// The serving version still reads it until its tenants move. Never
/// `ALTER … RENAME`, which would drift the serving version the instant it
/// landed. The new column's unique, reference and value set are their own
/// changes in the same step.
///
/// **No write is lost between the copy and the pin switch.** Both
/// versions' writes reach both columns through the host's dual writes
/// (increment 11a, [`crate::dual_writes::rename_overlays`]): a write on the
/// version before also sets the new column from the old one, and a write
/// on the new version sets the old column from the new one, each in the
/// write's own transaction. An insert that does not name a required
/// column takes its default first: the old column keeps its own, or gets
/// the new field's when it has none (`prev_default_required` refuses a
/// rename with neither).
pub fn rename_field_steps(
    e: &ordo_schema::Entity,
    live: &LiveShape,
    from: &str,
    field: &str,
    version: &str,
) -> Result<Vec<String>, String> {
    let Some(f) = e.field(field) else {
        return Err(format!("`{}.{field}` is not declared", e.name));
    };
    let mut open = e.clone();
    for g in open.fields.iter_mut().filter(|g| g.name == field) {
        g.optional = true;
    }
    let of = open
        .field(field)
        .ok_or_else(|| format!("`{}.{field}` is not declared", e.name))?;
    let mut out = rename_recorded(e, f, from, version);
    out.extend(
        ordo_schema::ddl::add_column(&open, of)
            .map_err(|x| format!("{}: {}", x.code, x.message))?,
    );
    out.extend(rename_old_default(e, f, live, from)?);
    let t = ordo_schema::ddl::q(&e.name);
    let new = ordo_schema::ddl::q(&f.column());
    let old = ordo_schema::ddl::q(from);
    out.push(format!("UPDATE {t} SET {new} = {old};\n"));
    if !f.optional {
        out.push(format!(
            "ALTER TABLE {t} ALTER COLUMN {new} SET NOT NULL;\n"
        ));
    }
    Ok(out)
}

/// **The rename recorded in the database it changes** (`$renames`,
/// [`ordo_exec::overlay::RENAMES_DDL`]), before its new column: the table,
/// its exclusive lock, and the rename's row. The lock waits for every write
/// that read the table before it, and every write after reads the row, so
/// no write lands between the new column and its dual writes, whatever a
/// node has read. [`execute`] runs these first in the step's transaction,
/// before any table's lock, in the order every write takes them.
pub(super) fn rename_recorded(
    e: &ordo_schema::Entity,
    f: &ordo_schema::Field,
    from: &str,
    version: &str,
) -> Vec<String> {
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    vec![
        format!("{};\n", ordo_exec::overlay::RENAMES_DDL),
        "LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n".to_string(),
        format!(
            "INSERT INTO \"$renames\" (\"entity\", \"from\", \"field\", \"column\", \"version\") \
             VALUES ({}, {}, {}, {}, {}) ON CONFLICT (\"entity\", \"from\") DO UPDATE SET \
             \"field\" = EXCLUDED.\"field\", \"column\" = EXCLUDED.\"column\", \
             \"version\" = EXCLUDED.\"version\";\n",
            lit(&e.name),
            lit(from),
            lit(&f.name),
            lit(&f.column()),
            lit(version)
        ),
    ]
}

/// **An entity rename** (`(prev: from)`, §5 B4): the new table made as the
/// program declares it, every row of the old one copied into it, and both
/// kept current until the rename lands. The step:
///
/// - records the rename in `$renames` (empty `field`), under its exclusive
///   lock, first: every write after it copies what it writes into the
///   other name's table (`ordo_exec::overlay::entity_mirrors`), and every
///   write before it has committed;
/// - makes the new table, copies the rows, then its uniques and indexes;
/// - adds the new table's references `NOT VALID`, validated after the
///   step, so the order the rows were copied in never matters;
/// - makes each reference another table holds into the old table checked
///   at commit (`DEFERRABLE INITIALLY DEFERRED`): a write by the new
///   version adds its row to the new table, and the dual write adds it to
///   the old one only after the write's own statements.
///
/// The old table is kept whole, so the version before still serves over
/// the database and a revert is a pin switch. The rename lands at a soak's
/// close, or when a version drops the mark ([`land_entity_rename`]).
///
/// **An entity with `acl`** (board `evolution-3-refusals-still-in-place`
/// ask 1): its link `<entity>Access` is renamed in the same step, as its
/// own change through this same function (`ordo_schema::prev::renames`
/// derives it). The link's back-ref, named after the root, is the one
/// column held under another name in the old table
/// (`ordo_schema::acl_link_renamed_column`): the copy, the dual writes and
/// the verify read it there. Every access row keeps its id, member and
/// level.
///
/// Refused: a sealed field (`rename_entity_sealed`: its ciphertext is
/// bound to the entity's name), a column the old table does not hold
/// (`rename_entity_reshaped`: rename in one version, change the fields in
/// the next), and an entity with `acl` that parts split off in the same
/// version (`rename_entity_acl`). Ids keep the key they were minted with.
pub(super) fn rename_entity_steps(
    c: &Change,
    schema: &Schema,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    from: &str,
    version: &str,
    choices: &Choices,
) -> Result<EntityRenameParts, Box<Refused>> {
    let refuse = |class: &'static str, why: String| -> Box<Refused> {
        Box::new(Refused {
            change: c.clone(),
            class,
            why,
            run: None,
        })
    };
    if let Some(f) = e.fields.iter().find(|f| f.sealed || f.private) {
        return Err(refuse(
            "rename_entity_sealed",
            format!(
                "`{}.{}` is sealed, and a sealed value is bound to its entity's name, so a copy \
                 under `{}` could not be opened. Keep the name `{from}`, or unseal `{}` in a \
                 version before the rename",
                e.name, f.name, e.name, f.name
            ),
        ));
    }
    let Some(old) = live.table(from) else {
        return Err(refuse(
            "mapping_invalid",
            format!("the database holds no table `{from}` to rename"),
        ));
    };
    // An `acl` link renamed with its root (board
    // `evolution-3-refusals-still-in-place` ask 1): its back-ref is named
    // after the root, so it holds that one column under its old name.
    let relinked = ordo_schema::acl_link_renamed_column(e, from);
    let columns: Vec<String> = ordo_schema::ddl::physical_columns(e)
        .into_iter()
        .map(|c| c.name)
        .collect();
    let missing: Vec<String> = columns
        .iter()
        .filter(|c| {
            let held = match &relinked {
                Some((new, was)) if new == *c => was,
                _ => *c,
            };
            !old.columns.contains_key(held)
        })
        .map(|c| format!("`{c}`"))
        .collect();
    if !missing.is_empty() {
        return Err(refuse(
            "rename_entity_reshaped",
            format!(
                "`{}` declares {} that `{from}` does not hold. Both names hold the same rows \
                 while the rename runs, so the step that renames an entity keeps its fields. \
                 Rename it in one version, and change its fields in the next",
                e.name,
                missing.join(", ")
            ),
        ));
    }
    let ddl_err = |x: ordo_schema::SchemaError| {
        refuse("mapping_invalid", format!("{}: {}", x.code, x.message))
    };
    let step = |phase: Phase, table: &str, sql: String| Step {
        code: c.code(),
        phase,
        sql,
        index: None,
        constraint: None,
        table: table.to_string(),
    };
    // Parts split off the entity in the same step take some of its
    // columns: both names then hold only the columns the new one declares,
    // and the rename's row names them for the mirrors.
    let shared = (ordo_schema::prev::split_whole(schema, from) == Some(e.name.as_str()))
        .then_some(columns.as_slice());
    // A part split off it would copy the access rows of the old name's
    // link while the rename moves them to the new one.
    if shared.is_some() && e.acl_levels.is_some() {
        return Err(refuse(
            "rename_entity_acl",
            format!(
                "`{from}` becomes `{}` and parts split off it in the same version, and `{}` \
                 declares `acl`. Its access rows move with the rename, and a part would copy \
                 them from `{from}Access` at the same time",
                e.name, e.name
            ),
        ));
    }
    if shared.is_some() {
        // Each column of the old table goes to the new name or to a part:
        // one neither declares would be left behind with the old table.
        let parts: Vec<String> = schema
            .prev
            .iter()
            .filter(|m| m.field.is_none() && m.prev == [from.to_string()] && m.entity != e.name)
            .filter_map(|m| schema.native(&m.entity))
            .flat_map(|p| p.declared().map(|f| f.column()).collect::<Vec<_>>())
            .collect();
        let left: Vec<String> = ordo_schema::ddl::physical_columns(e)
            .into_iter()
            .map(|c| c.name)
            .chain(parts)
            .collect();
        let behind: Vec<String> = old
            .columns
            .keys()
            .filter(|c| !left.contains(c) && !c.starts_with('$'))
            .map(|c| format!("`{c}`"))
            .collect();
        if !behind.is_empty() {
            return Err(refuse(
                "rename_entity_reshaped",
                format!(
                    "`{from}` becomes `{}` and parts split off it, and neither holds {}. A split \
                     moves fields as they are, and a rename keeps them. Declare each in `{}` or \
                     in a part, and drop it in the next version",
                    e.name,
                    behind.join(", "),
                    e.name
                ),
            ));
        }
    }
    let mut out: Vec<Step> = entity_rename_recorded(&e.name, from, version, shared)
        .into_iter()
        .map(|sql| step(Phase::Alter, &e.name, sql))
        .collect();
    out.push(step(
        Phase::Table,
        &e.name,
        ordo_schema::ddl::create_table(e).map_err(ddl_err)?,
    ));
    // `ordo apply` copies in the step. A stored step copies with the
    // backfill worker, in chunks, while `$renames` keeps every row written
    // meanwhile current in both tables.
    // **Only a stored step renames an entity**: its copy runs in chunks with
    // the backfill worker while `$renames` keeps every write current in
    // both tables. `ordo apply` runs no worker, and a copy in its step would
    // hold every write for its length.
    if !choices.renames_backfill {
        return Err(refuse(
            "rename_entity_needs_stored_plan",
            format!(
                "`{}` renames `{from}`. The rows are copied in chunks by the backfill worker, \
                 with every write kept in both tables meanwhile. `ordo apply` does not run that. \
                 Store the version with `ordo apply --no-activate`, then run the step with \
                 `ordo evolve --from <version> --to <version> --run`, or move tenants with \
                 `ordo evolve --tenant <id>`",
                e.name
            ),
        ));
    }
    let stored = true;
    let copy = vec![BackfillStep {
        code: c.code(),
        entity: e.name.clone(),
        field: String::new(),
        column: String::new(),
        column_ty: String::new(),
        mapping: FillMapping::Copy(from.to_string()),
        sql: None,
        audit: ordo_commandlog::BackfillAudit::Summarised,
        sealing_from: None,
        kept_plaintext: None,
        fallback_sql: None,
        indexing_from: None,
    }];
    let mut later = Vec::new();
    for f in &e.fields {
        out.extend(ordo_schema::ddl::unique(e, f).map(|sql| step(Phase::Alter, &e.name, sql)));
    }
    for key in &e.unique_keys {
        out.extend(
            ordo_schema::ddl::composite_unique(e, key)
                .map_err(ddl_err)?
                .map(|sql| step(Phase::Alter, &e.name, sql)),
        );
    }
    for key in &e.all_indexes() {
        out.extend(
            ordo_schema::ddl::index(e, key, false)
                .map_err(ddl_err)?
                .map(|sql| step(Phase::Alter, &e.name, sql)),
        );
    }
    for f in &e.fields {
        if let Some(sql) = ordo_schema::ddl::foreign_key(schema, e, f) {
            // A reference into the table being copied (its own tree) waits
            // for the copy: a chunk may hold a row before its parent.
            let into_itself =
                matches!(&f.ty, ordo_schema::FieldTy::Ref { target, .. } if *target == e.name);
            if stored && into_itself {
                later.push(sql);
                continue;
            }
            // An `acl` link's back-ref, into its root, which this step
            // copies too: it waits for the copy, and is checked at commit
            // while both names are written, since a write's dual writes
            // reach the root before its access rows. It is checked at once
            // again when the rename lands.
            if relinked.as_ref().is_some_and(|(new, _)| *new == f.name) {
                later.push(link_reference(&sql));
                continue;
            }
            out.extend(not_valid_then_validate(
                c,
                e,
                &format!("{}${}$fk", e.name, f.name),
                &sql,
            ));
        }
    }
    // The old link's back-ref into the old root is checked at commit too:
    // a delete on the new version reaches the old root before its access
    // rows. The reverse makes it immediate again (`references_into` of the
    // old root).
    let old_link_ref = relinked
        .as_ref()
        .map(|(_, was)| (from.to_string(), format!("{from}${was}$fk")));
    for (g, fk) in references_into(schema, &e.name)
        .into_iter()
        .chain(old_link_ref)
    {
        if live.table(&g).is_some_and(|t| t.constraints.contains(&fk)) {
            out.push(step(
                Phase::Alter,
                &g,
                format!(
                    "ALTER TABLE {} ALTER CONSTRAINT {} DEFERRABLE INITIALLY DEFERRED;\n",
                    ordo_schema::ddl::q(&g),
                    ordo_schema::ddl::q(&fk)
                ),
            ));
        }
    }
    let after = later
        .into_iter()
        .map(|sql| step(Phase::Alter, &e.name, sql))
        .collect();
    Ok((out, copy, after))
}

/// An `acl` link's back-ref into its renamed root, from its reference as
/// the program declares it: checked at commit while both names are
/// written. It lands after the copy: at the switch in a move
/// (`dual_writes`), or after the copy in `ordo evolve --run`.
fn link_reference(sql: &str) -> String {
    format!(
        "{}{LINK_REFERENCE};\n",
        sql.trim_end().trim_end_matches(';')
    )
}

const LINK_REFERENCE: &str = " DEFERRABLE INITIALLY DEFERRED";

/// The constraint an `acl` link's back-ref statement ([`link_reference`])
/// adds, or `None` for any other statement.
pub fn link_reference_name(sql: &str) -> Option<&str> {
    let body = sql.trim_end().strip_suffix(';')?;
    if !body.ends_with(LINK_REFERENCE) || !body.contains(" FOREIGN KEY ") {
        return None;
    }
    let (_, rest) = body.split_once("ADD CONSTRAINT \"")?;
    rest.split_once('"').map(|(name, _)| name)
}

/// An entity rename's statements, its copy when a stored step runs it with
/// the backfill worker, and what lands after the copy.
pub(super) type EntityRenameParts = (Vec<Step>, Vec<BackfillStep>, Vec<Step>);

/// Each reference another entity of `schema` holds into `entity`, as
/// `(table, constraint)`. The constraint is named for the referring field,
/// so it is the same name before and after a rename of `entity`.
pub fn references_into(schema: &Schema, entity: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for g in schema.entities.iter().filter(|g| g.name != entity) {
        for f in &g.fields {
            if matches!(&f.ty, ordo_schema::FieldTy::Ref { target, .. } if target == entity) {
                out.push((g.name.clone(), format!("{}${}$fk", g.name, f.name)));
            }
        }
    }
    out
}

/// An entity rename recorded in `$renames`: `entity` the new table, `from`
/// the old one, `field` and `column` empty. `shared`, when a split in the
/// same step takes some of the old table's columns, names the columns both
/// tables hold, in `split` (`ordo_exec::overlay::entity_mirrors`).
pub(super) fn entity_rename_recorded(
    entity: &str,
    from: &str,
    version: &str,
    shared: Option<&[String]>,
) -> Vec<String> {
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let mut out = vec![format!("{};\n", ordo_exec::overlay::RENAMES_DDL)];
    let Some(columns) = shared else {
        out.extend([
            "LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n".to_string(),
            format!(
                "INSERT INTO \"$renames\" (\"entity\", \"from\", \"field\", \"column\", \
                 \"version\") VALUES ({}, {}, '', '', {}) ON CONFLICT (\"entity\", \"from\") DO \
                 UPDATE SET \"version\" = EXCLUDED.\"version\";\n",
                lit(entity),
                lit(from),
                lit(version)
            ),
        ]);
        return out;
    };
    let shape = serde_json::json!({ "columns": columns }).to_string();
    out.extend([
        "ALTER TABLE \"$renames\" ADD COLUMN IF NOT EXISTS \"split\" text;\n".to_string(),
        "LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n".to_string(),
        format!(
            "INSERT INTO \"$renames\" (\"entity\", \"from\", \"field\", \"column\", \
             \"version\", \"split\") VALUES ({}, {}, '', '', {}, {}) ON CONFLICT (\"entity\", \
             \"from\") DO UPDATE SET \"version\" = EXCLUDED.\"version\", \
             \"split\" = EXCLUDED.\"split\";\n",
            lit(entity),
            lit(from),
            lit(version),
            lit(&shape)
        ),
    ]);
    out
}

/// **An entity rename lands** (`(prev: from)`): the old table is no longer
/// written. In one transaction, under `$renames`' exclusive lock: the
/// rename leaves `$renames`, so no write copies into the old table again;
/// every reference into the old table moves to the new one, `NOT VALID`,
/// then validated; the old table's own references go, so a row it keeps
/// never holds back a delete elsewhere. The caller records the old table
/// in `$orphans`. Nothing when the rename is not recorded there (already
/// landed). Answers whether it landed now.
pub async fn land_entity_rename(
    pool: &Pool,
    schema: &Schema,
    entity: &str,
    from: &str,
) -> Result<bool, SchemaFail> {
    let recorded = match pool
        .rows(&format!(
            "SELECT 1 FROM \"$renames\" WHERE \"entity\" = {} AND \"from\" = {} \
             AND \"field\" = ''",
            ordo_exec::sql_lit(entity),
            ordo_exec::sql_lit(from)
        ))
        .await
    {
        Ok(r) => !r.is_empty(),
        Err(e) if e.is_missing_table() => false,
        Err(e) => return Err(store_in("$renames", e)),
    };
    if !recorded {
        return Ok(false);
    }
    let q = ordo_schema::ddl::q;
    let pg = pool.schema().to_string();
    // The references into the old table and its own, from the catalog.
    let fks = pool
        .rows(&format!(
            "SELECT r.relname::text, c.conname::text, \
             CASE WHEN c.confrelid = o.oid THEN 'in' ELSE 'out' END \
             FROM pg_constraint c \
             JOIN pg_class r ON r.oid = c.conrelid \
             JOIN pg_class o ON o.relname = {} \
             JOIN pg_namespace n ON n.oid = o.relnamespace AND n.nspname = {} \
             WHERE c.contype = 'f' AND (c.confrelid = o.oid OR c.conrelid = o.oid) \
             AND r.relnamespace = n.oid",
            ordo_exec::sql_lit(from),
            ordo_exec::sql_lit(&pg)
        ))
        .await
        .map_err(|e| store_in(&format!("reading the references of `{from}`"), e))?;
    let mut sql = vec![
        "LOCK TABLE \"$renames\" IN EXCLUSIVE MODE".to_string(),
        format!(
            "DELETE FROM \"$renames\" WHERE \"entity\" = {} AND \"from\" = {} AND \"field\" = ''",
            ordo_exec::sql_lit(entity),
            ordo_exec::sql_lit(from)
        ),
    ];
    // The new table's own references checked at commit while both names
    // were written (an `acl` link's back-ref into its renamed root) are
    // checked at once again.
    let deferred = pool
        .rows(&format!(
            "SELECT c.conname::text FROM pg_constraint c \
             JOIN pg_class r ON r.oid = c.conrelid AND r.relname = {} \
             JOIN pg_namespace n ON n.oid = r.relnamespace AND n.nspname = {} \
             WHERE c.contype = 'f' AND c.condeferrable",
            ordo_exec::sql_lit(entity),
            ordo_exec::sql_lit(&pg)
        ))
        .await
        .map_err(|e| store_in(&format!("reading the references of `{entity}`"), e))?;
    for name in deferred
        .into_iter()
        .filter_map(|r| r.into_iter().next().flatten())
    {
        sql.push(format!(
            "ALTER TABLE {} ALTER CONSTRAINT {} NOT DEFERRABLE",
            q(entity),
            q(&name)
        ));
    }
    let mut validate = Vec::new();
    for r in fks {
        let mut it = r.into_iter();
        let (Some(Some(table)), Some(Some(name)), Some(Some(way))) =
            (it.next(), it.next(), it.next())
        else {
            continue;
        };
        sql.push(format!(
            "ALTER TABLE {} DROP CONSTRAINT {}",
            q(&table),
            q(&name)
        ));
        if way != "in" || table == from {
            continue;
        }
        // The same reference, onto the new table, as the program declares it.
        let declared = schema.native(&table).and_then(|g| {
            g.fields
                .iter()
                .find(|f| format!("{}${}$fk", g.name, f.name) == name)
                .and_then(|f| ordo_schema::ddl::foreign_key(schema, g, f))
        });
        if let Some(add) = declared {
            sql.push(format!(
                "{} NOT VALID",
                add.trim_end().trim_end_matches(';')
            ));
            validate.push(format!(
                "ALTER TABLE {} VALIDATE CONSTRAINT {}",
                q(&table),
                q(&name)
            ));
        }
    }
    let fail = |e: PoolError| store_in(&format!("landing `{from}` renamed `{entity}`"), e);
    let tx = pool.begin().await.map_err(fail)?;
    for s in &sql {
        if let Err(e) = tx.rows(s).await {
            let _ = tx.rollback().await;
            return Err(fail(e));
        }
    }
    tx.commit().await.map_err(fail)?;
    for v in validate {
        pool.rows(&v)
            .await
            .map_err(|e| store_in(&format!("validating a reference into `{entity}`"), e))?;
    }
    Ok(true)
}

/// Whether a step's statement is one of a rename's records in `$renames`,
/// or a seal's in `$seals`: each runs first in its transaction, the order
/// every write takes the lock in.
pub fn is_rename_record(sql: &str) -> bool {
    sql.contains("\"$renames\"") || sql.contains("\"$seals\"")
}

/// The old column of a rename keeps its `NOT NULL`, so an insert by the
/// new version, which does not name it, needs a default there. A column
/// with none gets the new field's; the dual writes then set the real value
/// in the same transaction. Nothing when the old column is optional or
/// has a default of its own.
pub(super) fn rename_old_default(
    e: &ordo_schema::Entity,
    f: &ordo_schema::Field,
    live: &LiveShape,
    from: &str,
) -> Result<Vec<String>, String> {
    let old_live = live.table(&e.name).and_then(|lt| lt.columns.get(from));
    if !old_live.is_some_and(|c| !c.nullable && !c.has_default) {
        return Ok(Vec::new());
    }
    match ordo_schema::ddl::column_default(f).map_err(|x| format!("{}: {}", x.code, x.message))? {
        Some(d) => Ok(vec![format!(
            "ALTER TABLE {} ALTER COLUMN {} SET DEFAULT {d};\n",
            ordo_schema::ddl::q(&e.name),
            ordo_schema::ddl::q(from)
        )]),
        None => Err(format!(
            "prev_default_required: `{}.{from}` is required and its column has no \
             default, and `{}.{}` {}, so an insert by the new version would leave it \
             empty. Give `{}` a literal default (`= <value>`)",
            e.name,
            e.name,
            f.name,
            ordo_schema::ddl::no_column_default(f),
            f.name
        )),
    }
}

/// A declared rename in a stored plan (increment 11a): the statements of
/// the expand, the backfill that copies the old column into the new one,
/// and the new column's `NOT NULL`, which lands when the move closes.
///
/// The expand adds the new column open to nulls (with its default, if it
/// has one). The old column keeps its `NOT NULL`, so the version before
/// still loads over the database; when it has no default it gets the new
/// field's, so the new version's inserts, which do not name it, are taken
/// and the dual writes set its value in the same transaction. Until the
/// move closes, the new field's `required` is held by the host's guards on
/// every write (`ordo_exec::overlay`). A sealed or file field is not copied
/// this way: its copy needs the write path's custody.
pub(super) type RenameParts = (Vec<String>, BackfillStep, Option<String>);

pub(super) fn rename_backfill(
    c: &Change,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    from: &str,
    field: &str,
    version: &str,
) -> Result<RenameParts, Box<Refused>> {
    let refuse = |class: &'static str, why: String| -> Box<Refused> {
        Box::new(Refused {
            change: c.clone(),
            class,
            why,
            run: None,
        })
    };
    let Some(f) = e.field(field) else {
        return Err(refuse(
            "mapping_invalid",
            format!("`{}.{field}` is not declared", e.name),
        ));
    };
    if f.sealed || f.indexed || f.is_content() {
        return Err(refuse(
            "rename_backfill_not_built",
            format!(
                "`{}.{field}` is sealed or a file, and the backfill worker copies neither: a \
                 sealed copy needs a key lease (increment 13), a file's handle the upload's \
                 custody. Apply the rename with `ordo apply`, which copies it in the step",
                e.name
            ),
        ));
    }
    let mut open = e.clone();
    for g in open.fields.iter_mut().filter(|g| g.name == field) {
        g.optional = true;
    }
    let of = open
        .field(field)
        .ok_or_else(|| refuse("mapping_invalid", format!("`{}.{field}`", e.name)))?;
    let mut expand = rename_recorded(e, f, from, version);
    expand.extend(
        ordo_schema::ddl::add_column(&open, of)
            .map_err(|x| refuse("mapping_invalid", format!("{}: {}", x.code, x.message)))?,
    );
    expand.extend(rename_old_default(e, f, live, from).map_err(|why| {
        let (class, why) = match why.split_once(": ") {
            Some(("prev_default_required", rest)) => ("prev_default_required", rest.to_string()),
            _ => ("mapping_invalid", why),
        };
        refuse(class, why)
    })?);
    let t = ordo_schema::ddl::q(&e.name);
    let close = (!f.optional).then(|| {
        format!(
            "ALTER TABLE {t} ALTER COLUMN {} SET NOT NULL;\n",
            ordo_schema::ddl::q(&f.column())
        )
    });
    Ok((
        expand,
        BackfillStep {
            code: c.code(),
            entity: e.name.clone(),
            field: field.to_string(),
            column: f.column(),
            column_ty: ordo_schema::ddl::column_ty(f),
            mapping: FillMapping::Expr(from.to_string()),
            sql: Some(ordo_schema::ddl::q(from)),
            audit: ordo_commandlog::BackfillAudit::Summarised,
            sealing_from: None,
            kept_plaintext: None,
            fallback_sql: None,
            indexing_from: None,
        },
        close,
    ))
}
