use super::assessed::Assessed;
use super::choices::{Choices, FillMapping};
use super::statement::Refused;
use super::steps::BackfillStep;
use ordo_exec::Pool;
use ordo_schema::diff::Change;
use ordo_schema::{LiveShape, Schema};
use std::collections::BTreeSet;

/// The physical column a sealed backfill (B7) fills beside the plaintext
/// one, until the plaintext is dropped and it takes the field's name.
pub fn seal_column(field: &ordo_schema::Field) -> String {
    format!("{}$seal", field.column())
}

/// The sealed backfill for a field a stored plan seals (B7), and the
/// statements that land once it verifies: the plaintext column dropped,
/// the sealed one renamed to the field's column, and its `NOT NULL`.
pub(super) fn seal_step(
    c: &Change,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    field: &str,
    version: &str,
    keep_plaintext: bool,
) -> Result<SealStep, Box<Refused>> {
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
    if f.indexed || f.unique {
        return Err(refuse(
            "seal_then_index",
            format!(
                "`{}.{field}` becomes `sealed indexed` or `sealed unique` in one step. Its \
                 blind index is computed from the sealed value, so seal it plain in one version, \
                 then add `indexed` in a later one (B8, §5 D5)",
                e.name
            ),
        ));
    }
    if f.is_content() {
        return Err(refuse(
            "mapping_invalid",
            format!(
                "`{}.{field}` is a file: its bytes are sealed by the blob door",
                e.name
            ),
        ));
    }
    let live_ty = live
        .table(&e.name)
        .and_then(|t| t.columns.get(&f.column()))
        .map(|col| col.ty.clone())
        .unwrap_or_default();
    if live_ty != "text" {
        return Err(refuse(
            "seal_type_not_built",
            format!(
                "`{}.{field}` is `{live_ty}` before the step. A sealed backfill seals a `text` \
                 field's value as it reads; another type is not built. Make it `text` in one \
                 version, then seal it in a later one",
                e.name
            ),
        ));
    }
    let table = ordo_schema::ddl::q(&e.name);
    let plain = ordo_schema::ddl::q(&f.column());
    let sealed = seal_column(f);
    let not_null = ordo_schema::ddl::physical_columns(e)
        .iter()
        .any(|pc| pc.name == f.column() && pc.not_null);
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let kept = keep_plaintext.then(|| kept_plaintext_column(f));
    // **The seal recorded where it runs** (`$seals`, live writes during
    // the seal): the expand takes `"$renames"` exclusively, as a rename's
    // does, so every write after it reads the row and seals what it wrote,
    // and every write before it has committed.
    let record = vec![
        format!("{};\n", ordo_exec::overlay::RENAMES_DDL),
        format!("{};\n", ordo_exec::overlay::SEALS_DDL),
        "LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n".to_string(),
        format!(
            "INSERT INTO \"$seals\" (\"entity\", \"field\", \"kind\", \"source\", \"target\", \
             \"version\") VALUES ({}, {}, 'seal', {}, {}, {}) ON CONFLICT (\"entity\", \"field\", \
             \"kind\") DO UPDATE SET \"source\" = EXCLUDED.\"source\", \"target\" = \
             EXCLUDED.\"target\", \"version\" = EXCLUDED.\"version\";\n",
            lit(&e.name),
            lit(field),
            lit(&f.column()),
            lit(&sealed),
            lit(version),
        ),
    ];
    // **The end, in one transaction under the same lock**: no write lands
    // between its seal and the plaintext's drop. A row written outside the
    // write path after verify, and left unsealed, refuses the end.
    let gone = match &kept {
        None => format!("ALTER TABLE {table} DROP COLUMN {plain};\n"),
        Some(k) => format!(
            "ALTER TABLE {table} RENAME COLUMN {plain} TO {};\n",
            ordo_schema::ddl::q(k)
        ),
    };
    let mut end = format!(
        "{};\n\
         LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n\
         DO $ordo$ BEGIN IF EXISTS (SELECT 1 FROM {table} WHERE {sq} IS NULL AND {plain} IS NOT \
         NULL) THEN RAISE EXCEPTION 'seal_unfinished: a row of {name}.{field} was written \
         outside the write path after verify and is not sealed; run the step again'; END IF; \
         END $ordo$;\n\
         {gone}\
         ALTER TABLE {table} RENAME COLUMN {sq} TO {plain};\n",
        ordo_exec::overlay::RENAMES_DDL,
        sq = ordo_schema::ddl::q(&sealed),
        name = e.name,
    );
    if not_null {
        end.push_str(&format!(
            "ALTER TABLE {table} ALTER COLUMN {plain} SET NOT NULL;\n"
        ));
    }
    end.push_str(&format!(
        "DELETE FROM \"$seals\" WHERE \"entity\" = {} AND \"field\" = {} AND \"kind\" = 'seal';\n",
        lit(&e.name),
        lit(field)
    ));
    Ok(SealStep {
        backfill: BackfillStep {
            code: c.code(),
            entity: e.name.clone(),
            field: field.to_string(),
            column: sealed,
            column_ty: "bytea".into(),
            mapping: FillMapping::Seal,
            sql: None,
            audit: ordo_commandlog::BackfillAudit::Summarised,
            sealing_from: Some(f.column()),
            kept_plaintext: kept,
            fallback_sql: None,
            indexing_from: None,
        },
        record,
        after: vec![end],
    })
}

/// The blind-index backfill for a sealed field that gains `indexed` (B8),
/// and the end that lands once it verifies: the index made `NOT NULL`.
/// Recorded in `$seals` as kind `index`, so a write by the version before,
/// which seals the field and computes no index, writes the index too.
pub(super) fn index_step(
    c: &Change,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    field: &str,
    version: &str,
) -> Result<SealStep, Box<Refused>> {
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
    let live_ty = live
        .table(&e.name)
        .and_then(|t| t.columns.get(&f.column()))
        .map(|col| col.ty.clone())
        .unwrap_or_default();
    if live_ty != "bytea" {
        return Err(refuse(
            "seal_then_index",
            format!(
                "`{}.{field}` is not sealed before the step. Its blind index is computed from the \
                 sealed value, so seal it plain in one version, then add `indexed` in a later \
                 one (B8, §5 D5)",
                e.name
            ),
        ));
    }
    let table = ordo_schema::ddl::q(&e.name);
    let bidx = f.index_column();
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let record = index_record(e, f, "index", &bidx, version);
    // `sealed indexed unique` (C1 over blind indexes): its duplicates are
    // found over the indexes the backfill computed, under the end's lock,
    // and the constraint lands in the same transaction.
    let mut end = format!(
        "{};\n\
         LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n\
         DO $ordo$ BEGIN IF EXISTS (SELECT 1 FROM {table} WHERE {b} IS NULL) THEN RAISE \
         EXCEPTION 'index_unfinished: a row of {name}.{field} was written outside the write \
         path after verify and has no blind index; run the step again'; END IF; END $ordo$;\n\
         ALTER TABLE {table} ALTER COLUMN {b} SET NOT NULL;\n",
        ordo_exec::overlay::RENAMES_DDL,
        b = ordo_schema::ddl::q(&bidx),
        name = e.name,
    );
    end.push_str(&sealed_unique_end(e, f, &bidx));
    end.push_str(&format!(
        "DELETE FROM \"$seals\" WHERE \"entity\" = {} AND \"field\" = {} AND \"kind\" = 'index';\n",
        lit(&e.name),
        lit(field),
    ));
    Ok(SealStep {
        backfill: BackfillStep {
            code: c.code(),
            entity: e.name.clone(),
            field: field.to_string(),
            column: bidx,
            column_ty: "bytea".into(),
            mapping: FillMapping::BlindIndex,
            sql: None,
            audit: ordo_commandlog::BackfillAudit::Summarised,
            sealing_from: None,
            kept_plaintext: None,
            fallback_sql: None,
            indexing_from: Some(f.column()),
        },
        record,
        after: vec![end],
    })
}

/// The record of a blind-index backfill in `$seals` (`index`, B8, or
/// `reindex`, B10), with the normalization its target is computed under,
/// so a write by any version computes the same index the worker does.
pub(super) fn index_record(
    e: &ordo_schema::Entity,
    f: &ordo_schema::Field,
    kind: &str,
    target: &str,
    version: &str,
) -> Vec<String> {
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    vec![
        format!("{};\n", ordo_exec::overlay::RENAMES_DDL),
        format!("{};\n", ordo_exec::overlay::SEALS_DDL),
        // After the lock: the `ALTER` locks `$seals`, which a write reads
        // under `"$renames"`. Taken first, a write holding `"$renames"`
        // and reading `$seals` would deadlock with it.
        "LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n".to_string(),
        format!("{};\n", ordo_exec::overlay::SEALS_NORMALIZE_DDL),
        format!(
            "INSERT INTO \"$seals\" (\"entity\", \"field\", \"kind\", \"source\", \"target\", \
             \"version\", \"normalize\") VALUES ({}, {}, {}, {}, {}, {}, {}) ON CONFLICT \
             (\"entity\", \"field\", \"kind\") DO UPDATE SET \"source\" = EXCLUDED.\"source\", \
             \"target\" = EXCLUDED.\"target\", \"version\" = EXCLUDED.\"version\", \
             \"normalize\" = EXCLUDED.\"normalize\";\n",
            lit(&e.name),
            lit(&f.name),
            lit(kind),
            lit(&f.column()),
            lit(target),
            lit(version),
            lit(f.normalize.as_deref().unwrap_or("")),
        ),
    ]
}

/// The end of a blind index's backfill for a `sealed indexed unique` field
/// (C1 over blind indexes, §7.3): two rows of one space with one index
/// refuse the end by name, then the constraint lands, in the end's
/// transaction under its lock. Nothing for a field that is not unique.
/// The step's run names the rows first (`crate::evolve`); this is the
/// guard for a write between that read and the lock.
pub(super) fn sealed_unique_end(
    e: &ordo_schema::Entity,
    f: &ordo_schema::Field,
    column: &str,
) -> String {
    if !f.unique || f.implicit {
        return String::new();
    }
    format!(
        "DO $ordo$ BEGIN IF EXISTS (SELECT 1 FROM {t} GROUP BY \"$space\", {c} HAVING count(*) > \
         1) THEN RAISE EXCEPTION 'sealed_unique_duplicates: two rows of one space hold the same \
         {name}.{field}; change one of each, then run the step again'; END IF; END $ordo$;\n{}",
        ordo_schema::ddl::unique(e, f).unwrap_or_default(),
        t = ordo_schema::ddl::q(&e.name),
        c = ordo_schema::ddl::q(column),
        name = e.name,
        field = f.name,
    )
}

/// Whether a `normalize` change on `field` has blind indexes to compute
/// again (B10): the field is sealed and indexed, and the database holds
/// its index, computed under the old normalization.
pub(super) fn reindexes(e: &ordo_schema::Entity, live: &LiveShape, field: &str) -> bool {
    e.field(field).is_some_and(|f| {
        f.sealed
            && f.indexed
            && live
                .table(&e.name)
                .is_some_and(|t| t.columns.contains_key(&f.index_column()))
    })
}

/// The `(entity, field)`s whose blind indexes a stored step computes by
/// backfill: a sealed field gaining `indexed` (B8), and one whose
/// `normalize` changes (B10). Empty outside a stored plan.
pub(super) fn indexed_by_backfill(
    schema: &Schema,
    live: &LiveShape,
    assessed: &[Assessed],
    choices: &Choices,
) -> BTreeSet<(String, String)> {
    if !choices.stored {
        return BTreeSet::new();
    }
    let mut out = choices.indexing_live.clone();
    out.extend(
        assessed
            .iter()
            .filter(|a| a.refused.is_empty())
            .filter_map(|a| indexed_by(schema, live, &a.change)),
    );
    out
}

/// The `(entity, field)` whose blind indexes change `c` computes by
/// backfill, if it does.
pub(super) fn indexed_by(
    schema: &Schema,
    live: &LiveShape,
    c: &Change,
) -> Option<(String, String)> {
    match c {
        Change::IndexSealedField { entity, field } => Some((entity.clone(), field.clone())),
        Change::Normalize { entity, field, .. }
            if schema
                .native(entity)
                .is_some_and(|e| reindexes(e, live, field)) =>
        {
            Some((entity.clone(), field.clone()))
        }
        _ => None,
    }
}

/// The physical column a re-normalized blind index (B10) is computed into
/// beside the one the version before reads, until it takes its name.
pub fn reindex_column(field: &ordo_schema::Field) -> String {
    format!("{}$next", field.index_column())
}

/// The physical column B10 keeps the old blind index in after its end,
/// written by every write, until its orphan is pruned.
pub fn kept_index_column(field: &ordo_schema::Field) -> String {
    format!("{}$prev", field.index_column())
}

/// The statements that make `incoming` the field's blind index and keep
/// the one it replaces as `outgoing`, open to nulls, under a lock the
/// caller holds. The field's unique and indexes are made again over the
/// new index: renamed, they would follow the old one. `incoming` and
/// `outgoing` may be one name (a swap).
pub(super) fn swap_index_columns(
    e: &ordo_schema::Entity,
    f: &ordo_schema::Field,
    incoming: &str,
    outgoing: &str,
) -> String {
    let q = ordo_schema::ddl::q;
    let table = q(&e.name);
    let bidx = f.index_column();
    let swap = format!("{bidx}$swap");
    let keys: Vec<Vec<String>> = e
        .all_indexes()
        .into_iter()
        .filter(|k| k.contains(&f.name))
        .collect();
    let mut out = format!(
        "ALTER TABLE {table} DROP CONSTRAINT IF EXISTS {};\n",
        q(&ordo_schema::diff::unique_name(&e.name, &f.name))
    );
    for key in &keys {
        out.push_str(&format!(
            "DROP INDEX IF EXISTS {};\n",
            q(&ordo_schema::diff::index_name(&e.name, key))
        ));
    }
    out.push_str(&format!(
        "ALTER TABLE {table} RENAME COLUMN {b} TO {s};\n\
         ALTER TABLE {table} RENAME COLUMN {i} TO {b};\n\
         ALTER TABLE {table} RENAME COLUMN {s} TO {o};\n\
         ALTER TABLE {table} ALTER COLUMN {o} DROP NOT NULL;\n\
         ALTER TABLE {table} ALTER COLUMN {b} SET NOT NULL;\n",
        b = q(&bidx),
        s = q(&swap),
        i = q(incoming),
        o = q(outgoing),
    ));
    out.push_str(&sealed_unique_end(e, f, &bidx));
    for key in &keys {
        if let Ok(Some(sql)) = ordo_schema::ddl::index(e, key, false) {
            out.push_str(&sql);
        }
    }
    out
}

/// **A rollback across B10 reads a whole index** (owner, 2026-11-24, PR
/// 80). For every blind index B10 kept (`$seals` kind `kept`) whose
/// normalization is the one `schema` declares, the kept index and the
/// field's index trade places under the `"$renames"` lock, and the row
/// records the normalization of the index now kept: `leaving`'s, the
/// version that served before. Every write kept both current, so `==`
/// under `schema` finds every row. Run before an activation's gate, and by
/// a node before it serves a tenant with a database of its own on a pin
/// (`crate::spaces::Spaces::resolve`), so every path that moves a tenant
/// back across B10, or forward again, reads a whole index.
///
/// The kept row's `live` says what the field's own index is under, and so
/// what the kept one becomes. A row recorded before that column takes
/// `leaving`'s declaration; with neither it is refused, not guessed. The
/// normalization is asked again under the lock, so two nodes trading at
/// once trade once. With `fence`, `(space, epoch)`, the space's pin fence
/// rises to the epoch in the trade's transaction, so a node still on the
/// pin before writes nothing more into the index it no longer reads. The
/// fields traded, `entity.field`.
pub async fn restore_kept_indexes(
    pool: &Pool,
    schema: &Schema,
    leaving: Option<&Schema>,
    fence: Option<(&str, i64)>,
) -> Result<Vec<String>, String> {
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let mut done = Vec::new();
    for k in kept_indexes_due(pool, schema)
        .await
        .map_err(|e| e.to_string())?
    {
        let (Some(e), entity, field) = (schema.native(&k.entity), &k.entity, &k.field) else {
            continue;
        };
        let Some(f) = e.field(field) else {
            continue;
        };
        let norm = f.normalize.clone().unwrap_or_default();
        let other = match k.live.clone().or_else(|| {
            leaving
                .and_then(|s| s.native(entity))
                .and_then(|e| e.field(field))
                .map(|f| f.normalize.clone().unwrap_or_default())
        }) {
            Some(o) => o,
            None => {
                return Err(format!(
                    "the kept index of `{entity}.{field}` does not record the normalization \
                     of the index it would replace, so it is not traded in. `ordo rollback` \
                     on the deployment trades it, or `ordo evolve --prune` drops it"
                ))
            }
        };
        let tx = pool.begin().await.map_err(|e| e.to_string())?;
        let traded = async {
            tx.rows(&format!(
                "{};\nLOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n{};\n",
                ordo_exec::overlay::RENAMES_DDL,
                ordo_exec::overlay::SEALS_LIVE_DDL,
            ))
            .await?;
            let now = tx
                .rows(&format!(
                    "SELECT coalesce(to_jsonb(s) ->> 'normalize', '') FROM \"$seals\" s WHERE \
                     s.\"entity\" = {} AND s.\"field\" = {} AND s.\"kind\" = 'kept'",
                    lit(entity),
                    lit(field),
                ))
                .await?;
            if now.first().and_then(|r| r.first().cloned().flatten()) != Some(norm.clone()) {
                return Ok(false); // traded by another node meanwhile
            }
            tx.rows(&format!(
                "{}UPDATE \"$seals\" SET \"normalize\" = {}, \"live\" = {} WHERE \"entity\" = \
                 {} AND \"field\" = {} AND \"kind\" = 'kept';\n",
                swap_index_columns(e, f, &k.target, &k.target),
                lit(&other),
                lit(&norm),
                lit(entity),
                lit(field),
            ))
            .await?;
            if let Some((space, epoch)) = fence {
                tx.rows(&format!(
                    "{};\nINSERT INTO \"$pin_fence\" (\"space\", \"epoch\") VALUES ({}, {epoch}) \
                     ON CONFLICT (\"space\") DO UPDATE SET \"epoch\" = \
                     GREATEST(\"$pin_fence\".\"epoch\", EXCLUDED.\"epoch\");\n",
                    ordo_exec::PIN_FENCE_DDL,
                    lit(space),
                ))
                .await?;
            }
            Ok::<bool, ordo_exec::PoolError>(true)
        }
        .await;
        match traded {
            Ok(true) => {
                tx.commit().await.map_err(|e| e.to_string())?;
                done.push(format!("{entity}.{field}"));
            }
            Ok(false) => {
                let _ = tx.rollback().await;
            }
            Err(e) => {
                let _ = tx.rollback().await;
                return Err(format!("the kept index of `{entity}.{field}`: {e}"));
            }
        }
    }
    Ok(done)
}

/// `prior` with each field in `kept` declaring the normalization `program`
/// does: what a database keeping that index whole holds, so a diff from
/// `prior` to `program` sees no `normalize` change to compute again. The
/// node trades the kept index in before it serves `program`.
pub fn as_kept(prior: &Schema, program: &Schema, kept: &[KeptIndex]) -> Schema {
    let mut out = prior.clone();
    for k in kept {
        let declared = program
            .native(&k.entity)
            .and_then(|e| e.field(&k.field))
            .and_then(|f| f.normalize.clone());
        if let Some(f) = out
            .entities
            .iter_mut()
            .find(|e| e.name == k.entity)
            .and_then(|e| e.fields.iter_mut().find(|f| f.name == k.field))
        {
            f.normalize = declared;
        }
    }
    out
}

/// One blind index B10 kept that `schema` reads: its normalization is the
/// one `schema` declares, and its column is still there.
#[derive(Debug, Clone)]
pub struct KeptIndex {
    pub entity: String,
    pub field: String,
    /// `<field>$bidx$prev`.
    pub target: String,
    /// The normalization the field's own index is under, when the row
    /// records it.
    pub live: Option<String>,
}

/// **The trade every activation makes** on the deployment's own database
/// ([`restore_kept_indexes`]): a blind index kept under the normalization
/// `version` declares is traded back in before "active" moves to it, so
/// `==` under `version` finds every row. `registry` holds the stored
/// versions; the version leaving is the active one. Called by every route
/// to "active": an apply that activates, the activation of a stored
/// version, and a rollout's end. Nothing when no index was kept, or when
/// `version` is not stored or does not compile (the gate, [`holds`](super::holds),
/// refuses those by name). The fields traded, `entity.field`.
pub async fn trade_kept(
    pool: &Pool,
    registry: &Pool,
    version: &str,
) -> Result<Vec<String>, String> {
    let v = crate::versions::Versions::on(registry);
    let compile = |source: &str| {
        ordo_conformance::Fixture::from_source(source, "")
            .ok()
            .map(|f| f.schema)
    };
    let Some(target) = v
        .get(version)
        .await
        .map_err(|e| e.to_string())?
        .and_then(|a| compile(&a.source))
    else {
        return Ok(Vec::new());
    };
    let leaving = match v.active_version().await.map_err(|e| e.to_string())? {
        Some(a) if a != version => v
            .get(&a)
            .await
            .map_err(|e| e.to_string())?
            .and_then(|a| compile(&a.source)),
        _ => None,
    };
    restore_kept_indexes(pool, &target, leaving.as_ref(), None).await
}

/// The kept blind indexes [`restore_kept_indexes`] would trade in for
/// `schema`. Reads; changes nothing. Empty on a database with no `$seals`.
/// The database's own error, so a caller can tell a busy pool apart.
pub async fn kept_indexes_due(
    pool: &Pool,
    schema: &Schema,
) -> Result<Vec<KeptIndex>, ordo_exec::PoolError> {
    Ok(kept_due_in(&kept_indexes(pool).await?, schema))
}

/// Of `held` ([`kept_indexes`]), those `schema` reads.
pub fn kept_due_in(held: &[(KeptIndex, String)], schema: &Schema) -> Vec<KeptIndex> {
    held.iter()
        .filter(|(k, norm)| {
            schema
                .native(&k.entity)
                .and_then(|e| e.field(&k.field))
                .filter(|f| f.sealed && f.indexed)
                .map(|f| f.normalize.clone().unwrap_or_default())
                .as_deref()
                == Some(norm.as_str())
        })
        .map(|(k, _)| k.clone())
        .collect()
}

/// Every blind index B10 kept on this database whose column is still
/// there, with the normalization it is under, due or not.
pub async fn kept_indexes(pool: &Pool) -> Result<Vec<(KeptIndex, String)>, ordo_exec::PoolError> {
    let rows = match pool
        .rows(
            "SELECT s.\"entity\", s.\"field\", s.\"target\", coalesce(to_jsonb(s) ->> \
             'normalize', ''), to_jsonb(s) ->> 'live', EXISTS (SELECT 1 FROM \
             information_schema.columns c WHERE c.table_schema = current_schema() AND \
             c.table_name = s.\"entity\" AND c.column_name = s.\"target\") FROM \"$seals\" s \
             WHERE s.\"kind\" = 'kept'",
        )
        .await
    {
        Ok(r) => r,
        Err(e) if e.is_missing_table() => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut due = Vec::new();
    for r in rows {
        let (Some(entity), Some(field), Some(target), Some(norm)) = (
            r.first().cloned().flatten(),
            r.get(1).cloned().flatten(),
            r.get(2).cloned().flatten(),
            r.get(3).cloned().flatten(),
        ) else {
            continue;
        };
        // Pruned: the column is gone, and the version before with it.
        if !matches!(r.get(5).cloned().flatten().as_deref(), Some("t" | "true")) {
            continue;
        }
        due.push((
            KeptIndex {
                entity,
                field,
                target,
                live: r.get(4).cloned().flatten(),
            },
            norm,
        ));
    }
    Ok(due)
}

/// **B10: a sealed indexed field's `normalize` changes.** Every row's blind
/// index is computed again under the new normalization into
/// `<field>$bidx$next`, beside the index the version before reads and
/// writes. Recorded in `$seals` as kind `reindex`, with the normalization,
/// so every write fills it too. Once verified, the end, under the lock:
/// a row left without one refuses it; under `unique`, two rows of one
/// space with one index refuse it (C4's collisions, found over the indexes
/// themselves since the values are sealed); then the old index is dropped,
/// the new one takes its name, and the field's constraints and indexes
/// are made again over it.
pub(super) fn reindex_step(
    c: &Change,
    e: &ordo_schema::Entity,
    field: &str,
    version: &str,
    from_normalize: Option<&str>,
) -> Result<SealStep, Box<Refused>> {
    let Some(f) = e.field(field) else {
        return Err(Box::new(Refused {
            change: c.clone(),
            class: "mapping_invalid",
            why: format!("`{}.{field}` is not declared", e.name),
            run: None,
        }));
    };
    let next = reindex_column(f);
    let record = index_record(e, f, "reindex", &next, version);
    let end = reindex_end(e, f, version, from_normalize, false);
    Ok(SealStep {
        backfill: BackfillStep {
            code: "B10",
            entity: e.name.clone(),
            field: field.to_string(),
            column: next,
            column_ty: "bytea".into(),
            mapping: FillMapping::BlindIndex,
            sql: None,
            audit: ordo_commandlog::BackfillAudit::Summarised,
            sealing_from: None,
            kept_plaintext: None,
            fallback_sql: None,
            indexing_from: Some(f.column()),
        },
        record,
        after: vec![end],
    })
}

/// **B10's end** (increment 13), under the `"$renames"` lock, once every
/// row has its index under the new normalization in `<field>$bidx$next`.
///
/// On a tenant's database the new index takes the field's name, and the
/// old one is kept as `<field>$bidx$prev`, written by every write under its
/// own normalization (`$seals` kind `kept`) until its orphan is pruned: a
/// move back trades it in ([`restore_kept_indexes`]) and reads a whole
/// index.
///
/// With `keep_live`, on the deployment's own database, every space there
/// serves the active version until the activation: the old index stays the
/// field's, and the new one is kept as `<field>$bidx$prev` under the new
/// normalization. The activation of the version declaring it trades it in
/// for every space at once, so no space there reads the other index
/// meanwhile.
pub fn reindex_end(
    e: &ordo_schema::Entity,
    f: &ordo_schema::Field,
    version: &str,
    from_normalize: Option<&str>,
    keep_live: bool,
) -> String {
    let table = ordo_schema::ddl::q(&e.name);
    let field = f.name.as_str();
    let next = reindex_column(f);
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let prev = kept_index_column(f);
    let old = from_normalize.unwrap_or("").to_string();
    let new = f.normalize.clone().unwrap_or_default();
    let (kept, live) = if keep_live { (new, old) } else { (old, new) };
    let mut end = format!(
        "{};\n\
         LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n\
         DO $ordo$ BEGIN IF EXISTS (SELECT 1 FROM {table} WHERE {n} IS NULL) THEN RAISE \
         EXCEPTION 'index_unfinished: a row of {name}.{field} was written outside the write \
         path after verify and has no blind index; run the step again'; END IF; END $ordo$;\n",
        ordo_exec::overlay::RENAMES_DDL,
        n = ordo_schema::ddl::q(&next),
        name = e.name,
    );
    if keep_live {
        end.push_str(&format!(
            "ALTER TABLE {table} RENAME COLUMN {n} TO {p};\n",
            n = ordo_schema::ddl::q(&next),
            p = ordo_schema::ddl::q(&prev),
        ));
    } else {
        end.push_str(&swap_index_columns(e, f, &next, &prev));
    }
    end.push_str(&format!(
        "{live_ddl};\n\
         DELETE FROM \"$seals\" WHERE \"entity\" = {e} AND \"field\" = {fl} AND \"kind\" = \
         'reindex';\n\
         INSERT INTO \"$seals\" (\"entity\", \"field\", \"kind\", \"source\", \"target\", \
         \"version\", \"normalize\", \"live\") VALUES ({e}, {fl}, 'kept', {s}, {p}, {v}, {o}, \
         {l}) ON CONFLICT (\"entity\", \"field\", \"kind\") DO UPDATE SET \"target\" = \
         EXCLUDED.\"target\", \"version\" = EXCLUDED.\"version\", \"normalize\" = \
         EXCLUDED.\"normalize\", \"live\" = EXCLUDED.\"live\";\n",
        live_ddl = ordo_exec::overlay::SEALS_LIVE_DDL,
        e = lit(&e.name),
        fl = lit(field),
        s = lit(&f.column()),
        p = lit(&prev),
        v = lit(version),
        o = lit(&kept),
        l = lit(&live),
    ));
    end
}

/// A seal's statements (increment 13): its record in `$seals`, the
/// backfill, and the end that lands once it verifies.
pub(super) struct SealStep {
    pub(super) backfill: BackfillStep,
    pub(super) record: Vec<String>,
    pub(super) after: Vec<String>,
}

/// The name `seal.keep_plaintext` keeps a sealed field's plaintext column
/// under, orphaned.
pub fn kept_plaintext_column(field: &ordo_schema::Field) -> String {
    format!("{}$plaintext", field.column())
}
