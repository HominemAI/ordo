//! **What each way of writing an amount does, pinned.**
//!
//! `money_places.rs` holds that the ways agree with each other. This table
//! holds what they answer: the value stored, or where and how it is refused.
//! A change to how money is read must not alter a line here. A line that goes
//! from a value to a refusal closes the tenants of a version that has it.
//!
//! One line is one value into one column: `column | value | outcome`. The
//! outcome is what the column holds afterwards (money in its minor units),
//! `register <code>` for a refusal when the op registers, or `call <code>` for
//! one when it is called. A failure prints each line that differs, as pinned and
//! as it is now.

mod gc_support;

use gc_support::{db, ANA};
use ordo_conformance::{Fixture, RunOnPsql, WriteLog};

const SHAPES: &str = r#"domain m @ 1.0.0

entity items (key: itm) {
  name:  text = "s"
  price: money(2) = 100
  yen:   money = 1
  dec:   decimal(4) = 0.5
  n:     int = 25
  p2:    money(2) = 10
  p0:    money = 7
  q:     int = 3
  rate:  decimal(4) = 0.0825
}
"#;

const TABLE: &str = include_str!("golden/money_outcomes.txt");

/// Runs the lines of one column, and says each as the table does.
fn outcomes(column: &str) -> (Vec<String>, Vec<String>) {
    let pg = db(&format!("ordo_money_outcomes_{column}"));
    let compile = |op: &str| Fixture::from_source(&format!("{SHAPES}\n{op}"), "");
    let one = compile("op one =\n  set items { name: \"s\" }\n").expect("compiles");
    one.reset(&pg).expect("fresh");
    let mut log = WriteLog::new();
    let params = "$i: id, $a: money(2), $b: money(2), $y: money, $n: int, $d: decimal(4)";
    let code = |e: String| {
        // `register: [code] …` of a registration, `code: …` of a call.
        let e = e.split_once('[').map_or(e.as_str(), |(_, e)| e);
        e.split([']', ':']).next().unwrap_or_default().to_string()
    };
    let (mut want, mut got) = (Vec::new(), Vec::new());
    for line in TABLE.lines().filter(|l| !l.is_empty()) {
        let cells: Vec<&str> = line.split(" | ").collect();
        let (at, value) = (cells[0], cells[1]);
        if at != column {
            continue;
        }
        let op = match at {
            "where" => format!("op t({params}) unbounded =\n  set items({value}) {{ n: 1 }}\n"),
            _ => format!("op t({params}) =\n  set items {{ id: $i, {at}: {value} }}\n"),
        };
        let made = one
            .run_write_as(&pg, &mut log, "one", ANA)
            .expect("a row of its own");
        let id = made[0]["created"].as_str().expect("an id");
        let outcome = match compile(&op) {
            Err(e) => format!("register {}", code(e)),
            Ok(f) => {
                let call = format!("t($i: \"{id}\", $a: 10, $b: 2.25, $y: 9, $n: 3, $d: 0.5)");
                match f.run_write_as(&pg, &mut log, &call, ANA) {
                    Err(e) => format!("call {}", code(e)),
                    Ok(_) => {
                        let held = if at == "where" { "n" } else { at };
                        let sql = format!("SELECT {held} FROM items WHERE id = '{id}'");
                        let rows = pg.query(&sql).expect("reads");
                        let v = rows[0][0].clone().unwrap_or("null".into());
                        match (at, v.as_str()) {
                            ("where", "1") => "meets".into(),
                            ("where", _) => "does not meet".into(),
                            _ => v,
                        }
                    }
                }
            }
        };
        want.push(line.to_string());
        got.push(format!("{at} | {value} | {outcome}"));
    }
    (want, got)
}

fn pinned(column: &str) {
    let (want, got) = outcomes(column);
    assert!(want.len() >= 20, "{column}: {} lines", want.len());
    let differ: Vec<String> = want
        .iter()
        .zip(&got)
        .filter(|(w, g)| w != g)
        .map(|(w, g)| format!("pinned {w}\n   now {g}"))
        .collect();
    assert!(differ.is_empty(), "{}\n{}", differ.len(), differ.join("\n"));
}

#[test]
fn into_a_text() {
    pinned("name");
}

#[test]
fn into_a_money() {
    pinned("price");
}

#[test]
fn into_a_bare_money() {
    pinned("yen");
}

#[test]
fn into_a_decimal() {
    pinned("dec");
}

#[test]
fn into_an_int() {
    pinned("n");
}

#[test]
fn in_a_condition() {
    pinned("where");
}
