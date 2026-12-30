use super::assessed::Probe;
use super::conversions::{json_conversion, JsonConversion};
use super::tree::{parent_of, TreePlaces};
use super::SAMPLE;
use ordo_exec::migrate;
use ordo_exec::Pool;
use ordo_schema::diff::Change;
use ordo_schema::{LiveShape, Schema};

// ── the probes, per class ───────────────────────────────────────────────

/// The C1/C2 answer for a constraint whose column the live table does not
/// have yet — a `unique` arriving on the same deploy as the field it
/// constrains.
///
/// `duplicates` cannot be asked: `GROUP BY` over a column that does not
/// exist is a SQL error, and reporting that as `probe_unavailable` would
/// tell an operator the database was unreachable when in fact the answer is
/// known and is usually **no**.
///
/// It is known because of the null rule. The new column arrives either
/// nullable — every row null — or `NOT NULL DEFAULT <lit>` — every row the
/// same literal; and DL's `null == null` is TRUE, so `ddl_for` emits
/// `NULLS NOT DISTINCT` and both cases collide identically. So a space
/// holding two or more rows violates the constraint the instant it lands,
/// and no probe of the existing data can say otherwise. This is the C1 note
/// stated at its sharpest: the change every other SQL system would accept
/// on a nullable column is the one Ordo cannot.
pub(super) async fn absent_column_unique(
    pool: &Pool,
    entity: &str,
    what: String,
) -> Result<Probe, ordo_exec::PoolError> {
    let extent = migrate::extent(pool, entity).await?;
    if extent.rows < 2 {
        return Ok(Probe::Clean(format!(
            "{what}: the column arrives with this deploy and `{entity}` holds \
             {} row(s), so nothing can collide",
            extent.rows
        )));
    }
    Ok(Probe::Dirty {
        what: format!("{what}: the column arrives with this deploy"),
        lines: vec![
            format!(
                "`{entity}` holds {} row(s) across {} space(s), and every one of them",
                extent.rows, extent.spaces
            ),
            "gets the SAME value — null for an optional field, the literal for a".into(),
            "defaulted one. DL's `null == null` is TRUE, so the generated DDL is".into(),
            "`UNIQUE NULLS NOT DISTINCT` and at most ONE such row per space is".into(),
            "admissible. Author this as two deploys: add the field, backfill".into(),
            "distinct values, then add the `unique`.".into(),
        ],
    })
}

/// Ask the database the one question the change's class needs answered.
pub async fn probe(
    pool: &Pool,
    schema: &Schema,
    live: &LiveShape,
    c: &Change,
) -> Result<Probe, ordo_exec::PoolError> {
    // Every probe below reads a column. One that the live table does not
    // have yet is not an error and not a clean answer — it is its own
    // question, and asking the database the first one would only produce a
    // syntax error dressed as an outage.
    let live_has = |entity: &str, cols: &[String]| {
        live.table(entity)
            .is_some_and(|t| cols.iter().all(|c| t.columns.contains_key(c)))
    };
    match c {
        // C1/C2 — duplicates, and the null rule that comes with them.
        Change::AddUnique { entity, column, .. } => {
            let what = format!("duplicates over `{entity}`.`{column}`");
            if !live_has(entity, std::slice::from_ref(column)) {
                return absent_column_unique(pool, entity, what).await;
            }
            let found =
                migrate::duplicates(pool, entity, std::slice::from_ref(column), SAMPLE).await?;
            Ok(dup_report(what, found))
        }
        Change::AddCompositeUnique { entity, key, .. } => {
            let cols = resolve_columns(schema, entity, key);
            let what = format!("duplicates over `{entity}` ({})", key.join(", "));
            if !live_has(entity, &cols) {
                return absent_column_unique(pool, entity, what).await;
            }
            let found = migrate::duplicates(pool, entity, &cols, SAMPLE).await?;
            Ok(dup_report(what, found))
        }
        // C3 — values outside the set.
        Change::AddEnum {
            entity,
            field,
            values,
            ..
        } => {
            let what = format!("values outside the set on `{entity}`.`{field}`");
            if !live_has(entity, std::slice::from_ref(field)) {
                return Ok(Probe::Clean(format!(
                    "{what}: the column arrives with this deploy, so it holds only its \
                     declared default"
                )));
            }
            let found = migrate::out_of_enum(pool, entity, field, values, SAMPLE).await?;
            if found.is_empty() {
                return Ok(Probe::Clean(what));
            }
            Ok(Probe::Dirty {
                what: format!("{what}: {} distinct offending value(s)", found.len()),
                lines: found
                    .iter()
                    .map(|o| {
                        format!(
                            "space `{}`  value {}  {} row(s)",
                            o.space,
                            o.value.as_deref().unwrap_or("NULL"),
                            o.rows
                        )
                    })
                    .collect(),
            })
        }
        // C5 — refs with no target.
        Change::AddForeignKey {
            entity,
            field,
            target,
            ..
        } => {
            let what = format!("dangling refs on `{entity}`.`{field}` → `{target}`");
            if !live_has(entity, std::slice::from_ref(field)) {
                return Ok(Probe::Clean(format!(
                    "{what}: the ref column arrives with this deploy, so it names nothing yet"
                )));
            }
            let found = migrate::dangling_refs(pool, entity, field, target).await?;
            if found.is_empty() {
                return Ok(Probe::Clean(what));
            }
            Ok(Probe::Dirty {
                what,
                lines: found
                    .iter()
                    .map(|d| {
                        format!(
                            "space `{}`  {} row(s) name a target that does not exist in \
                             that space",
                            d.space, d.rows
                        )
                    })
                    .collect(),
            })
        }
        // C9 — rows the invariant would refuse. An empty table has none
        // and is not asked; a check over a column that arrives with this
        // deploy would fail on every existing row (a null ordering
        // predicate is FALSE under the language's table), and the count
        // says so in numbers rather than by construction.
        Change::AddCheck {
            entity,
            source,
            sql,
            ..
        } => {
            let what = format!("rows violating `check {source}` on `{entity}`");
            if migrate::extent(pool, entity).await?.rows == 0 {
                return Ok(Probe::Clean(format!(
                    "{what}: `{entity}` is empty, so no row can violate it"
                )));
            }
            let found = migrate::check_violations(pool, entity, sql).await?;
            if found.is_empty() {
                return Ok(Probe::Clean(what));
            }
            let total: i64 = found.iter().map(|n| n.rows).sum();
            Ok(Probe::Dirty {
                what: format!("{what}: {total} row(s) in {} space(s)", found.len()),
                lines: found
                    .iter()
                    .take(SAMPLE)
                    .map(|n| format!("space `{}`  {} row(s)", n.space, n.rows))
                    .collect(),
            })
        }
        // B2/B5 — a required column over rows that may hold null.
        Change::RequireField { entity, field }
        | Change::AddRequiredField { entity, field }
        | Change::AddExecutionTimeField { entity, field, .. } => {
            let what = format!("nulls in `{entity}`.`{field}`");
            // B2 with the column absent: there is no value to count, and no
            // value to write either. Every existing row needs one and the
            // program supplies none, so the answer is the row count.
            if !live_has(entity, std::slice::from_ref(field)) {
                let extent = migrate::extent(pool, entity).await?;
                if extent.rows == 0 {
                    return Ok(Probe::Clean(format!(
                        "{what}: `{entity}` is empty, so no row needs a value"
                    )));
                }
                return Ok(Probe::Dirty {
                    what: format!(
                        "{what}: {} existing row(s) in {} space(s) need a value this \
                         program does not declare",
                        extent.rows, extent.spaces
                    ),
                    lines: vec![
                        "state it in the stored plan:".into(),
                        format!("`ordo evolve --fill {entity}.{field}=<expression>`"),
                    ],
                });
            }
            let found = migrate::nulls(pool, entity, field).await?;
            if found.is_empty() {
                return Ok(Probe::Clean(what));
            }
            let total: i64 = found.iter().map(|n| n.rows).sum();
            Ok(Probe::Dirty {
                what: format!(
                    "{what}: {total} row(s) in {} space(s) hold null. State what \
                     they get in the stored plan: `ordo evolve --fill \
                     {entity}.{field}=<expression>`",
                    found.len()
                ),
                lines: found
                    .iter()
                    .take(SAMPLE)
                    .map(|n| format!("space `{}`  {} row(s)", n.space, n.rows))
                    .collect(),
            })
        }
        // B9 — rows whose parents do not make a tree. With no parent ref in
        // the database there is nothing to ask: the triage refuses by name.
        Change::MakeTree { entity } => {
            let parent = schema
                .native(entity)
                .and_then(parent_of)
                .map(|f| f.column())
                .filter(|p| live_has(entity, std::slice::from_ref(p)));
            match parent {
                Some(parent) => {
                    TreePlaces {
                        entity,
                        parent: &parent,
                    }
                    .probe(pool)
                    .await
                }
                None => Ok(Probe::None),
            }
        }
        // B10 — a normalization change over a column that carries a unique.
        Change::Normalize {
            entity,
            field,
            to: Some(norm),
            ..
        } => {
            let declared = schema.native(entity).and_then(|e| e.field(field));
            let unique = declared.is_some_and(|f| f.unique);
            let what = format!("collisions under `normalize({norm})` on `{entity}`.`{field}`");
            // A sealed value is ciphertext, which SQL cannot fold. Its
            // collisions are equal blind indexes, found by the backfill
            // that computes them, at its end (B10).
            if declared.is_some_and(|f| f.sealed) {
                return Ok(Probe::Clean(format!(
                    "{what}: the values are sealed, so collisions are found over the blind \
                     indexes the backfill computes, before its end"
                )));
            }
            if !unique {
                return Ok(Probe::Clean(format!(
                    "{what}: the column carries no unique, so a merge loses no row"
                )));
            }
            let mapping = match norm.as_str() {
                "lower" => "lower({})",
                // The only other mapping the schema can carry today is
                // none. An unknown one is a refusal rather than a guess:
                // probing with the wrong expression answers a different
                // question and looks like an answer to this one.
                _ => {
                    return Ok(Probe::Dirty {
                        what: format!("`{norm}` is not a normalization this probe can express"),
                        lines: vec![
                            "the probe must apply the SAME mapping the backfill will".into()
                        ],
                    })
                }
            };
            let found = migrate::collisions(pool, entity, field, mapping, SAMPLE).await?;
            Ok(dup_report(what, found))
        }
        // B7/B8 — a sealed transform. The epochs must be checked before a
        // plan is offered, and a plan holds no key custody.
        // B7 from plaintext: nothing sealed yet, so no epoch to check. A
        // stored plan seals every row through the worker (increment 13).
        Change::SealField { entity, field } if live_has(entity, std::slice::from_ref(field)) => {
            let extent = migrate::extent(pool, entity).await?;
            Ok(Probe::Clean(format!(
                "`{entity}`.`{field}` to seal: {} row(s) in {} space(s), one key lease per \
                 space; the plaintext column is dropped once the seal verifies",
                extent.rows, extent.spaces
            )))
        }
        Change::SealField { entity, field } | Change::IndexSealedField { entity, field } => {
            let epochs = migrate::sealed_epochs(pool, entity, field).await.ok();
            let mut lines = vec![
                "every row in every space must be opened, transformed and RE-SEALED under"
                    .to_string(),
                "the current epoch, one key lease per space, inside one freeze window (§7.3)"
                    .to_string(),
            ];
            if let Some(e) = &epochs {
                for x in e.iter().take(SAMPLE) {
                    lines.push(format!(
                        "space `{}`  epoch {}  {} row(s)",
                        x.space, x.epoch, x.rows
                    ));
                }
            }
            lines.push(
                "a row under a DESTROYED epoch cannot be transformed, and writing null in"
                    .to_string(),
            );
            lines.push(
                "its place would be the platform deciding to lose data — so epoch liveness"
                    .to_string(),
            );
            lines.push(
                "must be checked against custody, which a read-only plan does not hold".to_string(),
            );
            Ok(Probe::Dirty {
                what: "sealed_epochs_unverified".into(),
                lines,
            })
        }
        // B3 between `text` and `json` (28b): every stored text must be a
        // JSON document before the column can become `jsonb`.
        Change::ChangeType {
            entity,
            field,
            live,
            declared,
        } if json_conversion(live, declared) == Some(JsonConversion::TextToJson) => {
            let what = format!("`{entity}`.`{field}` values that are not JSON");
            let Some(f) = schema.native(entity).and_then(|e| e.field(field)) else {
                return Ok(Probe::None);
            };
            let t = ordo_schema::ddl::q(entity);
            let col = ordo_schema::ddl::q(&f.column());
            let rows = pool
                .rows(&format!(
                    "SELECT id FROM {t} WHERE {col} IS NOT NULL \
                     AND NOT pg_input_is_valid({col}, 'jsonb') ORDER BY id"
                ))
                .await?;
            if rows.is_empty() {
                return Ok(Probe::Clean(format!(
                    "{what}: none, so every stored value parses as a document"
                )));
            }
            let mut lines: Vec<String> = rows
                .iter()
                .take(SAMPLE)
                .map(|r| format!("row `{}`", r[0].clone().unwrap_or_default()))
                .collect();
            lines.push("rewrite these as JSON first, or keep the field `text`".into());
            Ok(Probe::Dirty {
                what: format!("{what}: {} row(s)", rows.len()),
                lines,
            })
        }
        Change::ChangeType { live, declared, .. }
            if json_conversion(live, declared) == Some(JsonConversion::JsonToText) =>
        {
            Ok(Probe::Clean(
                "a document becomes its JSON text, which every document has".into(),
            ))
        }
        _ => Ok(Probe::None),
    }
}

pub(super) fn dup_report(what: String, found: Vec<migrate::Duplicate>) -> Probe {
    if found.is_empty() {
        return Probe::Clean(what);
    }
    let mut lines: Vec<String> = found
        .iter()
        .map(|d| {
            format!(
                "space `{}`  value {}  {} row(s)",
                d.space,
                d.value.as_deref().unwrap_or("NULL"),
                d.rows
            )
        })
        .collect();
    // §5's C1 note, in the words it asks for. DL's `null == null` is TRUE,
    // so `ddl_for` emits `UNIQUE NULLS NOT DISTINCT` and a nullable unique
    // column admits at most ONE null row per space. This is the line that
    // stops an operator concluding the tool is broken.
    if found.iter().any(|d| d.value.is_none()) {
        lines.push("DL's `null == null` is TRUE, so the generated DDL is `UNIQUE NULLS NOT".into());
        lines.push(
            "DISTINCT` and at most ONE null row per space is admissible. Every other SQL".into(),
        );
        lines.push("system would accept this table.".into());
    }
    Probe::Dirty { what, lines }
}

/// A composite key names FIELDS; the constraint lands on COLUMNS, and for a
/// sealed field those differ. `ddl_for` refuses a composite key over a
/// sealed field outright, so this only has to be right for the plain case —
/// but it is written from the same rule rather than assuming it.
pub(super) fn resolve_columns(schema: &Schema, entity: &str, key: &[String]) -> Vec<String> {
    let Some(e) = schema.native(entity) else {
        return key.to_vec();
    };
    key.iter()
        .map(|name| match e.field(name) {
            Some(f) if f.indexed => f.index_column(),
            Some(f) => f.column(),
            None => name.clone(),
        })
        .collect()
}
