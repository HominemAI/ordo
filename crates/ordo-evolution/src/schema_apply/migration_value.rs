use ordo_syntax::ScalarTy;

// ── a value the migration makes ─────────────────────────────────────────

/// The migration day, in UTC: the day the row's chunk ran.
const TODAY_SQL: &str = "(now() AT TIME ZONE 'UTC')::date";
/// The time the row's chunk began, in whole seconds, as a create writes
/// `now`.
const NOW_SQL: &str = "date_trunc('second', now())";
/// [`NOW_SQL`] as a plan stored before it was cut to seconds holds it.
const OLD_NOW_SQL: &str = "now()";

/// One word: its name, the type it fits, its SQL for a row of an entity.
type Word = (&'static str, ScalarTy, fn(&ordo_schema::Entity) -> String);

/// The words a fill may give in place of an expression, each the value the
/// migration itself makes (`forward-gaps` ask 3): the word, the type it
/// fits, and its SQL for a row of the entity. `newid` is a fresh id for each
/// row, of the row's own entity, in the shape a create mints
/// ([`ordo_write::minted_id_sql`]): the door takes it as an `id`.
const WORDS: [Word; 3] = [
    ("today", ScalarTy::Date, |_| TODAY_SQL.to_string()),
    ("now", ScalarTy::Datetime, |_| NOW_SQL.to_string()),
    ("newid", ScalarTy::Id, |e| ordo_write::minted_id_sql(&e.key)),
];

/// The SQL of a mapping that is one of the migration's own values, for
/// field `f` of `e`. `None` for an expression: `src` is no such word, or a
/// field of the row has that name. `Err` when the word does not fit the
/// field's type, which the database would cast without a word.
pub(super) fn migration_value(
    e: &ordo_schema::Entity,
    f: &ordo_schema::Field,
    src: &str,
) -> Option<Result<String, String>> {
    let (word, ty, sql) = WORDS.iter().find(|(w, ..)| *w == src.trim())?;
    if e.fields.iter().any(|x| x.name == *word && x.name != f.name) {
        return None;
    }
    let fits = matches!(&f.ty, ordo_schema::FieldTy::Scalar(t) if t == ty);
    Some(if fits {
        Ok(sql(e))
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
    [TODAY_SQL, NOW_SQL, OLD_NOW_SQL].contains(&sql) || ordo_write::is_minted_id_sql(sql)
}

/// The migration's own value for a default worked out at the write, as the
/// diff prints it (`today`), when it has one.
pub(super) fn word_of(default: &str) -> Option<&'static str> {
    WORDS
        .iter()
        .map(|(w, ..)| *w)
        .find(|w| *w == default.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A create writes `now` in whole seconds, so a fill does too, and a
    /// plan stored before that still reads as the migration's own value.
    #[test]
    fn a_fill_of_now_is_whole_seconds() {
        let now = WORDS.iter().find(|(w, ..)| *w == "now").expect("now");
        assert!(now.1 == ScalarTy::Datetime);
        assert!(NOW_SQL.starts_with("date_trunc('second',"), "{NOW_SQL}");
        assert!(is_migration_value(NOW_SQL));
        assert!(is_migration_value("now()"));
    }
}
