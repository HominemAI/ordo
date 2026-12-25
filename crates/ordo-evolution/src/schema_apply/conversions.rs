use super::assessed::Probe;
use super::{now_ms, SAMPLE};
use ordo_exec::migrate;
use ordo_exec::Pool;
use ordo_schema::diff::{Change, PlacesChoice};
use ordo_schema::Schema;

// ── a change between `text` and `json` (28b) ─────────────────────────────

/// Which way a B3 type change crosses between `text` and `json`, if it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum JsonConversion {
    TextToJson,
    JsonToText,
}

/// The two B3 type changes this increment applies in place (28b). Every
/// other type change stays `not_class_a`.
///
/// Both are conversions Postgres does exactly: `jsonb::text` prints a
/// document, and `text::jsonb` parses one, which the probe has proved
/// every stored value is. A sealed field never reaches here: its column is
/// `bytea` either way, so the diff sees no change (see the plan's open
/// question on sealed conversions).
pub(super) fn json_conversion(live: &str, declared: &str) -> Option<JsonConversion> {
    let base = |t: &str| t.split('(').next().unwrap_or(t).trim().to_string();
    match (base(live).as_str(), base(declared).as_str()) {
        ("text", "jsonb") => Some(JsonConversion::TextToJson),
        ("jsonb", "text") => Some(JsonConversion::JsonToText),
        _ => None,
    }
}

/// The statements that convert one column between `text` and `jsonb`.
///
/// Under an exclusive lock, so no write lands between the guard and the
/// conversion. The guard re-asks the probe's question over rows written
/// since the plan, and refuses rather than lets the cast fail half-way.
/// `rev` moves on every row, as a rescale does, so a client that caches
/// by `rev` refetches the value in its new shape.
pub(super) fn json_conversion_steps(
    e: &ordo_schema::Entity,
    field: &str,
    way: JsonConversion,
) -> Result<Vec<String>, String> {
    let f = e
        .field(field)
        .ok_or_else(|| format!("`{}.{field}` is not declared", e.name))?;
    let t = ordo_schema::ddl::q(&e.name);
    let col = ordo_schema::ddl::q(&f.column());
    let mut out = vec![format!("LOCK TABLE {t} IN EXCLUSIVE MODE;\n")];
    match way {
        JsonConversion::TextToJson => {
            let why = format!(
                "json_conversion_not_json: a row of {}.{field} written since the plan is not \
                 a JSON document",
                e.name
            );
            out.push(format!(
                "DO $ordo$ BEGIN IF EXISTS (SELECT 1 FROM {t} WHERE {col} IS NOT NULL AND NOT \
                 pg_input_is_valid({col}, 'jsonb')) THEN RAISE EXCEPTION {}; END IF; END \
                 $ordo$;\n",
                ordo_exec::sql_lit(&why)
            ));
            out.push(format!(
                "ALTER TABLE {t} ALTER COLUMN {col} TYPE jsonb USING {col}::jsonb;\n"
            ));
        }
        JsonConversion::JsonToText => {
            out.push(format!(
                "ALTER TABLE {t} ALTER COLUMN {col} TYPE text USING {col}::text;\n"
            ));
        }
    }
    out.push(format!("UPDATE {t} SET \"rev\" = \"rev\" + 1;\n"));
    Ok(out)
}

// ── a change of places (25aa) ───────────────────────────────────────────

/// `10^n` for the places between two declarations, or `None` past what a
/// `bigint` can multiply by.
pub(super) fn power_of_ten(from: u8, to: u8) -> Option<i64> {
    10i64.checked_pow(u32::from(from.abs_diff(to)))
}

/// `units` minor units at `places`, written as an amount: `2999` at 2 is
/// `29.99`.
pub(super) fn amount(units: i64, places: u8) -> String {
    if places == 0 {
        return units.to_string();
    }
    let s = format!("{:0>width$}", units, width = usize::from(places) + 1);
    let (whole, frac) = s.split_at(s.len() - usize::from(places));
    format!("{whole}.{frac}")
}

/// The refusal for a change of places that says nothing about the stored
/// amounts: the entity, the field, the old and new places, and the two
/// choices, each with what it does to one amount.
pub fn places_unstated(c: &Change) -> String {
    let Change::ChangePlaces {
        entity,
        field,
        money,
        from,
        to,
    } = c
    else {
        return String::new();
    };
    let target = format!("{entity}.{field}");
    if *money {
        let factor = power_of_ten(*from, *to).unwrap_or(i64::MAX);
        let (verb, dir) = if to > from {
            ("multiplies", "smaller")
        } else {
            ("divides", "larger")
        };
        let example: i64 = 2999 * power_of_ten(0, *from).unwrap_or(1);
        let rescaled = if to > from {
            example.saturating_mul(factor)
        } else {
            example / factor
        };
        format!(
            "places_choice_required — `{target}` goes from money({from}) to money({to}). Its \
             stored amounts are whole numbers of minor units, so the change must say what \
             happens to them. `--places {target}=rescale` {verb} every stored amount by \
             {factor} so each keeps its value ({} stays {}, stored as {rescaled}). \
             `--places {target}=keep` leaves the stored numbers as written, so each reads \
             {factor} times {dir} ({} would read {}).",
            amount(example, *from),
            amount(rescaled, *to),
            amount(example, *from),
            amount(example, *to),
        )
    } else {
        format!(
            "places_choice_required — `{target}` goes from decimal({from}) to decimal({to}). \
             State `--places {target}=rescale` or `--places {target}=keep`. A decimal column \
             holds each value itself, so both keep 29.99 as 29.99 and alter the column to \
             {to} places. Fewer places are refused while any stored value has more."
        )
    }
}

/// Decide a change of places against its stated choice and the rows it
/// would move. `Err` is a refusal by class; `Ok` is the probe.
pub(super) async fn places_check(
    pool: &Pool,
    schema: &Schema,
    c: &Change,
    choice: Option<PlacesChoice>,
) -> Result<Result<Probe, ordo_fault::StoreFault>, String> {
    let Change::ChangePlaces {
        entity,
        field,
        money,
        from,
        to,
    } = c
    else {
        return Ok(Ok(Probe::None));
    };
    let Some(choice) = choice else {
        return Err(places_unstated(c));
    };
    let Some(f) = schema.native(entity).and_then(|e| e.field(field)) else {
        return Err(format!("internal — `{entity}.{field}` is not declared"));
    };
    let Some(factor) = power_of_ten(*from, *to) else {
        return Err(format!(
            "places_too_far — `{entity}.{field}` moves {} places, past what a bigint can scale",
            from.abs_diff(*to)
        ));
    };
    let target = format!("`{entity}`.`{field}`");
    let col = ordo_schema::ddl::q(&f.column());
    let t = ordo_schema::ddl::q(entity);
    if f.sealed && ((*money && choice == PlacesChoice::Rescale) || (!*money && to < from)) {
        return Err(format!(
            "places_sealed — `{entity}.{field}` is sealed, so its stored amounts are \
             ciphertext that SQL cannot {}. That needs the reseal worker, which is not built.{}",
            if *money {
                "rescale"
            } else {
                "check for places"
            },
            if *money {
                format!(" `--places {entity}.{field}=keep` applies with no rewrite.")
            } else {
                String::new()
            }
        ));
    }
    let (what, cond) = match (*money, choice, to > from) {
        (true, PlacesChoice::Keep, _) => {
            return Ok(Ok(Probe::Clean(format!(
                "{target}: keep stated; the stored numbers stay as written and read {factor} \
                 times {}",
                if to > from { "smaller" } else { "larger" }
            ))))
        }
        (true, PlacesChoice::Rescale, true) => (
            format!("amounts on {target} too large to multiply by {factor} in a bigint"),
            format!("abs({col}) > {}", i64::MAX / factor),
        ),
        (true, PlacesChoice::Rescale, false) => (
            format!("amounts on {target} that dividing by {factor} would cut short"),
            format!("{col} % {factor} <> 0"),
        ),
        (false, _, true) => {
            return Ok(Ok(Probe::Clean(format!(
                "{target}: more places keep every stored value"
            ))))
        }
        (false, _, false) => (
            format!("values on {target} with more than {to} places"),
            format!("{col} <> round({col}, {to})"),
        ),
    };
    let rows = pool
        .rows(&format!(
            "SELECT \"id\", {col}::text, count(*) OVER () FROM {t} WHERE {cond} \
             ORDER BY \"id\" LIMIT {SAMPLE}"
        ))
        .await;
    Ok(match rows {
        Err(e) => Err(ordo_exec::store_fault(e)),
        Ok(rows) if rows.is_empty() => Ok(Probe::Clean(what)),
        Ok(rows) => {
            let g = |r: &Vec<Option<String>>, i: usize| r.get(i).cloned().flatten();
            let total = rows.first().and_then(|r| g(r, 2)).unwrap_or_default();
            let mut lines: Vec<String> = rows
                .iter()
                .map(|r| {
                    format!(
                        "row `{}`  stored {}",
                        g(r, 0).unwrap_or_default(),
                        g(r, 1).unwrap_or_else(|| "NULL".into())
                    )
                })
                .collect();
            lines.push(format!("{total} row(s) in all"));
            Ok(Probe::Dirty { what, lines })
        }
    })
}

/// The statements a stated change of places sends, in the apply's
/// transaction: the rewrite, guarded against rows written since the probe,
/// then the `$places` row that records it. The row and the amounts commit
/// together, so a later plan never proposes the same rescale twice.
pub(super) fn places_steps(
    c: &Change,
    e: &ordo_schema::Entity,
    choice: PlacesChoice,
    version: &str,
) -> Result<Vec<String>, String> {
    let Change::ChangePlaces {
        field,
        money,
        from,
        to,
        ..
    } = c
    else {
        return Ok(Vec::new());
    };
    let f = e
        .field(field)
        .ok_or_else(|| format!("`{}.{field}` is not declared", e.name))?;
    let factor = power_of_ten(*from, *to)
        .ok_or_else(|| format!("`{}.{field}` moves too many places", e.name))?;
    let t = ordo_schema::ddl::q(&e.name);
    let col = ordo_schema::ddl::q(&f.column());
    let guard = |cond: String, why: String| {
        format!(
            "DO $ordo$ BEGIN IF EXISTS (SELECT 1 FROM {t} WHERE {cond}) THEN RAISE EXCEPTION \
             {}; END IF; END $ordo$;\n",
            ordo_exec::sql_lit(&why)
        )
    };
    let lock = format!("LOCK TABLE {t} IN EXCLUSIVE MODE;\n");
    let mut out = vec![migrate::PLACES_DDL.to_string()];
    // A rescale moves `rev` on every row it rewrites, so a sync pull or a
    // device copy keyed on `rev` refetches the amount in its new places
    // (audit 2026-10-05d, finding 3). It appends no group. A revert past a
    // rescale reads the `$places` row below (its factor and the chain heads
    // it records) to convert the old amount and to expect the moved `rev`
    // (25ad, `ordo_exec::undo`).
    match (*money, choice, to > from) {
        (true, PlacesChoice::Keep, _) => {}
        (true, PlacesChoice::Rescale, true) => {
            out.push(lock);
            out.push(format!(
                "UPDATE {t} SET {col} = {col} * {factor}, \"rev\" = \"rev\" + 1;\n"
            ));
        }
        (true, PlacesChoice::Rescale, false) => {
            out.push(lock);
            out.push(guard(
                format!("{col} % {factor} <> 0"),
                format!(
                    "places_rescale_loses_digits: a row of {}.{field} written since the plan \
                     does not divide by {factor}",
                    e.name
                ),
            ));
            out.push(format!(
                "UPDATE {t} SET {col} = {col} / {factor}, \"rev\" = \"rev\" + 1;\n"
            ));
        }
        // A sealed decimal's ciphertext holds the value as written; more
        // places need no rewrite, and fewer were refused by the plan.
        (false, _, _) if f.sealed => {}
        (false, _, widening) => {
            if !widening {
                out.push(lock);
                out.push(guard(
                    format!("{col} <> round({col}, {to})"),
                    format!(
                        "places_narrowing_loses_digits: a row of {}.{field} written since the \
                         plan has more than {to} places",
                        e.name
                    ),
                ));
            }
            out.push(format!(
                "ALTER TABLE {t} ALTER COLUMN {col} TYPE numeric(1000, {to});\n"
            ));
        }
    }
    out.push(migrate::places_insert(
        &e.name,
        field,
        *from,
        *to,
        *money,
        choice.as_str(),
        version,
        now_ms(),
    ));
    Ok(out)
}
