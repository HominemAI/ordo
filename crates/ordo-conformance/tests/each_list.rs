//! **`$list each ->` in a write op** (DL §3, "`each` over a list
//! parameter"): what a program may declare, and what a block writes.
//!
//! The registration half needs no database: one program per refusal, each
//! holding its class and the words that say what to write instead. The
//! write half runs against Postgres, in this suite's own databases
//! (`ordo_each_list_*`). The door's refusals, the sealed value, the command
//! group and the revert are `ordo-host/tests/each_list.rs`.
//!
//! A regression looks like a list that reaches a read or a public op, an
//! element's field read outside its block, a statement in a block that can
//! touch many rows, or two elements on one row where one is lost.

use ordo_conformance::{Fixture, Pg, RunOnPsql, WriteLog};
use serde_json::Value;

const SHAPES: &str = r#"domain stock @ 1.0.0

entity bins (key: bn) {
  name: text unique
  n:    int = 0
}

entity crates (key: cr) {
  name: text
}

entity entries (key: en) {
  bin   -> bins?
  crate -> crates?
  n:    int
  note: text?
  price: money(2) = 0
  day:  date?
}

entity stamps (key: st) {
  who:  text
  due:  date = today
  seen: datetime = now
  code: id = newid unique
}

entity plans (key: pl) {
  next: date
}
"#;

fn program(ops: &str) -> Result<Fixture, String> {
    Fixture::from_source(&format!("{SHAPES}{ops}"), "")
}

/// The class a program is refused with, and every phrase its message holds.
fn refused(ops: &str, class: &str, says: &[&str]) {
    let e = match program(ops) {
        Ok(_) => panic!("accepted, and should be `{class}`:\n{ops}"),
        Err(e) => e,
    };
    assert!(e.contains(class), "class `{class}`:\n{ops}\n{e}");
    for s in says {
        assert!(e.contains(s), "`{s}` is not in the refusal:\n{ops}\n{e}");
    }
}

#[test]
fn a_list_belongs_to_a_write_op_that_runs_over_it() {
    refused(
        "op r($l: list of { n: int }) =\n  entries(n > 0)[id]\n",
        "invalid_each",
        &["`r` is a read op", "`$l` is a list"],
    );
    refused(
        "op w($l: list of { n: int }, $b: id) =\n  set entries { bin: $b, n: 1 }\n",
        "invalid_each",
        &["no block runs over it", "`$l each -> set …`"],
    );
    refused(
        "op w($l: list of { b: id }) public =\n  $l each ->\n    \
         set entries { bin: $l.b, n: 1 }\n",
        "invalid_each",
        &["`w` is public", "remove `public`"],
    );
    refused(
        "routine r {\n  trigger every 1h\n  run($l: list of { n: int }):\n    \
         del entries(n > 9)\n}\n",
        "invalid_each",
        &["routine `r`", "nobody sends one"],
    );
}

#[test]
fn an_elements_field_is_read_only_inside_its_own_block() {
    refused(
        "op w($l: list of { b: id }) =\n  set entries { bin: $l.b, n: 1 }\n  \
         $l each ->\n    set entries { bin: $l.b, n: 1 }\n",
        "invalid_each",
        &["`$l.b` names one element", "legal after `$l each ->`"],
    );
    refused(
        "op w($l: list of { b: id }, $m: list of { b: id }) =\n  $l each ->\n    \
         set entries { bin: $m.b, n: 1 }\n  $m each ->\n    set entries { bin: $m.b, n: 1 }\n",
        "invalid_each",
        &["legal after `$m each ->`"],
    );
    refused(
        "op w($l: list of { b: id }) =\n  $l each ->\n    set entries { bin: $l, n: 1 }\n",
        "invalid_each",
        &["`$l` is a list", "write `$l.<field>`"],
    );
    refused(
        "op w($l: list of { b: id, n: int }) =\n  $l each ->\n    \
         set entries { bin: $l.b, n: $l.m }\n",
        "invalid_each",
        &["has no field `m`", "`b`, `n`"],
    );
    refused(
        "op w($b: id, $l: list of { n: int }) =\n  $l each ->\n    \
         set entries { bin: $b.x, n: $l.n }\n",
        "invalid_each",
        &["`$b` is not a list"],
    );
    refused(
        "op w($b: id) =\n  $b each ->\n    set entries { bin: $b, n: 1 }\n",
        "invalid_each",
        &["`$b` is not a list"],
    );
    // The likeliest slip: the element's field without its list.
    refused(
        "op w($l: list of { b: id, qty: int }) =\n  $l each ->\n    \
         set entries { bin: $l.b, n: qty }\n",
        "projection_unknown_field",
        &["The element's field is written `$l.qty`"],
    );
}

#[test]
fn a_block_writes_at_most_one_row_for_each_element() {
    refused(
        "op w($l: list of { n: int }) unbounded =\n  $l each ->\n    \
         set entries(n == $l.n) { n: 0 }\n",
        "invalid_each",
        &["may match many rows", "set entries { id: $l.<field>, … }"],
    );
    refused(
        "op w($l: list of { n: int }) unbounded =\n  $l each ->\n    del entries(n == $l.n)\n",
        "invalid_each",
        &["may match many rows", "del entries { id: $l.<field> }"],
    );
    refused(
        "op w($l: list of { b: id }) =\n  $l each ->\n    del bins { id: $l.b } subtree\n",
        "invalid_each",
        &["whole subtree"],
    );
}

#[test]
fn a_name_an_element_binds_does_not_outlive_its_block() {
    refused(
        "op w($l: list of { name: text }, $m: list of { n: int }) =\n  $l each ->\n    \
         let b = set crates { name: $l.name }\n    set entries { crate: b.id, n: 1 }\n  \
         $m each ->\n    set entries { crate: b.id, n: $m.n }\n",
        "invalid_binding_expr",
        &["`b.id` names no bound row"],
    );
}

#[test]
fn an_elements_field_is_typed_as_a_parameter_is() {
    refused(
        "op w($l: list of { b: id, r: decimal(4) }) =\n  $l each ->\n    \
         set entries { bin: $l.b, n: 1, price: $l.r }\n",
        "implicit_rounding",
        &["entries.price"],
    );
}

#[test]
fn a_routines_own_each_and_a_plain_op_still_check() {
    program(
        "op w($b: id) =\n  set entries { bin: $b, n: 1 }\n\
         routine r {\n  trigger every 1h\n  run:\n    entries(n > 9)[id] each ->\n      \
         del entries { id: id }\n}\n",
    )
    .expect("nothing about them changed");
}

const OPS: &str = r#"
op addBin($name: text) =
  set bins { name: $name }

op bump($bumps: list of { bin: id, n: int }) =
  $bumps each ->
    set bins { id: $bumps.bin, n: n + $bumps.n }

op restock($label: text, $rows: list of { name: text, n: int = 1, price: money(2) = 2.50, day: date, note: text = null } <= 3) =
  let head = set crates { name: $label }
  $rows each ->
    let b = set crates { name: $rows.name }
    set entries { crate: b.id, n: $rows.n, price: $rows.price, day: $rows.day, note: $rows.note }
    set entries { crate: head.id, n: $rows.n }

op stamp($rows: list of { who: text }) =
  $rows each -> set stamps { who: $rows.who }

op schedule($rows: list of { day: date, wait: duration(mo) }) =
  $rows each -> set plans { next: $rows.day + $rows.wait }

op tidy($gone: list of { id: id }, $keep: list of { name: text, n: int }) =
  $gone each ->
    del bins { id: $gone.id }
  $keep each ->
    set bins { name: $keep.name, n: $keep.n }
"#;

fn fresh(db: &str) -> (Fixture, Pg, WriteLog) {
    let f = program(OPS).expect("the program checks");
    let pg = Pg::scoped(db);
    f.reset(&pg).expect("fresh database");
    (f, pg, WriteLog::new())
}

fn write(f: &Fixture, pg: &Pg, log: &mut WriteLog, call: &str) -> Result<Value, String> {
    let out = f
        .run_write_as(pg, log, call, Some("mem_1"))
        .map_err(|e| e.to_string())?;
    Ok(out)
}

/// A list argument as the executor writes it into the call.
fn list(v: Value) -> String {
    serde_json::to_string(&v.to_string()).expect("a string literal")
}

fn rows(pg: &Pg, sql: &str) -> Vec<String> {
    pg.query(sql)
        .expect("readback")
        .into_iter()
        .map(|r| {
            r.into_iter()
                .map(|c| c.unwrap_or("-".into()))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

#[test]
fn each_element_runs_its_writes_with_its_own_let_and_the_ops() {
    let (f, pg, mut log) = fresh("ordo_each_list_let");
    let l = list(serde_json::json!([
        {"name": "a", "day": "2026-05-01"},
        {"name": "b", "n": 7, "price": "0.99", "day": "2026-05-02", "note": "say \"hi\""},
    ]));
    let before = log.len();
    write(
        &f,
        &pg,
        &mut log,
        &format!("restock($label: \"head\", $rows: {l})"),
    )
    .expect("applies");
    assert_eq!(
        rows(
            &pg,
            "SELECT b.name, e.n, e.price, e.day, e.note FROM entries e \
             JOIN crates b ON b.id = e.crate ORDER BY b.name, e.n"
        ),
        [
            "a 1 250 2026-05-01 -",
            "b 7 99 2026-05-02 say \"hi\"",
            "head 1 0 - -",
            "head 7 0 - -",
        ]
    );
    assert_eq!(log.len(), before + 1, "one group for the call");
    let g = log.last().expect("the call's group");
    assert_eq!(g.commands.len(), 7, "1 head, then 3 writes for each of 2");
}

/// The default is the created row's: each element's row has its own
/// `newid`, and the one call has one `now`.
#[test]
fn each_element_takes_its_rows_defaults() {
    let (f, pg, mut log) = fresh("ordo_each_list_words");
    let l = list(serde_json::json!([{"who": "a"}, {"who": "b"}, {"who": "c"}]));
    write(&f, &pg, &mut log, &format!("stamp($rows: {l})")).expect("applies");
    assert_eq!(
        rows(
            &pg,
            "SELECT count(*), count(DISTINCT code), count(DISTINCT seen), \
             bool_and(due = (seen AT TIME ZONE 'UTC')::date), \
             bool_and(code LIKE 'st\\_w%' AND code <> id) FROM stamps"
        ),
        ["3 3 1 t t"]
    );
    let g = log.last().expect("the call's group");
    let codes: std::collections::BTreeSet<_> = g
        .commands
        .iter()
        .map(|c| format!("{:?}", c.after.as_ref().expect("a create")["code"]))
        .collect();
    assert_eq!(codes.len(), 3, "the log holds each row's own: {codes:?}");
}

/// An element's date moved by an element's duration keeps the unit.
#[test]
fn an_elements_duration_keeps_its_unit() {
    let (f, pg, mut log) = fresh("ordo_each_list_months");
    let l = list(serde_json::json!([
        {"day": "2026-01-31", "wait": "1mo"},
        {"day": "2026-01-31", "wait": "1y"},
    ]));
    write(&f, &pg, &mut log, &format!("schedule($rows: {l})")).expect("applies");
    assert_eq!(
        rows(&pg, "SELECT next FROM plans ORDER BY next"),
        ["2026-02-28", "2027-01-31"]
    );
}

#[test]
fn an_empty_list_still_runs_what_runs_once() {
    let (f, pg, mut log) = fresh("ordo_each_list_empty");
    write(
        &f,
        &pg,
        &mut log,
        "restock($label: \"head\", $rows: \"[]\")",
    )
    .expect("applies");
    assert_eq!(rows(&pg, "SELECT name FROM crates"), ["head"]);
    assert!(rows(&pg, "SELECT id FROM entries").is_empty());
}

#[test]
fn an_element_reads_the_row_as_the_elements_before_it_left_it() {
    let (f, pg, mut log) = fresh("ordo_each_list_bump");
    let made = write(&f, &pg, &mut log, "addBin($name: \"a\")").expect("a bin");
    let id = made[0]["created"].as_str().expect("an id").to_string();
    // The element has a field named as the entity's; the bare `n` is the
    // row's. The same row twice: both add.
    let l = list(serde_json::json!([{"bin": id, "n": 2}, {"bin": id, "n": 40}]));
    write(&f, &pg, &mut log, &format!("bump($bumps: {l})")).expect("applies");
    assert_eq!(rows(&pg, "SELECT n FROM bins"), ["42"]);
    // Each command's images are its own step: 0 to 2, then 2 to 42.
    let g = log.last().expect("the call's group");
    let [first, second] = g.commands.as_slice() else {
        panic!("two commands: {g:?}")
    };
    assert_eq!(
        first.after, second.before,
        "the second starts where the first ended"
    );
    assert_ne!(first.before, second.before);
}

#[test]
fn two_blocks_run_in_the_order_written() {
    let (f, pg, mut log) = fresh("ordo_each_list_blocks");
    let made = write(&f, &pg, &mut log, "addBin($name: \"a\")").expect("a bin");
    let id = made[0]["created"].as_str().expect("an id").to_string();
    // `a` is deleted, then made again under its key: only in that order.
    let gone = list(serde_json::json!([{"id": id}]));
    let keep = list(serde_json::json!([{"name": "a", "n": 1}, {"name": "a", "n": 2}]));
    write(
        &f,
        &pg,
        &mut log,
        &format!("tidy($gone: {gone}, $keep: {keep})"),
    )
    .expect("applies");
    assert_eq!(
        rows(&pg, "SELECT name, n FROM bins"),
        ["a 2"],
        "the second element converges the row the first made"
    );
}

#[test]
fn a_refused_element_is_named() {
    let (f, pg, mut log) = fresh("ordo_each_list_named");
    let l = list(serde_json::json!([{"bin": "bn_nobody", "n": 2}]));
    let e = write(&f, &pg, &mut log, &format!("bump($bumps: {l})")).expect_err("no such bin");
    assert!(e.contains("element 0 of `bumps`: "), "{e}");
}

/// **A list write on an entity with `acl` gives the creator each row**, as
/// one call per row would: one access row per element, on the log beside
/// the row it opens. A row an element converges on gets none, and neither
/// does a guest's. A regression leaves rows only the owners reach.
#[test]
fn each_created_row_with_acl_is_its_creators() {
    let f = Fixture::from_source(
        "domain desk @ 1.0.0\n\nentity note (key: nt) {\n  title: text unique\n  n: int = 0\n  \
         acl (read, write, admin)\n}\n\n\
         entity memo {\n  title: text\n  acl (read, write, admin)\n}\n\n\
         op addAll($rows: list of { title: text, n: int }) =\n  $rows each ->\n    \
         set note { title: $rows.title, n: $rows.n }\n\n\
         op addMemos($rows: list of { title: text, n: int }) =\n  $rows each ->\n    \
         set memo { title: $rows.title }\n",
        "",
    )
    .expect("the program checks");
    let pg = Pg::scoped("ordo_each_list_acl");
    f.reset(&pg).expect("fresh database");
    for (id, role) in [("mem_1", "'editor'"), ("mem_g", "NULL")] {
        pg.exec(&format!(
            "INSERT INTO members (\"$space\", id, rev, principal, \"displayName\", kind, \
             \"memberCount\", role, status, joined) VALUES ('{}', '{id}', 1, 'p_{id}', '{id}', \
             'principal', 1, {role}, 'active', '2024-03-01')",
            f.space().0
        ))
        .expect("a member");
    }
    let mut log = WriteLog::new();
    let mut add = |who: &str, op: &str, titles: &[&str]| {
        let l: Vec<_> = titles
            .iter()
            .enumerate()
            .map(|(n, t)| serde_json::json!({ "title": t, "n": n }))
            .collect();
        let call = format!("{op}($rows: {})", list(Value::Array(l)));
        f.run_write_as(&pg, &mut log, &call, Some(who))
            .expect("applies");
        let g = log.last().expect("the call's group");
        g.commands
            .iter()
            .map(|c| c.entity.clone())
            .collect::<Vec<_>>()
    };
    let access = "SELECT n.title, n.n, a.member, a.level FROM note n \
                  LEFT JOIN \"noteAccess\" a ON a.note = n.id ORDER BY n.title";
    // `b` twice: made by its first element, converged by its second.
    assert_eq!(
        add("mem_1", "addAll", &["a", "b", "b"]),
        ["note", "noteAccess", "note", "noteAccess", "note"]
    );
    assert_eq!(add("mem_g", "addMemos", &["c", "d"]), ["memo", "memo"]);
    assert_eq!(rows(&pg, access), ["a 0 mem_1 admin", "b 2 mem_1 admin"]);
    assert_eq!(rows(&pg, "SELECT count(*) FROM \"memoAccess\""), ["0"]);
}
