//! Checklist 21c, security finding S6-003 — **a sealed value is bound to
//! the row it lives on.**
//!
//! Before this, a sealed column's associated data named the entity and the
//! field and nothing else, so somebody holding the database and no key could
//! copy an envelope from one row to another in the same column and it opened
//! as if it had always been there. These tests do exactly that, in the
//! database, and require the read to fail.
//!
//! The falsification the plan names is the first test: transplant an
//! envelope between two rows and require the open to fail. It fails without
//! the change, because the two rows then share one label.
//!
//! Real Postgres, this suite's own databases (`ordo_seals_*`).

mod gc_support;

use gc_support::{db, ANA};
use ordo_conformance::{Fixture, RunOnPsql, WriteLog, FIXTURE, SEED};

/// A unique-keyed entity with a sealed field, and the ops that reach it and
/// `orders.memo` in the shapes the seal has to answer for: a create, an
/// addressed update, a converge-or-create on a unique key, and a ranged
/// update over many rows.
const EXTRA: &str = r#"
entity vaults (key: vlt) {
  slug: text unique
  memo: text sealed
}

op putVault($slug: text, $memo: text) =
  set vaults { slug: $slug, memo: $memo }

op readVaults unbounded =
  vaults[slug, memo]

op memoDone($memo: text) =
  set orders(status == "done") { memo: $memo }
"#;

fn fixture() -> Fixture {
    Fixture::from_source(&format!("{FIXTURE}\n{EXTRA}"), SEED).expect("the fixture compiles")
}

fn stored(pg: &ordo_conformance::Pg, entity: &str, column: &str, id: &str) -> String {
    pg.query(&format!(
        r#"SELECT encode("{column}", 'hex') FROM "{entity}" WHERE "id" = '{id}'"#
    ))
    .expect("read the stored bytes")[0][0]
        .clone()
        .expect("a stored envelope")
}

/// **The falsification for columns.** Two rows of one column, each holding
/// its own memo. The envelope of one is copied over the other, in the
/// database, by somebody with no key. The read of the row that received it
/// must fail, and the row that lost nothing must still read.
#[test]
fn an_envelope_moved_to_another_row_does_not_open() {
    let f = fixture();
    let pg = db("ordo_seals_transplant");
    f.reset(&pg).expect("seeded");
    let mut log = WriteLog::new();

    for (id, memo) in [("ord_1", "for the first"), ("ord_2", "for the second")] {
        f.run_write_as(
            &pg,
            &mut log,
            &format!(r#"setMemo($order: "{id}", $memo: "{memo}")"#),
            ANA,
        )
        .expect("an addressed sealed write");
    }
    let one = f
        .run_case(&pg, r#"orders(id == "ord_1")[memo]"#)
        .expect("row one reads");
    assert_eq!(one[0]["memo"], "for the first");

    // The transplant: no key, no write path, only the database.
    pg.exec(
        r#"UPDATE "orders" SET "memo" = (SELECT "memo" FROM "orders" WHERE "id" = 'ord_1')
           WHERE "id" = 'ord_2'"#,
    )
    .expect("the operator's UPDATE");
    assert_eq!(
        stored(&pg, "orders", "memo", "ord_1"),
        stored(&pg, "orders", "memo", "ord_2"),
        "the two rows now hold the same bytes"
    );

    let moved = f
        .run_case(&pg, r#"orders(id == "ord_2")[memo]"#)
        .expect_err("a moved envelope must not open");
    assert!(moved.starts_with("sealed_open_failed"), "{moved}");
    let still = f
        .run_case(&pg, r#"orders(id == "ord_1")[memo]"#)
        .expect("the row that kept its own envelope still reads");
    assert_eq!(still[0]["memo"], "for the first");
}

/// The same falsification over the create path, which seals before the row
/// exists: the id is minted first and the seal names it.
#[test]
fn a_created_row_holds_an_envelope_that_opens_only_at_its_own_id() {
    let f = fixture();
    let pg = db("ordo_seals_create");
    f.reset(&pg).expect("seeded");
    let mut log = WriteLog::new();

    let mut ids = Vec::new();
    for (slug, memo) in [("a", "alpha"), ("b", "beta")] {
        let r = f
            .run_write_as(
                &pg,
                &mut log,
                &format!(r#"putVault($slug: "{slug}", $memo: "{memo}")"#),
                ANA,
            )
            .expect("a create with a sealed field");
        ids.push(r[0]["created"].as_str().unwrap().to_string());
    }
    let read = f.run_case(&pg, "readVaults").expect("both rows read");
    assert_eq!(read.as_array().unwrap().len(), 2);

    pg.exec(&format!(
        r#"UPDATE "vaults" SET "memo" = (SELECT "memo" FROM "vaults" WHERE "id" = '{}')
           WHERE "id" = '{}'"#,
        ids[0], ids[1]
    ))
    .expect("the operator's UPDATE");
    let e = f
        .run_case(&pg, "readVaults")
        .expect_err("the read that meets the moved envelope fails");
    assert!(e.starts_with("sealed_open_failed"), "{e}");
}

/// **Question 1: an upsert onto a unique key.** The probe resolves the key
/// under the row lock and the value is sealed at the id it found. A second
/// write to the same key converges onto the same row and still opens.
#[test]
fn an_upsert_seals_at_the_row_the_key_resolved() {
    let f = fixture();
    let pg = db("ordo_seals_upsert");
    f.reset(&pg).expect("seeded");
    let mut log = WriteLog::new();

    let created = f
        .run_write_as(
            &pg,
            &mut log,
            r#"putVault($slug: "k", $memo: "first")"#,
            ANA,
        )
        .expect("the create branch");
    let id = created[0]["created"].as_str().unwrap().to_string();
    f.run_write_as(
        &pg,
        &mut log,
        r#"putVault($slug: "k", $memo: "second")"#,
        ANA,
    )
    .expect("the converge branch");

    let rows = pg.query(r#"SELECT "id" FROM "vaults""#).expect("the table");
    assert_eq!(rows.len(), 1, "one row, converged and not duplicated");
    assert_eq!(rows[0][0].as_deref(), Some(id.as_str()));
    let read = f
        .run_case(&pg, "readVaults")
        .expect("the converged row opens");
    assert_eq!(read[0]["memo"], "second");
}

/// **Question 2: a ranged write to a sealed field.** One statement used to
/// seal once and copy the envelope to every row, so the rows held identical
/// bytes. Now each row is sealed at its own id: every one opens where it
/// is, and no two share bytes.
#[test]
fn a_ranged_write_seals_every_row_at_its_own_id() {
    let f = fixture();
    let pg = db("ordo_seals_ranged");
    f.reset(&pg).expect("seeded");
    let mut log = WriteLog::new();

    let r = f
        .run_write_as(&pg, &mut log, r#"memoDone($memo: "shipped")"#, ANA)
        .expect("a ranged sealed write");
    let touched = r[0]["updated"].as_u64().unwrap();
    assert_eq!(touched, 4, "ord_1, ord_2, ord_4 and ord_7 are done");

    let read = f
        .run_case(&pg, r#"orders(status == "done")[memo]"#)
        .expect("every touched row opens at its own id");
    assert_eq!(read.as_array().unwrap().len(), 4);
    assert!(read
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["memo"] == "shipped"));

    let mut seen = std::collections::BTreeSet::new();
    for id in ["ord_1", "ord_2", "ord_4", "ord_7"] {
        assert!(
            seen.insert(stored(&pg, "orders", "memo", id)),
            "`{id}` shares its bytes with another row of the same range"
        );
    }
}

/// A chain image's payload is a copy of the row's envelope, so it keeps the
/// row's label: the sealed payload store records which row it images.
#[test]
fn a_chain_payload_records_the_row_it_images() {
    let f = fixture();
    let pg = db("ordo_seals_payload");
    f.reset(&pg).expect("seeded");
    let mut log = WriteLog::new();

    f.run_write_as(
        &pg,
        &mut log,
        r#"setMemo($order: "ord_3", $memo: "imaged")"#,
        ANA,
    )
    .expect("an addressed sealed write");
    let anchors = pg
        .query(r#"SELECT DISTINCT "anchor" FROM "$sealedpayload" WHERE "entity" = 'orders'"#)
        .expect("the payload store");
    let anchors: Vec<_> = anchors.iter().filter_map(|r| r[0].clone()).collect();
    assert_eq!(anchors, vec!["row:ord_3".to_string()]);
}

/// **A sealed field takes a value of its type**, from a default, a create, a
/// converge and an update. Only a text, an id, a date and a datetime were
/// written; `level: int sealed = 3` refused every create. The value seals as
/// the text its column would hold, so a read answers it as an open field's.
#[test]
fn a_sealed_field_of_every_type_is_written_and_read() {
    let fields = |sealed: &str| {
        format!(
            "  n:    int {sealed} = -3\n  live: bool {sealed} = true\n  \
             fee:  money(2) {sealed} = 1.5\n  yen:  money {sealed} = 7\n  \
             rate: decimal(4) {sealed} = 0.1\n  span: duration(h) {sealed} = 2d\n  \
             day:  date {sealed} = 2026-01-31\n"
        )
    };
    let src = format!(
        "domain v @ 1.0.0\n\nentity shut (key: sht) {{\n  slug: text unique\n{}}}\n\n\
         entity bare (key: bar) {{\n  slug: text unique\n{}}}\n",
        fields("sealed"),
        fields("")
    );
    let ops: String = ["shut", "bare"]
        .iter()
        .map(|e| {
            let all =
                "n: $n, live: $live, fee: $fee, yen: $yen, rate: $rate, span: $span, day: $day";
            let ps = "$n: int, $live: bool, $fee: money(2), $yen: money, $rate: decimal(4), \
                      $span: duration(h), $day: date";
            format!(
                "\nop {e}Def($slug: text) =\n  set {e} {{ slug: $slug }}\n\
                 \nop {e}Put($slug: text, {ps}) =\n  set {e} {{ slug: $slug, {all} }}\n\
                 \nop {e}Edit($slug: text, {ps}) =\n  \
                 set {e}(slug == $slug) {{ {all} }}\n\
                 \nop {e}All unbounded =\n  \
                 {e}[slug, n, live, fee, yen, rate, span, day] sort slug\n"
            )
        })
        .collect();
    let f = Fixture::from_source(&format!("{src}{ops}"), "").expect("compiles");
    let pg = db("ordo_seals_types");
    f.reset(&pg).expect("fresh");
    let mut log = WriteLog::new();
    let one = "$n: 4, $live: false, $fee: 10.5, $yen: 9, $rate: 0.25, $span: \"5h\", \
               $day: 2026-02-28";
    let two = "$n: -5, $live: true, $fee: 0, $yen: 0, $rate: 3, $span: \"1d\", $day: 2024-02-29";
    let mut read = Vec::new();
    for e in ["shut", "bare"] {
        for call in [
            format!("{e}Def($slug: \"a\")"),
            format!("{e}Put($slug: \"b\", {one})"),
            // Converges on the row the first call made.
            format!("{e}Def($slug: \"c\")"),
            format!("{e}Put($slug: \"c\", {two})"),
            format!("{e}Def($slug: \"d\")"),
            format!("{e}Edit($slug: \"d\", {one})"),
        ] {
            f.run_write_as(&pg, &mut log, &call, ANA)
                .unwrap_or_else(|e| panic!("{call}: {e}"));
        }
        read.push(f.run_case(&pg, &format!("{e}All")).expect("reads"));
    }
    assert_eq!(read[0], read[1], "sealed, then open");
    assert_eq!(read[0].as_array().map(Vec::len), Some(4));
}

/// A sealed key that is a number names its row: a second put converges.
#[test]
fn a_sealed_number_is_a_key() {
    let f = Fixture::from_source(
        "domain v @ 1.0.0\n\nentity pins (key: pin) {\n  code: int sealed indexed unique\n  \
         label: text\n}\n\nop putPin($code: int, $label: text) =\n  \
         set pins { code: $code, label: $label }\n",
        "",
    )
    .expect("compiles");
    let pg = db("ordo_seals_number_key");
    f.reset(&pg).expect("fresh");
    let mut log = WriteLog::new();
    for call in [
        "putPin($code: 41, $label: \"a\")",
        "putPin($code: 42, $label: \"b\")",
        "putPin($code: 41, $label: \"c\")",
    ] {
        f.run_write_as(&pg, &mut log, call, ANA)
            .unwrap_or_else(|e| panic!("{call}: {e}"));
    }
    let rows = f
        .run_case(&pg, "pins[label, code] sort label")
        .expect("reads");
    assert_eq!(
        rows,
        serde_json::json!([{ "label": "b", "code": 42 }, { "label": "c", "code": 41 }])
    );
}

/// **A key of any type is found by the value it was stored as**, by every
/// path: a second put, a read, a `set` and a `del`, by a parameter and by a
/// literal, sealed and open alike.
///
/// A regression is one spelling for the write and another for the lookup.
/// `del pins(fee == $fee)` looked for `1.50` where the column holds 150: a
/// sealed key answered `not_found`, and an open one, called with 2, found
/// the row of 2 cents.
#[test]
fn a_key_is_found_by_the_value_it_was_stored_as() {
    let mut fresh = 0;
    // The type, the key as a call and as a condition write it, another
    // spelling of the same key, and a key that no row holds.
    for (ty, key, literal, same, other) in [
        ("money(2)", "1.50", "1.50", "1.5", "150"),
        ("money(2)", "2", "2", "2.00", "0.02"),
        ("money", "7", "7", "7.00", "8"),
        ("decimal(4)", "0.1", "0.1", "0.1000", "0.01"),
        ("decimal(2)", "10.50", "10.50", "10.500", "10.51"),
        ("decimal(2)", "0", "0", "-0.0", "0.01"),
        ("int", "-3", "-3", "-3", "3"),
        ("duration(h)", "\"2d\"", "2d", "\"48h\"", "\"2h\""),
        (
            "date",
            "\"2026-01-31\"",
            "2026-01-31",
            "2026-01-31",
            "2026-02-01",
        ),
        (
            "datetime",
            "\"2026-01-31T09:00:00.250Z\"",
            "",
            "\"2026-01-31T09:00:00.250+00:00\"",
            "\"2026-01-31T09:00:00Z\"",
        ),
    ] {
        for words in ["sealed indexed unique", "unique"] {
            let at = format!("`{ty} {words}` at {key}");
            let by_literal = match literal {
                "" => String::new(),
                l => format!(
                    "\nop readLit unbounded =\n  pins(k == {l})[label]\n\
                     \nop editLit =\n  set pins(k == {l}) {{ label: \"literal\" }}\n\
                     \nop dropLit =\n  del pins(k == {l})\n"
                ),
            };
            let f = Fixture::from_source(
                &format!(
                    "domain v @ 1.0.0\n\nentity pins (key: pin) {{\n  k: {ty} {words}\n  \
                     label: text\n}}\n\n\
                     op put($k: {ty}, $label: text) =\n  set pins {{ k: $k, label: $label }}\n\n\
                     op read($k: {ty}) unbounded =\n  pins(k == $k)[label]\n\n\
                     op edit($k: {ty}, $label: text) =\n  \
                     set pins(k == $k) {{ label: $label }}\n\n\
                     op drop($k: {ty}) =\n  del pins(k == $k)\n\n\
                     op all unbounded =\n  pins[label] sort label\n{by_literal}"
                ),
                "",
            )
            .unwrap_or_else(|e| panic!("{at}: {e}"));
            fresh += 1;
            let pg = db(&format!("ordo_seals_keys_{fresh}"));
            f.reset(&pg).expect("fresh");
            let mut log = WriteLog::new();
            let mut write = |call: String| f.run_write_as(&pg, &mut log, &call, ANA);
            let read = |call: String| {
                f.run_case(&pg, &call)
                    .unwrap_or_else(|e| panic!("{at}: {call}: {e}"))
            };
            let labels = |l: &[&str]| {
                serde_json::Value::from(
                    l.iter()
                        .map(|l| serde_json::json!({ "label": l }))
                        .collect::<Vec<_>>(),
                )
            };
            let mut ok = |call: String| {
                write(call.clone()).unwrap_or_else(|e| panic!("{at}: {call}: {e}"));
            };
            ok(format!("put($k: {key}, $label: \"a\")"));
            ok(format!("put($k: {other}, $label: \"other\")"));
            // The same key converges, however it is spelled.
            ok(format!("put($k: {same}, $label: \"b\")"));
            assert_eq!(read("all".into()), labels(&["b", "other"]), "{at}: put");
            assert_eq!(read(format!("read($k: {same})")), labels(&["b"]), "{at}");
            ok(format!("edit($k: {same}, $label: \"c\")"));
            assert_eq!(read("all".into()), labels(&["c", "other"]), "{at}: set");
            if !literal.is_empty() {
                assert_eq!(read("readLit".into()), labels(&["c"]), "{at}: literal");
                ok("editLit".into());
                assert_eq!(read("all".into()), labels(&["literal", "other"]), "{at}");
                ok("dropLit".into());
                assert_eq!(read("all".into()), labels(&["other"]), "{at}: del literal");
                ok(format!("put($k: {key}, $label: \"d\")"));
            }
            ok(format!("drop($k: {same})"));
            assert_eq!(read("all".into()), labels(&["other"]), "{at}: del");
            let e = write(format!("drop($k: {key})")).expect_err("the row is gone");
            assert!(e.starts_with("not_found"), "{at}: {e}");
        }
    }
}

/// **A sealed decimal key has one spelling.** `10.50` and `10.500` are one
/// value, so a second row of it is a duplicate, by a create and by a `set`.
/// Sealed as they were written, both rows stayed. More places than the field
/// holds are refused, as in an open column.
#[test]
fn a_sealed_decimal_key_has_no_second_spelling() {
    let mut said = Vec::new();
    for words in ["sealed indexed unique", "unique"] {
        let f = Fixture::from_source(
            &format!(
                "domain v @ 1.0.0\n\nentity rates (key: rat) {{\n  k: decimal(2) {words}\n  \
                 tag: text\n}}\n\n\
                 op move($i: id, $k: decimal(2)) =\n  \
                 set rates {{ id: $i, k: $k }}\n\n\
                 op add($tag: text, $k: decimal(2)) =\n  set rates {{ tag: $tag, k: $k }}\n\n\
                 op find($k: decimal(2)) unbounded =\n  rates(k == $k)[tag]\n"
            ),
            "",
        )
        .unwrap_or_else(|e| panic!("{words}: {e}"));
        let pg = db(&format!("ordo_seals_spelling_{}", words.len()));
        f.reset(&pg).expect("fresh");
        let mut log = WriteLog::new();
        let mut c = String::new();
        for (tag, k) in [("a", "10.50"), ("zero", "0"), ("c", "3")] {
            let call = format!("add($tag: \"{tag}\", $k: {k})");
            let made = f
                .run_write_as(&pg, &mut log, &call, ANA)
                .unwrap_or_else(|e| panic!("{words}: {call}: {e}"));
            c = made[0]["created"].as_str().expect("an id").to_string();
        }
        for (k, tag) in [
            ("10.5", "a"),
            ("10.50", "a"),
            ("10.500", "a"),
            ("0", "zero"),
            ("-0.0", "zero"),
            ("-0", "zero"),
        ] {
            assert_eq!(
                f.run_case(&pg, &format!("find($k: {k})")).expect("reads"),
                serde_json::json!([{ "tag": tag }]),
                "{words}: {k}"
            );
        }
        let mut refused = |call: &str| {
            let e = f
                .run_write_as(&pg, &mut log, call, ANA)
                .err()
                .unwrap_or_else(|| panic!("{words}: `{call}` was accepted"));
            e.split([':', '\n']).next().unwrap_or_default().to_string()
        };
        said.push(
            [
                format!("move($i: \"{c}\", $k: 10.500)"),
                format!("move($i: \"{c}\", $k: -0.0)"),
                format!("move($i: \"{c}\", $k: 10.505)"),
            ]
            .map(|call| refused(&call)),
        );
    }
    assert_eq!(said[0], said[1], "sealed and open refuse alike");
    assert_eq!(said[0][..2], ["conflicting_identity"; 2], "a duplicate");
}
