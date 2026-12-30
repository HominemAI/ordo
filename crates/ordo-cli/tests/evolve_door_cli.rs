//! `ordo evolve` against a door that answers what the test says
//! (`support::fake_door`): what each form sends, and what it prints for the
//! answer. The refusals before anything is sent are in `evolve_cli.rs`;
//! what the host does with a step is proved against Postgres in
//! `ordo-host/tests/stored_plans.rs`.
//!
//! What these pin:
//!
//! - a step prints its digest, its receipt, the readers, the warnings, the
//!   sign-in removal, each pre-check issue with its fix, and what a run did;
//! - the receipt is written beside the sources and a failed write is said;
//! - `--list`, `--orphans`, `--failures` and `--prune` print what the door
//!   listed, and a prune is asked twice before it removes anything;
//! - `--tenant` prints each replayed step, where the pin stands and the
//!   phase of a move, and `--revert` and `--close-soak` print the same.
//!
//! A regression looks like a plan whose issue or reader is not printed, so
//! a run goes ahead on a warning nobody saw.

mod support;
use serde_json::json;
use support::deployment;
use support::fake_door::{refusal, row, serve, FakeDoor};

fn evolve(door: &FakeDoor, rest: &[&str]) -> deployment::Outcome {
    deployment::run("evolve", &door.args(rest))
}

fn temp(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ordo-evolve-cli-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn plan_row() -> serde_json::Value {
    json!({
        "from": "0.1.0", "to": "0.2.0", "digest": "sha256:abc", "stored": true,
        "options": "one-way",
        "receipt": {
            "changes": [{ "code": "C1", "class": "safe", "change": "add `task.due`" }],
            "forward": ["ALTER TABLE task ADD due"],
        },
        "readers": [{ "line": "listTasks reads task" }],
        "warnings": ["a field has no default"],
        "signIn": { "removed": ["password", "email"], "people": 2 },
        "prechecks": {
            "checked": ["default"],
            "issues": [{ "database": "default", "code": "C2", "what": "nulls in `task.title`",
                         "lines": ["2 row(s)"], "fix": "fill them" }],
            "preview": [{ "database": "default", "change": "task.due = 0",
                          "rows": ["r1 -> 0"], "hidden": "and 4 more" }],
            "freeze": [{ "database": "default", "change": "retype `task.n`",
                         "estimate": "~12s", "spaces": 2, "rows": 900 }],
        },
    })
}

#[test]
fn a_step_prints_its_digest_receipt_readers_warnings_signin_and_issues() {
    let door = serve(|_| row(plan_row()));
    let out = evolve(
        &door,
        &[
            "--from",
            "0.1.0",
            "--to",
            "0.2.0",
            "--places",
            "task.due=keep",
            "--fill",
            "task.due=0",
            "--approve-sign-in-removal",
            "2",
            "--one-way",
        ],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    let r = &out.report;
    assert!(
        r.starts_with("plan       0.1.0 to 0.2.0\ndigest     sha256:abc\nstored     yes\noptions    one-way\n"),
        "{r}"
    );
    assert!(r.contains("  C1 [safe] add `task.due`\n"), "{r}");
    assert!(r.contains("  forward: ALTER TABLE task ADD due\n"), "{r}");
    assert!(r.contains("READER     listTasks reads task\n"), "{r}");
    assert!(r.contains("WARNING    a field has no default\n"), "{r}");
    assert!(
        r.contains(
            "SIGN-IN    removes password, email; 2 person(s) left with no method (approved)\n"
        ),
        "{r}"
    );
    assert!(
        r.contains("prechecks  1 database(s) asked, 1 issue(s)\n"),
        "{r}"
    );
    assert!(
        r.contains("ISSUE      database `default`: C2 nulls in `task.title`\n"),
        "{r}"
    );
    assert!(r.contains("  fix      fill them\n"), "{r}");
    assert!(
        r.contains("PREVIEW    database `default`: task.due = 0\n"),
        "{r}"
    );
    assert!(r.contains("             and 4 more\n"), "{r}");
    assert!(!r.contains("ran        "), "no run was asked: {r}");
    let call = door.last();
    assert_eq!(call.method, "POST");
    assert_eq!(call.op(), ordo_host::deploy_ops::EVOLVE);
    assert_eq!(call.body["from"], "0.1.0");
    assert_eq!(call.body["places"], "task.due=keep");
    assert_eq!(call.body["fill"], "task.due=0");
    assert_eq!(call.body["oneWay"], true);
    assert_eq!(call.body["run"], false);
    assert_eq!(call.body["approveSignInRemoval"], "2");
}

#[test]
fn a_step_that_is_already_stored_with_no_signin_people_says_so() {
    let door = serve(|_| {
        row(json!({
            "digest": "sha256:abc", "stored": false,
            "signIn": { "removed": ["email"], "people": 0 },
        }))
    });
    let out = evolve(
        &door,
        &["--from", "0.1.0", "--to", "0.2.0", "--digest", "sha256:abc"],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    let r = &out.report;
    // The names asked for stand in when the door omits them.
    assert!(r.starts_with("plan       0.1.0 to 0.2.0\n"), "{r}");
    assert!(r.contains("stored     already stored\n"), "{r}");
    assert!(
        r.contains("SIGN-IN    removes email; 0 person(s) left with no method\n"),
        "{r}"
    );
    assert_eq!(door.last().body["expectDigest"], "sha256:abc");
}

#[test]
fn a_run_prints_what_it_did_to_the_database_and_each_backfill() {
    let door = serve(|_| {
        row(json!({
            "from": "0.1.0", "to": "0.2.0", "digest": "d", "stored": true,
            "ran": {
                "statements": 3,
                "backfills": [
                    { "entity": "task", "field": "due", "mapping": "0",
                      "progress": { "rowsDone": 10, "rowsTotal": 10, "state": "done" },
                      "verified": { "rows": 10, "spaces": ["a", "b"] }, "audit": "recorded" },
                    { "entity": "task", "field": "note", "mapping": "fn f",
                      "progress": { "rowsDone": 4, "rowsTotal": 9, "state": "running",
                                    "fallbackRows": [
                                        { "space": "a", "row": "r1", "class": "failed" }] } },
                    { "entity": "task", "field": "x", "mapping": "1",
                      "progress": { "rowsDone": 1, "rowsTotal": 1, "state": "done" },
                      "catchUp": "the copy" },
                    { "entity": "task", "field": "y", "mapping": "1",
                      "progress": { "rowsDone": 1, "rowsTotal": 1, "state": "done" },
                      "catchUp": "the switch", "heldMs": 120 },
                    { "entity": "task", "field": "z", "mapping": "1",
                      "progress": { "rowsDone": 1, "rowsTotal": 1, "state": "done" },
                      "catchUp": "the switch" },
                ],
                "ownSpace": { "space": "home", "version": "0.2.0" },
            },
        }))
    });
    let out = evolve(&door, &["--from", "0.1.0", "--to", "0.2.0", "--run"]);
    assert_eq!(out.code, 0, "{}", out.report);
    let r = &out.report;
    assert_eq!(door.last().body["run"], true);
    assert!(
        r.contains("ran        on the deployment's database: 3 statement(s)\n"),
        "{r}"
    );
    assert!(
        r.contains(
            "BACKFILL   task.due = 0: 10 of 10 row(s), done; verified 10 row(s) in 2 space(s), \
             recorded audit record\n"
        ),
        "{r}"
    );
    assert!(
        r.contains(
            "BACKFILL   task.note = fn f: 4 of 9 row(s), running; stopped at its budget, run \
             the step again to resume from its cursor; 1 row(s) took the fallback: a/r1 (failed)\n"
        ),
        "{r}"
    );
    assert!(
        r.contains("done; copied, verified at the catch-up after the switch\n"),
        "{r}"
    );
    assert!(
        r.contains("caught up at the switch, writes held 120 ms, verified at the catch-up"),
        "{r}"
    );
    assert!(
        r.contains("done; caught up, verified at the catch-up"),
        "{r}"
    );
    assert!(
        r.contains("own space  `home` now serves 0.2.0; activate 0.2.0 to move the rest\n"),
        "{r}"
    );

    let current = serve(|_| row(json!({ "digest": "d", "ran": { "current": true } })));
    let out = evolve(&current, &["--from", "0.1.0", "--to", "0.2.0", "--run"]);
    assert!(
        out.report
            .contains("ran        the deployment's database already records the step\n"),
        "{}",
        out.report
    );
}

#[test]
fn the_receipt_is_written_beside_the_sources_and_a_failed_write_is_said() {
    let dir = temp("receipt");
    let door = serve(|_| {
        let mut p = plan_row();
        p["from"] = json!("0.1.0/rc 1");
        row(p)
    });
    let out = evolve(
        &door,
        &[dir.to_str().unwrap(), "--from", "0.1.0", "--to", "0.2.0"],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    // The name is the step's, with anything unsafe made `_`.
    let path = dir.join("receipts").join("0.1.0_rc_1-to-0.2.0.json");
    assert!(
        out.report
            .contains(&format!("receipt    {}\n", path.display())),
        "{}",
        out.report
    );
    let text = std::fs::read_to_string(&path).expect("the receipt file");
    assert!(
        text.contains("sha256:abc") && text.contains("ALTER TABLE task ADD due"),
        "{text}"
    );

    // A source file names its folder.
    let file = dir.join("tasks.ordo");
    std::fs::write(&file, "x").unwrap();
    let out = evolve(
        &door,
        &[file.to_str().unwrap(), "--from", "0.1.0", "--to", "0.2.0"],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(
        out.report
            .contains(&format!("receipt    {}", path.display())),
        "{}",
        out.report
    );

    // A folder that cannot be made: the plan is stored, and the output says so.
    let blocked = dir.join("blocked");
    std::fs::write(&blocked, "a file").unwrap();
    let bad = format!("{}/sub", blocked.display());
    let out = evolve(&door, &[&bad, "--from", "0.1.0", "--to", "0.2.0"]);
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(
        out.report
            .contains("the plan is stored, and its receipt was not written: "),
        "{}",
        out.report
    );
    assert!(
        out.report.starts_with("plan       "),
        "the plan is still shown: {}",
        out.report
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn list_orphans_and_failures_print_what_the_door_listed() {
    let plans = serve(|_| {
        row(json!({ "plans": [
            { "from": "0.1.0", "to": "0.2.0", "digest": "d1", "actor": "ada", "at": 0,
              "options": "one-way" },
            { "from": "0.2.0", "to": "0.3.0", "digest": "d2", "actor": "bob", "at": 0,
              "options": "" },
        ]}))
    });
    let out = evolve(&plans, &["--list", "--from", "0.1.0"]);
    assert_eq!(out.code, 0, "{}", out.report);
    let at = ordo_host::versions::utc_minute(0);
    assert_eq!(
        out.report,
        format!(
            "0.1.0 to 0.2.0  d1  by ada at {at}  options one-way\n\
             0.2.0 to 0.3.0  d2  by bob at {at}\n"
        )
    );
    let call = plans.last();
    assert_eq!(call.method, "GET");
    assert_eq!(
        call.path,
        format!("/op/{}?from=0.1.0", ordo_host::deploy_ops::PLANS)
    );
    let none = serve(|_| row(json!({ "plans": [] })));
    assert_eq!(
        evolve(&none, &["--list"]).report,
        "no stored plans. Render one with `ordo evolve --from <version> --to <version>`\n"
    );

    let orphans = serve(|_| {
        row(json!({ "databases": [
            { "database": "default", "orphans": [
                { "name": "task.old", "to": "0.2.0", "orphanedAt": 0, "dropAfter": 0,
                  "due": true, "sealed": true },
                { "name": "task.older", "to": "0.2.0", "orphanedAt": 0, "dropAfter": null },
                { "name": "task.gone", "prunedAt": 0, "prunedBy": "ada" },
            ]},
            { "database": "acme", "error": "no connection" },
        ]}))
    });
    let out = evolve(&orphans, &["--orphans"]);
    assert_eq!(out.code, 0, "{}", out.report);
    let r = &out.report;
    assert!(
        r.contains(&format!(
            "ORPHAN     task.old  database `default`  left by 0.2.0  since {at}  drop date {at} (due)  sealed\n"
        )),
        "{r}"
    );
    assert!(
        r.contains(&format!(
            "ORPHAN     task.older  database `default`  left by 0.2.0  since {at}  drop date -\n"
        )),
        "{r}"
    );
    assert!(
        r.contains(&format!(
            "PRUNED     task.gone  database `default`  at {at} by ada\n"
        )),
        "{r}"
    );
    assert!(
        r.contains("database `acme`: not read: no connection\n"),
        "{r}"
    );
    let clean = serve(|_| row(json!({ "databases": [] })));
    assert_eq!(
        evolve(&clean, &["--orphans"]).report,
        "no orphans: no version left a field or an entity behind\n"
    );

    let failures = serve(|_| {
        row(
            json!({ "database": "default", "listed": 1, "fallbacks": 1, "rows": [
                { "outcome": "failed", "entity": "task", "field": "note", "space": "a",
                  "row": "r1", "class": "fn_error", "attempts": 3, "reason": "timed out" },
            ]}),
        )
    });
    let out = evolve(&failures, &["--failures", "--tenant", "acme"]);
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(
        out.report.starts_with(
            "BACKFILL LIST, database `default`: 1 listed, 1 took the fallback\n  \
             failed   task.note  tenant a  row r1  fn_error  (3 run(s)): timed out\n"
        ),
        "{}",
        out.report
    );
    assert!(
        out.report.ends_with(
            "Fix those rows or the function, then run the step again: it retries only the \
             listed rows and any still empty.\n"
        ),
        "{}",
        out.report
    );
    assert_eq!(
        failures.last().path,
        format!("/op/{}?tenant=acme", ordo_host::deploy_ops::FAILURES)
    );
    let empty = serve(|_| row(json!({ "rows": [] })));
    assert_eq!(
        evolve(&empty, &["--failures"]).report,
        "no backfill rows listed in database `default`\n"
    );
}

#[test]
fn a_prune_shows_what_it_would_remove_and_removes_only_when_confirmed() {
    let would = json!({
        "name": "task.old", "pruned": false, "environment": "dev",
        "databases": [{ "database": "default", "rows": 12 }],
        "notRead": [{ "database": "acme", "why": "closed" }],
        "readers": ["listTasks"],
        "confirm": "ordo evolve --prune task.old --confirm task.old",
    });
    // Confirmed in the same command: one call prunes, and prints PRUNED.
    let done = {
        let mut d = would.clone();
        d["pruned"] = json!(true);
        d
    };
    let door = serve(move |_| row(done.clone()));
    let out = evolve(
        &door,
        &[
            "--prune",
            "task.old",
            "--confirm",
            "task.old",
            "--confirm-deployment",
            "prod",
        ],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    let r = &out.report;
    assert!(
        r.contains("PRUNED       task.old  database `default`  12 row(s) hold a value\n"),
        "{r}"
    );
    assert!(r.contains("not read   database `acme`: closed\n"), "{r}");
    assert!(
        r.contains("READER     listTasks reads this table; it loses the column\n"),
        "{r}"
    );
    assert!(
        r.contains(
            "pruned     task.old: removed, with what was written to it; a tombstone is kept\n"
        ),
        "{r}"
    );
    let call = door.last();
    assert_eq!(call.op(), ordo_host::deploy_ops::PRUNE);
    assert_eq!(call.body["confirm"], "task.old");
    assert_eq!(call.body["confirmDeployment"], "prod");
    assert_eq!(door.seen().len(), 1);

    // The door says it would prune (the confirmation did not match): the
    // command asks again with the confirmation it holds, and prints both.
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let would2 = would.clone();
    let door = serve(move |_| {
        let mut r = would2.clone();
        if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
            r["pruned"] = json!(true);
        }
        row(r)
    });
    let out = evolve(&door, &["--prune", "task.old", "--confirm", "task.old"]);
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(
        out.report.contains("WOULD PRUNE  task.old"),
        "{}",
        out.report
    );
    assert!(
        out.report.contains("PRUNED       task.old"),
        "{}",
        out.report
    );
    assert_eq!(door.seen().len(), 2);

    // Without --confirm and with no terminal to ask on, nothing is pruned
    // and the command to ask again is printed. (Skipped on a terminal: the
    // command would wait for a typed answer.)
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        let door = serve(move |_| row(would.clone()));
        let out = evolve(&door, &["--prune", "task.old"]);
        assert_eq!(out.code, 0, "{}", out.report);
        assert!(
            out.report.ends_with(
                "nothing was pruned. To prune it, ask again: \
                 ordo evolve --prune task.old --confirm task.old\n"
            ),
            "{}",
            out.report
        );
        assert_eq!(
            door.seen().len(),
            1,
            "the one call that showed what would go"
        );
    }

    let refused = serve(|_| refusal(409, "conflict", "prune is off in production"));
    let out = evolve(&refused, &["--prune", "task.old", "--confirm", "task.old"]);
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(
        out.report
            .contains("REFUSED  [conflict] prune is off in production"),
        "{}",
        out.report
    );
}

#[test]
fn replay_prints_each_step_the_pin_and_the_phase_of_a_move() {
    let door = serve(|_| {
        row(json!({
            "from": "0.1.0", "to": "0.3.0",
            "steps": [
                { "from": "0.1.0", "to": "0.2.0", "digest": "d1", "statements": 2,
                  "backfills": [{ "entity": "task", "field": "due", "mapping": "0",
                      "progress": { "rowsDone": 1, "rowsTotal": 1, "state": "done" },
                      "catchUp": "the copy" }] },
                { "from": "0.2.0", "to": "0.3.0", "digest": "d2", "statements": 1 },
            ],
            "pinned": { "from": "0.1.0", "to": "0.3.0" },
            "move": { "phase": "soaking", "from": "0.2.0", "to": "0.3.0", "soakUntil": 0 },
        }))
    });
    let out = evolve(
        &door,
        &[
            "--tenant",
            "acme",
            "--to",
            "0.3.0",
            "--budget",
            "2",
            "--chunk-rows",
            "50",
            "--soak",
            "1d",
        ],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    let r = &out.report;
    assert!(
        r.starts_with(
            "tenant     acme\nreplayed   0.1.0 to 0.3.0, 2 step(s)\n  0.1.0 to 0.2.0  d1  2 statement(s)\n  0.2.0 to 0.3.0  d2  1 statement(s)\n"
        ),
        "{r}"
    );
    assert!(r.contains("BACKFILL   task.due = 0"), "{r}");
    assert!(r.contains("pinned     0.3.0 (was 0.1.0)\n"), "{r}");
    assert!(r.contains("move       0.2.0 to 0.3.0: soaking\n"), "{r}");
    let at = ordo_host::versions::utc_minute(0);
    assert!(
        r.contains(&format!(
            "soak       until {at}; every write keeps 0.2.0's shape too. `--revert` goes back \
             with every write kept, `--close-soak` ends it now\n"
        )),
        "{r}"
    );
    let call = door.last();
    assert_eq!(call.op(), ordo_host::deploy_ops::REPLAY);
    assert_eq!(call.body["tenant"], "acme");
    assert_eq!(call.body["to"], "0.3.0");
    assert_eq!(call.body["budget"], "2");
    assert_eq!(call.body["chunkRows"], "50");
    assert_eq!(call.body["soak"], "1d");
}

#[test]
fn replay_says_when_the_pin_waits_for_a_backfill_or_a_soak_runs_again() {
    let backfilling = serve(|_| {
        row(json!({
            "steps": [], "pinned": null,
            "move": { "phase": "backfilling", "from": "0.1.0", "to": "0.2.0" },
        }))
    });
    let out = evolve(&backfilling, &["--tenant", "acme"]);
    // A move in progress carries its own words; no "not yet" line beside them.
    assert!(!out.report.contains("not yet"), "{}", out.report);
    assert!(
        out.report
            .contains("move       0.1.0 to 0.2.0: backfilling\n           every write keeps both shapes; run again to resume the backfill\n"),
        "{}",
        out.report
    );

    let plain = serve(|_| row(json!({ "steps": [], "pinned": null })));
    let out = evolve(&plain, &["--tenant", "acme"]);
    assert!(out.report.contains("pinned     not yet"), "{}", out.report);

    // Stopped after amounts were converted: the tenant is pinned part way,
    // and the door's words for it are printed.
    let part_way = serve(|_| {
        row(json!({
            "from": "0.1.0", "to": "0.3.0", "steps": [],
            "pinned": { "from": "0.1.0", "to": "0.2.0" },
            "note": "run `ordo evolve --tenant acme --to 0.3.0` to go on",
        }))
    });
    let out = evolve(&part_way, &["--tenant", "acme"]);
    assert!(
        out.report
            .contains("pinned     0.2.0 for now (was 0.1.0): a backfill is still running"),
        "{}",
        out.report
    );
    assert!(
        out.report
            .contains("note       run `ordo evolve --tenant acme --to 0.3.0` to go on\n"),
        "{}",
        out.report
    );

    let gated = serve(|_| {
        row(json!({
            "steps": [], "pinned": { "to": "0.2.0" },
            "move": { "phase": "gated", "from": "0.1.0", "to": "0.2.0" },
        }))
    });
    let out = evolve(&gated, &["--tenant", "acme"]);
    assert!(
        out.report.contains("pinned     0.2.0 (was none)\n"),
        "{}",
        out.report
    );
    assert!(
        out.report
            .contains("serving 0.1.0, both shapes current; `--tenant <id>` switches it again\n"),
        "{}",
        out.report
    );

    // A move in its soak, run again: nothing moved, so no pin line at all.
    let again = serve(|_| {
        row(json!({
            "steps": [], "pinned": null,
            "move": { "phase": "soaking", "from": "0.1.0", "to": "0.2.0" },
        }))
    });
    let out = evolve(&again, &["--tenant", "acme"]);
    assert!(!out.report.contains("pinned"), "{}", out.report);
}

#[test]
fn revert_and_close_soak_print_the_pin_and_the_closed_phase() {
    let door = serve(|c| {
        if c.op() == ordo_host::deploy_ops::REVERT_SOAK {
            row(json!({
                "pinned": { "from": "0.2.0", "to": "0.1.0" },
                "phase": "gated", "from": "0.1.0", "to": "0.2.0",
            }))
        } else {
            row(json!({
                "phase": "closed", "from": "0.1.0", "to": "0.2.0",
                "orphaned": ["task.old", "task.older"],
            }))
        }
    });
    let out = evolve(&door, &["--tenant", "acme", "--revert"]);
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(
        out.report.starts_with(
            "tenant     acme\npinned     0.1.0 (was 0.2.0)\nmove       0.1.0 to 0.2.0: gated\n"
        ),
        "{}",
        out.report
    );
    assert_eq!(door.last().op(), ordo_host::deploy_ops::REVERT_SOAK);
    let out = evolve(&door, &["--tenant", "acme", "--close-soak"]);
    assert!(
        out.report
            .contains("closed     the soak is over; orphaned: task.old, task.older\n"),
        "{}",
        out.report
    );
    assert_eq!(door.last().op(), ordo_host::deploy_ops::CLOSE_SOAK);
    let none = serve(|_| row(json!({ "phase": "closed" })));
    let out = evolve(&none, &["--tenant", "acme", "--close-soak"]);
    assert!(
        out.report.contains("closed     the soak is over\n"),
        "{}",
        out.report
    );
}

#[test]
fn more_refusals_before_anything_is_sent_name_the_fix() {
    let door = serve(|_| row(json!({})));
    let cases: &[(&[&str], &str)] = &[
        (&["--tenant"], "name one tenant: `--tenant <id>`"),
        (
            &["--tenant", "acme", "--revert", "--close-soak"],
            "`--revert` and `--close-soak` are two acts: name one",
        ),
        (
            &["a", "b", "--from", "0.1.0", "--to", "0.2.0"],
            "one source directory at most",
        ),
    ];
    for (rest, expect) in cases {
        let out = evolve(&door, rest);
        assert_eq!(out.code, 2, "{rest:?}: {}", out.report);
        assert!(out.report.contains(expect), "{rest:?}: {}", out.report);
    }
    assert!(door.seen().is_empty(), "{:?}", door.seen());

    let refused = serve(|_| refusal(409, "conflict", "the step has errors"));
    for rest in [
        &["--from", "0.1.0", "--to", "0.2.0"][..],
        &["--list"][..],
        &["--orphans"][..],
        &["--failures"][..],
        &["--tenant", "acme"][..],
        &["--tenant", "acme", "--revert"][..],
    ] {
        let out = evolve(&refused, rest);
        assert_eq!(out.code, 1, "{rest:?}: {}", out.report);
        assert!(
            out.report
                .contains("REFUSED  [conflict] the step has errors"),
            "{rest:?}: {}",
            out.report
        );
    }
}

#[test]
fn a_step_prints_how_long_each_database_will_freeze_writes() {
    let door = serve(|_| row(plan_row()));
    let out = evolve(&door, &["--from", "0.1.0", "--to", "0.2.0"]);
    assert!(
        out.report.contains(
            "freeze     database `default`: retype `task.n`: ~12s over 2 space(s), 900 row(s)\n"
        ),
        "{}",
        out.report
    );
    assert!(out.report.contains("it is a floor"), "{}", out.report);
}

#[test]
fn a_plan_prints_how_long_each_change_will_freeze_writes() {
    let door = serve(|_| {
        row(json!({
            "version": "0.2.0", "serving": "0.1.0", "would": { "state": "held" },
            "changes": [{
                "class": "B", "code": "B1", "change": "retype `task.n`", "refused": [],
                "freeze": { "estimate": "~2m 5s", "spaces": 1, "rows": 40 },
            }],
        }))
    });
    let dir = temp("plan-freeze");
    let path = dir.join("p.ordo");
    std::fs::write(&path, "entity task {\n  n: int\n}\n").unwrap();
    let out = deployment::run("plan", &door.args(&[path.to_str().unwrap()]));
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(
        out.report
            .contains("      freeze   ~2m 5s over 1 space(s), 40 row(s)\n"),
        "{}",
        out.report
    );
}
