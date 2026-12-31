//! A date or a datetime moved by a duration, answered by Postgres.
//!
//! - The value Postgres works out and the constant the compiler folds are
//!   the same, for every unit, over month ends, leap days and negatives,
//!   whatever the session's time zone.
//! - Reads, writes, a `check` and a routine all keep the unit.
//!
//! A regression looks like `+ 1mo` moving one day, a datetime write refused
//! by Postgres, or two answers for one expression.
//!
//! The rendering itself is `ordo-plan/tests/date_durations.rs`. Its own
//! databases, prefixed `ordo_datedur_`.

mod gc_support;

use gc_support::{class_of, db, ANA};
use ordo_conformance::{Fixture, Pg, RunOnPsql, WriteLog, FIXTURE, SEED};
use ordo_schema::temporal::{civil_from_days, days_from_civil, shift_date, shift_datetime, TimeOp};
use ordo_syntax::token::DurationUnit;
use ordo_syntax::{BinOp, ScalarTy};
use serde_json::json;

const PROGRAM: &str = r#"
entity bills (key: bil) {
  name:   text unique
  next:   date
  until:  date?
  sent:   datetime = 2026-01-31T23:30:00Z
  step:   duration(mo) = 1mo
  grace:  duration(ms) = 7d
  check until is null or until <= next + 1y
}

entity notices (key: ntc) {
  key: text unique
  day: date
}

op addBill($name: text, $next: date) =
  set bills { name: $name, next: $next }

op dueWithinMonth($today: date filled) unbounded =
  bills(next <= $today + 1mo)[name] sort name

op late($today: date filled) unbounded =
  bills(next <= $today - grace)[name] sort name

op ahead unbounded =
  bills[name, w: next + 1w, m: next + step, y: next + 1y, h: sent + 45m, sm: sent + 1mo] sort name

op sentBefore($now: datetime filled) unbounded =
  bills(sent < $now - 7d)[name] sort name

op roll($name: text) =
  set bills(name == $name) { next: next + step, sent: sent + 1mo }

op plan($name: text, $today: date, $now: datetime, $by: duration(ms)) =
  set bills { name: $name, next: $today + $by, sent: $now + 7d }

op note($name: text, $now: datetime) =
  set notices { key: $name + " " + $now, day: 2026-01-01 }
  set notices { key: $now, day: 2026-01-01 }

op stretch($name: text, $until: date) =
  set bills(name == $name) { until: $until }

routine remind in market {
  trigger every day 08:00Z
  run($today: date):
    bills[id, name, next, grace]
    each ->
      set notices { key: name, day: next - grace }
}
"#;

fn fixture() -> Fixture {
    Fixture::from_source(&format!("{FIXTURE}\n{PROGRAM}"), SEED).expect("compiles")
}

/// Asked without a database, so a refusal is told from an outage.
#[test]
fn the_program_registers() {
    let f = fixture();
    ordo_plan::cost::check_registration(&f.schema, &f.registry).expect("registers");
}

fn fresh(name: &str) -> (Fixture, Pg, WriteLog) {
    let f = fixture();
    let pg = db(name);
    f.reset(&pg).expect("seeded");
    (f, pg, WriteLog::new())
}

fn write(f: &Fixture, pg: &Pg, log: &mut WriteLog, call: &str) {
    f.run_write_as(pg, log, call, ANA)
        .unwrap_or_else(|e| panic!("{call}: {e}"));
}

/// Every unit, on the days where the calendar is awkward, both ways: the
/// folded constant is what Postgres answers.
#[test]
fn a_folded_constant_is_what_postgres_answers() {
    use DurationUnit::*;
    let pg = db("ordo_datedur_parity");
    let days = [
        (2026, 1, 1),
        (2026, 1, 29),
        (2026, 1, 30),
        (2026, 1, 31),
        (2024, 2, 29),
        (2026, 2, 28),
        (2026, 3, 29),
        (2026, 3, 31),
        (2026, 10, 31),
        (2026, 12, 31),
        (1969, 12, 31),
        (1900, 3, 1),
    ];
    // 23:30:00, near enough midnight for an hour to cross it.
    let from_us = 84_600_000_000;
    let mut cells = Vec::new();
    let mut want = Vec::new();
    for (y, m, d) in days {
        assert_eq!(civil_from_days(days_from_civil(y, m, d)), (y, m, d));
        for unit in DurationUnit::ALL.iter().copied() {
            let counts: &[i128] = match unit {
                Ms => &[2_000, 86_400_000, 129_600_000],
                S | M | H => &[1, 36, 100_000],
                D | W | Mo | Y => &[0, 1, 2, 13],
            };
            for &n in counts {
                for op in [BinOp::Add, BinOp::Sub] {
                    let signed = if op == BinOp::Sub { -n } else { n };
                    let sql = |at, from: &str| {
                        TimeOp::Shift {
                            at,
                            by: unit,
                            duration_first: false,
                        }
                        .sql(op, from, &n.to_string())
                    };
                    let day = sql(ScalarTy::Date, &format!("DATE '{y:04}-{m:02}-{d:02}'"));
                    cells.push(format!("to_char({day}, 'YYYY-MM-DD')"));
                    let (a, b, c) = shift_date((y, m, d), signed, unit).expect("in range");
                    want.push(format!("{a:04}-{b:02}-{c:02}"));

                    let from = format!("TIMESTAMPTZ '{y:04}-{m:02}-{d:02}T23:30:00Z'");
                    let at = sql(ScalarTy::Datetime, &from);
                    cells.push(format!(
                        "to_char({at} AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')"
                    ));
                    let ((a, b, c), us) =
                        shift_datetime((y, m, d), from_us, signed, unit).expect("in range");
                    let s = us / 1_000_000;
                    want.push(format!(
                        "{a:04}-{b:02}-{c:02} {:02}:{:02}:{:02}",
                        s / 3600,
                        s % 3600 / 60,
                        s % 60
                    ));
                }
            }
        }
    }
    // A zone that changes its clocks, so a day added there is not 24 hours.
    for zone in ["UTC", "America/New_York"] {
        for (cells, want) in cells.chunks(200).zip(want.chunks(200)) {
            // One session: psql answers the `SET` on a line of its own.
            let rows = pg
                .query(&format!(
                    "SET TIME ZONE '{zone}'; SELECT {}",
                    cells.join(", ")
                ))
                .expect("Postgres answers");
            let got = |i: usize| rows[0][i].as_deref().map(|c| c.trim_start_matches("SET\n"));
            for (i, w) in want.iter().enumerate() {
                assert_eq!(got(i), Some(w.as_str()), "{zone}: {}", cells[i]);
            }
        }
    }
}

#[test]
fn a_read_keeps_the_unit() {
    let (f, pg, mut log) = fresh("ordo_datedur_read");
    for (name, next) in [
        ("a", "2026-01-31"),
        ("b", "2026-02-28"),
        ("c", "2026-03-01"),
    ] {
        write(
            &f,
            &pg,
            &mut log,
            &format!("addBill($name: \"{name}\", $next: {next})"),
        );
    }
    let names = |call: &str| {
        let rows = f
            .run_case(&pg, call)
            .unwrap_or_else(|e| panic!("{call}: {e}"));
        rows.as_array()
            .expect("rows")
            .iter()
            .map(|r| r["name"].as_str().expect("a name").to_string())
            .collect::<String>()
    };
    // One month from the 31st of January is the 28th of February. As one
    // day, only `a` was due.
    assert_eq!(names("dueWithinMonth($today: 2026-01-31)"), "ab");
    // `grace` holds 604,800,000 milliseconds, which is 7 days.
    assert_eq!(names("late($today: 2026-03-07)"), "ab");
    assert_eq!(names("late($today: 2026-03-08)"), "abc");
    assert_eq!(names("sentBefore($now: \"2026-02-07T23:30:00Z\")"), "");
    assert_eq!(names("sentBefore($now: \"2026-02-07T23:30:01Z\")"), "abc");
    let rows = f.run_case(&pg, "ahead").expect("reads");
    let a = &rows[0];
    for (col, want) in [
        ("w", "2026-02-07"),
        ("m", "2026-02-28"),
        ("y", "2027-01-31"),
    ] {
        assert_eq!(a[col], json!(want), "{col}: {a}");
    }
    for (col, want) in [("h", "2026-02-01 00:15:00"), ("sm", "2026-02-28 23:30:00")] {
        assert!(a[col].to_string().contains(want), "{col}: {a}");
    }
}

#[test]
fn a_write_keeps_the_unit_and_a_check_holds_it() {
    let (f, pg, mut log) = fresh("ordo_datedur_write");
    write(
        &f,
        &pg,
        &mut log,
        "addBill($name: \"a\", $next: 2026-01-31)",
    );
    write(&f, &pg, &mut log, "roll($name: \"a\")");
    // A computed value with no row to read: a datetime was refused here,
    // and a quoted instant and a duration are what the door sends.
    write(
        &f,
        &pg,
        &mut log,
        "plan($name: \"b\", $today: 2026-01-31, $now: \"2026-01-31T09:00:00Z\", $by: \"2w\")",
    );
    let stored = |name: &str| {
        let rows = pg
            .query(&format!(
                "SELECT \"next\"::text, to_char(\"sent\" AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI') \
                 FROM \"bills\" WHERE \"name\" = '{name}'"
            ))
            .expect("reads back");
        rows[0].iter().flatten().cloned().collect::<Vec<_>>()
    };
    assert_eq!(stored("a"), ["2026-02-28", "2026-02-28 23:30"]);
    assert_eq!(stored("b"), ["2026-02-14", "2026-02-07 09:00"]);

    write(
        &f,
        &pg,
        &mut log,
        "stretch($name: \"a\", $until: 2027-02-28)",
    );
    let e = f
        .run_write_as(
            &pg,
            &mut log,
            "stretch($name: \"a\", $until: 2027-03-01)",
            ANA,
        )
        .expect_err("a day past the year");
    assert_eq!(class_of(&e), "check_violation", "{e}");
    let e = f
        .run_write_as(
            &pg,
            &mut log,
            "plan($name: \"c\", $today: 2026-01-31, $now: \"2026-01-31T09:00:00Z\", $by: \"1mo\")",
            ANA,
        )
        .expect_err("a month is no number of milliseconds");
    assert_eq!(class_of(&e), "param_type_mismatch", "{e}");
}

/// A `datetime` parameter is typed now, and still reads in a text as the
/// caller sent it: a key built from one must not change its spelling.
#[test]
fn an_instant_joined_to_a_text_keeps_its_spelling() {
    let (f, pg, mut log) = fresh("ordo_datedur_text");
    write(
        &f,
        &pg,
        &mut log,
        "note($name: \"a\", $now: \"2026-01-31T09:00:00Z\")",
    );
    let rows = pg
        .query("SELECT \"key\" FROM \"notices\" ORDER BY \"key\"")
        .expect("reads back");
    let got: Vec<_> = rows.iter().filter_map(|r| r[0].as_deref()).collect();
    assert_eq!(got, ["2026-01-31T09:00:00Z", "a 2026-01-31T09:00:00Z"]);
}

/// An `each` puts the row's stored duration into the write's source. One
/// that is not whole days is a value there, not a literal somebody wrote.
#[test]
fn a_routine_moves_a_date_by_the_duration_its_row_holds() {
    let (f, pg, mut log) = fresh("ordo_datedur_routine");
    write(
        &f,
        &pg,
        &mut log,
        "addBill($name: \"a\", $next: 2026-03-07)",
    );
    write(
        &f,
        &pg,
        &mut log,
        "addBill($name: \"b\", $next: 2026-03-07)",
    );
    pg.query("UPDATE \"bills\" SET \"grace\" = 129600000 WHERE \"name\" = 'b' RETURNING \"id\"")
        .expect("36 hours");
    let routine = f
        .schema
        .routines
        .iter()
        .find(|r| r.name.name == "remind")
        .expect("declared");
    f.run_routine_on(
        &pg,
        &mut log,
        routine,
        "remind@v1",
        &None,
        1_791_450_000,
        500,
    )
    .expect("runs");
    let rows = pg
        .query("SELECT \"key\", \"day\"::text FROM \"notices\" ORDER BY \"key\"")
        .expect("reads back");
    let got: Vec<String> = rows
        .iter()
        .map(|r| r.iter().flatten().cloned().collect::<Vec<_>>().join(" "))
        .collect();
    assert_eq!(got, ["a 2026-02-28", "b 2026-03-05"]);
}

/// A stored instant with a part of a second moves like any other, to the
/// microsecond, in a routine's `each` and from a caller's clock. It was
/// refused when the routine ran: `at` arrived as a text and did not fold.
#[test]
fn an_instant_with_a_part_of_a_second_moves() {
    let f = Fixture::from_source(
        r#"domain clinic @ 1.0.0

entity visits (key: vst) {
  name: text unique
  at:   datetime
}

entity calls (key: cll) {
  key: text unique
  at:  datetime
}

op book($name: text, $at: datetime) =
  set visits { name: $name, at: $at }

op callAfter($key: text, $at: datetime) =
  set calls { key: $key, at: $at + 2h }

op after($at: datetime) unbounded =
  visits(at > $at - 7d)[name] sort name

routine follow in clinic {
  trigger every day 08:00Z
  run:
    visits[name, at]
    each ->
      set calls { key: name, at: at + 1mo }
}
"#,
        "",
    )
    .expect("compiles");
    let pg = db("ordo_datedur_part");
    f.reset(&pg).expect("fresh");
    let mut log = WriteLog::new();
    for (name, at) in [
        ("a", "2026-01-31T09:00:00Z"),
        ("b", "2026-01-31T23:59:59.250Z"),
        ("c", "2026-01-31T09:00:00.000001Z"),
    ] {
        let call = format!("book($name: \"{name}\", $at: \"{at}\")");
        write(&f, &pg, &mut log, &call);
    }
    let routine = &f.schema.routines[0];
    f.run_routine_on(
        &pg,
        &mut log,
        routine,
        "follow@v1",
        &None,
        1_791_450_000,
        500,
    )
    .expect("runs");
    write(
        &f,
        &pg,
        &mut log,
        "callAfter($key: \"d\", $at: \"2026-01-31T23:00:00.125Z\")",
    );
    let rows = pg
        .query(
            "SELECT \"key\", to_char(\"at\" AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS.US') \
             FROM \"calls\" ORDER BY \"key\"",
        )
        .expect("reads back");
    let got: Vec<String> = rows
        .iter()
        .map(|r| r.iter().flatten().cloned().collect::<Vec<_>>().join(" "))
        .collect();
    assert_eq!(
        got,
        [
            "a 2026-02-28 09:00:00.000000",
            "b 2026-02-28 23:59:59.250000",
            "c 2026-02-28 09:00:00.000001",
            "d 2026-02-01 01:00:00.125000",
        ]
    );
    let rows = f
        .run_case(&pg, "after($at: \"2026-02-07T09:00:00.0000005Z\")")
        .err();
    assert!(rows.is_some(), "finer than a datetime holds");
    let rows = f
        .run_case(&pg, "after($at: \"2026-02-07T09:00:00.000001Z\")")
        .expect("reads");
    assert_eq!(rows, json!([{ "name": "b" }]));
}
