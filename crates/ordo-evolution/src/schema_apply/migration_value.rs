use ordo_syntax::ScalarTy;

// ── a value the migration makes ─────────────────────────────────────────

/// The migration day, in UTC: the day the row's chunk ran.
const TODAY_SQL: &str = "(now() AT TIME ZONE 'UTC')::date";
/// The time the row's chunk began.
const NOW_SQL: &str = "now()";
/// A fresh id for each row, in the shape the write path mints: the time in
/// milliseconds first, so ids sort by age, then random digits.
const NEWID_SQL: &str = "lpad(to_hex((extract(epoch FROM clock_timestamp()) * 1000)::bigint), 12, \
                         '0') || replace(gen_random_uuid()::text, '-', '')";

/// The words a fill may give in place of an expression, each the value the
/// migration itself makes (`forward-gaps` ask 3): the word, the type it
/// fits, and its SQL.
const WORDS: [(&str, ScalarTy, &str); 3] = [
    ("today", ScalarTy::Date, TODAY_SQL),
    ("now", ScalarTy::Datetime, NOW_SQL),
    ("newid", ScalarTy::Id, NEWID_SQL),
];

/// The SQL of a mapping that is one of the migration's own values, for
/// field `f` of `e`. `None` for an expression: `src` is no such word, or a
/// field of the row has that name. `Err` when the word does not fit the
/// field's type, which the database would cast without a word.
pub(super) fn migration_value(
    e: &ordo_schema::Entity,
    f: &ordo_schema::Field,
    src: &str,
) -> Option<Result<&'static str, String>> {
    let (word, ty, sql) = WORDS.iter().find(|(w, ..)| *w == src.trim())?;
    if e.fields.iter().any(|x| x.name == *word && x.name != f.name) {
        return None;
    }
    let fits = matches!(&f.ty, ordo_schema::FieldTy::Scalar(t) if t == ty);
    Some(if fits {
        Ok(sql)
    } else {
        let kind = match ty {
            ScalarTy::Date => "a `date`",
            ScalarTy::Datetime => "a `datetime`",
            _ => "an `id`",
        };
        Err(format!(
            "`{word}` fills {kind} field, and `{}.{}` is not one",
            e.name, f.name
        ))
    })
}

/// Whether a fill's SQL is one of the migration's own values: it gives
/// another value each time it runs, so a row that holds one keeps it, and
/// verify compares nothing with it.
pub(super) fn is_migration_value(sql: &str) -> bool {
    WORDS.iter().any(|(.., s)| *s == sql)
}

/// The migration's own value for a default worked out at the write, as the
/// diff prints it (`today`), when it has one.
pub(super) fn word_of(default: &str) -> Option<&'static str> {
    WORDS
        .iter()
        .map(|(w, ..)| *w)
        .find(|w| *w == default.trim())
}
