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
  n:     int = 25
  cadence: duration(d) = 3d
  p2:    money(2) = 10
  p0:    money = 10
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
/// compared exactly, and lands in a `money(2)` through an explicit `round`.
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
        // As a `money(2)` field there is.
        ("yen", "yen + $a", "money_places_mismatch", "money(2)"),
        // Two moneys multiply to a plain number at 0 places too.
        ("yen", "$y * $y", "implicit_rounding", "round(x, 0)"),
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

/// A condition compares in dollars and stores nothing.
#[test]
fn a_money_parameter_in_a_condition() {
    let f = Fixture::from_source(
        &format!(
            "{FIXTURE}\n{CLUSTER}\n{OPS}\n\
             op zero($a: money(2)) unbounded =\n  set items(price < $a * 2) {{ fee: 0 }}\n"
        ),
        SEED,
    )
    .expect("registers");
    let pg = db("ordo_money_param_places");
    f.reset(&pg).expect("seeded");
    let mut log = WriteLog::new();
    let i = add(&f, &pg, &mut log, r#"addItem($name: "a", $price: 20.99)"#);
    f.run_write_as(&pg, &mut log, "zero($a: 10.49)", ANA)
        .expect("runs");
    assert_eq!(col(&pg, &i, "fee"), "150", "20.99 is not under 20.98");
    f.run_write_as(&pg, &mut log, "zero($a: 10.50)", ANA)
        .expect("runs");
    assert_eq!(col(&pg, &i, "fee"), "0", "20.99 is under 21.00");
}

/// What one call of `sum` left: every column it can write, or its refusal.
fn outcome(f: &Fixture, pg: &ordo_conformance::Pg, log: &mut WriteLog, call: &str) -> String {
    match f.run_write_as(pg, log, call, ANA) {
        // The rest of a database's refusal names the row it made.
        Err(e) => e.split("DETAIL").next().unwrap().into(),
        Ok(v) => {
            let id = v[0]["created"].as_str().expect("created id");
            let row = pg
                .query(&format!(
                    "SELECT name, price, yen, n, rate FROM items WHERE id = '{id}'"
                ))
                .expect("read back");
            format!("{:?}", row[0])
        }
    }
}

/// **One amount has one outcome, however it is spelled.** Every operator and
/// function over a money parameter, into every kind of field, called with
/// `10`, `10.0` and `10.00`. A regression is an amount that is stored one
/// way and refused, or stored as another number, the other way.
///
/// **And a field holding the amount has the same one.** A refusal is the same
/// whether it comes when the op registers or at the call: a parameter's is
/// known at registration, and a field's beside another parameter at the call.
/// The one exception is the language's: a parameter meets money of other
/// places, where two of the same kind (two fields, or two parameters) are
/// refused.
///
/// One test per kind of field, so they run side by side.
fn spelling_never_decides(field: &str) {
    let pg = db(&format!("ordo_money_param_spelling_{field}"));
    let shapes = format!("domain m @ 1.0.0\n{CLUSTER}");
    Fixture::from_source(&shapes, "")
        .expect("compiles")
        .reset(&pg)
        .expect("fresh");
    let mut log = WriteLog::new();
    let one = Fixture::from_source(
        &format!("{shapes}\nop one =\n  set items {{ name: \"o\", price: 1 }}\n"),
        "",
    )
    .expect("compiles");
    let row = add(&one, &pg, &mut log, "one");
    let mut values = Vec::new();
    for x in ["$a", "$y"] {
        for op in ["+", "-", "*", "/"] {
            for other in ["3", "0.5", "$n", "$b", "$y", "$d", "$a", "rate"] {
                values.push(format!("{x} {op} {other}"));
                values.push(format!("{other} {op} {x}"));
            }
        }
        for f in ["mod", "least", "greatest", "coalesce"] {
            for other in ["3", "$n", "$b", "$y", "$d", "rate"] {
                values.push(format!("{f}({x}, {other})"));
                values.push(format!("{f}({other}, {x})"));
            }
        }
        for f in ordo_syntax::parser::function_names() {
            values.push(format!("{f}({x})"));
            values.push(format!("{f}({x} * 2)"));
        }
        for v in [
            "{x}",
            "-{x}",
            "-{x} * 3",
            "round({x}, 1)",
            "round({x} / 3, 2)",
            "cond($n > 1 -> {x}, 0)",
            "cond($n > 1 -> {x}, rate)",
            "cond($n > 9 -> {x}, {x} / 3)",
            "cond({x} > 5 -> 1, 0)",
            "cond({x} == 10 -> 1, 0)",
            "\"r\" + least({x}, 3)",
            "\"r\" + greatest({x}, 20)",
            "\"r\" + cond($n > 5 -> {x}, 0)",
            "\"r\" + round({x}, 1)",
            "cond({x} > $n -> 1, 0)",
            "cond({x} > $d -> 1, 0)",
            "cond({x} == $y -> 1, 0)",
            "cond({x} == $b -> 1, 0)",
            "cond({x} == p0 -> 1, 0)",
            "floor({x} / 3)",
            "round({x}, 0)",
            "\"r\" + {x}",
            "{x} + \"r\"",
            "\"r\" + {x} * 2",
            "\"r\" + mod({x}, 3)",
            "\"r\" + text({x} + 1)",
        ] {
            values.push(v.replace("{x}", x));
        }
    }
    let (mut wrote, mut refused) = (0, 0);
    let mut differ = Vec::new();
    for value in &values {
        let mut fields = vec![format!("{field}: {value}")];
        for (f, v) in [("name", "\"s\""), ("price", "1")] {
            if f != field {
                fields.push(format!("{f}: {v}"));
            }
        }
        let src = format!(
            "{shapes}\nop sum($a: money(2), $b: money(2), $y: money, $n: int, \
                 $d: decimal(4)) =\n  set items {{ {} }}\n",
            fields.join(", ")
        );
        // The same value over the row's own money.
        let of_field = value.replace("$a", "p2").replace("$y", "p0");
        let update = |value: &str| {
            Fixture::from_source(
                &format!(
                    "{shapes}\nop set1($i: id, $a: money(2), $b: money(2), $y: money, \
                     $n: int, $d: decimal(4)) =\n  set items {{ id: $i, {field}: {value} }}\n"
                ),
                "",
            )
            .map_err(|e| e.to_string())
        };
        let (own, field_s) = (update(value), update(&of_field));
        let call = format!("set1($i: \"{row}\", $a: 10, $b: 2.25, $y: 10, $n: 3, $d: 0.5)");
        let run = |f: &Fixture, log: &mut WriteLog| match f.run_write_as(&pg, log, &call, ANA) {
            Err(e) => Err(e.split("DETAIL").next().unwrap().to_string()),
            Ok(_) => Ok(col(&pg, &row, field)),
        };
        let f = match Fixture::from_source(&src, "") {
            Ok(f) => f,
            // A create has no row to read `p0` from.
            Err(_) if value.contains("p0") || value.contains("rate") => continue,
            Err(e) => {
                refused += 1;
                // `$y` and `$b` are two moneys of different places, refused
                // as two fields are. Here `$b` meets a field.
                let two = value.contains("$y") && value.contains("$b");
                let apart = two && e.to_string().contains("money_places_mismatch");
                let field_s = field_s.and_then(|f| run(&f, &mut log));
                if own.is_ok() || (field_s.is_ok() && !apart) {
                    differ.push(format!(
                        "`{field}: {value}` is refused, and an update registers or \
                         `{of_field}` runs: {field_s:?}"
                    ));
                }
                continue;
            }
        };
        let got = ["10", "10.0", "10.00"].map(|m| {
            let call = format!("sum($a: {m}, $b: 2.25, $y: {m}, $n: 3, $d: 0.5)");
            outcome(&f, &pg, &mut log, &call)
        });
        wrote += 1;
        if got[0] != got[1] || got[1] != got[2] {
            differ.push(format!("`{field}: {value}`: {got:?}"));
        }
        let (own, field_s) = match (own, field_s) {
            (Ok(own), Ok(field_s)) => (own, field_s),
            (Ok(_), Err(e)) if e.contains("money_places_mismatch") => continue,
            (own, field_s) => {
                differ.push(format!(
                    "`{field}: {value}` registers. An update: {:?}. `{of_field}`: {:?}",
                    own.err(),
                    field_s.err()
                ));
                continue;
            }
        };
        let (own, field_s) = (run(&own, &mut log), run(&field_s, &mut log));
        let places = matches!(&field_s, Err(e) if e.contains("money_places_mismatch"));
        if own != field_s && !(own.is_ok() && places) {
            differ.push(format!(
                "`{field}: {value}` {own:?}, `{of_field}` {field_s:?}"
            ));
        }
    }
    assert!(wrote > 10 && refused > 10, "{wrote} ran, {refused} refused");
    assert!(differ.is_empty(), "{}\n{}", differ.len(), differ.join("\n"));
}

#[test]
fn an_amounts_spelling_never_decides_a_money() {
    spelling_never_decides("price");
}

#[test]
fn an_amounts_spelling_never_decides_a_bare_money() {
    spelling_never_decides("yen");
}

#[test]
fn an_amounts_spelling_never_decides_an_int() {
    spelling_never_decides("n");
}

#[test]
fn an_amounts_spelling_never_decides_a_decimal() {
    spelling_never_decides("rate");
}

#[test]
fn an_amounts_spelling_never_decides_a_text() {
    spelling_never_decides("name");
}

/// `mod` is a remainder in dollars whichever side is the money. A fields'
/// `mod(n, price)` ran `25` against `1000` cents and answered `25`.
#[test]
fn mod_of_an_int_and_a_money_is_in_dollars() {
    let pg = db("ordo_money_param_mod");
    let src = format!(
        "{FIXTURE}\n{CLUSTER}\n{OPS}\n\
         op left($n: int, $a: money(2)) =\n  set items {{ name: \"m\", price: mod($n, $a) }}\n\
         op right($n: int, $a: money(2)) =\n  set items {{ name: \"m\", price: mod($a, $n) }}\n\
         op own($i: id) =\n  set items {{ id: $i, fee: mod(n, price) }}\n"
    );
    let f = Fixture::from_source(&src, SEED).expect("registers");
    f.reset(&pg).expect("seeded");
    let mut log = WriteLog::new();
    for (call, want) in [
        ("left($n: 25, $a: 10)", "500"),
        ("left($n: 25, $a: 10.00)", "500"),
        ("left($n: 25, $a: 10.50)", "400"),
        ("right($n: 3, $a: 10.50)", "150"),
    ] {
        let id = add(&f, &pg, &mut log, call);
        assert_eq!(col(&pg, &id, "price"), want, "{call}");
    }
    let i = add(&f, &pg, &mut log, r#"addItem($name: "a", $price: 10.50)"#);
    f.run_write_as(&pg, &mut log, &format!(r#"own($i: "{i}")"#), ANA)
        .expect("runs");
    assert_eq!(col(&pg, &i, "fee"), "400", "the fields' own mod");
    let rows = f
        .run_case(&pg, "items(name == \"a\")[m: mod(n, price)]")
        .expect("reads");
    assert_eq!(rows[0]["m"], 400, "in cents, as the harness reads: {rows}");
}

/// A money parameter joined to a text reads in dollars, never in cents.
#[test]
fn a_money_parameter_joins_a_text_in_dollars() {
    let pg = db("ordo_money_param_text");
    fixture().reset(&pg).expect("seeded");
    let mut log = WriteLog::new();
    for (value, want) in [
        ("\"r\" + $a", "r10.00"),
        ("\"r\" + mod($a, 3)", "r1.00"),
        ("mod($a, 3) + \"r\"", "1.00r"),
        ("\"r\" + text(mod($a, 3))", "r1.00"),
        ("\"r\" + $y", "r7"),
    ] {
        let src = format!(
            "{FIXTURE}\n{CLUSTER}\nop t($a: money(2), $y: money) =\n  \
             set items {{ name: {value}, price: 1 }}\n"
        );
        let f = Fixture::from_source(&src, SEED).expect("registers");
        let id = add(&f, &pg, &mut log, "t($a: 10, $y: 7.0)");
        assert_eq!(col(&pg, &id, "name"), want, "`{value}`");
    }
}

/// Past 32 bits of cents inside `least`, `cond` and a negation.
#[test]
fn a_large_amount_computes_inside_functions() {
    let pg = db("ordo_money_param_large");
    fixture().reset(&pg).expect("seeded");
    let mut log = WriteLog::new();
    for (value, a, want) in [
        ("least($a, $b) * 3", "20000000.01", "6000000003"),
        ("-$a * 3", "20000000.01", "-6000000003"),
        ("cond($n > 1 -> $a, 0) * 3", "20000000.01", "6000000003"),
        ("cond($n > 1 -> $a, 0)", "30000000", "3000000000"),
        ("cond($n > 1 -> $a, 0)", "30000000.00", "3000000000"),
        ("-$a", "30000000", "-3000000000"),
        ("-$a", "30000000.00", "-3000000000"),
        ("$n * $a", "20000000.01", "6000000003"),
        ("cond($n > 1 -> $y, 0)", "0", "3000000000"),
    ] {
        let f = Fixture::from_source(&sum_op("fee", value), SEED).expect("registers");
        let call = format!("sum($a: {a}, $b: 20000000.02, $y: 30000000, $n: 3)");
        let id = add(&f, &pg, &mut log, &call);
        assert_eq!(col(&pg, &id, "fee"), want, "`{value}` of {a}");
    }
}

/// A decimal parameter beside a money one, and what a duration may not do.
#[test]
fn a_money_parameter_beside_a_decimal_or_a_duration() {
    let pg = db("ordo_money_param_decimal");
    fixture().reset(&pg).expect("seeded");
    let mut log = WriteLog::new();
    let op = |field: &str, value: &str| {
        let src = format!(
            "{FIXTURE}\n{CLUSTER}\nop t($a: money(2), $d: decimal(4)) =\n  \
             set items {{ name: \"d\", price: 1, {field}: {value} }}\n"
        );
        Fixture::from_source(&src, SEED).map_err(|e| e.to_string())
    };
    for (field, value, want) in [
        ("rate", "$a * $d", "5.2500"),
        ("fee", "round($a * $d, 2)", "525"),
        ("rate", "$a + $d", "11.0000"),
    ] {
        let f = op(field, value).unwrap_or_else(|e| panic!("`{value}`: {e}"));
        let id = add(&f, &pg, &mut log, "t($a: 10.50, $d: 0.5)");
        assert_eq!(col(&pg, &id, field), want, "`{field}: {value}`");
    }
    let e = op("fee", "$a * $d").err().expect("a decimal");
    assert!(e.contains("implicit_rounding"), "{e}");
    for value in ["$a + 3d", "$a * 2 + 3d"] {
        let e = op("fee", value)
            .err()
            .unwrap_or_else(|| panic!("`{value}` registered"));
        assert!(e.contains("argument_type_mismatch"), "`{value}`: {e}");
    }
    for value in ["fee + cadence", "$a + cadence", "cadence + fee"] {
        let src = format!(
            "{FIXTURE}\n{CLUSTER}\nop t($i: id, $a: money(2)) =\n  \
             set items {{ id: $i, fee: {value} }}\n"
        );
        let e = match Fixture::from_source(&src, SEED) {
            Ok(_) => panic!("`{value}` registered"),
            Err(e) => e.to_string(),
        };
        assert!(e.contains("argument_type_mismatch"), "`{value}`: {e}");
    }
}

/// Every conversion and comparison means the same for a money parameter as
/// for a money field holding the amount.
#[test]
fn a_money_parameter_converts_and_compares_as_a_money_field() {
    let pg = db("ordo_money_param_convert");
    let shapes = format!("domain m @ 1.0.0\n{CLUSTER}");
    let op = |field: &str, value: &str| {
        Fixture::from_source(
            &format!(
                "{shapes}\nop add =\n  set items {{ name: \"a\", price: 10.50 }}\n\
                 op t($i: id, $a: money(2), $y: money, $m: int, $d: decimal(4)) =\n  \
                 set items {{ id: $i, {field}: {value} }}\n"
            ),
            "",
        )
        .map_err(|e| e.to_string())
    };
    let base = op("n", "1").expect("compiles");
    base.reset(&pg).expect("fresh");
    let mut log = WriteLog::new();
    for (field, value, want) in [
        ("n", "round({x})", "11"),
        ("n", "floor({x})", "10"),
        ("n", "ceil({x})", "11"),
        ("fee", "round({x}, 1)", "1050"),
        ("n", "int($y)", "7"),
        ("name", "text({x})", "10.50"),
        ("n", "cond({x} > $m -> 1, 0)", "0"),
        ("n", "cond({x} > 10 -> 1, 0)", "1"),
        ("n", "cond({x} > $d -> 1, 0)", "1"),
        ("n", "cond({x} == 10.5 -> 1, 0)", "1"),
        ("n", "cond({x} > $y -> 1, 0)", "1"),
    ] {
        for x in ["price", "$a"] {
            let value = value.replace("{x}", x);
            let f = op(field, &value).unwrap_or_else(|e| panic!("`{value}`: {e}"));
            let i = add(&base, &pg, &mut log, "add");
            for a in ["10.5", "10.50"] {
                let call = format!("t($i: \"{i}\", $a: {a}, $y: 7.0, $m: 11, $d: 0.5)");
                f.run_write_as(&pg, &mut log, &call, ANA)
                    .unwrap_or_else(|e| panic!("`{value}`: {e}"));
                assert_eq!(col(&pg, &i, field), want, "`{field}: {value}` by {call}");
            }
        }
    }
    // `int` reads the whole number a text spells. Of an amount with places
    // it was the count of cents for a field and null for a parameter.
    for value in ["int($a)", "int($a * 2)", "int(price)", "int(price) + 1"] {
        for field in ["n", "fee"] {
            let e = match op(field, value) {
                Ok(_) => panic!("`{field}: {value}` registered"),
                Err(e) => e,
            };
            assert!(
                e.contains("argument_type_mismatch") && e.contains("round(x, 0)"),
                "`{value}`: {e}"
            );
        }
    }
    for value in ["int(price)", "int(rate)"] {
        let e = base
            .run_case(&pg, &format!("items[x: {value}]"))
            .expect_err("a read refuses it too");
        assert!(e.to_string().contains("argument_type_mismatch"), "{e}");
    }
    base.run_case(&pg, "items[x: int(yen)]")
        .expect("money(0) is whole");
}

/// **A money field joined to a text reads in its currency's places**, as a
/// money parameter does. `"r" + price` printed `r1050` for $10.50.
#[test]
fn a_money_field_joins_a_text_in_dollars() {
    let pg = db("ordo_money_field_text");
    let src = format!(
        "domain m @ 1.0.0\n{CLUSTER}\nop add($p: money(2)) =\n  \
         set items {{ name: \"a\", price: $p, yen: 7 }}\n\
         op label($i: id) =\n  set items {{ id: $i, name: \"r\" + price }}\n"
    );
    let f = Fixture::from_source(&src, "").expect("compiles");
    f.reset(&pg).expect("fresh");
    let mut log = WriteLog::new();
    let i = add(&f, &pg, &mut log, "add($p: 10.50)");
    f.run_write_as(&pg, &mut log, &format!("label($i: \"{i}\")"), ANA)
        .expect("runs");
    assert_eq!(col(&pg, &i, "name"), "r10.50");
    for (value, want) in [
        ("\"r\" + price", "r10.50"),
        ("price + \"r\"", "10.50r"),
        ("\"r\" + price * 2", "r21.00"),
        ("text(price)", "10.50"),
        ("\"r\" + yen", "r7"),
        ("\"r\" + fee + \"/\" + n", "r1.50/25"),
    ] {
        let rows = f
            .run_case(&pg, &format!("items[x: {value}]"))
            .unwrap_or_else(|e| panic!("`{value}`: {e}"));
        assert_eq!(rows[0]["x"], want, "`{value}`");
    }
}

/// A money parameter prints as a money field holding the amount does.
/// `"r" + least($a, 3)` was `r3` beside the field's `r3.00`.
#[test]
fn a_money_parameter_prints_as_a_money_field() {
    let pg = db("ordo_money_param_prints");
    let shapes = format!("domain m @ 1.0.0\n{CLUSTER}");
    let mut log = WriteLog::new();
    let mut fresh = true;
    for (value, want) in [
        ("least({x}, 3)", "r3.00"),
        ("greatest({x}, 20)", "r20.00"),
        ("cond($n > 1 -> {x}, 0)", "r0.00"),
        ("coalesce({x}, 1)", "r10.00"),
        ("{x} * 3", "r30.00"),
    ] {
        for x in ["p2", "$a"] {
            let value = value.replace("{x}", x);
            let f = Fixture::from_source(
                &format!(
                    "{shapes}\nop add =\n  set items {{ name: \"a\", price: 1 }}\n\
                     op t($i: id, $a: money(2), $n: int) =\n  \
                     set items {{ id: $i, name: \"r\" + {value} }}\n\
                     op find($i: id, $a: money(2), $n: int) unbounded =\n  \
                     set items(\"r\" + {value} == \"{want}\") {{ n: 77 }}\n"
                ),
                "",
            )
            .unwrap_or_else(|e| panic!("`{value}`: {e}"));
            if std::mem::take(&mut fresh) {
                f.reset(&pg).expect("fresh");
            }
            let i = add(&f, &pg, &mut log, "add");
            for op in ["t", "find"] {
                let call = format!("{op}($i: \"{i}\", $a: 10, $n: 1)");
                f.run_write_as(&pg, &mut log, &call, ANA)
                    .unwrap_or_else(|e| panic!("`{value}` in {op}: {e}"));
            }
            assert_eq!(col(&pg, &i, "name"), want, "`{value}`");
            assert_eq!(col(&pg, &i, "n"), "77", "`{value}` in a condition");
        }
    }
}

/// `int` of a decimal parameter is refused when the op registers, whatever
/// field it lands in. It registered into a text and a decimal, and `0.5`
/// was refused at the call.
#[test]
fn int_of_a_decimal_parameter_does_not_register() {
    for (field, value) in [
        ("name", "\"r\" + int($d)"),
        ("name", "text(int($d))"),
        ("rate", "int($d)"),
        ("n", "int($d)"),
        ("n", "cond(int($d) > 1 -> 1, 0)"),
        ("rate", "mod($a, $d)"),
    ] {
        let src = format!(
            "domain m @ 1.0.0\n{CLUSTER}\nop t($i: id, $a: money(2), $d: decimal(4)) =\n  \
             set items {{ id: $i, {field}: {value} }}\n"
        );
        let e = match Fixture::from_source(&src, "") {
            Ok(_) => panic!("`{field}: {value}` registered"),
            Err(e) => e.to_string(),
        };
        assert!(
            e.contains("argument_type_mismatch") || e.contains("implicit_rounding"),
            "`{value}`: {e}"
        );
    }
}

/// A write's condition is put to the same check as its values. `set
/// items(int(price) > 10)` registered and refused every call.
#[test]
fn a_write_condition_is_checked_when_the_op_registers() {
    let program = |stmt: &str| {
        Fixture::from_source(
            &format!(
                "domain m @ 1.0.0\n{CLUSTER}\n\
                 op t($a: money(2), $y: money, $d: decimal(4)) unbounded =\n  {stmt}\n"
            ),
            "",
        )
    };
    for cond in [
        "int(price) > 10",
        "int($a) > n",
        "int($d) > n",
        "lower($a) == name",
        "n > 1 and int(price) > 10",
        "$a + cadence > price",
    ] {
        for stmt in [
            format!("set items({cond}) {{ fee: 0 }}"),
            format!("del items({cond})"),
        ] {
            let e = match program(&stmt) {
                Ok(_) => panic!("`{stmt}` registered"),
                Err(e) => e.to_string(),
            };
            assert!(e.contains("argument_type_mismatch"), "`{stmt}`: {e}");
        }
    }
    // And one that means something runs, as it does over a field.
    let pg = db("ordo_money_param_range");
    let mut log = WriteLog::new();
    for (k, cond) in ["mod($a, 3) == price and $a * 2 > p2", "p2 > $y"]
        .iter()
        .enumerate()
    {
        let f = Fixture::from_source(
            &format!(
                "domain m @ 1.0.0\n{CLUSTER}\nop add =\n  set items {{ name: \"a\", price: 1 }}\n\
                 op t($a: money(2), $y: money) unbounded =\n  \
                 set items({cond}) {{ n: 77 }}\n"
            ),
            "",
        )
        .unwrap_or_else(|e| panic!("`{cond}`: {e}"));
        if k == 0 {
            f.reset(&pg).expect("fresh");
        }
        let i = add(&f, &pg, &mut log, "add");
        f.run_write_as(&pg, &mut log, "t($a: 10, $y: 9)", ANA)
            .unwrap_or_else(|e| panic!("`{cond}`: {e}"));
        assert_eq!(col(&pg, &i, "n"), "77", "`{cond}`");
    }
}

/// **What no call could write does not register.** Two money fields multiply
/// to a decimal, so `price: price * fee` registered and refused every call.
/// The refusal says what to write, and what it says registers and runs.
#[test]
fn a_money_that_can_never_land_does_not_register() {
    let pg = db("ordo_money_never_lands");
    let mut fresh = true;
    let mut log = WriteLog::new();
    for (field, value, class, says, instead, want) in [
        (
            "price",
            "price * fee",
            "implicit_rounding",
            "round(x, 2)",
            "round(price * fee, 2)",
            "300",
        ),
        (
            "yen",
            "yen * yen",
            "implicit_rounding",
            "round(x, 0)",
            "round(yen * yen, 0)",
            "49",
        ),
        (
            "price",
            "yen",
            "money_places_mismatch",
            "round(x * 1.0, 2)",
            "round(yen * 1.0, 2)",
            "700",
        ),
    ] {
        let e = match lands(field, value) {
            Ok(_) => panic!("`{field}: {value}` registered"),
            Err(e) => e,
        };
        assert!(
            e.contains(class) && e.contains(says),
            "`{field}: {value}`: {e}"
        );
        assert!(e.contains("`t`"), "names the op: {e}");
        let f = lands(field, instead).unwrap_or_else(|e| panic!("`{instead}`: {e}"));
        if std::mem::take(&mut fresh) {
            f.reset(&pg).expect("fresh");
        }
        assert_eq!(
            landed(&f, &pg, &mut log, field),
            want,
            "`{field}: {instead}`"
        );
    }
    // Where a parameter decides it, the call says so and the op registers:
    // this one lands with `$n: 0`.
    let f = lands("yen", "round(price * fee, $n)").expect("some call can");
    assert_eq!(landed(&f, &pg, &mut log, "yen"), "3");
}

/// **Money without places lands in an `int` as its whole units**, from a
/// parameter and from a field alike. A regression is either one refused, or
/// another number in the column. Money with places still says how its cents
/// go.
#[test]
fn a_bare_money_lands_in_an_int() {
    let pg = db("ordo_money_int");
    let mut fresh = true;
    let mut log = WriteLog::new();
    for (value, want) in [
        ("$y", "9"),
        ("yen", "7"),
        ("$y * 2", "18"),
        ("yen * 2", "14"),
        ("$y + yen", "16"),
        ("yen + yen", "14"),
        ("yen - $y", "-2"),
        ("-yen", "-7"),
        ("n + yen", "32"),
        ("n + $y", "34"),
    ] {
        let f = lands("n", value).unwrap_or_else(|e| panic!("`n: {value}`: {e}"));
        if std::mem::take(&mut fresh) {
            f.reset(&pg).expect("fresh");
        }
        assert_eq!(landed(&f, &pg, &mut log, "n"), want, "`n: {value}`");
    }
    // A choice that says how its fraction goes is whole.
    for (value, want) in [
        ("floor(least(yen, rate))", "0"),
        ("round(least(yen, rate), 0)", "0"),
        ("least(yen, round(rate, 0))", "0"),
        ("least(yen, 3)", "3"),
    ] {
        let f = lands("n", value).unwrap_or_else(|e| panic!("`n: {value}`: {e}"));
        assert_eq!(landed(&f, &pg, &mut log, "n"), want, "`n: {value}`");
    }
    // `least(yen, 2.50)` may be 2.50, and an `int` would round it.
    for value in [
        "least(yen, $a)",
        "least(yen, 2.5)",
        "cond(n > 1 -> yen, 2.5)",
        "least(yen, rate)",
        "greatest(rate, yen)",
        "coalesce(yen, rate)",
        "cond(n > 1 -> yen, yen / 3)",
        "cond(n > 1 -> yen, rate)",
        "least(yen, rate) * 2",
        "round(least(yen, rate), 2)",
        "least(yen, round(rate, 2))",
    ] {
        assert!(lands("n", value).is_err(), "`n: {value}` registered");
    }
    for value in ["$a", "fee", "$a * 2", "fee * 2"] {
        let e = lands("n", value)
            .err()
            .unwrap_or_else(|| panic!("`n: {value}` registered"));
        assert!(e.contains("param_type_mismatch"), "`n: {value}`: {e}");
    }
}

/// **The refusal names what made the decimal**, and the slot's own places
/// first. A product is not a division: it said "scale 12" for both.
#[test]
fn a_refused_decimal_says_where_it_came_from() {
    let says = |field: &str, value: &str| {
        let e = lands(field, value)
            .err()
            .unwrap_or_else(|| panic!("`{field}: {value}` registered"));
        let (_, text) = e.split_once("no call could: ").expect("the refusal");
        text.split(" at ").next().unwrap_or_default().to_string()
    };
    let to = |slot: &str, n: u8| {
        format!(
            ", so it does not land in `{slot}` on its own: nothing rounds implicitly. Say how \
             it converts: `round(x, {n})`, `floor(x)` or `ceil(x)`"
        )
    };
    let split = ". If the parts must sum back to a total, that is `allocate`, not division";
    let product = |n: u8| format!("a product keeps every place, here up to {n}");
    let twelve = "a division is a `decimal` with up to 12 places";
    for (value, why) in [
        ("price * 1.5", product(3)),
        ("price * rate", product(6)),
        ("price * rate * rate", product(10)),
        ("rate", "`rate` is a `decimal(4)`".into()),
        ("price + rate", "`rate` is a `decimal(4)`".into()),
    ] {
        assert_eq!(says("price", value), why + &to("money(2)", 2), "{value}");
    }
    for value in ["price / 3", "price / 3 * rate", "fee * (price / fee)"] {
        let want = format!("{twelve}{}{split}", to("money(2)", 2));
        assert_eq!(says("price", value), want, "{value}");
    }
    // A slot without places has only the whole number to round to.
    for (field, value, slot, n) in [
        ("price", "price * fee", "money(2)", 2),
        ("price", "(price + 1) * fee", "money(2)", 2),
        ("price", "$a * $a", "money(2)", 2),
        ("price", "$y * fee", "money(2)", 2),
        ("yen", "yen * yen * $n", "money", 0),
        ("n", "price * fee", "int", 0),
    ] {
        assert_eq!(
            says(field, value),
            format!(
                "a money times a money is a plain number, so it does not land in `{slot}` on \
                 its own, whatever its places. Write `round(x, {n})` to store it"
            ),
            "{value}"
        );
    }
    assert_eq!(
        says("n", "round(price * fee, 2)"),
        format!("`round(x, 2)` is a `decimal(2)`{}", to("int", 0))
    );
}

/// **A decimal that fits by its places lands without a `round`, by every path
/// a value takes** (ruled 2026-12-31): a create, a `set` by id, a write by its
/// key, a sealed field, a sealed key, an element of a list and a part of a
/// total.
///
/// A regression is one path that refuses what another stores, or a sealed key
/// that keeps a second spelling and is not found again.
#[test]
fn a_decimal_that_fits_lands_by_every_path() {
    let f = Fixture::from_source(
        "domain m @ 1.0.0\n\nentity fees (key: fee) {\n  code: text\n  open: money(2)\n  \
         hid: money(2) sealed = 0\n  units: int = 0\n}\n\n\
         entity marks (key: mrk) {\n  k: money(2) sealed indexed unique\n  tag: text\n}\n\n\
         entity rates (key: rat) {\n  k: decimal(4) sealed indexed unique\n  tag: text\n}\n\n\
         op add($c: text, $g: decimal(2), $n: int) =\n  \
         set fees { code: $c, open: $g * $n, hid: $g, units: floor($g) }\n\n\
         op edit($i: id, $g: decimal(2)) =\n  \
         set fees { id: $i, open: open + $g, hid: $g + 1 }\n\n\
         op mark($g: decimal(2), $tag: text) =\n  set marks { k: $g, tag: $tag }\n\n\
         op rate($g: decimal(2), $tag: text) =\n  set rates { k: $g, tag: $tag }\n\n\
         op split($t: money(2), $l: list of { c: text, w: int, g: decimal(2) }) =\n  $l each ->\n    \
         set fees { code: $l.c, open: allocate($t, $l.w) + $l.g, hid: $l.g }\n",
        "",
    )
    .expect("registers");
    let pg = db("ordo_money_fits_paths");
    f.reset(&pg).expect("fresh");
    let mut log = WriteLog::new();
    let row = |c: &str| {
        f.run_case(&pg, &format!("fees(code == \"{c}\")[open, hid, units]"))
            .expect("reads")
    };
    let made = add(&f, &pg, &mut log, "add($c: \"a\", $g: 1.25, $n: 3)");
    assert_eq!(
        row("a"),
        serde_json::json!([{ "open": 375, "hid": 125, "units": 1 }])
    );
    f.run_write_as(
        &pg,
        &mut log,
        &format!("edit($i: \"{made}\", $g: 0.5)"),
        ANA,
    )
    .expect("edits");
    assert_eq!(
        row("a"),
        serde_json::json!([{ "open": 425, "hid": 150, "units": 1 }])
    );
    // One key in every spelling of one value: the second write finds the first.
    for op in ["mark", "rate"] {
        for (g, tag) in [("1.5", "first"), ("1.50", "second"), ("2", "other")] {
            let call = format!("{op}($g: {g}, $tag: \"{tag}\")");
            f.run_write_as(&pg, &mut log, &call, ANA)
                .unwrap_or_else(|e| panic!("{call}: {e}"));
        }
        assert_eq!(
            f.run_case(&pg, &format!("{op}s[tag] sort tag"))
                .expect("reads"),
            serde_json::json!([{ "tag": "other" }, { "tag": "second" }]),
            "{op}"
        );
    }
    let l = serde_json::json!([{ "c": "x", "w": 1, "g": "0.25" }, { "c": "y", "w": 1, "g": "1" }])
        .to_string();
    let l = serde_json::to_string(&l).expect("a string");
    f.run_write_as(&pg, &mut log, &format!("split($t: 3, $l: {l})"), ANA)
        .expect("splits");
    for (c, open, hid) in [("x", 175, 25), ("y", 250, 100)] {
        assert_eq!(
            row(c),
            serde_json::json!([{ "open": open, "hid": hid, "units": 0 }]),
            "{c}"
        );
    }
}

/// **Where the types decide it, the op does not register**, in a `decimal`
/// field as in a money. A regression is an op that registers and that every
/// call refuses. Where a caller's value decides, the call still says so.
#[test]
fn a_decimal_that_never_fits_does_not_register() {
    for value in ["rate * rate", "price / 3", "rate * price"] {
        let e = lands("rate", value)
            .err()
            .unwrap_or_else(|| panic!("`rate: {value}` registered"));
        assert!(e.contains("implicit_rounding"), "`{value}`: {e}");
        assert!(e.contains("`t`"), "names the op: {e}");
    }
    for value in ["round(price / 3, $n)", "price * $a", "price * fee"] {
        lands("rate", value).unwrap_or_else(|e| panic!("`rate: {value}`: {e}"));
    }
}

/// An op `t` that writes `value` to `field` of one item.
fn lands(field: &str, value: &str) -> Result<Fixture, String> {
    Fixture::from_source(
        &format!(
            "domain m @ 1.0.0\n{CLUSTER}\n\
             op add =\n  set items {{ name: \"a\", price: 2, fee: 1.50, yen: 7 }}\n\
             op t($i: id, $y: money, $a: money(2), $n: int) =\n  \
             set items {{ id: $i, {field}: {value} }}\n"
        ),
        "",
    )
    .map_err(|e| e.to_string())
}

/// What `t` of [`lands`] leaves in `field` of a new item.
fn landed(f: &Fixture, pg: &ordo_conformance::Pg, log: &mut WriteLog, field: &str) -> String {
    let i = add(f, pg, log, "add");
    let call = format!("t($i: \"{i}\", $y: 9, $a: 2.50, $n: 0)");
    f.run_write_as(pg, log, &call, ANA)
        .unwrap_or_else(|e| panic!("{call}: {e}"));
    col(pg, &i, field)
}

/// **Each clause of a condition is read on its own.** `mod($a, 3) == price
/// and p2 > $y` was refused, though each half registers alone: `$y` is whole
/// dollars beside a `money(2)`, and that reading was taken for the whole
/// condition. A regression is a condition that means something else once
/// another clause stands beside it.
#[test]
fn a_clause_means_the_same_beside_another() {
    let clauses = [
        "mod($a, 3) == price",
        "p2 > $y",
        "p0 < $y * 2",
        "$y == n - 16",
        "$a * 2 > p2",
        "\"r\" + $y == \"r9\"",
        "fee in ($y, 1.50)",
        "price != $y",
    ];
    let pg = db("ordo_money_clauses");
    let mut fresh = true;
    let mut log = WriteLog::new();
    let mut program = |cond: &str| {
        let f = Fixture::from_source(
            &format!(
                "domain m @ 1.0.0\n{CLUSTER}\nop add =\n  set items {{ name: \"a\", price: 1 }}\n\
                 op t($a: money(2), $y: money) unbounded =\n  \
                 set items({cond}) {{ cadence: 9d }}\n"
            ),
            "",
        )
        .unwrap_or_else(|e| panic!("`{cond}`: {e}"));
        if std::mem::take(&mut fresh) {
            f.reset(&pg).expect("fresh");
        }
        f
    };
    let mut holds = |cond: &str| {
        let f = program(cond);
        let i = add(&f, &pg, &mut log, "add");
        f.run_write_as(&pg, &mut log, "t($a: 10, $y: 9)", ANA)
            .unwrap_or_else(|e| panic!("`{cond}`: {e}"));
        col(&pg, &i, "cadence") == "9"
    };
    let alone = clauses.map(&mut holds);
    assert!(alone.iter().all(|h| *h), "{alone:?}");
    // Each beside the next, and the last beside the first.
    for (i, a) in clauses.iter().enumerate() {
        let b = clauses[(i + 1) % clauses.len()];
        assert!(holds(&format!("{a} and {b}")), "`{a} and {b}`");
        assert!(!holds(&format!("{a} and not ({b})")), "`{a}`, not `{b}`");
    }
}
