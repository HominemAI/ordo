//! Two outputs of one name are accepted, and a row keeps one of them.
//!
//! **This documents today's behaviour, not a wanted one.** A walked field is
//! named by its last segment, so `member.displayName` and `group.displayName`
//! are both `displayName`. The SQL selects both and [`canonical`] builds the
//! row by name, so the later value replaces the earlier. Change this test
//! with whatever the owner rules.

use ordo_exec::canonical;
use ordo_sema::{bind, Registry};
use ordo_syntax::{parse_pipeline, parse_program};

/// The row a caller gets when the database answers `cells` for `pipeline`,
/// with the names the plan declares.
fn answered(src: &str, pipeline: &str, cells: &[&str]) -> (String, Vec<String>, String) {
    let program = parse_program(src).expect("parses");
    let schema = ordo_schema::build(&program).expect("schema builds");
    let registry = Registry::from_program(&program);
    let query = bind(
        &schema,
        &registry,
        &parse_pipeline(pipeline).expect("pipeline parses"),
        ordo_sema::Clock::CORPUS,
    )
    .expect("accepted");
    let plan = ordo_plan::plan(&query, &ordo_plan::Space::bound("s1")).expect("plans");
    let row = cells.iter().map(|c| Some(c.to_string())).collect();
    let rows = canonical(&[row], &plan.outputs);
    let names = plan.outputs.into_iter().map(|(n, _)| n).collect();
    (plan.sql, names, rows[0].to_string())
}

const SRC: &str = "entity people {\n  displayName: text\n}\n\n\
                   entity teams {\n  displayName: text\n}\n\n\
                   entity seats {\n  person -> people\n  team -> teams\n}\n";

#[test]
fn two_walked_fields_of_one_name_answer_one_key_with_the_later_value() {
    let (sql, names, row) = answered(
        SRC,
        "seats[person.displayName, team.displayName]",
        &["Ada", "Editors"],
    );
    assert_eq!(names, ["displayName", "displayName"]);
    assert_eq!(sql.matches("AS \"displayName\"").count(), 2, "{sql}");
    assert_eq!(row, r#"{"displayName":"Editors"}"#);
}

#[test]
fn two_group_keys_of_one_name_answer_one_key_with_the_later_value() {
    let (sql, names, row) = answered(
        SRC,
        "seats group person.displayName, team.displayName { n: count }",
        &["Ada", "Editors", "2"],
    );
    assert_eq!(names, ["displayName", "displayName", "n"]);
    assert_eq!(sql.matches("AS \"displayName\"").count(), 2, "{sql}");
    assert_eq!(row, r#"{"displayName":"Editors","n":2}"#);
}

#[test]
fn a_rename_keeps_both_values() {
    let (_, names, row) = answered(
        SRC,
        "seats[person: person.displayName, team: team.displayName]",
        &["Ada", "Editors"],
    );
    assert_eq!(names, ["person", "team"]);
    assert_eq!(row, r#"{"person":"Ada","team":"Editors"}"#);
}

/// A group key has no rename of its own. A projection before the group does.
#[test]
fn a_projection_rename_keeps_two_group_keys_apart() {
    let (_, names, _) = answered(
        SRC,
        "seats[person: person.displayName, team: team.displayName]\n\
         group person, team { n: count }",
        &["Ada", "Editors", "2"],
    );
    assert_eq!(names, ["person", "team", "n"]);
}
