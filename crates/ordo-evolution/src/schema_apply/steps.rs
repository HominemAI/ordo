use super::choices::{Fill, FillMapping};
use super::map::{mapping_fits, money_places, stored_sql};
use super::migration_value::{is_migration_value, migration_value};
use super::statement::{Phase, Refused, Step};
use ordo_exec::Pool;
use ordo_schema::diff::Change;

/// **A split or merge in a stored step** (B12, `plan-versions.md`
/// increment 15b). Its new fields are backfills ([`BackfillStep`], code
/// `B12`); this is the rest: the old fields, and the reverse rule for each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapStep {
    pub entity: String,
    /// The old fields.
    pub from: Vec<String>,
    /// The new fields.
    pub to: Vec<String>,
    /// Each old field's reverse, where one was given.
    pub reverse: Vec<ReverseSet>,
    /// An old field has no reverse, and `--one-way` accepted it.
    pub one_way: bool,
}

/// One old field kept current from the new ones while the new version
/// writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReverseSet {
    pub field: String,
    pub column: String,
    /// The expression as written.
    pub mapping: String,
    /// It lowered to SQL over the new version's columns.
    pub sql: String,
    /// The version before requires it, so a write the reverse leaves
    /// empty is refused by name.
    pub required: bool,
}

/// The code of a reverse function's fill: a backfill of an old field from
/// the new ones, over the rows the new version wrote, run by a revert.
pub const REVERSE_FILL_CODE: &str = "B12R";

impl ReverseSet {
    /// A reverse by a backend function (`fn <name> ...`), or `None` for an
    /// expression.
    pub fn function(&self) -> Option<FillMapping> {
        if !self.mapping.trim_start().starts_with("fn ") {
            return None;
        }
        FillMapping::parse(&self.mapping)
            .ok()
            .filter(|m| matches!(m, FillMapping::Function { .. }))
    }

    /// The fill a revert runs for a reverse function: the old column of
    /// `entity`, by the function, over the rows the new version wrote.
    /// `ty` is the old column's type.
    pub fn fill(&self, entity: &str, ty: &str) -> Option<BackfillStep> {
        Some(BackfillStep {
            code: REVERSE_FILL_CODE,
            entity: entity.to_string(),
            field: self.field.clone(),
            column: self.column.clone(),
            column_ty: ty.to_string(),
            mapping: self.function()?,
            sql: None,
            fallback_sql: None,
            audit: ordo_commandlog::BackfillAudit::Summarised,
            sealing_from: None,
            indexing_from: None,
            kept_plaintext: None,
        })
    }
}

impl MapStep {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "entity": self.entity,
            "from": self.from,
            "to": self.to,
            "reverse": self.reverse.iter().map(|r| serde_json::json!({
                "field": r.field, "column": r.column, "mapping": r.mapping,
                "sql": r.sql, "required": r.required,
            })).collect::<Vec<_>>(),
            "oneWay": self.one_way,
        })
    }

    pub fn from_json(v: &serde_json::Value) -> Option<MapStep> {
        let names = |k: &str| -> Option<Vec<String>> {
            v[k].as_array()?
                .iter()
                .map(|x| x.as_str().map(String::from))
                .collect()
        };
        Some(MapStep {
            entity: v["entity"].as_str()?.to_string(),
            from: names("from")?,
            to: names("to")?,
            reverse: v["reverse"]
                .as_array()?
                .iter()
                .map(|r| {
                    Some(ReverseSet {
                        field: r["field"].as_str()?.to_string(),
                        column: r["column"].as_str()?.to_string(),
                        mapping: r["mapping"].as_str()?.to_string(),
                        sql: r["sql"].as_str()?.to_string(),
                        required: r["required"].as_bool()?,
                    })
                })
                .collect::<Option<Vec<_>>>()?,
            one_way: v["oneWay"].as_bool()?,
        })
    }

    /// Every map of a stored receipt.
    pub fn all_of(receipt: &serde_json::Value) -> Vec<MapStep> {
        receipt["maps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(MapStep::from_json)
            .collect()
    }
}

/// One unique or check held to a step's close ([`Triaged::held`](super::Triaged::held)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub entity: String,
    /// The constraint's name in the database.
    pub name: String,
    pub kind: HeldKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldKind {
    /// A unique over `columns`, within a space. `distinct_nulls`: two nulls
    /// do not collide (a blind index); otherwise they do.
    Unique {
        fields: Vec<String>,
        columns: Vec<String>,
        distinct_nulls: bool,
    },
    /// A row invariant: `sql` over the row's own columns.
    Check { source: String, sql: String },
}

impl Held {
    pub fn to_json(&self) -> serde_json::Value {
        match &self.kind {
            HeldKind::Unique {
                fields,
                columns,
                distinct_nulls,
            } => serde_json::json!({
                "entity": self.entity, "name": self.name, "kind": "unique",
                "fields": fields, "columns": columns, "distinctNulls": distinct_nulls,
            }),
            HeldKind::Check { source, sql } => serde_json::json!({
                "entity": self.entity, "name": self.name, "kind": "check",
                "source": source, "sql": sql,
            }),
        }
    }

    pub fn from_json(v: &serde_json::Value) -> Option<Held> {
        let strings = |k: &str| -> Option<Vec<String>> {
            v[k].as_array()?
                .iter()
                .map(|c| c.as_str().map(String::from))
                .collect()
        };
        let kind = match v["kind"].as_str()? {
            "unique" => HeldKind::Unique {
                fields: strings("fields")?,
                columns: strings("columns")?,
                distinct_nulls: v["distinctNulls"].as_bool()?,
            },
            "check" => HeldKind::Check {
                source: v["source"].as_str()?.to_string(),
                sql: v["sql"].as_str()?.to_string(),
            },
            _ => return None,
        };
        Some(Held {
            entity: v["entity"].as_str()?.to_string(),
            name: v["name"].as_str()?.to_string(),
            kind,
        })
    }

    /// What a written row must hold, as SQL over its own table
    /// (`"<entity>"`): the guard the host runs on each row a moving version
    /// writes while the constraint is held.
    pub fn holds(&self) -> String {
        let t = ordo_schema::ddl::q(&self.entity);
        match &self.kind {
            HeldKind::Unique {
                columns,
                distinct_nulls,
                ..
            } => {
                let cols: Vec<String> = columns.iter().map(|c| ordo_schema::ddl::q(c)).collect();
                let join = |op: &dyn Fn(&str) -> String| {
                    cols.iter().map(|c| op(c)).collect::<Vec<_>>().join(" AND ")
                };
                let other = |same: String| {
                    format!(
                        "EXISTS (SELECT 1 FROM {t} AS o WHERE o.\"$space\" = {t}.\"$space\" \
                         AND o.\"id\" <> {t}.\"id\" AND {same})"
                    )
                };
                // Spelled with `=` so the held index ([`Held::index`]) is
                // read: `IS NOT DISTINCT FROM`, or an `OR` for the nulls, is
                // not indexable, and the table would be read for each row.
                let equal = other(join(&|c| format!("o.{c} = {t}.{c}")));
                if *distinct_nulls {
                    format!("NOT {equal}")
                } else {
                    // Two nulls collide too. Asked only of a row that holds
                    // a null there, which a required field never does.
                    let present = join(&|c| format!("{t}.{c} IS NOT NULL"));
                    let alike = other(join(&|c| format!("o.{c} IS NOT DISTINCT FROM {t}.{c}")));
                    format!("NOT {equal} AND ({present} OR NOT {alike})")
                }
            }
            // Postgres passes a check whose result is null.
            HeldKind::Check { sql, .. } => format!("coalesce(({sql}), true)"),
        }
    }

    /// **The plain index a held unique's guard reads** (11b part 5):
    /// `(index name, CREATE INDEX CONCURRENTLY …)` over the space and the
    /// unique's columns, made once the expand has made them and dropped at
    /// the close. Without it the guard reads the whole table for each row
    /// written. `None` for a check, whose guard reads the row alone.
    pub fn index(&self) -> Option<(String, String)> {
        let HeldKind::Unique { columns, .. } = &self.kind else {
            return None;
        };
        let mut name = format!("{}$held", self.name);
        if name.len() > 63 {
            let mut cut = 63;
            while !name.is_char_boundary(cut) {
                cut -= 1;
            }
            name.truncate(cut);
        }
        let cols = std::iter::once(ordo_schema::ddl::q(ordo_schema::SPACE_COLUMN))
            .chain(columns.iter().map(|c| ordo_schema::ddl::q(c)))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS {} ON {} ({cols});\n",
            ordo_schema::ddl::q(&name),
            ordo_schema::ddl::q(&self.entity)
        );
        Some((name, sql))
    }

    /// The guard's rule, and what it asks, in words. `to` is the version
    /// that adds it.
    pub fn rule(&self, to: &str) -> (String, String) {
        match &self.kind {
            HeldKind::Unique { fields, .. } => (
                format!("holds the unique `{}` that `{to}` adds", self.name),
                format!("{} unique in its space", fields.join(", ")),
            ),
            HeldKind::Check { source, .. } => (
                format!("holds the check `{}` that `{to}` adds", self.name),
                format!("check {source}"),
            ),
        }
    }

    /// The rows that break it, `space/id`, at most `limit`: what a close
    /// names when the constraint would not land.
    pub async fn breaking(
        &self,
        pool: &Pool,
        limit: usize,
    ) -> Result<Vec<String>, ordo_fault::StoreFault> {
        let t = ordo_schema::ddl::q(&self.entity);
        let sql = match &self.kind {
            // One pass: the rows of each duplicated key, in a space.
            HeldKind::Unique {
                columns,
                distinct_nulls,
                ..
            } => {
                let cols = columns
                    .iter()
                    .map(|c| ordo_schema::ddl::q(c))
                    .collect::<Vec<_>>();
                let present = if *distinct_nulls {
                    format!(
                        "WHERE {}",
                        cols.iter()
                            .map(|c| format!("{c} IS NOT NULL"))
                            .collect::<Vec<_>>()
                            .join(" AND ")
                    )
                } else {
                    String::new()
                };
                format!(
                    "SELECT \"$space\", \"id\"::text FROM (SELECT \"$space\", \"id\", \
                     count(*) OVER (PARTITION BY \"$space\", {k}) AS n FROM {t} {present}) d \
                     WHERE n > 1 ORDER BY \"$space\", \"id\" LIMIT {limit}",
                    k = cols.join(", ")
                )
            }
            HeldKind::Check { sql, .. } => format!(
                "SELECT \"$space\", \"id\"::text FROM {t} WHERE NOT coalesce(({sql}), true) \
                 ORDER BY \"$space\", \"id\" LIMIT {limit}"
            ),
        };
        let rows = pool.rows(&sql).await.map_err(ordo_exec::store_fault)?;
        Ok(rows
            .into_iter()
            .map(|r| {
                format!(
                    "{}/{}",
                    r.first().cloned().flatten().unwrap_or_default(),
                    r.get(1).cloned().flatten().unwrap_or_default()
                )
            })
            .collect())
    }
}

/// A statement a stored receipt's `after` holds, as [`execute`](super::execute) runs it: a
/// `VALIDATE CONSTRAINT` runs after the transaction, on its own (§3.7).
pub fn after_step(sql: &str) -> Step {
    let sql = sql.trim_end();
    let validate = sql
        .strip_prefix("ALTER TABLE ")
        .and_then(|rest| rest.split_once(" VALIDATE CONSTRAINT "))
        .map(|(table, name)| {
            let unq = |s: &str| {
                s.trim()
                    .trim_end_matches(';')
                    .trim_matches('"')
                    .replace("\"\"", "\"")
            };
            (unq(table), unq(name))
        });
    match validate {
        Some((table, name)) => Step {
            code: "C9",
            phase: Phase::Validate,
            sql: format!("{sql}\n"),
            index: None,
            constraint: Some(name),
            table,
        },
        None => Step {
            code: "B",
            phase: Phase::Alter,
            sql: format!("{sql}\n"),
            index: None,
            constraint: None,
            table: String::new(),
        },
    }
}

/// One backfill a step runs, as rendered (`plan-backfill-dual-writes.md`
/// §2). Everything in it is in the receipt, so in the plan digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfillStep {
    /// `A6` (the creators of an entity that gains `acl`), `B2` (a new
    /// required field), `B1` (one whose default is worked out
    /// at the write) or `B5` (an optional field made required).
    pub code: &'static str,
    pub entity: String,
    pub field: String,
    /// The physical column filled.
    pub column: String,
    /// Its Postgres type.
    pub column_ty: String,
    pub mapping: FillMapping,
    /// The mapping lowered to SQL over the row's own columns. `None` for a
    /// backfill function, which computes values outside the database.
    pub sql: Option<String>,
    /// A backfill function's `else <expression>`, lowered to SQL over the
    /// row's own columns: the value a row the function fails on takes.
    pub fallback_sql: Option<String>,
    pub audit: ordo_commandlog::BackfillAudit,
    /// A sealed backfill (B7): the plaintext column the seal reads. The
    /// filled `column` is a new `bytea` beside it; once verified, the
    /// plaintext column is dropped and the sealed one takes its name.
    pub sealing_from: Option<String>,
    /// A blind-index backfill (B8): the sealed column each row's index is
    /// computed from. The filled `column` is `<field>$bidx`, made
    /// `NOT NULL` once verified.
    pub indexing_from: Option<String>,
    /// `seal.keep_plaintext`: the name the plaintext column is kept under,
    /// orphaned, instead of being dropped.
    pub kept_plaintext: Option<String>,
}

impl BackfillStep {
    pub fn to_json(&self) -> serde_json::Value {
        let mut j = serde_json::json!({
            "code": self.code,
            "entity": self.entity,
            "field": self.field,
            "column": self.column,
            "type": self.column_ty,
            "mapping": self.mapping.text(),
            "sql": self.sql,
            "audit": self.audit.as_str(),
        });
        // Present only on a sealed backfill, so every plan stored before
        // them keeps its digest.
        if let Some(plain) = &self.sealing_from {
            j["sealFrom"] = serde_json::json!(plain);
        }
        if let Some(kept) = &self.kept_plaintext {
            j["keptAs"] = serde_json::json!(kept);
        }
        if let Some(from) = &self.indexing_from {
            j["indexFrom"] = serde_json::json!(from);
        }
        // Present only on a function fill with a fallback.
        if let Some(f) = &self.fallback_sql {
            j["fallbackSql"] = serde_json::json!(f);
        }
        // Present only on an entity rename's copy.
        if let FillMapping::Copy(from) = &self.mapping {
            j["copyFrom"] = serde_json::json!(from);
        }
        // Present only on an entity that becomes a tree.
        if let FillMapping::Tree { parent } = &self.mapping {
            j["treeOf"] = serde_json::json!(parent);
        }
        // Present only on an entity that gains `acl`.
        if let FillMapping::Creator(g) = &self.mapping {
            j["creatorOf"] = g.to_json();
        }
        // Present only on an entity split's copy.
        if let FillMapping::Part {
            whole,
            link,
            key,
            access,
        } = &self.mapping
        {
            j["partOf"] = serde_json::json!({ "whole": whole, "link": link, "key": key });
            // Present only on a part with `acl` of its own, so every plan
            // stored before keeps its digest.
            if let Some(a) = access {
                j["partOf"]["access"] = a.to_json();
            }
        }
        // Present only on a move's or a merge's copy.
        if let FillMapping::Merge {
            from,
            link,
            key,
            columns,
            merge,
            pick,
        } = &self.mapping
        {
            j["mergeFrom"] = serde_json::json!({
                "from": from, "link": link, "key": key, "columns": columns, "merge": merge,
            });
            // Present only on a move through a link that is not unique.
            if let Some(p) = pick {
                j["mergeFrom"]["pick"] = serde_json::json!(p);
            }
        }
        j
    }

    /// A move's or a merge's copy: the entity the rows come from, its link,
    /// the moved columns, and whether it is a merge.
    pub fn merge_from(&self) -> Option<(&str, &str, &[String], bool)> {
        match &self.mapping {
            FillMapping::Merge {
                from,
                link,
                columns,
                merge,
                ..
            } => Some((from, link, columns, *merge)),
            _ => None,
        }
    }

    /// A move through a link that is not unique: its rule.
    pub fn pick(&self) -> Option<ordo_exec::pick::PickMove> {
        self.mapping.pick()
    }

    /// An entity that becomes a tree: where each row sits, by its parent.
    pub fn tree(&self) -> Option<super::TreePlaces<'_>> {
        match &self.mapping {
            FillMapping::Tree { parent } => Some(super::TreePlaces {
                entity: &self.entity,
                parent,
            }),
            _ => None,
        }
    }

    /// An entity that gains `acl`: who each row goes to.
    pub fn creator(&self) -> Option<&crate::creator_grants::CreatorGrants> {
        match &self.mapping {
            FillMapping::Creator(g) => Some(g),
            _ => None,
        }
    }

    /// The fill gives a value the migration makes (`today`, `now`,
    /// `newid`): another each time it runs.
    pub fn is_migration_value(&self) -> bool {
        self.sql.as_deref().is_some_and(is_migration_value)
    }

    /// An entity split's copy: the whole, its link and the part's key.
    pub fn part_of(&self) -> Option<(&str, &str, &str)> {
        match &self.mapping {
            FillMapping::Part {
                whole, link, key, ..
            } => Some((whole, link, key)),
            _ => None,
        }
    }

    /// An entity split's copy whose part declares `acl`: the access rows
    /// each part row starts with.
    pub fn part_access(&self) -> Option<&ordo_exec::overlay::PartAccess> {
        match &self.mapping {
            FillMapping::Part { access, .. } => access.as_ref(),
            _ => None,
        }
    }

    /// An entity rename's copy: the old table, when this backfill is one.
    pub fn copy_from(&self) -> Option<&str> {
        match &self.mapping {
            FillMapping::Copy(from) => Some(from),
            _ => None,
        }
    }

    /// Read one back from a stored receipt ([`BackfillStep::to_json`]).
    pub fn from_json(v: &serde_json::Value) -> Option<BackfillStep> {
        let code = match v["code"].as_str()? {
            "A6" => "A6",
            "B1" => "B1",
            "B2" => "B2",
            "B9" => "B9",
            "B4" => "B4",
            "B5" => "B5",
            "B12" => "B12",
            "B13" => "B13",
            "B14" => "B14",
            "B7" => "B7",
            "B8" => "B8",
            "B10" => "B10",
            _ => return None,
        };
        Some(BackfillStep {
            code,
            entity: v["entity"].as_str()?.to_string(),
            field: v["field"].as_str()?.to_string(),
            column: v["column"].as_str()?.to_string(),
            column_ty: v["type"].as_str()?.to_string(),
            // A seal's mapping is `seal`, which reads back as no expression.
            mapping: if v["sealFrom"].is_string() {
                FillMapping::Seal
            } else if v["indexFrom"].is_string() {
                FillMapping::BlindIndex
            } else if let Some(from) = v["copyFrom"].as_str() {
                FillMapping::Copy(from.to_string())
            } else if let Some(parent) = v["treeOf"].as_str() {
                FillMapping::Tree {
                    parent: parent.to_string(),
                }
            } else if v["creatorOf"].is_object() {
                FillMapping::Creator(crate::creator_grants::CreatorGrants::from_json(
                    v["entity"].as_str()?,
                    &v["creatorOf"],
                )?)
            } else if v["partOf"].is_object() {
                FillMapping::Part {
                    whole: v["partOf"]["whole"].as_str()?.to_string(),
                    link: v["partOf"]["link"].as_str()?.to_string(),
                    key: v["partOf"]["key"].as_str()?.to_string(),
                    access: ordo_exec::overlay::PartAccess::from_json(&v["partOf"]["access"]),
                }
            } else if v["mergeFrom"].is_object() {
                let m = &v["mergeFrom"];
                FillMapping::Merge {
                    from: m["from"].as_str()?.to_string(),
                    link: m["link"].as_str()?.to_string(),
                    key: m["key"].as_str()?.to_string(),
                    columns: m["columns"]
                        .as_array()?
                        .iter()
                        .map(|c| c.as_str().map(String::from))
                        .collect::<Option<Vec<_>>>()?,
                    merge: m["merge"].as_bool()?,
                    pick: m["pick"].as_str().map(String::from),
                }
            } else {
                FillMapping::parse(v["mapping"].as_str()?).ok()?
            },
            sql: v["sql"].as_str().map(String::from),
            fallback_sql: v["fallbackSql"].as_str().map(String::from),
            audit: match v["audit"].as_str()? {
                "images" => ordo_commandlog::BackfillAudit::Images,
                _ => ordo_commandlog::BackfillAudit::Summarised,
            },
            sealing_from: v["sealFrom"].as_str().map(String::from),
            kept_plaintext: v["keptAs"].as_str().map(String::from),
            indexing_from: v["indexFrom"].as_str().map(String::from),
        })
    }
}

/// The backfill for a B1, B2 or B5 change the plan fills, or the refusal.
pub(super) fn backfill_step(
    c: &Change,
    e: &ordo_schema::Entity,
    field: &str,
    fill: &Fill,
) -> Result<BackfillStep, Box<Refused>> {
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
    // A function fills a sealed field (owner ruling 2026-11-30, ask 4):
    // the fill seals its answer under the row's space key. A fill of a
    // blind-indexed field stays refused (owner, 2026-12-06: "Refuse, warn,
    // offer alternatives"): the digest column is `NOT NULL` and the chunk
    // writes no digest. The ways round are `evolve::fix_for`'s, each proved
    // by a test in `ordo-evolution/tests/backfill.rs`.
    if f.indexed {
        return Err(refuse(
            "sealed_backfill_not_built",
            format!(
                "`{}.{field}` has a blind index (`sealed indexed`). A backfill fill cannot \
                 write its digest yet, so the fill is refused rather than leave an index \
                 that finds nothing",
                e.name
            ),
        ));
    }
    let by_function = matches!(fill.mapping, FillMapping::Function { .. });
    if f.sealed && !by_function {
        return Err(refuse(
            "sealed_backfill_not_built",
            format!(
                "`{}.{field}` is sealed: a sealed backfill needs a key lease per space and no \
                 plaintext dual write (plan-versions.md increment 13). Fill it in a version \
                 before the one that seals it",
                e.name
            ),
        ));
    }
    if f.is_content() {
        return Err(refuse(
            "mapping_invalid",
            format!(
                "`{}.{field}` is a file: a handle is minted by an upload, never computed",
                e.name
            ),
        ));
    }
    // An expression over the row's own fields, lowered to SQL.
    let lower = |src: &str| -> Result<String, Box<Refused>> {
        if let Some(own) = migration_value(e, f, src) {
            return own
                .map(str::to_string)
                .map_err(|why| refuse("mapping_invalid", why));
        }
        let expr = ordo_syntax::parse_expr(src).map_err(|err| {
            refuse(
                "mapping_invalid",
                format!("the mapping `{src}` does not parse: {err}"),
            )
        })?;
        // The row's own fields, without the one being filled: it holds
        // nothing yet.
        let fields: Vec<ordo_schema::Field> = e
            .fields
            .iter()
            .filter(|x| x.name != field)
            .cloned()
            .collect();
        let sql = ordo_schema::check::render_mapping(&e.name, &fields, &expr)
            .map_err(|err| refuse("mapping_invalid", format!("{}: {}", err.code, err.message)))?;
        if money_places(f).is_some() {
            if let Some((class, why)) = mapping_fits(&e.name, f, &fields, &expr, src, "") {
                return Err(refuse(class, why));
            }
        }
        Ok(stored_sql(f, &sql))
    };
    let mut fallback_sql = None;
    let sql = match &fill.mapping {
        FillMapping::Expr(src) => Some(lower(src)?),
        FillMapping::Function { fallback, .. } => {
            if let Some(src) = fallback {
                // A fallback is computed in the database: for a sealed
                // field that is plaintext in a migration (D9).
                if f.sealed {
                    return Err(refuse(
                        "mapping_invalid",
                        format!(
                            "`{}.{field}` is sealed, and `else {src}` would compute its value \
                             in the database as plaintext. Drop `else`: a row the function \
                             fails on is listed, and a run again retries it",
                            e.name
                        ),
                    ));
                }
                fallback_sql = Some(lower(src)?);
            }
            None
        }
        FillMapping::Seal
        | FillMapping::BlindIndex
        | FillMapping::Copy(_)
        | FillMapping::Tree { .. }
        | FillMapping::Creator(_)
        | FillMapping::Part { .. }
        | FillMapping::Merge { .. } => {
            return Err(refuse(
                "mapping_invalid",
                format!("`seal` is not a fill: a stored plan seals `{}.{field}` when the version declares it `sealed`", e.name),
            ))
        }
    };
    if fill.audit == ordo_commandlog::BackfillAudit::Images
        && e.fields.iter().any(|x| x.sealed || x.is_content())
    {
        return Err(refuse(
            "backfill_images_unsupported",
            format!(
                "`{}` has a sealed or file field, and full images of its rows need the custody \
                 the write path uses. Leave `--audit-images` off for `{}.{field}`: the \
                 summarised record is the default",
                e.name, e.name
            ),
        ));
    }
    Ok(BackfillStep {
        code: c.code(),
        entity: e.name.clone(),
        field: field.to_string(),
        column: f.column(),
        column_ty: ordo_schema::ddl::column_ty(f),
        mapping: fill.mapping.clone(),
        sql,
        audit: fill.audit,
        sealing_from: None,
        kept_plaintext: None,
        fallback_sql,
        indexing_from: None,
    })
}
