//! A value set that moves (`ordo_schema::diff`): an `acl` level added or
//! removed keeps the constraint's name (`boardsAccess$level$enum`) and
//! moves its values. `ordo-host`'s `acl_levels.rs` runs it against
//! Postgres.
//!
//! A regression looks like no change for a moved set (the plan prints
//! nothing while the gate finds drift), or a change for a set the live
//! constraint already holds.

use ordo_schema::diff::{diff, Change};
use ordo_schema::{build, LiveShape, Schema};
use ordo_syntax::parse_program;

fn schema_of(levels: &str) -> Schema {
    build(
        &parse_program(&format!(
            "domain d @ 1\n\nentity boards {{\n  name: text\n  acl ({levels})\n}}\n"
        ))
        .expect("parses"),
    )
    .expect("builds")
}

/// The live tables, each holding its constraint names; `holds` is what
/// the reader says the value set holds, if it asked.
fn live(holds: Option<&[&str]>) -> LiveShape {
    let mut l = LiveShape::default();
    for t in ["boards", "boardsAccess"] {
        l.tables.entry(t.into()).or_default();
    }
    l.object("boardsAccess", "boardsAccess$level$enum", true);
    if let Some(v) = holds {
        l.enum_values(
            "boardsAccess",
            "boardsAccess$level$enum",
            v.iter().map(|s| s.to_string()).collect(),
        );
    }
    l
}

fn sets(changes: Vec<Change>) -> Vec<String> {
    changes
        .into_iter()
        .filter(|c| matches!(c, Change::AddEnum { .. } | Change::DropEnum { .. }))
        .map(|c| format!("{} {c}", c.code()))
        .collect()
}

#[test]
fn a_level_added_moves_the_set_from_the_declarations_or_the_live_values() {
    let x = schema_of("read, write");
    let y = schema_of("read, write, admin");
    let want =
        ["C3 `boardsAccess.level`'s value set moves from (read, write) to (read, write, admin)"];
    // The reader did not say: the two declarations tell.
    assert_eq!(sets(diff(&live(None), Some(&x), &y)), want);
    // The reader said: the live values tell, whatever the serving version.
    assert_eq!(
        sets(diff(&live(Some(&["read", "write"])), Some(&y), &y)),
        want
    );
    assert_eq!(sets(diff(&live(Some(&["read", "write"])), None, &y)), want);
    // Already moved by a stored step: nothing left.
    assert!(sets(diff(&live(Some(&["read", "write", "admin"])), Some(&x), &y)).is_empty());
}

#[test]
fn a_level_removed_moves_the_set_and_an_unchanged_set_is_no_change() {
    let x = schema_of("read, write, admin");
    let y = schema_of("read, write");
    assert_eq!(
        sets(diff(&live(None), Some(&x), &y)),
        ["C3 `boardsAccess.level`'s value set moves from (read, write, admin) to (read, write)"]
    );
    assert!(sets(diff(&live(None), Some(&x), &x)).is_empty());
    assert!(sets(diff(&live(Some(&["read", "write", "admin"])), Some(&x), &x)).is_empty());
}
