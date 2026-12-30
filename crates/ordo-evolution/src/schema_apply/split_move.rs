use super::assessed::Probe;
use super::choices::{Choices, CorrespondRule, FillMapping};
use super::rename::EntityRenameParts;
use super::statement::{not_valid_then_validate, Phase, Refused, Step};
use super::steps::BackfillStep;
use super::SAMPLE;
use ordo_exec::Pool;
use ordo_schema::diff::Change;
use ordo_schema::{LiveShape, Schema};

/// **An entity split** (B13; `forward-gaps` ask 8, owner: *"declared
/// correspondence tool based on prev"*): `part (prev: whole)` while `whole`
/// stays declared. The step:
///
/// - records the split in `$renames` (`field` [`ordo_exec::overlay::SPLIT_FIELD`],
///   `column` the link, `split` the part's key and moved columns), under its
///   exclusive lock, first: every write after it keeps both shapes current
///   (`ordo_exec::overlay::split_mirrors`);
/// - makes the part's table, its uniques and indexes, and its references
///   `NOT VALID` then validated, the link checked at commit
///   (`DEFERRABLE INITIALLY DEFERRED`) so the version before can delete a
///   whole row and the overlay its part row after;
/// - copies one part row per whole row with the backfill worker, in
///   chunks: the rule `--correspond <part>.<link>` states.
///
/// The whole keeps the moved columns, kept current, orphaned at the close,
/// when the link is checked at once again.
///
/// Refused, each naming the fix: no stored plan (`split_needs_stored_plan`);
/// no rule (`split_rule_required`); a link that is not `-> whole owned
/// unique` and required (`split_entity_link`); a part field the whole does
/// not hold the same way, or a moved field the whole still declares
/// (`split_entity_reshaped`); a sealed or file field (`split_entity_sealed`);
/// a moved field required with no default (`split_default_required`: the
/// new version's inserts of the whole do not name it); a part that is a
/// tree, or has `acl` while the whole has none (`split_entity_acl`); a
/// level of the whole a part with `acl` does not hold the same way
/// (`split_acl_level`). A part with `acl` of its own starts with a copy of
/// each grant of its whole row ([`part_access`]).
pub(super) fn split_entity_steps(
    c: &Change,
    schema: &Schema,
    e: &ordo_schema::Entity,
    whole: &str,
    moved: &[ordo_schema::Field],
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
    let part = &e.name;
    // The whole as the new version names it: itself, or the entity this
    // step renames it to (owner, 2026-11-29).
    let whole_as = ordo_schema::prev::split_whole(schema, whole).unwrap_or(whole);
    let candidate = e
        .fields
        .iter()
        .find(|f| matches!(&f.ty, ordo_schema::FieldTy::Ref { target, .. } if target == whole_as))
        .map(|f| f.name.clone())
        .unwrap_or_else(|| whole_as.to_string());
    if !choices.renames_backfill {
        return Err(refuse(
            "split_needs_stored_plan",
            format!(
                "`{part}` is split off `{whole}`. Its rows are copied in chunks by the backfill \
                 worker, with every write kept in both shapes meanwhile. `ordo apply` does not \
                 run that. Store the version with `ordo apply --no-activate`, then move tenants \
                 with `ordo evolve --from <version> --to <version> --correspond \
                 {part}.{candidate}` and `ordo evolve --tenant <id>`"
            ),
        ));
    }
    let Some(link_name) = choices.correspond.get(part) else {
        return Err(refuse(
            "split_rule_required",
            format!(
                "`{part}` takes its rows from `{whole}`, and Ordo does not guess how they \
                 correspond. State it: `--correspond {part}.{candidate}`, one `{part}` row per \
                 `{whole}` row, its `{candidate}` naming it"
            ),
        ));
    };
    if let Some(r) = choices.rules_for(part).first() {
        return Err(refuse(
            "correspond_rule_not_built",
            format!(
                "`{}`: a split makes one `{part}` row per `{whole}` row, so a pick or a \
                 condition has nothing to choose from. State the plain rule: `--correspond \
                 {part}.{link_name}`",
                r.text()
            ),
        ));
    }
    let link_fix =
        format!("declare the link in `{part}`: `{link_name} -> {whole_as} owned unique`, required");
    let Some(link) = e.field(link_name) else {
        return Err(refuse(
            "split_entity_link",
            format!("`{part}` declares no `{link_name}`; {link_fix}"),
        ));
    };
    let owned_ref = matches!(&link.ty,
        ordo_schema::FieldTy::Ref { target, owned: true, .. } if target == whole_as);
    if !owned_ref || !link.unique || link.optional {
        return Err(refuse(
            "split_entity_link",
            format!(
                "`{part}.{link_name}` must name one `{whole}` row each, and be part of it: \
                 {link_fix}"
            ),
        ));
    }
    if e.is_tree {
        return Err(refuse(
            "split_entity_acl",
            format!(
                "`{part}` is a tree. A part takes its access from `{whole}` through its owned \
                 link. Drop the tree from `{part}` in this version"
            ),
        ));
    }
    let whole_now = schema.native(whole);
    let access = match &e.acl_levels {
        None => None,
        Some(levels) => Some(
            part_access(schema, whole, whole_now, part, levels)
                .map_err(|(class, why)| refuse(class, why))?,
        ),
    };
    let mut columns = Vec::new();
    let mut cleared = Vec::new();
    for f in e.declared().filter(|f| f.name != *link_name) {
        let Some(was) = moved.iter().find(|m| m.name == f.name) else {
            return Err(refuse(
                "split_entity_reshaped",
                format!(
                    "`{part}.{}` is not a field of `{whole}` in the version serving now. A split \
                     moves fields as they are. Split them in this version, and add or change \
                     fields in the next",
                    f.name
                ),
            ));
        };
        if f.sealed || f.private || was.sealed || f.is_content() {
            return Err(refuse(
                "split_entity_sealed",
                format!(
                    "`{whole}.{}` is sealed or a file. A sealed value is bound to its entity, \
                     and a file's handle to its row, so neither moves into `{part}`. Keep it in \
                     `{whole}`",
                    f.name
                ),
            ));
        }
        let ty = |x: &ordo_schema::Field| {
            (
                ordo_schema::ddl::column_ty(x),
                x.text_max,
                x.optional,
                x.ty.clone(),
            )
        };
        if ty(f) != ty(was) {
            return Err(refuse(
                "split_entity_reshaped",
                format!(
                    "`{part}.{}` is not declared as `{whole}.{}` was (its type or whether it is \
                     optional). A split moves fields as they are; change them in the next \
                     version",
                    f.name, f.name
                ),
            ));
        }
        if whole_now.is_some_and(|w| w.field(&f.name).is_some()) {
            return Err(refuse(
                "split_entity_reshaped",
                format!(
                    "`{whole}.{}` is still declared, so `{part}.{}` would copy it, not move it. \
                     Remove it from `{whole}`",
                    f.name, f.name
                ),
            ));
        }
        let default = ordo_schema::ddl::column_default(was)
            .map_err(|x| refuse("mapping_invalid", format!("{}: {}", x.code, x.message)))?;
        if !was.optional && default.is_none() {
            return Err(refuse(
                "split_default_required",
                format!(
                    "`{whole}.{}` is required and {}. While both versions write, the new \
                     version's inserts of `{whole}` do not name it, and the version before \
                     would read a value nobody wrote. Give it a literal default, or make it \
                     optional, in a version before this one",
                    f.name,
                    ordo_schema::ddl::no_column_default(was)
                ),
            ));
        }
        cleared.push(serde_json::json!([
            was.column(),
            default.unwrap_or_else(|| "NULL".into())
        ]));
        columns.push(f.column());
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
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let mut shape = serde_json::json!({
        "key": e.key, "columns": columns, "cleared": cleared,
    });
    // Present only on a part with `acl` of its own: the forward mirror
    // copies each grant on the whole to the part.
    if let Some(a) = &access {
        shape["access"] = a.to_json();
        if let Some(step) = &choices.step {
            shape["step"] = step.as_str().into();
        }
    }
    let shape = shape.to_string();
    let mut out: Vec<Step> = [
        format!("{};\n", ordo_exec::overlay::RENAMES_DDL),
        "ALTER TABLE \"$renames\" ADD COLUMN IF NOT EXISTS \"split\" text;\n".to_string(),
        "LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n".to_string(),
        format!(
            "INSERT INTO \"$renames\" (\"entity\", \"from\", \"field\", \"column\", \
             \"version\", \"split\") VALUES ({}, {}, {}, {}, {}, {}) ON CONFLICT (\"entity\", \
             \"from\") DO UPDATE SET \"version\" = EXCLUDED.\"version\", \
             \"split\" = EXCLUDED.\"split\";\n",
            lit(part),
            lit(whole),
            lit(ordo_exec::overlay::SPLIT_FIELD),
            lit(&link.column()),
            lit(version),
            lit(&shape)
        ),
    ]
    .into_iter()
    .map(|sql| step(Phase::Alter, part, sql))
    .collect();
    out.push(step(
        Phase::Table,
        part,
        ordo_schema::ddl::create_table(e).map_err(ddl_err)?,
    ));
    for f in &e.fields {
        out.extend(ordo_schema::ddl::unique(e, f).map(|sql| step(Phase::Alter, part, sql)));
    }
    for key in &e.unique_keys {
        out.extend(
            ordo_schema::ddl::composite_unique(e, key)
                .map_err(ddl_err)?
                .map(|sql| step(Phase::Alter, part, sql)),
        );
    }
    for key in &e.all_indexes() {
        out.extend(
            ordo_schema::ddl::index(e, key, false)
                .map_err(ddl_err)?
                .map(|sql| step(Phase::Alter, part, sql)),
        );
    }
    let link_fk = format!("{part}${link_name}$fk");
    for f in &e.fields {
        if let Some(sql) = ordo_schema::ddl::foreign_key(schema, e, f) {
            let sql = if f.name == *link_name {
                format!(
                    "{} DEFERRABLE INITIALLY DEFERRED;\n",
                    sql.trim_end().trim_end_matches(';')
                )
            } else {
                sql
            };
            out.extend(not_valid_then_validate(
                c,
                e,
                &format!("{part}${}$fk", f.name),
                &sql,
            ));
        }
    }
    let copy = vec![BackfillStep {
        code: c.code(),
        entity: part.clone(),
        field: String::new(),
        column: link.column(),
        column_ty: String::new(),
        mapping: FillMapping::Part {
            whole: whole.to_string(),
            link: link.column(),
            key: e.key.clone(),
            access: access.clone(),
        },
        sql: None,
        audit: ordo_commandlog::BackfillAudit::Summarised,
        sealing_from: None,
        kept_plaintext: None,
        fallback_sql: None,
        indexing_from: None,
    }];
    // At the close the link is checked at once again, as declared.
    let after = vec![step(
        Phase::Alter,
        part,
        format!(
            "ALTER TABLE {} ALTER CONSTRAINT {} NOT DEFERRABLE;\n",
            ordo_schema::ddl::q(part),
            ordo_schema::ddl::q(&link_fk)
        ),
    )];
    Ok((out, copy, after))
}

/// **The grants a part with `acl` of its own starts with** (owner,
/// 2026-11-29, board `versions-remainders-the-build-left-with` ask 6): a
/// copy of each access row of its whole row, the same member and level.
/// Refused by name: a whole with no `acl` (`split_entity_acl`: there is
/// nothing to copy, and each part row would start with no access rows); a
/// level of the whole the part does not declare, or declares at another
/// place, so it would confer more or less (`split_acl_level`).
pub(super) fn part_access(
    schema: &Schema,
    whole: &str,
    whole_now: Option<&ordo_schema::Entity>,
    part: &str,
    levels: &[String],
) -> Result<ordo_exec::overlay::PartAccess, (&'static str, String)> {
    let Some(whole_levels) = whole_now.and_then(|w| w.acl_levels.as_ref()) else {
        return Err((
            "split_entity_acl",
            format!(
                "`{part}` declares `acl` and `{whole}` has none in this version, so there are no \
                 grants to copy and each `{part}` row would start with no access rows. Drop \
                 `acl` from `{part}`: it takes its access from `{whole}` through its owned link"
            ),
        ));
    };
    // What a level confers is its place in the ladder: the first reads,
    // the second writes, the last administers (DL §acl).
    let rights = |ladder: &[String], level: &str| -> Option<&'static str> {
        let at = ladder.iter().position(|l| l == level)?;
        let admin = ladder.len().saturating_sub(1);
        Some(if at == admin {
            "administers"
        } else if at >= admin.min(1) {
            "writes"
        } else {
            "reads"
        })
    };
    let ladder = format!("acl ({})", whole_levels.join(", "));
    for level in whole_levels {
        let was = rights(whole_levels, level).unwrap_or("reads");
        match rights(levels, level) {
            None => {
                return Err((
                    "split_acl_level",
                    format!(
                        "`{whole}` grants `{level}`, and `{part}` declares no level `{level}`, so \
                         a copied grant would hold a level `{part}` does not have. Declare it: \
                         `{ladder}` on `{part}`"
                    ),
                ))
            }
            Some(now) if now != was => {
                return Err((
                    "split_acl_level",
                    format!(
                        "`{level}` {was} on `{whole}` and {now} on `{part}`: a level confers by \
                         its place in the ladder, so a copied grant would confer more or less \
                         than it did. Declare `{part}`'s levels in the same places: `{ladder}`"
                    ),
                ))
            }
            Some(_) => {}
        }
    }
    let back = |root: &str, table: &str| -> Option<String> {
        let name = root.strip_suffix('s').unwrap_or(root);
        Some(schema.native(table)?.field(name)?.column())
    };
    let (from, to) = (format!("{whole}Access"), format!("{part}Access"));
    let missing = || {
        (
            "split_entity_acl",
            format!("`{part}`'s or `{whole}`'s access entity is not in this version"),
        )
    };
    Ok(ordo_exec::overlay::PartAccess {
        from_link: back(whole, &from).ok_or_else(missing)?,
        to_link: back(part, &to).ok_or_else(missing)?,
        key: schema.native(&to).ok_or_else(missing)?.key.clone(),
        from,
        to,
    })
}

/// **A move from another entity, or an entity merge** (B14; `forward-gaps`
/// asks 7 and 8, owner: *"dev named"*, *"declared correspondence tool based
/// on prev"*): fields of `e` each `prev(<source>.<field>)`. The rule is the
/// stored plan's `--correspond <source>.<link>`: each `source` row gives its
/// values to the `e` row its link names. The built link is the one a split
/// makes, `-> e owned unique` and required, so the rows pair one to one.
/// The step:
///
/// - records the move in `$renames` (`field` [`ordo_exec::overlay::MERGE_FIELD`],
///   `column` the link, `split` the source's key, the moved columns, what
///   each becomes in `e` when its source row goes, and whether it is a
///   merge), under its exclusive lock, first: every write after it keeps
///   both shapes current (`ordo_exec::overlay::split_mirrors`);
/// - adds the moved columns to `e`, open to nulls, each with its default;
/// - copies each source row's values with the backfill worker, in chunks.
///
/// A required moved column's `NOT NULL` lands at the close. An entity merge
/// (the source is gone) keeps the source table, kept current by the new
/// version's writes, so a revert in the soak loses nothing; it is orphaned
/// at the close. A move whose source stays is one way: a value the new
/// version gives an `e` row with no source row has no place in the version
/// before, so the step needs `--one-way`, and the old columns are orphaned
/// at the close.
///
/// Refused, each naming the fix: `move_needs_stored_plan`,
/// `move_rule_required`, `move_link` (no link from the source to `e`, or not
/// `owned unique` and required), `move_rule_not_built` (a link to `e` that
/// is not unique: several source rows per row, `forward-gaps` ask 7),
/// `move_reshaped`, `move_sealed`, `move_ref_not_built`,
/// `move_column_orphaned`, `move_default_required`, `move_acl`,
/// `one_way_unconfirmed`.
#[allow(clippy::too_many_arguments)]
pub(super) fn move_steps(
    c: &Change,
    schema: &Schema,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    source: &ordo_schema::Entity,
    moved: &[ordo_schema::Field],
    merge: bool,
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
    let (into, from) = (&e.name, &source.name);
    let is_link = |f: &ordo_schema::Field| matches!(&f.ty, ordo_schema::FieldTy::Ref { target, .. } if target == into);
    let candidate = source
        .fields
        .iter()
        .find(|f| is_link(f))
        .map(|f| f.name.clone())
        .unwrap_or_else(|| into.to_string());
    let what = if merge {
        format!("`{from}` merges into `{into}`")
    } else {
        format!("fields of `{from}` move to `{into}`")
    };
    if !choices.renames_backfill {
        return Err(refuse(
            "move_needs_stored_plan",
            format!(
                "{what}. Its values are copied in chunks by the backfill worker, with every \
                 write kept in both shapes meanwhile. `ordo apply` does not run that. Store the \
                 version with `ordo apply --no-activate`, then move tenants with `ordo evolve \
                 --from <version> --to <version> --correspond {from}.{candidate}` and `ordo \
                 evolve --tenant <id>`"
            ),
        ));
    }
    // Into the many side: the rule names a link of `into` to `from`, and
    // which of its rows take the values.
    let back = e
        .fields
        .iter()
        .find(|f| matches!(&f.ty, ordo_schema::FieldTy::Ref { target, .. } if target == from));
    if let (None, Some(link_name)) = (choices.correspond.get(from), choices.correspond.get(into)) {
        let rules = choices.rules_for(into);
        let Some(link) = e.field(link_name).filter(
            |f| matches!(&f.ty, ordo_schema::FieldTy::Ref { target, .. } if target == from),
        ) else {
            return Err(refuse(
                "move_link",
                format!(
                    "`{into}.{link_name}` is not a link to `{from}`. A rule names the link that \
                     pairs the rows: `--correspond {into}.<link> all`, the link `-> {from} \
                     owned`, required"
                ),
            ));
        };
        if rules.is_empty() {
            return Err(refuse(
                "move_rule_required",
                format!(
                    "{what}, and several `{into}` rows may name one `{from}` row. Name which of \
                     them take its values: `--correspond \"{into}.{link_name} all\"`, or \
                     `first by <field>` or `latest by <field>` in place of `all`"
                ),
            ));
        }
        return pick_move_steps(
            c, schema, e, live, source, moved, merge, version, choices, link, &rules, true,
        );
    }
    let Some(link_name) = choices.correspond.get(from) else {
        let hint = match (source.fields.iter().find(|f| is_link(f)), back) {
            (None, Some(b)) => format!(
                "`--correspond \"{into}.{} all\"`, every `{into}` row taking the values of the \
                 `{from}` row it names, or `first by <field>` or `latest by <field>` in place of \
                 `all`",
                b.name
            ),
            _ => format!(
                "`--correspond {from}.{candidate}`, each `{from}` row into the `{into}` row its \
                 `{candidate}` names"
            ),
        };
        return Err(refuse(
            "move_rule_required",
            format!(
                "{what}, and Ordo does not guess which `{into}` row each `{from}` row's values \
                 go to. State it: {hint}"
            ),
        ));
    };
    let link_fix = format!(
        "in a version before this one, declare the link in `{from}`: `{link_name} -> {into} \
         owned unique`, required"
    );
    let Some(link) = source.field(link_name) else {
        return Err(refuse(
            "move_link",
            format!("`{from}` declares no `{link_name}` in the version serving now; {link_fix}"),
        ));
    };
    if !is_link(link) {
        return Err(refuse(
            "move_link",
            format!(
                "`{from}.{link_name}` is not a link to `{into}`. The rule built pairs each \
                 `{from}` row with the `{into}` row its link names, `-> {into} owned unique`"
            ),
        ));
    }
    let rules = choices.rules_for(from);
    if !link.unique {
        if rules.is_empty() {
            return Err(refuse(
                "move_rule_required",
                format!(
                    "`{from}.{link_name}` is not unique, so several `{from}` rows may name one \
                     `{into}` row. Name which one gives the values: `--correspond \
                     \"{from}.{link_name} latest by <field>\"`, or `first by <field>`, the \
                     field ordering the rows"
                ),
            ));
        }
        return pick_move_steps(
            c, schema, e, live, source, moved, merge, version, choices, link, &rules, false,
        );
    }
    if let Some(r) = rules.first() {
        return Err(refuse(
            "correspond_rule_not_built",
            format!(
                "`{}`: `{from}.{link_name}` is unique, so each `{into}` row has at most one \
                 `{from}` row, and a pick or a condition has nothing to choose from. State the \
                 plain rule: `--correspond {from}.{link_name}`",
                r.text()
            ),
        ));
    }
    let owned = matches!(&link.ty, ordo_schema::FieldTy::Ref { owned: true, .. });
    if !owned || link.optional {
        return Err(refuse(
            "move_link",
            format!(
                "`{from}.{link_name}` must name one `{into}` row each, and be part of it: \
                 {link_fix}"
            ),
        ));
    }
    if source.acl_levels.is_some() || source.is_tree {
        return Err(refuse(
            "move_acl",
            format!(
                "`{from}` declares `acl` or is a tree, and its rows' access would not follow \
                 the values into `{into}`. Drop it from `{from}` in a version before this one"
            ),
        ));
    }
    if merge {
        // A merge moves every field: one left behind would be dropped.
        if let Some(left) = source
            .declared()
            .find(|f| f.name != *link_name && !moved.iter().any(|m| m.name == f.name))
        {
            return Err(refuse(
                "move_reshaped",
                format!(
                    "`{from}` is gone and `{from}.{}` does not move into `{into}`. A merge moves \
                     every field: mark it `prev({from}.{})` in `{into}`, or remove it from \
                     `{from}` in a version before this one",
                    left.name, left.name
                ),
            ));
        }
    }
    let MovedColumns {
        columns,
        cleared,
        expand,
        close,
    } = move_columns(c, schema, e, live, from, moved, merge, merge)?;
    if !merge && !choices.one_way {
        return Err(refuse(
            "one_way_unconfirmed",
            format!(
                "`{from}` stays, so a value the new version gives a `{into}` row that no `{from}` \
                 row names has no place in the version before, and a revert in the soak could \
                 lose it. Accept this one way change with `--one-way`; revert then requires \
                 this or manual intervention. A merge (`{from}` removed, every field moved) \
                 keeps both shapes and reverts"
            ),
        ));
    }
    let step = |phase: Phase, table: &str, sql: String| Step {
        code: c.code(),
        phase,
        sql,
        index: None,
        constraint: None,
        table: table.to_string(),
    };
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let shape = serde_json::json!({
        "key": source.key, "columns": columns, "cleared": cleared, "merge": merge,
    })
    .to_string();
    let mut out: Vec<Step> = [
        format!("{};\n", ordo_exec::overlay::RENAMES_DDL),
        "ALTER TABLE \"$renames\" ADD COLUMN IF NOT EXISTS \"split\" text;\n".to_string(),
        "LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n".to_string(),
        format!(
            "INSERT INTO \"$renames\" (\"entity\", \"from\", \"field\", \"column\", \
             \"version\", \"split\") VALUES ({}, {}, {}, {}, {}, {}) ON CONFLICT (\"entity\", \
             \"from\") DO UPDATE SET \"version\" = EXCLUDED.\"version\", \
             \"split\" = EXCLUDED.\"split\";\n",
            lit(from),
            lit(into),
            lit(ordo_exec::overlay::MERGE_FIELD),
            lit(&link.column()),
            lit(version),
            lit(&shape)
        ),
    ]
    .into_iter()
    .map(|sql| step(Phase::Alter, into, sql))
    .collect();
    out.extend(expand.into_iter().map(|sql| step(Phase::Alter, into, sql)));
    // After a merge the new version deletes a row of `into` with no
    // knowledge of `from`, and the overlay deletes the `from` row naming it
    // after: the link is checked at commit until the close drops it.
    if merge {
        out.push(step(
            Phase::Alter,
            from,
            format!(
                "ALTER TABLE {} ALTER CONSTRAINT {} DEFERRABLE INITIALLY DEFERRED;\n",
                ordo_schema::ddl::q(from),
                ordo_schema::ddl::q(&format!("{from}${link_name}$fk"))
            ),
        ));
    }
    let copy = vec![BackfillStep {
        code: c.code(),
        entity: into.clone(),
        field: from.clone(),
        column: columns.first().cloned().unwrap_or_default(),
        column_ty: String::new(),
        mapping: FillMapping::Merge {
            from: from.clone(),
            link: link.column(),
            key: source.key.clone(),
            columns: columns.clone(),
            merge,
            pick: None,
        },
        sql: None,
        audit: ordo_commandlog::BackfillAudit::Summarised,
        sealing_from: None,
        kept_plaintext: None,
        fallback_sql: None,
        indexing_from: None,
    }];
    let after = close
        .into_iter()
        .map(|sql| step(Phase::Alter, into, sql))
        .collect();
    Ok((out, copy, after))
}

/// **A move through a link that is not unique** (B14 with a named rule;
/// `forward-gaps` ask 7, owner: *"dev named"*; [`ordo_exec::pick`]). The
/// link is a field of the many side naming a row of the one side:
///
/// - into the one side (`into_many` false, the link a field of `source`):
///   each rule picks the row that gives the values, `first` or `latest`
///   `by` a field;
/// - into the many side (`into_many` true, the link a field of `e`): each
///   rule picks the rows that take them, `all`, or the `first` or `latest`.
///
/// Each rule may carry a condition over the many side's fields, in Ordo's
/// own expression language; a row is in the first rule it meets, and the
/// pre-check lists the rows that meet none. The step records the move in
/// `$renames` (as a move's row, its shape holding `pick`), adds the
/// columns, and the backfill worker sets each group in chunks. The version
/// before keeps them current in each write's own transaction; the version
/// after writes nothing back, so the step is one way (`--one-way`).
///
/// **A merge** (`from` gone, every field moved into the one side; owner,
/// 2026-11-29): the same, one way. The link to `into` takes `from`'s rows
/// with a deleted `into` row (`ON DELETE CASCADE`) until the close, which
/// orphans `from` whole; the rows the rule leaves out stay there until a
/// prune.
///
/// Refused, each naming the fix: `move_reshaped` (a merge that leaves a
/// field behind), `correspond_rule_invalid` (a rule with no pick, `all` into the one
/// side, `first` or `latest` with no `by`, a field or a condition Ordo
/// cannot read), `move_link`, `move_acl`, and what [`move_columns`]
/// refuses.
#[allow(clippy::too_many_arguments)]
pub(super) fn pick_move_steps(
    c: &Change,
    schema: &Schema,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    source: &ordo_schema::Entity,
    moved: &[ordo_schema::Field],
    merge: bool,
    version: &str,
    choices: &Choices,
    link: &ordo_schema::Field,
    rules: &[&CorrespondRule],
    into_many: bool,
) -> Result<EntityRenameParts, Box<Refused>> {
    use ordo_exec::pick::Pick;
    let refuse = |class: &'static str, why: String| -> Box<Refused> {
        Box::new(Refused {
            change: c.clone(),
            class,
            why,
            run: None,
        })
    };
    let (into, from) = (&e.name, &source.name);
    let (one, many) = if into_many {
        (from, into)
    } else {
        (into, from)
    };
    let link_name = &link.name;
    // A merge through a link that is not unique: `from` is gone, and the
    // rule picks the one of its rows that gives each `into` row its values.
    // Into the many side `from` would be the one side, which the many side
    // still links to, so it cannot be gone.
    if merge && into_many {
        return Err(refuse(
            "move_link",
            format!(
                "`{from}` is gone, and `{into}.{link_name}` still names it. Keep `{from}`, or \
                 move the fields one way (`--one-way`) and remove the link in the next version"
            ),
        ));
    }
    if merge {
        // A merge moves every field: one left behind would be dropped.
        if let Some(left) = source
            .declared()
            .find(|f| f.name != *link_name && !moved.iter().any(|m| m.name == f.name))
        {
            return Err(refuse(
                "move_reshaped",
                format!(
                    "`{from}` is gone and `{from}.{}` does not move into `{into}`. A merge moves \
                     every field: mark it `prev({from}.{})` in `{into}`, or remove it from \
                     `{from}` in a version before this one",
                    left.name, left.name
                ),
            ));
        }
    }
    let owned = matches!(&link.ty, ordo_schema::FieldTy::Ref { owned: true, .. });
    if !owned || link.optional {
        return Err(refuse(
            "move_link",
            format!(
                "`{many}.{link_name}` must name one `{one}` row each, and be part of it. In a \
                 version before this one, declare it `{link_name} -> {one} owned`, required"
            ),
        ));
    }
    if into_many
        && !live
            .table(many)
            .is_some_and(|t| t.columns.contains_key(&link.column()))
    {
        return Err(refuse(
            "move_link",
            format!(
                "`{many}.{link_name}` is not in the version serving now. Declare the link in a \
                 version before this one, then move the fields"
            ),
        ));
    }
    // The many side is part of the one side (`owned`), so both read alike;
    // its own `acl` or tree would not follow the values.
    let many_entity = if into_many { e } else { source };
    if many_entity.acl_levels.is_some() || many_entity.is_tree {
        return Err(refuse(
            "move_acl",
            format!(
                "`{many}` declares `acl` or is a tree, and its rows' access would not follow the \
                 values. Drop it from `{many}` in a version before this one"
            ),
        ));
    }
    // The many side's fields a rule may read, as served now. Into the many
    // side, the moved fields are not among them yet.
    let fields: Vec<ordo_schema::Field> = if into_many {
        e.fields
            .iter()
            .filter(|f| !moved.iter().any(|m| m.name == f.name))
            .cloned()
            .collect()
    } else {
        source.fields.clone()
    };
    let words = if into_many {
        "`all`, `first by <field>` or `latest by <field>`"
    } else {
        "`first by <field>` or `latest by <field>`"
    };
    let mut picked = Vec::new();
    for r in rules {
        let invalid =
            |why: String| refuse("correspond_rule_invalid", format!("`{}`: {why}", r.text()));
        let Some(pick) = r.pick else {
            return Err(invalid(format!(
                "name which `{many}` rows the rule pairs: {words}"
            )));
        };
        if pick == Pick::All && !into_many {
            return Err(invalid(format!(
                "several `{many}` rows cannot all give one `{one}` row its value. Name one: \
                 {words}"
            )));
        }
        let by = match (&r.by, pick) {
            (Some(_), Pick::All) => {
                return Err(invalid("`all` takes every row, so it takes no `by`".into()))
            }
            (None, Pick::All) => None,
            (None, _) => {
                return Err(invalid(format!(
                    "Ordo keeps no creation time for a row, so `{p}` needs the field that \
                     orders the rows: `{p} by <field>`",
                    p = pick.as_str()
                )))
            }
            (Some(b), _) => {
                let f = fields.iter().find(|f| f.name == *b).ok_or_else(|| {
                    invalid(format!(
                        "`{many}` has no field `{b}` in the version serving now"
                    ))
                })?;
                if f.sealed || f.private || ordo_schema::check::field_type(f).is_none() {
                    return Err(invalid(format!(
                        "`{many}.{b}` does not order its rows: name a text, number, date or \
                         time field that is not sealed"
                    )));
                }
                Some(f.column())
            }
        };
        let when = match &r.condition {
            None => None,
            Some(src) => {
                let cond = ordo_syntax::parse_condition(src).map_err(|err| {
                    invalid(format!("the condition `{src}` does not parse: {err}"))
                })?;
                Some(
                    ordo_schema::check::render_condition(many, &fields, &cond)
                        .map_err(|err| invalid(format!("{}: {}", err.code, err.message)))?,
                )
            }
        };
        picked.push(ordo_exec::pick::PickRule { pick, by, when });
    }
    let MovedColumns {
        columns,
        cleared,
        expand,
        close,
    } = move_columns(c, schema, e, live, from, moved, merge, false)?;
    if !choices.one_way {
        let why = if merge {
            format!(
                "`{from}` is gone, and several `{from}` rows may name one `{into}` row: the \
                 rule picks one, and the values of the rows it leaves out stay only in the \
                 orphaned `{from}` table until `ordo evolve --prune {from}`. The new version \
                 writes nothing back, so a revert in the soak could lose its writes. Accept \
                 this one way merge with `--one-way`; revert then requires this or manual \
                 intervention"
            )
        } else {
            format!(
                "`{from}` stays, and a value the new version gives a `{into}` row has no place \
                 in the version before, so a revert in the soak could lose it. Accept this one \
                 way change with `--one-way`; revert then requires this or manual intervention"
            )
        };
        return Err(refuse("one_way_unconfirmed", why));
    }
    let pick = ordo_exec::pick::PickMove {
        one: one.clone(),
        many: many.clone(),
        link: link.column(),
        into_many,
        columns: columns.clone(),
        cleared: cleared
            .iter()
            .filter_map(|v| Some((v[0].as_str()?.to_string(), v[1].as_str()?.to_string())))
            .collect(),
        rules: picked,
    };
    let step = |table: &str, sql: String| Step {
        code: c.code(),
        phase: Phase::Alter,
        sql,
        index: None,
        constraint: None,
        table: table.to_string(),
    };
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let shape = serde_json::json!({
        "key": source.key, "columns": columns, "cleared": cleared, "merge": merge,
        "pick": pick.to_json(),
    })
    .to_string();
    let mut out: Vec<Step> = [
        format!("{};\n", ordo_exec::overlay::RENAMES_DDL),
        "ALTER TABLE \"$renames\" ADD COLUMN IF NOT EXISTS \"split\" text;\n".to_string(),
        "LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n".to_string(),
        format!(
            "INSERT INTO \"$renames\" (\"entity\", \"from\", \"field\", \"column\", \
             \"version\", \"split\") VALUES ({}, {}, {}, {}, {}, {}) ON CONFLICT (\"entity\", \
             \"from\") DO UPDATE SET \"version\" = EXCLUDED.\"version\", \
             \"split\" = EXCLUDED.\"split\";\n",
            lit(from),
            lit(into),
            lit(ordo_exec::overlay::MERGE_FIELD),
            lit(&link.column()),
            lit(version),
            lit(&shape)
        ),
    ]
    .into_iter()
    .map(|sql| step(into, sql))
    .collect();
    out.extend(expand.into_iter().map(|sql| step(into, sql)));
    // After a merge the new version deletes a row of `into` with no
    // knowledge of `from`, whose rows are part of it (`owned`): its link
    // takes them with it until the close drops the link.
    if merge {
        let fk = ordo_schema::ddl::q(&format!("{from}${link_name}$fk"));
        let t = ordo_schema::ddl::q(from);
        out.push(step(
            from,
            format!("ALTER TABLE {t} DROP CONSTRAINT IF EXISTS {fk};\n"),
        ));
        out.push(step(
            from,
            format!(
                "ALTER TABLE {t} ADD CONSTRAINT {fk} FOREIGN KEY ({sp}, {l}) REFERENCES {i} \
                 ({sp}, \"id\") ON DELETE CASCADE NOT VALID;\n",
                sp = ordo_schema::ddl::q(ordo_schema::SPACE_COLUMN),
                l = ordo_schema::ddl::q(&link.column()),
                i = ordo_schema::ddl::q(into),
            ),
        ));
    }
    let copy = vec![BackfillStep {
        code: c.code(),
        entity: into.clone(),
        field: from.clone(),
        column: columns.first().cloned().unwrap_or_default(),
        column_ty: String::new(),
        mapping: FillMapping::Merge {
            from: from.clone(),
            link: link.column(),
            key: source.key.clone(),
            columns,
            merge,
            pick: Some(pick.to_json().to_string()),
        },
        sql: None,
        audit: ordo_commandlog::BackfillAudit::Summarised,
        sealing_from: None,
        kept_plaintext: None,
        fallback_sql: None,
        indexing_from: None,
    }];
    let after = close.into_iter().map(|sql| step(into, sql)).collect();
    Ok((out, copy, after))
}

/// What a move's fields come to: the moved columns, each with what it
/// holds when no row gives it a value, the statements that add them, and
/// the `NOT NULL`s that land at the close.
pub(super) struct MovedColumns {
    columns: Vec<String>,
    cleared: Vec<serde_json::Value>,
    expand: Vec<String>,
    close: Vec<String>,
}

/// Each moved field checked and its column made, for a move into `e` from
/// `from` (B14): refused, each naming the fix, as `move_sealed`,
/// `move_ref_owned`, `move_reshaped`, `move_column_orphaned`,
/// `move_default_required`.
///
/// **A moved link** (owner, 2026-11-29): a link that is not `owned` moves
/// like any field. Its new column gets its index and its reference, checked
/// at commit while both shapes are written, so the overlay that clears it
/// runs first, and validated at the close. When the new version writes
/// nothing back (`writes_back` false: a one way move), the old column's
/// reference sets it to null when its row goes, so the stale value never
/// holds back a delete; the column is orphaned at the close.
#[allow(clippy::too_many_arguments)]
pub(super) fn move_columns(
    c: &Change,
    schema: &Schema,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    from: &str,
    moved: &[ordo_schema::Field],
    merge: bool,
    writes_back: bool,
) -> Result<MovedColumns, Box<Refused>> {
    let refuse = |class: &'static str, why: String| -> Box<Refused> {
        Box::new(Refused {
            change: c.clone(),
            class,
            why,
            run: None,
        })
    };
    let into = &e.name;
    let still = schema.native(from);
    let mut columns = Vec::new();
    let mut cleared = Vec::new();
    let mut expand = Vec::new();
    let mut close = Vec::new();
    let t = ordo_schema::ddl::q(into);
    for was in moved {
        let name = &was.name;
        let Some(f) = e.field(name) else {
            return Err(refuse(
                "mapping_invalid",
                format!("`{into}.{name}` is not declared"),
            ));
        };
        if f.sealed || f.private || was.sealed || was.private || f.is_content() {
            return Err(refuse(
                "move_sealed",
                format!(
                    "`{from}.{name}` is sealed or a file. A sealed value is bound to its entity, \
                     and a file's handle to its row, so neither moves into `{into}`. Keep it in \
                     `{from}`"
                ),
            ));
        }
        if let ordo_schema::FieldTy::Ref { owned, tree, .. } = &f.ty {
            // An owned link makes its row part of the row it names, so its
            // access follows that row: moved, it would change who reads
            // `into`, which is no copy of values.
            if *owned || *tree {
                return Err(refuse(
                    "move_ref_owned",
                    format!(
                        "`{from}.{name}` is an owned link, which makes a `{from}` row part of \
                         the row it names, and its access follow that row. Moved, it would \
                         change who reads `{into}`. Declare it `{name}: -> <entity>` (not \
                         owned) in a version before this one, or add it to `{into}` as a new \
                         field and fill it with an op"
                    ),
                ));
            }
        }
        let ty = |x: &ordo_schema::Field| {
            (
                ordo_schema::ddl::column_ty(x),
                x.text_max,
                x.optional,
                x.ty.clone(),
            )
        };
        if ty(f) != ty(was) || f.unique {
            return Err(refuse(
                "move_reshaped",
                format!(
                    "`{into}.{name}` is not declared as `{from}.{name}` was (its type, whether \
                     it is optional, or a new `unique`). A move takes fields as they are; change \
                     them in the next version"
                ),
            ));
        }
        // An orphaned column of the same name, left by an earlier step,
        // holds values nobody keeps current: the move would read them as
        // its own for every row no source row names.
        if live
            .table(into)
            .is_some_and(|t| t.columns.contains_key(&f.column()))
        {
            return Err(refuse(
                "move_column_orphaned",
                format!(
                    "`{into}` still holds a column `{}`, orphaned by an earlier step, so the \
                     moved values would land beside stale ones. Prune it first: `ordo evolve \
                     --prune {into}.{name}`, or move the field under another name",
                    f.column()
                ),
            ));
        }
        if still.is_some_and(|s| s.field(name).is_some()) {
            return Err(refuse(
                "move_reshaped",
                format!(
                    "`{from}.{name}` is still declared, so `{into}.{name}` would copy it, not \
                     move it. Remove it from `{from}`"
                ),
            ));
        }
        let default = ordo_schema::ddl::column_default(f)
            .map_err(|x| refuse("mapping_invalid", format!("{}: {}", x.code, x.message)))?;
        if !f.optional && default.is_none() {
            return Err(refuse(
                "move_default_required",
                format!(
                    "`{into}.{name}` is required and {}. A `{into}` row no `{from}` row \
                     names, and one the version before adds, has no value for it. Give it a \
                     literal default: `{name}: {} = <value> prev({from}.{name})`",
                    ordo_schema::ddl::no_column_default(f),
                    ordo_schema::ddl::column_ty(f)
                ),
            ));
        }
        if !merge && !was.optional {
            let old_default = ordo_schema::ddl::column_default(was)
                .map_err(|x| refuse("mapping_invalid", format!("{}: {}", x.code, x.message)))?;
            if old_default.is_none() {
                return Err(refuse(
                    "move_default_required",
                    format!(
                        "`{from}.{name}` is required and {}, and `{from}` stays: the new \
                         version's inserts of `{from}` do not name it, and the version before \
                         would read a value nobody wrote. Give it a literal default, or make it \
                         optional, in a version before this one",
                        ordo_schema::ddl::no_column_default(was)
                    ),
                ));
            }
        }
        let col = f.column();
        expand.push(format!(
            "ALTER TABLE {t} ADD COLUMN IF NOT EXISTS {} {}{};\n",
            ordo_schema::ddl::q(&col),
            ordo_schema::ddl::column_ty(f),
            default
                .as_ref()
                .map(|d| format!(" DEFAULT {d}"))
                .unwrap_or_default()
        ));
        if !f.optional {
            close.push(format!(
                "ALTER TABLE {t} ALTER COLUMN {} SET NOT NULL;\n",
                ordo_schema::ddl::q(&col)
            ));
        }
        if let Some(fk_sql) = ordo_schema::ddl::foreign_key(schema, e, f) {
            let ddl_err = |x: ordo_schema::SchemaError| {
                refuse("mapping_invalid", format!("{}: {}", x.code, x.message))
            };
            if let Some(ix) =
                ordo_schema::ddl::index(e, std::slice::from_ref(name), false).map_err(ddl_err)?
            {
                expand.push(ix);
            }
            let fk = ordo_schema::ddl::q(&format!("{into}${name}$fk"));
            expand.push(format!("ALTER TABLE {t} DROP CONSTRAINT IF EXISTS {fk};\n"));
            expand.push(format!(
                "{} DEFERRABLE INITIALLY DEFERRED NOT VALID;\n",
                fk_sql.trim_end().trim_end_matches(';')
            ));
            close.push(format!("ALTER TABLE {t} VALIDATE CONSTRAINT {fk};\n"));
            close.push(format!(
                "ALTER TABLE {t} ALTER CONSTRAINT {fk} NOT DEFERRABLE;\n"
            ));
            if !writes_back {
                if let ordo_schema::FieldTy::Ref { target, .. } = &f.ty {
                    let old_t = ordo_schema::ddl::q(from);
                    let old_fk = ordo_schema::ddl::q(&format!("{from}${}$fk", was.name));
                    let sp = ordo_schema::ddl::q(ordo_schema::SPACE_COLUMN);
                    let old_col = ordo_schema::ddl::q(&was.column());
                    expand.push(format!(
                        "ALTER TABLE {old_t} DROP CONSTRAINT IF EXISTS {old_fk};\n"
                    ));
                    expand.push(format!(
                        "ALTER TABLE {old_t} ADD CONSTRAINT {old_fk} FOREIGN KEY ({sp}, \
                         {old_col}) REFERENCES {} ({sp}, \"id\") ON DELETE SET NULL ({old_col}) \
                         NOT VALID;\n",
                        ordo_schema::ddl::q(target)
                    ));
                    // Orphaned at the close, the old column names nothing.
                    close.push(format!(
                        "ALTER TABLE {old_t} DROP CONSTRAINT IF EXISTS {old_fk};\n"
                    ));
                }
            }
        }
        cleared.push(serde_json::json!([
            col,
            default.unwrap_or_else(|| "NULL".into())
        ]));
        columns.push(col);
    }
    Ok(MovedColumns {
        columns,
        cleared,
        expand,
        close,
    })
}

/// **The rows a split's or a merge's mapping does not parse** (15b): for
/// A move's rule, when it moves through a link that is not unique and
/// renders: what the pre-check and the preview read.
pub fn move_pick(
    c: &Change,
    schema: &Schema,
    live: &LiveShape,
    choices: &Choices,
) -> Option<ordo_exec::pick::PickMove> {
    let Change::MoveFields {
        entity,
        fields,
        merge,
        source,
        ..
    } = c
    else {
        return None;
    };
    let e = schema.native(entity)?;
    let mut c2 = choices.clone();
    c2.renames_backfill = true;
    let (_, bfs, _) = move_steps(c, schema, e, live, source, fields, *merge, "", &c2).ok()?;
    bfs.first().and_then(BackfillStep::pick)
}

/// **The rows a move's rules leave out** (`forward-gaps` ask 7): each row
/// of the many side that meets no rule, listed as `space/id` (never its
/// values), up to [`SAMPLE`], with the count. The move does not start
/// while any remain.
pub async fn unmatched(
    pool: &Pool,
    p: &ordo_exec::pick::PickMove,
) -> Result<Probe, ordo_exec::PoolError> {
    let what = format!(
        "rows of `{}` that meet no rule of the correspondence",
        p.many
    );
    let rows = pool.rows(&p.unmatched_sql(SAMPLE)).await?;
    if rows.is_empty() {
        return Ok(Probe::Clean(format!(
            "every row of `{}` meets a rule of the correspondence",
            p.many
        )));
    }
    let g = |r: &Vec<Option<String>>, i: usize| r.get(i).cloned().flatten().unwrap_or_default();
    let count: usize = rows
        .first()
        .and_then(|r| g(r, 2).parse().ok())
        .unwrap_or(rows.len());
    let ids: Vec<String> = rows
        .iter()
        .map(|r| format!("{}/{}", g(r, 0), g(r, 1)))
        .collect();
    Ok(Probe::Dirty {
        what,
        lines: vec![format!(
            "`{}`: {count} row(s) meet no rule: {}{}",
            p.many,
            ids.join(", "),
            if count > ids.len() { ", ..." } else { "" }
        )],
    })
}
