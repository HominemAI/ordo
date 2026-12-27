//! `ordo branches` and `ordo apply --branch` against a door that answers
//! what the test says (`support::fake_door`). What these pin:
//!
//! - `branches list` prints each branch with its tenant, version and when
//!   it was applied, marks an idle one, and says when there are none;
//! - `branches set idle-list-after` and `branches delete` send their ops
//!   and print what was kept or removed, and both refuse without a reason;
//! - `apply --branch` prints the report and then where the branch stands
//!   (made, moved, already there), and a seed file runs only on a new
//!   branch, stops at the first op the door refuses, and waits out the
//!   door's "not yet" answers;
//! - every refusal made before anything is sent names the fix.
//!
//! A regression looks like a branch reported as made when it was moved, a
//! seed run against a branch that already held data, or a refusal that
//! does not name the flag to change.

mod support;
use serde_json::{json, Value};
use support::deployment;
use support::fake_door::{refusal, row, serve};

fn branches(args: &[String]) -> deployment::Outcome {
    deployment::run("branches", args)
}

fn temp(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ordo-branches-cli-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn list_prints_each_branch_and_marks_the_idle_ones() {
    let door = serve(|_| {
        row(json!({
            "idleAfter": 7 * 86_400,
            "idleProblem": "ORDO_BRANCH_IDLE_LIST_AFTER is `soon`; reading the default",
            "branches": [
                { "branch": "feat-a", "tenant": "t_a", "version": "0.2.0", "appliedAt": 0,
                  "idle": false },
                { "branch": "feat-b", "tenant": "t_b", "version": "0.3.0", "appliedAt": 0,
                  "idle": true },
            ],
        }))
    });
    let out = branches(&door.args(&["list"]));
    assert_eq!(out.code, 0, "{}", out.report);
    let at = ordo_host::versions::utc_minute(0);
    assert!(
        out.report
            .starts_with("problem    ORDO_BRANCH_IDLE_LIST_AFTER is `soon`"),
        "{}",
        out.report
    );
    assert!(
        out.report.contains(&format!("applied {at}\n")),
        "{}",
        out.report
    );
    assert!(
        out.report
            .contains(&format!("applied {at}  idle (unused 7d+)\n")),
        "{}",
        out.report
    );
    assert!(
        out.report.contains(
            "2 branch(es). Idle after 7d (branch.idle_list_after). \
             `ordo branches delete <name> --reason \"...\"` removes one.\n"
        ),
        "{}",
        out.report
    );
    let call = door.last();
    assert_eq!(call.method, "GET");
    assert_eq!(call.op(), ordo_host::branches::BRANCHES);

    let none = serve(|_| row(json!({ "branches": [] })));
    let out = branches(&none.args(&["list"]));
    assert_eq!(out.report, "no branches\n");
}

#[test]
fn set_idle_list_after_and_delete_send_their_ops_and_print_the_result() {
    let door = serve(|c| {
        if c.op() == ordo_host::branches::SET_SETTING {
            row(json!({ "idleAfter": 3600 }))
        } else {
            row(json!({ "branch": {
                "branch": "feat-a", "tenant": "t_a", "space": "spc_a",
            }}))
        }
    });
    let out = branches(&door.args(&["set", "idle-list-after", "1h", "--reason", "tidy"]));
    assert_eq!(out.code, 0, "{}", out.report);
    assert_eq!(
        out.report,
        "set        branch.idle_list_after is 1h (kept with who, when and why)\n"
    );
    let call = door.last();
    assert_eq!(call.method, "POST");
    assert_eq!(call.body["value"], "1h");
    assert_eq!(call.body["reason"], "tidy");

    let out = branches(&door.args(&["delete", "feat-a", "--reason", "merged"]));
    assert_eq!(out.code, 0, "{}", out.report);
    assert_eq!(
        out.report,
        "deleted    branch feat-a (tenant t_a, spc_a): its database dropped, its keys destroyed\n"
    );
    let call = door.last();
    assert_eq!(call.op(), ordo_host::branches::DELETE_BRANCH);
    assert_eq!(call.body["branch"], "feat-a");
    assert_eq!(call.body["reason"], "merged");
}

#[test]
fn a_change_without_a_reason_and_an_unknown_word_are_refused_before_sending() {
    let door = serve(|_| row(json!({})));
    for rest in [
        &["set", "idle-list-after", "1h"][..],
        &["delete", "feat-a"][..],
    ] {
        let out = branches(&door.args(rest));
        assert_eq!(out.code, 2, "{rest:?}: {}", out.report);
        assert!(
            out.report.contains("`--reason \"<text>\"` says why"),
            "{rest:?}: {}",
            out.report
        );
    }
    let out = branches(&door.args(&["prune"]));
    assert_eq!(out.code, 2, "{}", out.report);
    assert!(
        out.report.contains("ordo branches list") && out.report.contains("ordo apply <dir"),
        "{}",
        out.report
    );
    let out = branches(&door.args(&["list", "--bogus", "x"]));
    assert_eq!(out.code, 2, "{}", out.report);
    assert!(out.report.contains("--bogus"), "{}", out.report);
    assert!(door.seen().is_empty(), "{:?}", door.seen());
}

#[test]
fn a_door_refusal_of_a_branch_command_is_printed_with_its_class() {
    let door = serve(|_| refusal(404, "not_found", "no branch `nope`"));
    let out = branches(&door.args(&["delete", "nope", "--reason", "x"]));
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(
        out.report.contains("REFUSED  [not_found] no branch `nope`"),
        "{}",
        out.report
    );
    let out = branches(&door.args(&["list"]));
    assert_eq!(out.code, 1, "{}", out.report);
    let out = branches(&door.args(&["set", "idle-list-after", "x", "--reason", "r"]));
    assert_eq!(out.code, 1, "{}", out.report);
}

// ── apply --branch ──────────────────────────────────────────────────────

const PROGRAM: &str = "domain tasks @ 0.1.0\n\nentity task {\n  title: text\n}\n";

/// The door's answer to a branch apply: the report, and the branch.
fn applied(created: bool, from: Option<&str>) -> Value {
    json!({
        "version": "0.1.0", "ordinal": 5, "label": null, "gitCommit": null,
        "notes": [], "schema": { "state": "untouched" }, "stored": "written",
        "activation": { "state": "staged" }, "landedPrev": [],
        "tenants": { "advanced": 0, "current": 0, "held": [] },
        "branch": {
            "branch": "feat-a", "tenant": "t_a", "space": "spc_a",
            "created": created, "from": from,
        },
    })
}

fn apply_args(
    door: &support::fake_door::FakeDoor,
    file: &std::path::Path,
    more: &[&str],
) -> Vec<String> {
    let mut rest = vec![file.to_str().unwrap(), "--branch", "feat-a"];
    rest.extend(more);
    door.args(&rest)
}

fn program(dir: &std::path::Path) -> std::path::PathBuf {
    let file = dir.join("tasks.ordo");
    std::fs::write(&file, PROGRAM).unwrap();
    file
}

#[test]
fn apply_branch_reports_whether_the_branch_was_made_moved_or_already_there() {
    let dir = temp("report");
    let file = program(&dir);
    for (created, from, expect) in [
        (
            true,
            None,
            "pinned     0.1.0  (a new tenant, a database of its own, you its owner)\n",
        ),
        (false, Some("0.0.9"), "pinned     0.1.0  (was 0.0.9)\n"),
        (false, None, "pinned     0.1.0  (already)\n"),
    ] {
        let door = serve(move |c| {
            if c.op() == ordo_host::apply_op::APPLY {
                row(applied(created, from))
            } else {
                row(json!({}))
            }
        });
        let out = deployment::run("apply", &apply_args(&door, &file, &["--label", "try"]));
        assert_eq!(out.code, 0, "{}", out.report);
        assert!(
            out.report.contains("stored     #5 · 0.1.0"),
            "{}",
            out.report
        );
        assert!(
            out.report
                .contains("schema     untouched  (a branch: the deployment's own database"),
            "{}",
            out.report
        );
        assert!(
            out.report
                .contains("branch     feat-a → tenant t_a (spc_a)\n"),
            "{}",
            out.report
        );
        assert!(out.report.contains(expect), "{}", out.report);
        let call = door
            .seen()
            .into_iter()
            .find(|c| c.op() == ordo_host::apply_op::APPLY)
            .expect("the apply");
        assert_eq!(call.body["branch"], "feat-a");
        assert_eq!(call.body["label"], "try");
        assert_eq!(call.body["program"], PROGRAM);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_seed_runs_each_line_through_the_door_on_a_new_branch() {
    let dir = temp("seed");
    let file = program(&dir);
    let seed = dir.join("seed.jsonl");
    std::fs::write(
        &seed,
        "# two notes\n{\"op\": \"createTask\", \"params\": {\"title\": \"a\"}}\n\
         {\"op\": \"createTask\", \"params\": {\"title\": \"b\"}}\n",
    )
    .unwrap();
    let door = serve(|c| {
        if c.op() == ordo_host::apply_op::APPLY {
            row(applied(true, None))
        } else {
            row(json!({}))
        }
    });
    let out = deployment::run(
        "apply",
        &apply_args(&door, &file, &["--seed", seed.to_str().unwrap()]),
    );
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(
        out.report
            .ends_with(&format!("seeded     2 op(s) from {}\n", seed.display())),
        "{}",
        out.report
    );
    let runs: Vec<_> = door
        .seen()
        .into_iter()
        .filter(|c| c.op() == "createTask")
        .collect();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].body["title"], "a");
    assert_eq!(runs[1].body["title"], "b");
    // Each runs in the branch's own space.
    assert_eq!(runs[0].body["$space"], "spc_a");

    // The branch already existed: the seed is not run, and the output says why.
    let door = serve(|c| {
        if c.op() == ordo_host::apply_op::APPLY {
            row(applied(false, Some("0.0.9")))
        } else {
            row(json!({}))
        }
    });
    let out = deployment::run(
        "apply",
        &apply_args(&door, &file, &["--seed", seed.to_str().unwrap()]),
    );
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(
        out.report
            .contains("fills a new branch tenant only, and this one was made before"),
        "{}",
        out.report
    );
    assert!(door.seen().iter().all(|c| c.op() != "createTask"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_seed_stops_at_the_first_refused_op_and_says_how_far_it_got() {
    let dir = temp("seed-stop");
    let file = program(&dir);
    let seed = dir.join("seed.jsonl");
    std::fs::write(
        &seed,
        "{\"op\": \"createTask\", \"params\": {\"title\": \"a\"}}\n\
         {\"op\": \"badOp\"}\n{\"op\": \"createTask\"}\n",
    )
    .unwrap();
    let door = serve(|c| match c.op() {
        o if o == ordo_host::apply_op::APPLY => row(applied(true, None)),
        "badOp" => refusal(400, "invalid_input", "no such op"),
        _ => row(json!({})),
    });
    let out = deployment::run(
        "apply",
        &apply_args(&door, &file, &["--seed", seed.to_str().unwrap()]),
    );
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(
        out.report.contains(&format!(
            "seed       stopped at line 2 of {} (`badOp`), 1 of 3 run:\nREFUSED  [invalid_input] no such op",
            seed.display()
        )),
        "{}",
        out.report
    );
    assert_eq!(
        door.seen()
            .iter()
            .filter(|c| c.op() == "createTask")
            .count(),
        1,
        "the line after the refused one is not run"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_seed_waits_out_a_door_that_does_not_serve_the_new_tenant_yet() {
    let dir = temp("seed-wait");
    let file = program(&dir);
    let seed = dir.join("seed.jsonl");
    std::fs::write(&seed, "{\"op\": \"createTask\"}\n").unwrap();
    let tries = std::sync::atomic::AtomicUsize::new(0);
    let door = serve(move |c| {
        if c.op() == ordo_host::apply_op::APPLY {
            return row(applied(true, None));
        }
        if c.op() != "createTask" {
            return row(json!({}));
        }
        match tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => refusal(403, "access_denied", "no such tenant yet"),
            1 => refusal(503, "space_unavailable", "the space is closed"),
            _ => row(json!({})),
        }
    });
    let out = deployment::run(
        "apply",
        &apply_args(&door, &file, &["--seed", seed.to_str().unwrap()]),
    );
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(out.report.contains("seeded     1 op(s)"), "{}", out.report);
    assert_eq!(
        door.seen()
            .iter()
            .filter(|c| c.op() == "createTask")
            .count(),
        3
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn apply_branch_refusals_name_what_to_change() {
    let dir = temp("refuse");
    let file = program(&dir);
    let door = serve(|c| {
        if c.op() == ordo_host::apply_op::APPLY {
            row(json!({ "version": "0.1.0", "schema": { "state": "weird" } }))
        } else {
            row(json!({}))
        }
    });
    // A bad seed file refuses the command before anything is applied.
    let bad = dir.join("bad.jsonl");
    std::fs::write(&bad, "{\"op\": \"x\", \"params\": 3}\n").unwrap();
    let out = deployment::run(
        "apply",
        &apply_args(&door, &file, &["--seed", bad.to_str().unwrap()]),
    );
    assert_eq!(out.code, 2, "{}", out.report);
    assert!(
        out.report.contains("line 1: `params` is an object"),
        "{}",
        out.report
    );
    let missing = dir.join("nope.jsonl");
    let out = deployment::run(
        "apply",
        &apply_args(&door, &file, &["--seed", missing.to_str().unwrap()]),
    );
    assert_eq!(out.code, 2, "{}", out.report);
    assert!(out.report.contains("nope.jsonl"), "{}", out.report);
    let notjson = dir.join("notjson.jsonl");
    std::fs::write(&notjson, "{\"op\": \n").unwrap();
    let out = deployment::run(
        "apply",
        &apply_args(&door, &file, &["--seed", notjson.to_str().unwrap()]),
    );
    assert_eq!(out.code, 2, "{}", out.report);
    assert!(out.report.contains("line 1: not JSON"), "{}", out.report);
    assert!(
        door.seen()
            .iter()
            .all(|c| c.op() != ordo_host::apply_op::APPLY),
        "nothing was applied"
    );

    // A report the client cannot read is refused, not guessed at.
    let out = deployment::run("apply", &apply_args(&door, &file, &[]));
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(
        out.report
            .starts_with("REFUSED  the apply's result named schema state"),
        "{}",
        out.report
    );

    // The door's own refusal comes back as it is.
    let door = serve(|c| {
        if c.op() == ordo_host::apply_op::APPLY {
            refusal(409, "conflict", "a branch name is 1 to 40 characters")
        } else {
            row(json!({}))
        }
    });
    let out = deployment::run("apply", &apply_args(&door, &file, &[]));
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(
        out.report
            .contains("REFUSED  [conflict] a branch name is 1 to 40"),
        "{}",
        out.report
    );
    let _ = std::fs::remove_dir_all(&dir);
}
