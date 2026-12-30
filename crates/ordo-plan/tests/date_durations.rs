//! A date or a datetime moved by a duration keeps the duration's unit, in
//! every place an expression is legal.
//!
//! The defect: `next <= $today + 1mo` planned `"next" <= ($2 + 1)`, and `1w`
//! and `1y` planned the same `+ 1`. A regression looks like a bare count
//! beside a date. What the SQL answers is asked of Postgres in
//! `ordo-conformance/tests/date_durations.rs`.

use ordo_plan::{cost::check_registration, plan, Space};
use ordo_schema::build;
use ordo_sema::{bind, bind_op_generic, Clock, Registry, SemaError};
use ordo_syntax::{parse_pipeline, parse_program};

const SRC: &str = r#"
entity bills {
  name:    text
  next:    date
  sent:    datetime
  days:    int = 0
  weeks:   duration(w) = 2w
  months:  duration(mo) = 1mo
  exact:   duration(ms) = 7d
}
"#;

fn compile(ops: &str) -> Result<(ordo_schema::Schema, Registry), SemaError> {
    let p = parse_program(&format!("{SRC}{ops}")).expect("parses");
    let s = build(&p).expect("schema");
    let r = Registry::from_program(&p);
    check_registration(&s, &r)?;
    Ok((s, r))
}

fn op_sql(op: &str) -> String {
    let (s, r) = compile(&format!("op q{op}")).unwrap_or_else(|e| panic!("{op}: {e}"));
    let q = bind_op_generic(&s, &r, "q", Clock::CORPUS).expect("binds");
    plan(&q, &Space::Slot).expect("plans").sql
}

fn refusal(ops: &str) -> SemaError {
    match compile(ops) {
        Ok((s, r)) => bind_op_generic(&s, &r, "q", Clock::CORPUS).expect_err(ops),
        Err(e) => e,
    }
}

const UNITS: &[(&str, &str)] = &[
    ("1d", "1 * interval '1 day'"),
    ("1w", "1 * interval '7 days'"),
    ("1mo", "1 * interval '1 month'"),
    ("1y", "1 * interval '1 year'"),
];

#[test]
fn a_filter_keeps_the_unit_of_the_duration() {
    for (d, sql) in UNITS {
        for sign in ["+", "-"] {
            let got = op_sql(&format!(
                "($today: date filled) unbounded = bills(next <= $today {sign} {d})[name]"
            ));
            assert!(
                got.contains(&format!("::date {sign} {sql})::date")),
                "{d}: {got}"
            );
        }
    }
}

#[test]
fn a_projection_and_a_sort_keep_the_unit() {
    for (d, sql) in UNITS {
        let got = op_sql(&format!(
            " unbounded = bills[name, due: next + {d}] sort next - {d}"
        ));
        assert!(
            got.contains(&format!("\"next\" + {sql})::date AS \"due\"")),
            "{d}: {got}"
        );
        assert!(
            got.contains(&format!("\"next\" - {sql})::date ASC")),
            "{d}: {got}"
        );
    }
}

/// `timestamptz + 7` is what Postgres refused at run time. The move is made
/// in UTC, whatever the session's time zone.
#[test]
fn a_datetime_takes_every_unit_in_utc() {
    let sub_day = [
        ("500ms", "500 * interval '1 millisecond'"),
        ("30s", "30 * interval '1 second'"),
        ("5m", "5 * interval '1 minute'"),
        ("2h", "2 * interval '1 hour'"),
    ];
    for (d, sql) in UNITS.iter().chain(&sub_day) {
        let got = op_sql(&format!(
            "($now: datetime filled) unbounded = bills(sent < $now - {d})[due: sent + {d}]"
        ));
        assert!(
            got.contains(&format!(
                "::timestamptz AT TIME ZONE 'UTC' - {sql}) AT TIME ZONE 'UTC'"
            )),
            "{d}: {got}"
        );
        assert!(
            got.contains(&format!(
                "\"sent\" AT TIME ZONE 'UTC' + {sql}) AT TIME ZONE 'UTC'"
            )),
            "{d}: {got}"
        );
    }
}

#[test]
fn a_duration_field_counts_in_its_own_unit() {
    let got = op_sql(
        "($today: date filled, $by: duration(mo)) unbounded = \
         bills(next <= $today - exact)[a: next + weeks, b: next + months, c: next + $by, \
         d: weeks + next, e: next + 2 * 1mo]",
    );
    for want in [
        "\"exact\" * interval '1 millisecond')::date",
        "\"weeks\" * interval '7 days')::date AS \"a\"",
        "\"months\" * interval '1 month')::date AS \"b\"",
        "::bigint * interval '1 month')::date AS \"c\"",
        "\"next\" + \"t0\".\"weeks\" * interval '7 days')::date AS \"d\"",
        "(2 * 1) * interval '1 month')::date AS \"e\"",
    ] {
        assert!(got.contains(want), "wanted {want} in {got}");
    }
}

/// `next - next` is a duration, so a literal beside it is counted in days
/// (`1w` used to compare as 1).
#[test]
fn two_dates_subtract_to_a_duration_a_literal_is_counted_in() {
    let got = op_sql("($d: date) unbounded = bills(next - $d <= 1w)[name]");
    assert!(got.contains(")::bigint <= 7"), "{got}");
    let got = op_sql("($t: datetime) unbounded = bills(sent - $t <= 2h)[name]");
    assert!(got.contains("* 1000)::bigint <= 7200000"), "{got}");
    let got = op_sql(" unbounded = bills(weeks in (1w, 14d))[name]");
    assert!(got.contains("IN (1, 2)"), "{got}");
}

#[test]
fn what_has_no_meaning_is_refused_at_check_and_says_what_to_write() {
    for (expr, code, says) in [
        (
            "next + 12h",
            "duration_unit_mismatch",
            "or use a `datetime`",
        ),
        (
            "next - 90m",
            "duration_unit_mismatch",
            "`90m` is not a whole number of days",
        ),
        ("next + next", "argument_type_mismatch", "takes a duration"),
        ("next * 2", "argument_type_mismatch", "takes a duration"),
        ("7d - next", "argument_type_mismatch", "takes a duration"),
        ("sent + days", "argument_type_mismatch", "takes a duration"),
        (
            "next + (1mo + 1d)",
            "duration_unit_mismatch",
            "one at a time",
        ),
        ("weeks + 1mo", "duration_unit_mismatch", "one at a time"),
        (
            "next + cond(days == 0 -> 1mo, 7d)",
            "duration_unit_mismatch",
            "one unit",
        ),
    ] {
        let read = refusal(&format!("op q unbounded = bills[x: {expr}]"));
        assert_eq!(read.code, code, "{expr}: {}", read.message);
        assert!(read.message.contains(says), "{expr}: {}", read.message);
    }
    let e = refusal("op q unbounded = bills(next <= 7d)[name]");
    assert_eq!(e.code, "argument_type_mismatch");
    assert!(e.message.contains("due <= $today + 7d"), "{}", e.message);
}

/// A write's right-hand side is bound when it runs, so its arithmetic is
/// checked over the source when the op is registered.
#[test]
fn a_write_with_no_meaning_does_not_register() {
    for stmt in [
        "set bills(name == \"a\") { next: next + 12h }",
        "set bills(next < $today - 12h) { days: 1 }",
        "del bills(next <= 7d)",
        "set bills { id: $b, next: $today + $at }",
    ] {
        let e = compile(&format!(
            "op w($b: id, $today: date, $at: datetime) =\n  {stmt}\n"
        ))
        .expect_err(stmt);
        assert!(
            matches!(e.code, "duration_unit_mismatch" | "argument_type_mismatch"),
            "{stmt}: {} {}",
            e.code,
            e.message
        );
    }
    compile(
        "op w($b: id, $today: date) =\n  set bills { id: $b, next: next + 1mo, sent: sent + 2h }\n\
         \u{20}\u{20}set bills(next < $today - exact) { next: $today + months }\n",
    )
    .expect("these have a meaning");
}

/// A call's constants fold to the value Postgres would answer.
#[test]
fn a_constant_folds_by_the_same_rule() {
    let (s, r) = compile(
        "op due($d: date, $t: datetime = 2026-01-01T00:00:00Z) unbounded = \
         bills(next <= $d and sent <= $t)[name]\n",
    )
    .expect("compiles");
    let sql = |call: &str| {
        let pl = parse_pipeline(call).expect("parses");
        bind(&s, &r, &pl, Clock::CORPUS).map(|q| plan(&q, &Space::Slot).expect("plans").sql)
    };
    for (arg, want) in [
        ("$d: 2026-01-31 + 1mo", "DATE '2026-02-28'"),
        ("$d: 2024-02-29 + 1y", "DATE '2025-02-28'"),
        ("$d: 2026-03-31 - 1mo", "DATE '2026-02-28'"),
        ("$d: 1w + 2026-01-31", "DATE '2026-02-07'"),
        ("$d: 2026-01-31 + 48h", "DATE '2026-02-02'"),
        (
            "$d: 2026-01-01, $t: 2026-01-31T23:30:00Z + 1mo",
            "TIMESTAMPTZ '2026-02-28T23:30:00Z'",
        ),
        (
            "$d: 2026-01-01, $t: 2026-01-31T23:30:00Z + 45m",
            "TIMESTAMPTZ '2026-02-01T00:15:00Z'",
        ),
        // The door sends an instant as text.
        (
            "$d: 2026-01-01, $t: \"2026-01-31T23:30:00Z\"",
            "TIMESTAMPTZ '2026-01-31T23:30:00Z'",
        ),
    ] {
        let got = sql(&format!("due({arg})")).unwrap_or_else(|e| panic!("{arg}: {e}"));
        assert!(got.contains(want), "{arg}: {got}");
    }
    let e = sql("due($d: 2026-01-31 + 12h)").expect_err("not whole days");
    assert_eq!(e.code, "duration_unit_mismatch");
}
