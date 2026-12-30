//! `members.principal` is queryable like any field: the bare word heads a
//! path in a projection, a predicate, a sort key and a named value
//! (board task `principal-projection`).

use ordo_schema::build;
use ordo_sema::{bind_op, Clock, Query, Registry};
use ordo_syntax::parse_program;

fn bound(op: &str) -> Query {
    let src = format!("entity tasks {{\n  assignee -> members\n  title: text\n}}\n\n{op}\n");
    let p = parse_program(&src).unwrap_or_else(|e| panic!("{src}: {e:?}"));
    let s = build(&p).expect("schema builds");
    let r = Registry::from_program(&p);
    bind_op(&s, &r, "q", Clock::CORPUS).unwrap_or_else(|e| panic!("{src}: {e:?}"))
}

#[test]
fn principal_is_projected() {
    let q = bound("op q =\n  members[id, principal]");
    assert!(
        q.outputs.iter().any(|f| f.name == "principal"),
        "{:?}",
        q.outputs
    );
}

#[test]
fn principal_is_compared_in_a_predicate() {
    bound("op q($x: text = \"usr_1\") =\n  members(principal == $x)[id]");
}

#[test]
fn principal_is_a_sort_key() {
    let q = bound("op q =\n  members[id]\n  sort principal");
    assert!(!q.sort.is_empty());
}

#[test]
fn principal_is_a_named_value() {
    let q = bound("op q =\n  members[p: principal]");
    assert!(q.outputs.iter().any(|f| f.name == "p"), "{:?}", q.outputs);
}

#[test]
fn principal_after_a_dot_binds() {
    bound("op q =\n  tasks[assignee.principal]");
}
