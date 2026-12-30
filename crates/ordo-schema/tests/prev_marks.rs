//! `prev` marks read beside the version serving now (`ordo_schema::prev`):
//! which renames, moves, merges and splits a step makes, and each mark it
//! refuses, by class, with what the developer can do. `ordo-host`'s
//! `prev_rename.rs` runs the same marks against Postgres.

use ordo_schema::prev::{check, renames, PrevIssue, PrevReport};
use ordo_schema::{build, Schema};
use ordo_syntax::parse_program;

fn schema_of(src: &str) -> Schema {
    build(&parse_program(&format!("domain d @ 1\n\n{src}")).expect("parses")).expect("builds")
}

fn report(prior: &str, declared: &str) -> PrevReport {
    check(Some(&schema_of(prior)), &schema_of(declared))
}

fn one_error(prior: &str, declared: &str) -> PrevIssue {
    let r = report(prior, declared);
    assert!(r.stale.is_empty(), "{:?}", r.stale);
    assert_eq!(r.errors.len(), 1, "{:?}", r.errors);
    r.errors.into_iter().next().unwrap()
}

// ── entities ─────────────────────────────────────────────────────────────

#[test]
fn an_entity_mark_already_landed_is_stale_and_changes_nothing() {
    let prior = "entity customers { name: text }";
    let declared = "entity customers (prev: clients) { name: text }";
    let r = report(prior, declared);
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.stale.len(), 1);
    let issue = &r.stale[0];
    assert_eq!(issue.class, "prev_stale");
    assert_eq!(
        issue.message,
        "`customers (prev: clients)` is done: the version serving now already has `customers`"
    );
    assert_eq!(issue.fix, "remove the mark");
    assert_eq!(issue.mark.text(), "customers (prev: clients)");
    // A stale mark makes no rename: the diff sees what it would without it.
    let made = renames(Some(&schema_of(prior)), &schema_of(declared));
    assert!(made.entities.is_empty());
}

#[test]
fn an_entity_mark_naming_nothing_served_now_is_unresolved() {
    let issue = one_error(
        "entity notes { body: text }",
        "entity memos (prev: ghosts) { body: text }",
    );
    assert_eq!(issue.class, "prev_unresolved");
    assert_eq!(
        issue.message,
        "the version serving now has no `ghosts`. `prev` reaches one version back only"
    );
    assert_eq!(
        issue.fix,
        "name an entity of the version serving now, or remove `prev: ghosts`"
    );
}

#[test]
fn an_entity_renamed_in_the_step_renames_and_its_fields_stay_with_it() {
    let prior = schema_of("entity clients { name: text }");
    let declared = schema_of("entity customers (prev: clients) { name: text }");
    assert!(check(Some(&prior), &declared).errors.is_empty());
    let made = renames(Some(&prior), &declared);
    assert_eq!(
        made.entities.get("clients").map(String::as_str),
        Some("customers")
    );
    assert_eq!(made.entity_from("customers"), Some("clients"));
    assert_eq!(made.entity_from("clients"), None);
    assert!(made.parts.is_empty());
}

#[test]
fn a_field_renamed_inside_a_renamed_entity_is_left_to_the_entity_rename() {
    let prior = schema_of("entity clients { name: text }");
    let declared =
        schema_of("entity customers (prev: clients) {\n  fullName: text = \"\" prev(name)\n}");
    // The field mark finds its old entity through the entity's own mark.
    assert!(check(Some(&prior), &declared).errors.is_empty());
    let made = renames(Some(&prior), &declared);
    assert_eq!(made.entities.len(), 1);
    assert!(made.fields.is_empty(), "{:?}", made.fields);
}

#[test]
fn a_field_mark_in_an_entity_that_is_new_names_what_to_remove() {
    let issue = one_error(
        "entity notes { body: text }",
        "entity tasks {\n  title: text = \"\" prev(name)\n}\nentity notes { body: text }",
    );
    assert_eq!(issue.class, "prev_unresolved");
    assert_eq!(
        issue.message,
        "the version serving now has no `tasks`, so `title` renames nothing. `prev` reaches \
         one version back only"
    );
    assert_eq!(issue.fix, "remove `prev(name)`");
}

#[test]
fn a_field_mark_in_an_entity_whose_own_mark_is_unresolved_reports_only_the_entity() {
    let r = report(
        "entity notes { body: text }",
        "entity tasks (prev: ghosts) {\n  title: text = \"\" prev(name)\n}\nentity notes { body: text }",
    );
    assert_eq!(r.errors.len(), 1, "{:?}", r.errors);
    assert_eq!(r.errors[0].mark.field, None);
    assert_eq!(r.errors[0].class, "prev_unresolved");
}

#[test]
fn with_no_version_serving_nothing_is_checked_or_renamed() {
    let declared = schema_of("entity notes {\n  title: text = \"\" prev(name)\n}");
    assert_eq!(check(None, &declared), PrevReport::default());
    assert_eq!(renames(None, &declared), Default::default());
}

// ── moves and merges between entities ────────────────────────────────────

const MOVE_PRIOR: &str =
    "entity people { name: text }\nentity profiles {\n  email: text\n  phone: text?\n}";

#[test]
fn a_move_from_another_entity_is_recorded_with_its_fields_and_is_a_merge_once_it_is_gone() {
    let prior = schema_of(MOVE_PRIOR);
    // `profiles` stays declared: a move.
    let kept = schema_of(
        "entity people {\n  name: text\n  email: text = \"\" prev(profiles.email)\n}\n\
         entity profiles {\n  email: text\n  phone: text?\n}",
    );
    assert!(check(Some(&prior), &kept).errors.is_empty());
    let made = renames(Some(&prior), &kept);
    assert_eq!(made.moves.len(), 1);
    let m = &made.moves[0];
    assert_eq!(
        (m.entity.as_str(), m.from.as_str(), m.merge),
        ("people", "profiles", false)
    );
    assert_eq!(m.fields, vec![("email".to_string(), "email".to_string())]);
    assert!(made.move_to("people", "email").is_some());
    assert!(made.move_to("people", "name").is_none());
    assert!(made.moved_from("profiles", "email").is_some());
    assert!(made.merged_into("profiles").is_none());

    // `profiles` gone, every field moved: an entity merge, both fields in one move.
    let merged = schema_of(
        "entity people {\n  name: text\n  email: text = \"\" prev(profiles.email)\n  \
         phone: text? prev(profiles.phone)\n}",
    );
    assert!(check(Some(&prior), &merged).errors.is_empty());
    let made = renames(Some(&prior), &merged);
    assert_eq!(made.moves.len(), 1);
    assert!(made.moves[0].merge);
    assert_eq!(made.moves[0].fields.len(), 2);
    assert_eq!(
        made.merged_into("profiles").map(|m| m.entity.as_str()),
        Some("people")
    );
}

#[test]
fn a_move_that_renames_the_field_is_refused_and_the_fix_splits_it_over_two_versions() {
    let issue = one_error(
        MOVE_PRIOR,
        "entity people {\n  name: text\n  mail: text = \"\" prev(profiles.email)\n}\n\
         entity profiles {\n  email: text\n  phone: text?\n}",
    );
    assert_eq!(issue.class, "move_renamed");
    assert!(
        issue
            .message
            .contains("renames the field as it moves. A move keeps the name"),
        "{}",
        issue.message
    );
    assert_eq!(
        issue.fix,
        "write `email: ... prev(profiles.email)` in this version, and rename it to `mail` in the next"
    );
}

#[test]
fn a_move_from_an_entity_or_field_not_served_now_is_unresolved() {
    let no_entity = one_error(
        MOVE_PRIOR,
        "entity people {\n  name: text\n  email: text = \"\" prev(accounts.email)\n}\n\
         entity profiles {\n  email: text\n  phone: text?\n}",
    );
    assert_eq!(no_entity.class, "prev_unresolved");
    assert_eq!(
        no_entity.message,
        "the version serving now has no `accounts`. `prev` reaches one version back only"
    );
    assert_eq!(
        no_entity.fix,
        "name an entity of the version serving now, or remove `prev(accounts.email)`"
    );

    let no_field = one_error(
        MOVE_PRIOR,
        "entity people {\n  name: text\n  email: text = \"\" prev(profiles.mail)\n}\n\
         entity profiles {\n  email: text\n  phone: text?\n}",
    );
    assert_eq!(no_field.class, "prev_unresolved");
    assert_eq!(
        no_field.message,
        "the version serving now has no `profiles.mail`. `prev` reaches one version back only"
    );
    assert_eq!(
        no_field.fix,
        "name a field of `profiles` that is served now, or remove the mark"
    );
}

#[test]
fn a_move_into_an_entity_renamed_in_the_same_step_is_refused() {
    let issue = one_error(
        MOVE_PRIOR,
        "entity persons (prev: people) {\n  name: text\n  email: text = \"\" prev(profiles.email)\n}\n\
         entity profiles {\n  email: text\n  phone: text?\n}",
    );
    assert_eq!(issue.class, "prev_mapping_required");
    assert!(
        issue
            .message
            .contains("moves a field into `persons`, which this step also renames from `people`"),
        "{}",
        issue.message
    );
    assert_eq!(
        issue.fix,
        "rename the entity in one version, and move the field in the next"
    );
}

#[test]
fn fields_moved_out_of_one_entity_into_two_are_refused() {
    let prior = "entity people { name: text }\nentity firms { title: text }\n\
                 entity profiles {\n  email: text\n  site: text\n}";
    let r = report(
        prior,
        "entity people {\n  name: text\n  email: text = \"\" prev(profiles.email)\n}\n\
         entity firms {\n  title: text\n  site: text = \"\" prev(profiles.site)\n}\n\
         entity profiles {\n  email: text\n  site: text\n}",
    );
    // Each of the two marks is refused, with the same words.
    assert_eq!(r.errors.len(), 2, "{:?}", r.errors);
    assert_eq!(r.errors[0].message, r.errors[1].message);
    let issue = r.errors[0].clone();
    assert_eq!(issue.class, "prev_mapping_required");
    assert!(
        issue
            .message
            .contains("fields of `profiles` move into `firms` and `people`. Moves out of one entity go to one entity in a step"),
        "{}",
        issue.message
    );
    assert_eq!(
        issue.fix,
        "move them into one entity in this version, and the rest in the next"
    );
}

#[test]
fn a_mark_that_mixes_an_entity_move_with_other_fields_is_refused_with_the_way_out() {
    let issue = one_error(
        "entity people {\n  name: text\n  nick: text\n}\nentity profiles { email: text }",
        "entity people {\n  name: text\n  alias: text = \"\" prev(nick, profiles.email)\n}\n\
         entity profiles { email: text }",
    );
    assert_eq!(issue.class, "prev_mapping_required");
    assert!(
        issue.message.contains(
            "computes one field from several fields, some of another entity. A mapping over two entities is not built"
        ),
        "{}",
        issue.message
    );
    assert_eq!(
        issue.fix,
        "move the fields into `people` first (`prev(<entity>.<field>)` each), and merge them in the next version"
    );
}

#[test]
fn a_move_from_the_entity_itself_is_a_rename_and_says_so() {
    let issue = one_error(
        "entity people {\n  name: text\n  nick: text\n}",
        "entity people {\n  name: text\n  alias: text = \"\" prev(people.nick)\n}",
    );
    assert_eq!(issue.class, "prev_mapping_required");
    assert!(
        issue
            .message
            .contains("names its own entity: that is a rename, `prev(nick)`"),
        "{}",
        issue.message
    );
    assert_eq!(issue.fix, "write `prev(nick)`");
}

// ── splits, merges and type changes inside one entity ────────────────────

#[test]
fn a_split_names_every_new_field_and_the_old_one_it_comes_from() {
    let prior = schema_of("entity people {\n  fullName: text\n}");
    let declared = schema_of(
        "entity people {\n  first: text = \"\" prev(fullName)\n  last: text = \"\" prev(fullName)\n}",
    );
    assert!(check(Some(&prior), &declared).errors.is_empty());
    let made = renames(Some(&prior), &declared);
    assert_eq!(made.maps.len(), 1, "{:?}", made.maps);
    let map = &made.maps[0];
    assert!(map.is_split());
    assert_eq!(map.to, ["first", "last"]);
    assert_eq!(map.from_names(), ["fullName"]);
    assert!(made.map_to("people", "last").is_some());
    assert!(made.map_from("people", "fullName").is_some());
    assert!(made.fields.is_empty());
}

#[test]
fn a_merge_is_one_new_field_from_several_old_ones() {
    let prior = schema_of("entity people {\n  first: text\n  last: text\n}");
    let declared = schema_of("entity people {\n  fullName: text = \"\" prev(first, last)\n}");
    assert!(check(Some(&prior), &declared).errors.is_empty());
    let map = &renames(Some(&prior), &declared).maps[0];
    assert!(!map.is_split());
    assert_eq!(map.from_names(), ["first", "last"]);
    assert_eq!(map.to, ["fullName"]);
}

#[test]
fn a_rename_that_changes_the_type_is_a_one_to_one_map_not_a_plain_rename() {
    let prior = schema_of("entity people {\n  age: text\n}");
    let declared = schema_of("entity people {\n  years: int = 0 prev(age)\n}");
    assert!(check(Some(&prior), &declared).errors.is_empty());
    let made = renames(Some(&prior), &declared);
    assert!(made.fields.is_empty());
    assert_eq!(made.maps.len(), 1);
    assert_eq!(made.maps[0].from_names(), ["age"]);
    assert_eq!(made.maps[0].to, ["years"]);
}

#[test]
fn a_merge_naming_a_field_not_served_now_is_unresolved_and_names_the_fields_to_use() {
    let issue = one_error(
        "entity people {\n  first: text\n}",
        "entity people {\n  fullName: text = \"\" prev(first, last)\n}",
    );
    assert_eq!(issue.class, "prev_unresolved");
    assert_eq!(
        issue.message,
        "the version serving now has no `people.last`. `prev` reaches one version back only"
    );
    assert_eq!(
        issue.fix,
        "name fields of `people` that are served now, or remove `prev(first, last)`"
    );
}

#[test]
fn a_merge_over_a_sealed_field_is_refused_as_sealed() {
    let issue = one_error(
        "entity people {\n  first: text\n  last: text sealed\n}",
        "entity people {\n  fullName: text = \"\" prev(first, last)\n}",
    );
    assert_eq!(issue.class, "prev_sealed");
    assert!(
        issue.message.contains("maps a sealed field") && issue.message.contains("only ciphertext"),
        "{}",
        issue.message
    );
    assert_eq!(
        issue.fix,
        "keep the fields as they are, or split them in a version before the one that seals them"
    );
}

#[test]
fn a_type_change_over_a_file_is_refused_as_a_type_because_no_expression_computes_a_handle() {
    let issue = one_error(
        "entity people {\n  photo: blob?\n}",
        "entity people {\n  picture: text? prev(photo)\n}",
    );
    assert_eq!(issue.class, "prev_type");
    assert!(
        issue.message.contains("maps a file")
            && issue
                .message
                .contains("a file's handle is minted by an upload, never computed"),
        "{}",
        issue.message
    );
}

#[test]
fn a_mark_names_where_it_is_written() {
    let r = report(
        "entity people {\n  first: text\n}",
        "entity people {\n  fullName: text = \"\" prev(first, last)\n}",
    );
    assert_eq!(r.errors[0].mark.text(), "people.fullName prev(first, last)");
    assert!(r.errors[0].mark.line > 0);
}

/// While both versions write, the database fills the renamed column. A
/// default worked out at the write is not there to fill it.
#[test]
fn a_required_rename_needs_a_literal_default_and_not_a_word() {
    let issue = one_error(
        "entity people {\n  met: datetime\n}",
        "entity people {\n  seen: datetime = now prev(met)\n}",
    );
    assert_eq!(issue.class, "prev_default_required");
    assert!(issue.fix.contains("literal"), "{}", issue.fix);
}
