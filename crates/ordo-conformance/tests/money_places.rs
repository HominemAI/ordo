//! Checklist 27ak — **money declares its places**, executed against Postgres.
//!
//! Ruled 2026-10-04: `price: money(2)` stores whole cents and source writes
//! dollars. The binder's half is proved on the bound IR in
//! `ordo-sema/tests/money_places.rs`; this half writes rows and reads the
//! column back, because "the literal became 2999" is only true if 2999 is
//! what the database holds and what a filter compares with.
//!
//! Antagonist finding 6 (2026-08-12) was a raw `29.99` compared against
//! stored cents. The fix then refused the literal; this suite pins the fix
//! the first spec promised: `price > 29.99` against a `money(2)` field
//! compares with 2999.
//!
//! Real Postgres, this suite's own databases (`ordo_money_*`).

mod gc_support;

use gc_support::{db, ANA};
use ordo_conformance::{Fixture, RunOnPsql, WriteLog, FIXTURE, SEED};

const CLUSTER: &str = r#"
entity items (key: itm) {
  name:  text
  price: money(2)
  fee:   money(2) = 1.50
  yen:   money = 0
  rate:  decimal(4) = 0.0825
  check price <= 1000.00
}
"#;

const OPS: &str = r#"
op addItem($name: text, $price: money(2)) =
  set items { name: $name, price: $price }

op addPlain($name: text) =
  set items { name: $name, price: 29.99 }

op bump($i: id) =
  set items { id: $i, price: price + 0.01 }

op taxOf($i: id) =
  set items { id: $i, fee: round(price * 0.08, 2) }

op dearer($floor: money(2)) =
  items(price > $floor)[name]

op setRate($i: id, $r: decimal(4)) =
  set items { id: $i, rate: $r }

op taxed($i: id) =
  set items { id: $i, fee: round(price * rate, 2) }
"#;

fn fixture() -> Fixture {
    let src = format!("{FIXTURE}\n{CLUSTER}\n{OPS}");
    Fixture::from_source(&src, SEED).expect("the money cluster compiles")
}

fn col(pg: &ordo_conformance::Pg, id: &str, column: &str) -> String {
    pg.query(&format!(
        r#"SELECT "{column}" FROM "items" WHERE "id" = '{id}'"#
    ))
    .expect("read back")[0][0]
        .clone()
        .unwrap_or_else(|| "NULL".into())
}

fn names(v: &serde_json::Value) -> Vec<String> {
    let mut n: Vec<String> = v
        .as_array()
        .expect("rows")
        .iter()
        .map(|r| r["name"].as_str().unwrap_or_default().to_string())
        .collect();
    n.sort();
    n
}

fn add(f: &Fixture, pg: &ordo_conformance::Pg, log: &mut WriteLog, call: &str) -> String {
    f.run_write_as(pg, log, call, ANA).expect("written")[0]["created"]
        .as_str()
        .expect("created id")
        .to_string()
}

#[test]
fn major_units_are_written_and_minor_units_are_stored() {
    let f = fixture();
    let pg = db("ordo_money_store");
    f.reset(&pg).expect("seeded");
    let mut log = WriteLog::new();

    let a = add(&f, &pg, &mut log, r#"addItem($name: "a", $price: 29.99)"#);
    assert_eq!(col(&pg, &a, "price"), "2999", "29.99 dollars is 2999 cents");
    assert_eq!(col(&pg, &a, "fee"), "150", "the default 1.50 is 150 cents");
    assert_eq!(col(&pg, &a, "yen"), "0");

    let b = add(&f, &pg, &mut log, r#"addItem($name: "b", $price: 30)"#);
    assert_eq!(col(&pg, &b, "price"), "3000", "an int is dollars too");

    let c = add(&f, &pg, &mut log, r#"addPlain($name: "c")"#);
    assert_eq!(
        col(&pg, &c, "price"),
        "2999",
        "a literal in the op body converts"
    );

    // The harness has no door, so this reaches the write path's backstop,
    // which refuses rather than rounds. Through HTTP the door answers
    // first with `invalid_param` (`ordo-api`).
    let e = f
        .run_write_as(&pg, &mut log, r#"addItem($name: "d", $price: 29.999)"#, ANA)
        .expect_err("finer than a cent");
    assert!(e.contains("`money(2)` holds 2"), "{e}");
    assert_eq!(
        pg.query(r#"SELECT count(*) FROM "items""#).expect("count")[0][0].as_deref(),
        Some("3"),
        "nothing was written"
    );
}

/// Finding 6: the filter compares in cents.
#[test]
fn a_filter_in_dollars_compares_in_cents() {
    let f = fixture();
    let pg = db("ordo_money_filter");
    f.reset(&pg).expect("seeded");
    let mut log = WriteLog::new();
    add(
        &f,
        &pg,
        &mut log,
        r#"addItem($name: "cheap", $price: 29.99)"#,
    );
    add(&f, &pg, &mut log, r#"addItem($name: "dear", $price: 30)"#);

    let rows = f
        .run_case(&pg, "items(price > 29.99)[name]")
        .expect("reads");
    assert_eq!(
        names(&rows),
        ["dear"],
        "29.99 is 2999 cents, not 29.99 cents"
    );
    let rows = f
        .run_case(&pg, "items(price == 29.99)[name]")
        .expect("reads");
    assert_eq!(names(&rows), ["cheap"]);
    let rows = f
        .run_case(&pg, "items(price > 29.989)[name]")
        .expect("reads");
    assert_eq!(
        names(&rows),
        ["cheap", "dear"],
        "a finer literal compares exactly in dollars"
    );
    let rows = f
        .run_case(&pg, "dearer($floor: 29.99)[name]")
        .expect("reads");
    assert_eq!(names(&rows), ["dear"], "a parameter takes dollars");
}

#[test]
fn computed_money_stays_in_cents() {
    let f = fixture();
    let pg = db("ordo_money_computed");
    f.reset(&pg).expect("seeded");
    let mut log = WriteLog::new();
    let a = add(&f, &pg, &mut log, r#"addItem($name: "a", $price: 29.99)"#);

    f.run_write_as(&pg, &mut log, &format!(r#"bump($i: "{a}")"#), ANA)
        .expect("a cent more");
    assert_eq!(col(&pg, &a, "price"), "3000", "29.99 + 0.01 is 30.00");

    f.run_write_as(&pg, &mut log, &format!(r#"taxOf($i: "{a}")"#), ANA)
        .expect("8% of 30.00");
    assert_eq!(col(&pg, &a, "fee"), "240", "round(30.00 * 0.08, 2) is 2.40");
}

/// A `check` is written in dollars and reads the column in dollars.
#[test]
fn a_check_reads_dollars() {
    let f = fixture();
    let pg = db("ordo_money_check");
    f.reset(&pg).expect("seeded");
    let mut log = WriteLog::new();
    add(&f, &pg, &mut log, r#"addItem($name: "ok", $price: 1000)"#);
    let e = f
        .run_write_as(
            &pg,
            &mut log,
            r#"addItem($name: "no", $price: 1000.01)"#,
            ANA,
        )
        .expect_err("over the cap");
    assert!(e.contains("check_violation"), "{e}");
}

/// The places are checked when the program registers, not on the first call.
#[test]
fn a_literal_finer_than_the_places_does_not_register() {
    let src =
        format!("{FIXTURE}\n{CLUSTER}\nop bad =\n  set items {{ name: \"x\", price: 1.005 }}\n");
    let e = Fixture::from_source(&src, SEED)
        .map(|_| ())
        .expect_err("1.005 dollars has no cent value");
    assert!(e.to_string().contains("implicit_rounding"), "{e}");

    let src = format!("{FIXTURE}\nentity bad {{ p: money(2) = 1.005 }}\n");
    let e = Fixture::from_source(&src, SEED)
        .map(|_| ())
        .expect_err("a default that would round");
    assert!(e.to_string().contains("implicit_rounding"), "{e}");
}

// ── decimal(p): a storable exact decimal (27ak item 4) ───────────────────

/// `rate: decimal(4)` is a `numeric` at scale 4. It is stored exactly,
/// compared exactly, and becomes money only through an explicit `round`.
#[test]
fn a_decimal_field_stores_exactly_and_becomes_money_by_round() {
    let f = fixture();
    let pg = db("ordo_money_decimal");
    f.reset(&pg).expect("seeded");
    let mut log = WriteLog::new();
    let a = add(&f, &pg, &mut log, r#"addItem($name: "a", $price: 100)"#);
    assert_eq!(col(&pg, &a, "rate"), "0.0825", "the default, at scale 4");

    f.run_write_as(&pg, &mut log, &format!(r#"taxed($i: "{a}")"#), ANA)
        .expect("8.25% of 100.00");
    assert_eq!(
        col(&pg, &a, "fee"),
        "825",
        "round(100.00 * 0.0825, 2) is 8.25"
    );

    f.run_write_as(
        &pg,
        &mut log,
        &format!(r#"setRate($i: "{a}", $r: 0.1)"#),
        ANA,
    )
    .expect("a rate with fewer places");
    assert_eq!(col(&pg, &a, "rate"), "0.1000");
    // The chain records the value in its one canonical spelling, under the
    // decimal tag: `0.1`, whatever scale the column prints it at.
    let group = log.last().expect("a group");
    let after = group.commands[0].after.as_ref().expect("an after image");
    assert_eq!(
        after.get("rate"),
        Some(&ordo_commandlog::Value::Decimal(
            ordo_commandlog::value::Decimal::parse("0.1").expect("a decimal")
        )),
        "{after:?}"
    );
    let rows = f
        .run_case(&pg, "items(rate > 0.0999)[name]")
        .expect("reads");
    assert_eq!(names(&rows), ["a"]);
    let rows = f.run_case(&pg, "items(rate > 0.1)[name]").expect("reads");
    assert!(names(&rows).is_empty(), "0.1000 is not more than 0.1");

    let e = f
        .run_write_as(
            &pg,
            &mut log,
            &format!(r#"setRate($i: "{a}", $r: 0.12345)"#),
            ANA,
        )
        .expect_err("five places into decimal(4)");
    assert!(e.contains("`decimal(4)` holds 4"), "{e}");
    assert_eq!(col(&pg, &a, "rate"), "0.1000", "nothing was written");
}

/// A decimal does not land in a money field on its own.
#[test]
fn a_decimal_into_money_needs_round() {
    let src =
        format!("{FIXTURE}\n{CLUSTER}\nop bad($i: id) =\n  set items {{ id: $i, fee: rate }}\n");
    let e = Fixture::from_source(&src, SEED)
        .map(|_| ())
        .expect_err("a rate is not an amount of money");
    assert!(e.to_string().contains("implicit_rounding"), "{e}");
    let src = format!(
        "{FIXTURE}\n{CLUSTER}\nop bad($i: id) =\n  set items {{ id: $i, fee: price * 0.5 }}\n"
    );
    let e = Fixture::from_source(&src, SEED)
        .map(|_| ())
        .expect_err("half a price may not be whole cents");
    assert!(e.to_string().contains("implicit_rounding"), "{e}");
}

// ── a money parameter in arithmetic ──────────────────────────────────────

/// The op `sum` over `$a`, `$b` and `$t` (money(2)), `$y` (money(0)), `$n`
/// (int), writing `field` from `value`.
fn sum_op(field: &str, value: &str) -> String {
    let field = match field {
        "price" => format!("price: {value}"),
        other => format!("price: 1, {other}: {value}"),
    };
    format!(
        "{FIXTURE}\n{CLUSTER}\nop sum($a: money(2), $b: money(2), $y: money, $n: int) =\n  \
         set items {{ name: \"s\", {field} }}\n"
    )
}

/// **A money parameter is money in arithmetic, however its amount is
/// spelled.** `$a * 2` registered, and a call with `10.50` answered
/// `implicit_rounding`: the parameter was typed by its spelling, a decimal.
/// A regression is an op that registers and refuses an ordinary amount.
#[test]
fn a_money_parameter_computes_as_money() {
    let pg = db("ordo_money_param");
    for (field, value, want) in [
        ("price", "$a * 2", "2100"),
        ("price", "2 * $a", "2100"),
        ("price", "$a * $n", "3150"),
        ("price", "$a + 5", "1550"),
        ("price", "$a + $n", "1350"),
        ("price", "$a + $b", "1275"),
        ("price", "$a - $b", "825"),
        ("price", "-$b + $a", "825"),
        ("price", "$a + 0.01", "1051"),
        ("price", "least($a, $b)", "225"),
        ("price", "cond($n > 1 -> $a, 0)", "1050"),
        ("price", "round($a * 0.5, 2)", "525"),
        ("price", "round($a / $n, 2)", "350"),
        ("price", "round($a * $b, 2)", "2363"),
        ("rate", "$a * 2", "21.0000"),
        // Bare money beside money(2) is whole dollars, as it always was.
        ("price", "$y * 2", "1400"),
        ("yen", "$y * 2", "14"),
    ] {
        let f = Fixture::from_source(&sum_op(field, value), SEED)
            .unwrap_or_else(|e| panic!("`{field}: {value}` registers: {e}"));
        f.reset(&pg).expect("seeded");
        let mut log = WriteLog::new();
        for call in [
            "sum($a: 10.50, $b: 2.25, $y: 7, $n: 3)",
            "sum($a: 10.5, $b: 2.250, $y: 7.00, $n: 3)",
        ] {
            let id = add(&f, &pg, &mut log, call);
            assert_eq!(col(&pg, &id, field), want, "`{field}: {value}` by {call}");
        }
    }
}

/// Past 32 bits of cents, and spelled without its places.
#[test]
fn a_money_parameter_computes_at_any_size() {
    let pg = db("ordo_money_param_size");
    let src = sum_op("fee", "$a * 3");
    let f = Fixture::from_source(&src, SEED).expect("registers");
    f.reset(&pg).expect("seeded");
    let mut log = WriteLog::new();
    for (a, want) in [
        ("10", "3000"),
        ("10.00", "3000"),
        ("-0.05", "-15"),
        ("20000000.01", "6000000003"),
    ] {
        let call = format!("sum($a: {a}, $b: 0, $y: 0, $n: 1)");
        let id = add(&f, &pg, &mut log, &call);
        assert_eq!(col(&pg, &id, "fee"), want, "{call}");
    }
}

/// A value no amount could land is refused when the op registers, and the
/// refusal says what to write. Each of these registered and refused calls.
#[test]
fn a_money_parameter_that_can_never_land_does_not_register() {
    for (field, value, class, says) in [
        ("price", "$a * $b", "implicit_rounding", "round(x, 2)"),
        (
            "price",
            "$a + $y",
            "money_places_mismatch",
            "round(x * 1.0, 2)",
        ),
        ("yen", "yen + $a * 2", "money_places_mismatch", "money(2)"),
        ("yen", "$a * 2", "money_places_mismatch", "money(2)"),
        // Refused before this, and still.
        ("price", "$a * 1.5", "implicit_rounding", "round(x, 2)"),
        ("price", "$a / 2", "implicit_rounding", "round(x, 2)"),
    ] {
        let src = if value.starts_with("yen") {
            format!(
                "{FIXTURE}\n{CLUSTER}\nop sum($i: id, $a: money(2)) =\n  \
                 set items {{ id: $i, {field}: {value} }}\n"
            )
        } else {
            sum_op(field, value)
        };
        let e = match Fixture::from_source(&src, SEED) {
            Ok(_) => panic!("`{field}: {value}` registered"),
            Err(e) => e.to_string(),
        };
        assert!(e.contains(class) && e.contains(says), "`{value}`: {e}");
        assert!(e.contains("`sum`"), "names the op: {e}");
    }
}

/// Two neighbours that already answered, held where they were. A whole
/// `money(2)` amount adds to a money of fewer places and one with cents is
/// refused; a condition compares in dollars and stores nothing.
#[test]
fn a_money_parameter_beside_other_places_and_in_a_condition() {
    let f = Fixture::from_source(
        &format!(
            "{FIXTURE}\n{CLUSTER}\n{OPS}\n\
             op addYen($i: id, $a: money(2)) =\n  set items {{ id: $i, yen: yen + $a }}\n\
             op zero($a: money(2)) unbounded =\n  set items(price < $a * 2) {{ fee: 0 }}\n"
        ),
        SEED,
    )
    .expect("registers");
    let pg = db("ordo_money_param_places");
    f.reset(&pg).expect("seeded");
    let mut log = WriteLog::new();
    let i = add(&f, &pg, &mut log, r#"addItem($name: "a", $price: 20.99)"#);
    f.run_write_as(
        &pg,
        &mut log,
        &format!(r#"addYen($i: "{i}", $a: 7.00)"#),
        ANA,
    )
    .expect("a whole amount");
    assert_eq!(col(&pg, &i, "yen"), "7");
    let e = f
        .run_write_as(
            &pg,
            &mut log,
            &format!(r#"addYen($i: "{i}", $a: 7.50)"#),
            ANA,
        )
        .expect_err("half a yen");
    assert!(e.starts_with("money_places_mismatch"), "{e}");

    f.run_write_as(&pg, &mut log, "zero($a: 10.49)", ANA)
        .expect("runs");
    assert_eq!(col(&pg, &i, "fee"), "150", "20.99 is not under 20.98");
    f.run_write_as(&pg, &mut log, "zero($a: 10.50)", ANA)
        .expect("runs");
    assert_eq!(col(&pg, &i, "fee"), "0", "20.99 is under 21.00");
}
