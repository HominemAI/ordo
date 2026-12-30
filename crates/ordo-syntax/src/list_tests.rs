//! `list of { … }` parameters and `$list each ->` blocks
//! (`docs/plan-each-list-parameter.md`): what parses, and what is refused
//! at the spelling.

use crate::decl::{declared_param, OpBody, ScalarTy, WriteStmt};
use crate::{parse_program, Expr};

const PLACE_ORDER: &str = r#"
op placeOrder($customer: id, $placed: datetime, $lines: list of { product: id, qty: int <= 1000 } <= 100) =
  let o = set orders { customer: $customer, placed: $placed }
  $lines each ->
    set orderLines { order: o.id, product: $lines.product, qty: $lines.qty }
    set products   { id: $lines.product, stock: stock - $lines.qty }
"#;

fn refused(src: &str) -> String {
    let e = parse_program(src).expect_err(src);
    assert_eq!(e.code, "parse_error", "{e}");
    e.message
}

fn with_type(ty: &str) -> String {
    format!("op x($l: {ty}) =\n  $l each -> set t {{ a: $l.a }}\n")
}

#[test]
fn an_op_over_a_list_parses() {
    let p = parse_program(PLACE_ORDER).expect("the ruling's own example");
    let op = &p.ops[0];
    let list = op.params[2].list.as_ref().expect("a list parameter");
    assert_eq!(list.max, Some(100));
    let names: Vec<&str> = list.fields.iter().map(|f| f.name.name.as_str()).collect();
    assert_eq!(names, ["product", "qty"]);
    assert!(
        list.fields[1].max.is_some(),
        "an element's field is bounded"
    );
    assert_eq!(
        declared_param(&op.params, "lines.qty").map(|d| d.ty),
        Some(ScalarTy::Int)
    );
    let OpBody::Write(w) = &op.body else {
        panic!("a write op")
    };
    let blocks: Vec<Option<u32>> = w.iter().map(|s| s.each().map(|e| e.block)).collect();
    assert_eq!(blocks, [None, Some(0), Some(0)]);
    let WriteStmt::Set { fields, .. } = &w[1] else {
        panic!("a set")
    };
    assert!(matches!(&fields[1].1, Expr::Param { name, .. } if name == "lines.product"));
}

#[test]
fn an_op_holds_several_blocks_and_may_open_with_one() {
    let p = parse_program(
        "op x($a: list of { n: int }, $b: list of { n: int = 1, note: text(20) = \"\" }) =\n  \
           $a each -> set t { n: $a.n }\n  \
           $b each ->\n    set t { n: $b.n }\n    del t { id: \"t_1\" }\n  \
           $a each -> set u { n: $a.n }\n\n\
         op after = t\n",
    )
    .expect("three blocks");
    let OpBody::Write(w) = &p.ops[0].body else {
        panic!("a write op")
    };
    let of: Vec<(String, u32)> = w
        .iter()
        .map(|s| s.each().expect("in a block"))
        .map(|e| (e.list.name.clone(), e.block))
        .collect();
    let want = [("a", 0), ("b", 1), ("b", 1), ("a", 2)];
    assert_eq!(of, want.map(|(l, b)| (l.to_string(), b)));
    assert_eq!(p.ops.len(), 2, "the block ends where the op does");
}

#[test]
fn list_of_and_item_stay_ordinary_names() {
    parse_program(
        "entity list { of: int\n  item: text\n}\n\
         op x($list: int, $item: text) = set list { of: $list, item: $item }\n",
    )
    .expect("contextual words");
}

#[test]
fn a_limit_outside_the_range_names_the_range() {
    for n in ["0", "10001"] {
        let m = refused(&with_type(&format!("list of {{ a: int }} <= {n}")));
        assert!(m.contains("from 1 to 10000"), "{m}");
    }
    let m = refused(&with_type("list of { a: int } >= 1"));
    assert!(m.contains("no minimum"), "{m}");
}

#[test]
fn what_an_element_cannot_hold_is_refused_by_name() {
    for (ty, says) in [
        ("list of { a: json }", "holds no `json`"),
        ("list of { a: blob }", "holds no `blob`"),
        ("list of { a: list of { b: int } }", "holds no list"),
        ("list of { a: date filled }", "`filled` marks a parameter"),
        ("list of { a: int, a: text }", "twice"),
        ("list of { $a: int }", "without the `$`"),
        ("list of { a: int = $n }", "is a literal"),
        ("list of id", "`list of { id: id }`"),
        ("list", "`list of { <field>: <type>, … }`"),
        ("list of { a: int } = 3", "sends `[]`"),
        ("list of { a: int } filled", "is a list"),
    ] {
        let m = refused(&with_type(ty));
        assert!(m.contains(says), "{ty}: {m}");
    }
}

#[test]
fn the_retired_spelling_is_answered_with_the_new_one() {
    let m =
        refused("op x($lines: list of { q: int }) =\n  set orderLines each $lines { q: item.q }\n");
    assert!(m.contains("`$lines each -> set orderLines { … }`"), "{m}");
    assert!(m.contains("`$lines.<field>`"), "{m}");
}

#[test]
fn a_block_holds_write_statements_and_no_block() {
    let m = refused("op x($l: list of { a: int }) =\n  $l each -> $l each -> set t { a: 1 }\n");
    assert!(m.contains("do not nest"), "{m}");
}
