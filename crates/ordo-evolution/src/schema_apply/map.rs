use super::assessed::Probe;
use super::choices::{Choices, Fill, FillMapping};
use super::statement::Refused;
use super::steps::{BackfillStep, MapStep, ReverseSet};
use super::SAMPLE;
use ordo_exec::Pool;
use ordo_schema::diff::Change;
use ordo_schema::{LiveShape, Schema};

/// each new field the program requires, the rows whose mapping is null,
/// listed as `space/id` (never their values), up to [`SAMPLE`] per field,
/// with the count.
pub async fn unparsed(
    pool: &Pool,
    schema: &Schema,
    backfills: &[BackfillStep],
) -> Result<Probe, ordo_exec::PoolError> {
    let mut lines = Vec::new();
    let mut asked = Vec::new();
    for b in backfills.iter().filter(|b| b.code == "B12") {
        let required = schema
            .native(&b.entity)
            .and_then(|e| e.field(&b.field))
            .is_some_and(|f| !f.optional);
        let Some(sql) = b.sql.as_ref().filter(|_| required) else {
            continue;
        };
        asked.push(format!("`{}.{}`", b.entity, b.field));
        let t = ordo_schema::ddl::q(&b.entity);
        let count = pool
            .rows(&format!(
                "SELECT count(*)::text FROM {t} WHERE ({sql}) IS NULL"
            ))
            .await?
            .first()
            .and_then(|r| r.first().cloned().flatten())
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0);
        if count == 0 {
            continue;
        }
        let rows = pool
            .rows(&format!(
                "SELECT \"$space\", \"id\"::text FROM {t} WHERE ({sql}) IS NULL \
                 ORDER BY \"$space\", \"id\" LIMIT {SAMPLE}"
            ))
            .await?;
        let ids: Vec<String> = rows
            .iter()
            .map(|r| {
                format!(
                    "{}/{}",
                    r.first().cloned().flatten().unwrap_or_default(),
                    r.get(1).cloned().flatten().unwrap_or_default()
                )
            })
            .collect();
        lines.push(format!(
            "`{}.{}`: {count} row(s) the mapping `{}` does not parse: {}{}",
            b.entity,
            b.field,
            b.mapping.text(),
            ids.join(", "),
            if count as usize > ids.len() {
                ", ..."
            } else {
                ""
            }
        ));
    }
    let what = format!(
        "rows the split or merge does not parse, under {}",
        asked.join(", ")
    );
    Ok(if lines.is_empty() {
        Probe::Clean(what)
    } else {
        Probe::Dirty { what, lines }
    })
}

/// The parts of a split or merge in a stored plan: the expand, one
/// backfill per new field, the `NOT NULL`s that land at the close, and the
/// map.
pub type MapParts = (Vec<String>, Vec<BackfillStep>, Vec<String>, MapStep);

/// **A split or merge in a stored plan** (B12, increment 15b; `forward-gaps`
/// asks 8 and 18, owner: *"expand on prev"*).
///
/// - Each new field is added open to nulls and filled by the backfill
///   worker with its `--fill` expression, which reads the old fields. A
///   required one gets its `NOT NULL` at the close. A row the expression
///   does not parse (null) under a required field is listed by the
///   pre-check, and the step waits for it.
/// - Each old column is kept with its `NOT NULL`, so the version before
///   still loads. Its `--reverse` expression, over the new fields, keeps it
///   current while the new version writes; a required one with no default
///   takes a placeholder default its type's zero, which the reverse
///   replaces in the same write.
/// - An old field with no `--reverse` makes the step one way: refused
///   unless `--one-way` accepts it.
/// - Without a stored plan (`ordo apply`) it is refused: the mapping is a
///   plan option, never guessed.
pub fn map_step(
    c: &Change,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    from: &[ordo_schema::Field],
    to: &[String],
    choices: &Choices,
) -> Result<MapParts, Box<Refused>> {
    let old_names = from
        .iter()
        .map(|f| f.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    // The new fields' mappings read the old fields and every field the
    // two versions share, never another new one.
    let mut over: Vec<ordo_schema::Field> = e
        .fields
        .iter()
        .filter(|x| !to.contains(&x.name))
        .cloned()
        .collect();
    over.extend(from.iter().cloned());
    let cx = MapCx {
        c,
        e,
        from,
        to,
        choices,
        old_names,
        t: ordo_schema::ddl::q(&e.name),
        over,
    };
    cx.refuse_unstored()?;
    let mut out = MapOut::default();
    for name in to {
        cx.map_field(name, &mut out)?;
    }
    let (reverse, missing) = cx.reverse_sets()?;
    cx.refuse_one_way(&missing)?;
    cx.placeholder_defaults(live, &missing, &mut out.expand)?;
    let MapOut { expand, close, bfs } = out;
    let m = MapStep {
        entity: e.name.clone(),
        from: from.iter().map(|f| f.name.clone()).collect(),
        to: to.to_vec(),
        reverse,
        one_way: !missing.is_empty(),
    };
    Ok((expand, bfs, close, m))
}

/// What every part of [`map_step`] reads: the change, its entity, the
/// old fields and the new, the developer's choices, the old fields'
/// names as a refusal lists them, the quoted table, and the fields the
/// new fields' mappings read.
pub(super) struct MapCx<'a> {
    c: &'a Change,
    e: &'a ordo_schema::Entity,
    from: &'a [ordo_schema::Field],
    to: &'a [String],
    choices: &'a Choices,
    old_names: String,
    t: String,
    over: Vec<ordo_schema::Field>,
}

/// What [`map_step`] gathers over the new fields: the expand, the
/// `NOT NULL`s that land at the close, and one backfill per new field.
#[derive(Default)]
pub(super) struct MapOut {
    expand: Vec<String>,
    close: Vec<String>,
    bfs: Vec<BackfillStep>,
}

impl MapCx<'_> {
    /// A refusal of this split or merge.
    fn refuse(&self, class: &'static str, why: String) -> Box<Refused> {
        Box::new(Refused {
            change: self.c.clone(),
            class,
            why,
            run: None,
        })
    }

    /// Without a stored plan (`ordo apply`) it is refused: the mapping is
    /// a plan option, never guessed.
    fn refuse_unstored(&self) -> Result<(), Box<Refused>> {
        let (e, to, old_names) = (self.e, self.to, &self.old_names);
        if !self.choices.stored {
            return Err(self.refuse(
                "map_needs_stored_plan",
                format!(
                    "a split, a merge or a type change needs a mapping for each new field, which is a stored \
                     plan's option. Render it with `ordo evolve --from <version> --to <version> \
                     --fill {}.{}=<expression over {old_names}>`",
                    e.name, to[0]
                ),
            ));
        }
        Ok(())
    }

    /// One new field: its column added open to nulls, its `NOT NULL` at
    /// the close when required, and its backfill by the `--fill` given.
    fn map_field(&self, name: &String, out: &mut MapOut) -> Result<(), Box<Refused>> {
        let (e, from, to, old_names) = (self.e, self.from, self.to, &self.old_names);
        let refuse = |class: &'static str, why: String| self.refuse(class, why);
        let Some(f) = e.field(name) else {
            return Err(refuse(
                "mapping_invalid",
                format!("`{}.{name}` is not declared", e.name),
            ));
        };
        let example = if from.len() == 1 && to.len() == 1 {
            convert_example(&from[0], f)
        } else if from.len() == 1 {
            format!("before({}, \" \")", from[0].name)
        } else {
            from.iter()
                .map(|x| x.name.clone())
                .collect::<Vec<_>>()
                .join(" + \" \" + ")
        };
        let Some(fill) = self.choices.fill_for(&e.name, name) else {
            return Err(refuse(
                "map_fill_required",
                format!(
                    "`{}.{name}` takes its value from {old_names}, and Ordo does not guess how. \
                     State it: `--fill {}.{name}=<expression>`, for example \
                     `--fill {}.{name}={example}`",
                    e.name, e.name, e.name
                ),
            ));
        };
        // A part filled by a backend function (owner ruling 2026-11-30,
        // versions ask 1): the worker calls it over the old fields, with
        // build 1's list, cap, handles and `else`. The version before's
        // writes empty it, and the move's catch-up fills it again.
        if let FillMapping::Function { fallback, .. } = &fill.mapping {
            return self.map_by_function(name, f, fill, fallback, &example, out);
        }
        self.map_by_expression(name, f, fill, &example, out)
    }

    /// A new field filled by a backend function: always required, its
    /// fallback rendered when it has one.
    fn map_by_function(
        &self,
        name: &String,
        f: &ordo_schema::Field,
        fill: &Fill,
        fallback: &Option<String>,
        example: &str,
        out: &mut MapOut,
    ) -> Result<(), Box<Refused>> {
        let (c, e, t, old_names, over) = (self.c, self.e, &self.t, &self.old_names, &self.over);
        let refuse = |class: &'static str, why: String| self.refuse(class, why);
        if f.optional {
            return Err(refuse(
                "map_function_optional",
                format!(
                    "`{}.{name}` is optional, and a backend function's empty answer is \
                     listed as a failure, never kept. Fill it with an expression over \
                     {old_names} (`--fill {}.{name}={example}`), or make it required",
                    e.name, e.name
                ),
            ));
        }
        if f.sealed || f.is_content() {
            return Err(refuse(
                "map_function_not_built",
                format!(
                    "`{}.{name}` is sealed or a file: a split's part filled by a function \
                     is built for plain fields. Fill it with an expression over {old_names}",
                    e.name
                ),
            ));
        }
        let fallback_sql = match fallback {
            Some(src) => {
                let expr = ordo_syntax::parse_expr(src).map_err(|err| {
                    refuse(
                        "mapping_invalid",
                        format!("the fallback `{src}` does not parse: {err}"),
                    )
                })?;
                let sql =
                    ordo_schema::check::render_mapping(&e.name, over, &expr).map_err(|err| {
                        refuse("mapping_invalid", format!("{}: {}", err.code, err.message))
                    })?;
                Some(stored_sql(f, &sql))
            }
            None => None,
        };
        let col = f.column();
        let ty = ordo_schema::ddl::column_ty(f);
        out.expand.push(format!(
            "ALTER TABLE {t} ADD COLUMN IF NOT EXISTS {} {ty};\n",
            ordo_schema::ddl::q(&col)
        ));
        out.close.push(format!(
            "ALTER TABLE {t} ALTER COLUMN {} SET NOT NULL;\n",
            ordo_schema::ddl::q(&col)
        ));
        out.bfs.push(BackfillStep {
            code: c.code(),
            entity: e.name.clone(),
            field: name.clone(),
            column: col,
            column_ty: ty,
            mapping: fill.mapping.clone(),
            sql: None,
            audit: fill.audit,
            sealing_from: None,
            kept_plaintext: None,
            fallback_sql,
            indexing_from: None,
        });
        Ok(())
    }

    /// A new field filled by an expression over the old fields, checked
    /// against the field's type.
    fn map_by_expression(
        &self,
        name: &String,
        f: &ordo_schema::Field,
        fill: &Fill,
        example: &str,
        out: &mut MapOut,
    ) -> Result<(), Box<Refused>> {
        let (c, e, t, old_names, over) = (self.c, self.e, &self.t, &self.old_names, &self.over);
        let refuse = |class: &'static str, why: String| self.refuse(class, why);
        let FillMapping::Expr(src) = &fill.mapping else {
            return Err(refuse(
                "map_function_not_built",
                format!(
                    "`{}.{name}` is filled by `{}`, which is not a mapping. Write it as an \
                     expression over {old_names}",
                    e.name,
                    fill.mapping.text()
                ),
            ));
        };
        let expr = ordo_syntax::parse_expr(src).map_err(|err| {
            refuse(
                "mapping_invalid",
                format!("the mapping `{src}` does not parse: {err}"),
            )
        })?;
        let sql = ordo_schema::check::render_mapping(&e.name, over, &expr)
            .map_err(|err| refuse("mapping_invalid", format!("{}: {}", err.code, err.message)))?;
        if let Some((class, why)) = mapping_fits(&e.name, f, over, &expr, src, example) {
            return Err(refuse(class, why));
        }
        let sql = stored_sql(f, &sql);
        let col = f.column();
        let ty = ordo_schema::ddl::column_ty(f);
        out.expand.push(format!(
            "ALTER TABLE {t} ADD COLUMN IF NOT EXISTS {} {ty};\n",
            ordo_schema::ddl::q(&col)
        ));
        if !f.optional {
            out.close.push(format!(
                "ALTER TABLE {t} ALTER COLUMN {} SET NOT NULL;\n",
                ordo_schema::ddl::q(&col)
            ));
        }
        out.bfs.push(BackfillStep {
            code: c.code(),
            entity: e.name.clone(),
            field: name.clone(),
            column: col,
            column_ty: ty,
            mapping: fill.mapping.clone(),
            sql: Some(sql),
            audit: fill.audit,
            sealing_from: None,
            kept_plaintext: None,
            fallback_sql: None,
            indexing_from: None,
        });
        Ok(())
    }

    /// The reverses read the new version's fields. Answers each old
    /// field's reverse, and the old fields with none.
    fn reverse_sets(&self) -> Result<(Vec<ReverseSet>, Vec<String>), Box<Refused>> {
        let (e, from) = (self.e, self.from);
        let mut reverse = Vec::new();
        let mut missing = Vec::new();
        for old in from {
            let Some(src) = self
                .choices
                .reverses
                .get(&(e.name.clone(), old.name.clone()))
            else {
                missing.push(old.name.clone());
                continue;
            };
            reverse.push(self.reverse_set(old, src)?);
        }
        Ok((reverse, missing))
    }

    /// One old field's reverse, `src`: by a backend function, or by an
    /// expression over the new version's fields.
    fn reverse_set(
        &self,
        old: &ordo_schema::Field,
        src: &String,
    ) -> Result<ReverseSet, Box<Refused>> {
        let (e, to) = (self.e, self.to);
        let refuse = |class: &'static str, why: String| self.refuse(class, why);
        // A reverse by a backend function (D16: optional): a revert in the
        // soak calls it over the rows the new version wrote, before the pin
        // moves back. No per-write rule, so no SQL.
        if let Ok(FillMapping::Function { fallback, .. }) = FillMapping::parse(src) {
            if fallback.is_some() {
                return Err(refuse(
                    "mapping_invalid",
                    format!(
                        "the reverse of `{}.{}` declares `else`: a reverse function lists a \
                         row it fails on, and the revert waits for it. Drop `else`, or write \
                         the reverse as an expression",
                        e.name, old.name
                    ),
                ));
            }
            if old.sealed || old.is_content() {
                return Err(refuse(
                    "map_function_not_built",
                    format!(
                        "`{}.{}` is sealed or a file: a reverse function is built for plain \
                         fields. Write the reverse as an expression",
                        e.name, old.name
                    ),
                ));
            }
            return Ok(ReverseSet {
                field: old.name.clone(),
                column: old.column(),
                mapping: src.trim().to_string(),
                sql: String::new(),
                required: !old.optional,
            });
        }
        let expr = ordo_syntax::parse_expr(src).map_err(|err| {
            refuse(
                "mapping_invalid",
                format!("the reverse `{src}` does not parse: {err}"),
            )
        })?;
        let sql = ordo_schema::check::render_mapping(&e.name, &e.fields, &expr).map_err(|err| {
            refuse(
                "mapping_invalid",
                format!(
                    "the reverse of `{}.{}`: {}: {}",
                    e.name, old.name, err.code, err.message
                ),
            )
        })?;
        let back = if to.len() == 1 {
            e.field(&to[0])
                .map(|t| convert_example(t, old))
                .unwrap_or_default()
        } else {
            String::new()
        };
        if let Some((class, why)) = mapping_fits(&e.name, old, &e.fields, &expr, src, &back) {
            return Err(refuse(class, why.replace("--fill", "--reverse")));
        }
        let sql = stored_sql(old, &sql);
        Ok(ReverseSet {
            field: old.name.clone(),
            column: old.column(),
            mapping: src.clone(),
            sql,
            required: !old.optional,
        })
    }

    /// An old field with no `--reverse` makes the step one way: refused
    /// unless `--one-way` accepts it.
    fn refuse_one_way(&self, missing: &[String]) -> Result<(), Box<Refused>> {
        let (e, to) = (self.e, self.to);
        if !missing.is_empty() && !self.choices.one_way {
            let join = if to.len() > 1 {
                to.join(" + \" \" + ")
            } else {
                format!("before({}, \" \")", to[0])
            };
            return Err(self.refuse(
                "one_way_unconfirmed",
                format!(
                    "no reverse is given for {}, so a revert in the soak could not give the \
                     version before its values. Give one: `--reverse {}.{}={join}`, or accept this \
                     one way change with `--one-way`; revert then requires this or manual \
                     intervention",
                    missing
                        .iter()
                        .map(|m| format!("`{}.{m}`", e.name))
                        .collect::<Vec<_>>()
                        .join(", "),
                    e.name,
                    missing[0]
                ),
            ));
        }
        Ok(())
    }

    /// An old required column the new version's inserts do not name takes
    /// a placeholder its type's zero, only where the reverse sets the real
    /// value in the same write. With no reverse the placeholder would stay,
    /// where the version before can read it as data (a share read by a space
    /// on it, a later rollback), so it is refused by name.
    fn placeholder_defaults(
        &self,
        live: &LiveShape,
        missing: &[String],
        expand: &mut Vec<String>,
    ) -> Result<(), Box<Refused>> {
        let (e, from, t) = (self.e, self.from, &self.t);
        let refuse = |class: &'static str, why: String| self.refuse(class, why);
        for old in from.iter().filter(|o| !o.optional) {
            let held = live
                .table(&e.name)
                .and_then(|lt| lt.columns.get(&old.column()));
            if !held.is_some_and(|c| !c.nullable && !c.has_default) {
                continue;
            }
            if missing.contains(&old.name) {
                return Err(refuse(
                    "map_default_required",
                    format!(
                        "`{}.{}` is required, {}, and it has no reverse, so the new \
                         version's inserts would leave it a value nobody wrote, which the \
                         version before reads as data. Give a reverse (`--reverse {}.{}=<expression>`), \
                         or give `{}` a literal default in a version before this one",
                        e.name,
                        old.name,
                        ordo_schema::ddl::no_column_default(old),
                        e.name,
                        old.name,
                        old.name
                    ),
                ));
            }
            let zero = match ordo_schema::ddl::column_ty(old).as_str() {
                "text" => "''",
                "bigint" | "integer" | "smallint" | "numeric" => "0",
                "boolean" => "false",
                other => {
                    return Err(refuse(
                        "map_type_not_built",
                        format!(
                            "`{}.{}` is a required `{other}` and {}, and the new version's \
                             inserts do not name it. Give it a literal default in a version \
                             before this one, or make it optional there",
                            e.name,
                            old.name,
                            ordo_schema::ddl::no_column_default(old)
                        ),
                    ))
                }
            };
            expand.push(format!(
                "ALTER TABLE {t} ALTER COLUMN {} SET DEFAULT {zero};\n",
                ordo_schema::ddl::q(&old.column())
            ));
        }
        Ok(())
    }
}

/// The conversion a mapping from `from` into `to` would be written with,
/// for a refusal's example: `int(count)`, `text(count)`, or the field.
pub(super) fn convert_example(from: &ordo_schema::Field, to: &ordo_schema::Field) -> String {
    use ordo_schema::check::Family;
    let (a, b) = (
        ordo_schema::check::field_type(from).map(|t| t.family),
        ordo_schema::check::field_type(to),
    );
    let n = &from.name;
    match (a, b) {
        (Some(x), Some(t)) if t.family == Family::Text && x != Family::Text => format!("text({n})"),
        (Some(Family::Text), Some(t)) if t.family == Family::Number => {
            format!("int({n})")
        }
        (Some(Family::Number), Some(t)) if t.family == Family::Number => {
            format!("round({n}, {})", t.places.unwrap_or(0))
        }
        (Some(Family::Text), Some(t)) if t.family == Family::Bool => format!("bool({n})"),
        (Some(Family::Text), Some(t)) if t.family == Family::Date => format!("date({n})"),
        (Some(Family::Text), Some(t)) if t.family == Family::Datetime => {
            format!("datetime({n})")
        }
        _ => n.clone(),
    }
}

/// Whether the mapping `src` gives what `f` holds (type casts on a rename,
/// `forward-gaps` asks 15 and 17): the same kind, and for a number no more
/// places than `f` keeps. `None` when it does, or when the kind cannot be
/// told without the database. Else the refusal, naming a conversion.
///
/// A conversion Ordo has no function for (text to a date) is refused as
/// `map_cast_not_built`; one that loses places as `map_cast_required`,
/// naming `round`, since Ordo never rounds unasked. A `money` field is
/// stored in minor units, and no mapping fills one yet.
pub(super) fn mapping_fits(
    entity: &str,
    f: &ordo_schema::Field,
    over: &[ordo_schema::Field],
    expr: &ordo_syntax::Expr,
    src: &str,
    example: &str,
) -> Option<(&'static str, String)> {
    use ordo_schema::check::Family;
    let want = ordo_schema::check::field_type(f)?;
    let fix = if example.is_empty() || example == src {
        String::new()
    } else {
        format!(", for example `--fill {entity}.{}={example}`", f.name)
    };
    // A money field is stored in minor units and a mapping gives major
    // ones, converted exactly ([`stored_sql`]): only a value whose places
    // are known to fit converts without rounding.
    let money = money_places(f);
    let Some(got) = ordo_schema::check::mapping_type(over, expr) else {
        return money.map(|p| {
            (
                "map_cast_required",
                format!(
                    "`{entity}.{}` is money with {p} place(s), and Ordo cannot tell how many \
                     `{src}` gives. State it: `--fill {entity}.{}=round({src}, {p})`",
                    f.name, f.name
                ),
            )
        });
    };
    if want.family != got.family {
        let built = matches!(
            (got.family, want.family),
            (_, Family::Text)
                | (Family::Text, Family::Number)
                | (Family::Text, Family::Bool)
                | (Family::Text, Family::Date)
                | (Family::Text, Family::Datetime)
        );
        if !built {
            return Some((
                "map_cast_not_built",
                format!(
                    "`{entity}.{}` holds {} and `{src}` gives {}. Ordo has no conversion from {} to {} yet. Keep the type in this version, or fill `{}` with an op",
                    f.name,
                    want.family.as_str(),
                    got.family.as_str(),
                    got.family.as_str(),
                    want.family.as_str(),
                    f.name
                ),
            ));
        }
        return Some((
            "map_cast_required",
            format!(
                "`{entity}.{}` holds {} and `{src}` gives {}. Ordo does not convert unasked: state the conversion{fix}",
                f.name,
                want.family.as_str(),
                got.family.as_str()
            ),
        ));
    }
    if let (Some(keep), Some(has)) = (want.places, got.places) {
        if has > keep {
            return Some((
                "map_cast_required",
                format!(
                    "`{entity}.{}` keeps {keep} place(s) and `{src}` gives {has}. Ordo never \
                     rounds unasked: state it with `round`{fix}",
                    f.name
                ),
            ));
        }
    }
    if let (Some(p), None) = (money, got.places) {
        return Some((
            "map_cast_required",
            format!(
                "`{entity}.{}` is money with {p} place(s), and Ordo cannot tell how many `{src}` \
                 gives. State it: `--fill {entity}.{}=round({src}, {p})`",
                f.name, f.name
            ),
        ));
    }
    None
}

/// The places of a `money` field, or `None` for any other.
pub(super) fn money_places(f: &ordo_schema::Field) -> Option<u8> {
    if f.sealed {
        return None;
    }
    f.ty.value_ty().minor_unit_places()
}

/// A mapping's SQL as `f`'s column stores it. A mapping reads and gives
/// money in major units (`check` does too, 27ak); a `money(p)` column holds
/// minor ones, so the value is multiplied by `10^p`, which rounds nothing,
/// and stored as the column's integer. [`mapping_fits`] has already refused
/// a value with more places than `p`.
pub fn stored_sql(f: &ordo_schema::Field, sql: &str) -> String {
    match money_places(f) {
        Some(0) => format!("(({sql}))::bigint"),
        Some(p) => format!("(({sql}) * 1{})::bigint", "0".repeat(usize::from(p))),
        None => sql.to_string(),
    }
}
