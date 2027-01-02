//! `ordo apply` flags that shape what is sent or printed, against a door
//! that answers what the test says (`support::fake_door`):
//!
//! - `--remove-landed-prev` cuts the `prev` marks a clean apply named as
//!   landed out of the source, and only those, and says so when none has
//!   landed;
//! - `--branch` refuses the flags it cannot take, and a missing door, before
//!   anything is sent; `--seed` goes only with `--branch`.
//!
//! A regression looks like a `prev` mark cut that no environment holds yet,
//! or a branch apply that goes on with `--no-activate` and activates.

mod support;
use serde_json::json;
use support::deployment;
use support::fake_door::{row, serve, FakeDoor};

fn temp(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ordo-apply-door-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const SOURCE: &str =
    "domain notes @ 1.0.0\n\nentity notes (key: note) {\n  heading: text prev(title)\n  body: text?\n}\n";

fn report(landed: &[&str]) -> serde_json::Value {
    json!({
        "version": "1.0.0", "ordinal": 2, "notes": [],
        "schema": { "state": "matches", "pending": 0 }, "stored": "alreadyPresent",
        "activation": { "state": "alreadyActive", "version": "1.0.0" },
        "landedPrev": landed,
        "tenants": { "advanced": 0, "current": 0, "held": [] },
    })
}

fn door_with(landed: &'static [&'static str]) -> FakeDoor {
    serve(move |c| {
        if c.op() == ordo_host::apply_op::APPLY {
            row(report(landed))
        } else {
            row(json!({}))
        }
    })
}

fn apply(door: &FakeDoor, file: &std::path::Path, more: &[&str]) -> deployment::Outcome {
    let mut rest = vec![file.to_str().unwrap()];
    rest.extend(more);
    deployment::run("apply", &door.args(&rest))
}

#[test]
fn remove_landed_prev_cuts_the_marks_the_apply_named() {
    let dir = temp("landed");
    let file = dir.join("notes.ordo");
    std::fs::write(&file, SOURCE).unwrap();
    let door = door_with(&["notes.heading prev(title)"]);
    let out = apply(&door, &file, &["--remove-landed-prev"]);
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(
        out.report
            .contains("prev landed `notes.heading prev(title)` has landed in every environment; the mark can go\n"),
        "{}",
        out.report
    );
    assert!(
        out.report.contains("removed    a landed `prev` mark at "),
        "{}",
        out.report
    );
    assert!(
        out.report
            .ends_with("           apply again to store the source without it\n"),
        "{}",
        out.report
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "domain notes @ 1.0.0\n\nentity notes (key: note) {\n  heading: text\n  body: text?\n}\n",
        "only the mark is cut"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn remove_landed_prev_says_so_when_no_mark_has_landed_and_leaves_the_source_alone() {
    let dir = temp("none");
    let file = dir.join("notes.ordo");
    std::fs::write(&file, SOURCE).unwrap();
    let door = door_with(&[]);
    let out = apply(&door, &file, &["--remove-landed-prev"]);
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(
        out.report
            .ends_with("prev       no `prev` mark has landed everywhere yet\n"),
        "{}",
        out.report
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), SOURCE);

    // Without the flag, the offer is printed and the source is not touched.
    let door = door_with(&["notes.heading prev(title)"]);
    let out = apply(&door, &file, &[]);
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(
        out.report.contains("remove them with `ordo apply"),
        "{}",
        out.report
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), SOURCE);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_mark_the_source_does_not_hold_cuts_nothing() {
    let dir = temp("refused");
    let file = dir.join("notes.ordo");
    std::fs::write(
        &file,
        "domain notes @ 1.0.0\n\nentity notes (key: note) {\n  body: text?\n}\n",
    )
    .unwrap();
    let door = door_with(&["notes.heading prev(title)"]);
    let out = apply(&door, &file, &["--remove-landed-prev"]);
    // The apply itself succeeded and the source holds no such mark: nothing
    // is cut and no cut is reported.
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(
        !out.report.contains("removed    a landed"),
        "{}",
        out.report
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "domain notes @ 1.0.0\n\nentity notes (key: note) {\n  body: text?\n}\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn branch_refuses_the_flags_it_cannot_take_and_a_missing_door() {
    let dir = temp("branch");
    let file = dir.join("notes.ordo");
    std::fs::write(&file, SOURCE).unwrap();
    let door = door_with(&[]);
    for clash in ["--no-activate", "--env", "--as", "--bump"] {
        let rest: Vec<&str> = match clash {
            "--env" | "--as" => vec!["--branch", "b", clash, "x"],
            _ => vec!["--branch", "b", clash],
        };
        let out = apply(&door, &file, &rest);
        assert_eq!(out.code, 2, "{clash}: {}", out.report);
        assert!(
            out.report.contains(&format!(
                "`--branch` takes no `{clash}`: a branch's version is stored in dev and never \
                 activated"
            )),
            "{clash}: {}",
            out.report
        );
    }
    let out = deployment::run(
        "apply",
        &[
            file.to_str().unwrap().to_string(),
            "--branch".into(),
            "b".into(),
            "--direct".into(),
        ],
    );
    assert_eq!(out.code, 2, "{}", out.report);
    assert!(
        out.report
            .contains("`--branch` goes through the door: drop `--direct` and give `--host <dev>`"),
        "{}",
        out.report
    );
    let out = deployment::run(
        "apply",
        &[
            file.to_str().unwrap().to_string(),
            "--branch".into(),
            "b".into(),
        ],
    );
    assert_eq!(out.code, 2, "{}", out.report);
    assert!(
        out.report.contains("needs a way to reach the deployment"),
        "{}",
        out.report
    );

    let out = apply(&door, &file, &["--seed", "x.jsonl"]);
    assert_eq!(out.code, 2, "{}", out.report);
    assert!(
        out.report.contains(
            "`--seed <file>` fills a new branch tenant, so it goes with `--branch <name>`"
        ),
        "{}",
        out.report
    );
    assert!(
        door.seen()
            .iter()
            .all(|c| c.op() != ordo_host::apply_op::APPLY),
        "nothing was applied"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A running door that tells this caller only whether it has settled, as it
/// tells an anonymous one: the apply must not read that as 0 nodes. One
/// that takes the caller's token names them, and the apply counts them.
#[test]
fn a_health_answer_with_no_nodes_is_not_read_as_no_node_running() {
    let dir = temp("served");
    let file = dir.join("notes.ordo");
    std::fs::write(&file, SOURCE).unwrap();
    for knows_the_caller in [false, true] {
        let looks = std::sync::atomic::AtomicUsize::new(0);
        let door = serve(move |c| {
            if !c.path.starts_with("/health/deploy") {
                return row(report(&[]));
            }
            // Pending for the first 3 looks, so the wait reads again.
            let settled = looks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 3;
            let mut body = json!({ "status": "x", "settled": settled });
            if knows_the_caller && c.bearer.as_deref() == Some("t") {
                body["nodes"] = json!([{ "node": "a" }, { "node": "b" }]);
            }
            (200, body)
        });
        let out = apply(&door, &file, &[]);
        assert_eq!(out.code, 0, "{}", out.report);
        assert!(!out.report.contains("no node is running"), "{}", out.report);
        let said = if knows_the_caller {
            "on 2 node(s)"
        } else {
            "did not say how many nodes run"
        };
        assert!(out.report.contains(said), "{}", out.report);
        // A token the door does not take is not sent on every look.
        let signed = door
            .seen()
            .iter()
            .filter(|c| c.path.starts_with("/health/deploy") && c.bearer.is_some())
            .count();
        assert_eq!(signed > 1, knows_the_caller, "{signed} signed looks");
    }
}
