//! `since` anchors to execution time — and nothing supplied one.
//!
//! DL §5: *"`since` anchors to execution time — the same op returns different
//! rows tomorrow."* The engine folds the window at BIND time into an exact
//! date literal, so no `NOW()` reaches SQL and a plan stays reproducible.
//! That design was always right. What was missing is that **all eight
//! `Binder` construction sites hard-coded the conformance corpus's pinned
//! date**, including `bind_as` — the one the executor calls per request.
//!
//! So `since 30d` compiled to a window anchored to 2026-05-01 and widening by
//! a day, every day, in the one feature whose entire point is not being
//! stale. Invisible to the corpus, because the corpus pins that date on
//! purpose.
//!
//! The clock is now a **required argument**, not a defaulted field: a default
//! here is exactly the shape of the bug — the wrong answer, available without
//! anyone choosing it.

use ordo_conformance::{Fixture, RunOnPsql};
use ordo_sema::Clock;

fn window_for(clock: Clock) -> String {
    let f = Fixture::load().expect("fixture");
    let pl = ordo_syntax::parse_pipeline("orders(placed since 30d)[total]").expect("parses");
    let q =
        ordo_sema::bind_as(&f.schema, &f.registry, &pl, &[], Some("mem_1"), clock).expect("binds");
    ordo_plan::plan(&q, &f.plan_space()).expect("plans").sql
}

/// The window moves with the clock. Under the frozen clock these two were the
/// same string, which is the whole bug in one assertion.
#[test]
fn the_window_follows_the_execution_clock() {
    let may = window_for(Clock::at(2026, 5, 1));
    let june = window_for(Clock::at(2026, 6, 1));
    assert_ne!(
        may, june,
        "a `since` window that does not move is not a window"
    );
    assert!(may.contains("2026-04-01"), "30 days before 1 May:\n{may}");
    assert!(
        june.contains("2026-05-02"),
        "30 days before 1 June:\n{june}"
    );
}

/// It is still folded to a literal — the reproducibility property that made
/// bind-time folding right in the first place. A `NOW()` in the plan would
/// make two runs of one op incomparable and defeat every golden here.
#[test]
fn the_window_is_a_literal_not_a_server_clock() {
    let sql = window_for(Clock::at(2026, 5, 1));
    let upper = sql.to_uppercase();
    assert!(
        !upper.contains("NOW()") && !upper.contains("CURRENT_DATE"),
        "the window must be folded, not delegated to the server:\n{sql}"
    );
    assert!(sql.contains("DATE '2026-04-01'"), "{sql}");
}

/// `Clock::now()` is a real date, not the pinned one. Asserted by shape
/// rather than by value — a test that hard-codes today's date fails tomorrow,
/// which is the same class of mistake as the bug being fixed.
#[test]
fn the_real_clock_is_not_the_corpus_pin() {
    let now = Clock::now();
    assert_ne!(
        now,
        Clock::CORPUS,
        "if these are equal the machine's clock is set to the corpus date, \
         which is possible but worth knowing about"
    );
    let (y, m, d) = now.day;
    assert!((2020..2200).contains(&y), "a plausible year: {y}");
    assert!((1..=12).contains(&m) && (1..=31).contains(&d), "{m}-{d}");
}

/// The corpus keeps its pin, and now says so at the call site instead of
/// inheriting it from a default nobody could see.
#[test]
fn the_corpus_pin_is_still_available_and_named() {
    assert_eq!(Clock::CORPUS, Clock::at(2026, 5, 1));
    assert!(window_for(Clock::CORPUS).contains("2026-04-01"));
}

const VISITS: &str = "domain clinic @ 1.0.0\n\nentity visits (key: vst) {\n  name: text\n  \
                      at: datetime\n  day: date\n}\n\nop book($name: text, $at: datetime) =\n  \
                      set visits { name: $name, at: $at, day: 2026-05-01 }\n";

/// What `since` over `field` compares with, at 10:30:15 on 1 May 2026.
fn anchor(field: &str, window: &str) -> Result<String, String> {
    let f = Fixture::from_source(VISITS, "").expect("compiles");
    let pl = ordo_syntax::parse_pipeline(&format!("visits({field} since {window})[name]"))
        .expect("parses");
    let clock = Clock::from_unix(1_777_631_415);
    let q = ordo_sema::bind_as(&f.schema, &f.registry, &pl, &[], Some("mem_1"), clock)
        .map_err(|e| format!("{}: {}", e.code, e.message))?;
    Ok(ordo_plan::plan(&q, &f.plan_space()).expect("plans").sql)
}

/// DL §2: `since` on a `datetime` counts back from the instant, so a window
/// may be shorter than a day. `since 2h` was refused, and `since 7d` began
/// at midnight.
#[test]
fn a_datetime_window_starts_from_the_instant() {
    for (window, from) in [
        ("2h", "2026-05-01T08:30:15Z"),
        ("45m", "2026-05-01T09:45:15Z"),
        ("90s", "2026-05-01T10:28:45Z"),
        ("250ms", "2026-05-01T10:30:14.750Z"),
        ("11h", "2026-04-30T23:30:15Z"),
        ("25h", "2026-04-30T09:30:15Z"),
    ] {
        let sql = anchor("at", window).unwrap_or_else(|e| panic!("since {window}: {e}"));
        assert!(
            sql.contains(&format!("TIMESTAMPTZ '{from}'")),
            "since {window}:\n{sql}"
        );
    }
}

/// **A window of whole days starts at midnight**, on a `datetime` too, as it
/// always has. A regression is one that rolls: a daily routine reads
/// `since 1d` whenever it comes to run, so a rolling day would skip the rows
/// between two runs.
#[test]
fn a_day_window_on_a_datetime_starts_at_midnight() {
    for (window, from) in [
        ("1d", "2026-04-30"),
        ("7d", "2026-04-24"),
        ("2w", "2026-04-17"),
        ("3mo", "2026-02-01"),
        ("1y", "2025-05-01"),
        ("48h", "2026-04-29"),
    ] {
        let sql = anchor("at", window).unwrap_or_else(|e| panic!("since {window}: {e}"));
        assert!(
            sql.contains(&format!("DATE '{from}'")) && !sql.contains("TIMESTAMPTZ"),
            "since {window}:\n{sql}"
        );
    }
}

/// A `date` has no time of day: its window is whole days, from the day.
#[test]
fn a_date_window_is_whole_days() {
    for (window, from) in [
        ("7d", "2026-04-24"),
        ("48h", "2026-04-29"),
        ("1mo", "2026-04-01"),
    ] {
        let sql = anchor("day", window).unwrap_or_else(|e| panic!("since {window}: {e}"));
        assert!(
            sql.contains(&format!("DATE '{from}'")),
            "since {window}:\n{sql}"
        );
    }
    let e = anchor("day", "2h").expect_err("not whole days");
    assert!(
        e.contains("duration_unit_mismatch") && e.contains("use a `datetime`"),
        "{e}"
    );
    let e = anchor("name", "7d").expect_err("a text has no window");
    assert!(e.contains("argument_type_mismatch"), "{e}");
    let e = anchor("at", "9999y").expect_err("before the calendar");
    assert!(e.contains("write a shorter one"), "{e}");
}

/// And Postgres answers it by the instant.
#[test]
fn a_two_hour_window_answers_the_last_two_hours() {
    let f = Fixture::from_source(VISITS, "").expect("compiles");
    let pg = ordo_conformance::Pg::named("ordo_clock_window");
    f.reset(&pg).expect("fresh");
    let mut log = ordo_conformance::WriteLog::new();
    // The harness reads at the corpus's instant, midnight on 1 May 2026.
    for (name, at) in [
        ("in", "2026-04-30T22:00:00Z"),
        ("out", "2026-04-30T21:59:59.999Z"),
    ] {
        let call = format!("book($name: \"{name}\", $at: \"{at}\")");
        f.run_write_as(&pg, &mut log, &call, Some("mem_1"))
            .expect("written");
    }
    let rows = f.run_case(&pg, "visits(at since 2h)[name]").expect("reads");
    assert_eq!(rows, serde_json::json!([{ "name": "in" }]));
}

/// **A write's window follows the clock too.** A ranged `set` or `del` took
/// the corpus's pinned date in every deployment, so `del visits(at since 1d)`
/// reached back to 30 April 2026 whatever the day.
#[test]
fn a_ranged_writes_window_follows_the_execution_clock() {
    let f = Fixture::from_source(
        &format!(
            "{VISITS}\nop dropDay unbounded =\n  del visits(at since 1d)\n\n\
             op dropHours unbounded =\n  del visits(at since 2h)\n"
        ),
        "",
    )
    .expect("compiles");
    let pg = ordo_conformance::Pg::named("ordo_clock_write_window");
    f.reset(&pg).expect("fresh");
    // 2026-05-05T10:30:15Z.
    let mut log = ordo_conformance::WriteLog::serving(
        "0123456789abcdef_",
        std::sync::Arc::new(|| 1_777_977_015),
    );
    for (name, at) in [
        ("may 1", "2026-05-01T12:00:00Z"),
        ("before midnight", "2026-05-03T23:59:59Z"),
        ("midnight", "2026-05-04T00:00:00Z"),
        ("two hours", "2026-05-05T08:30:15Z"),
    ] {
        let call = format!("book($name: \"{name}\", $at: \"{at}\")");
        f.run_write_as(&pg, &mut log, &call, Some("mem_1"))
            .expect("written");
    }
    let mut left = |call: &str| {
        f.run_write_as(&pg, &mut log, call, Some("mem_1"))
            .unwrap_or_else(|e| panic!("{call}: {e}"));
        f.run_case(&pg, "visits[name] sort name").expect("reads")
    };
    let rows = |names: &[&str]| {
        serde_json::Value::from(
            names
                .iter()
                .map(|n| serde_json::json!({ "name": n }))
                .collect::<Vec<_>>(),
        )
    };
    assert_eq!(
        left("dropHours"),
        rows(&["before midnight", "may 1", "midnight"])
    );
    assert_eq!(left("dropDay"), rows(&["before midnight", "may 1"]));
}
