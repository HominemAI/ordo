//! `ordo tenant-builds` against a door that answers what the test says
//! (`support::fake_door`). What these pin:
//!
//! - each subcommand sends its own op with the parameters the words gave,
//!   a read as a `GET` and a change as a `POST`;
//! - each subcommand prints the door's answer in the words a person reads;
//! - each refusal made before anything is sent says what to type, and a
//!   door's refusal is printed with its class and its message.
//!
//! A regression looks like a subcommand that sends the wrong op or drops a
//! parameter, or an answer printed with a field missing.

mod support;
use serde_json::json;
use support::deployment;
use support::fake_door::{refusal, row, serve};

fn run(args: &[String]) -> deployment::Outcome {
    deployment::run("tenant-builds", args)
}

#[test]
fn list_prints_each_build_with_its_tenants_and_says_when_there_are_none() {
    let door = serve(|_| {
        row(json!({ "builds": [{
            "name": "beta", "version": "0.2.0", "ordinal": 4,
            "setBy": "ada", "setAt": 0, "reason": "try the new tasks",
            "tenants": [{ "tenant": "acme" }, { "tenant": "globex" }],
        }, {
            "name": "empty", "version": "0.1.0",
            "setBy": "ada", "setAt": 0, "reason": "spare",
            "tenants": [],
        }]}))
    });
    let out = run(&door.args(&["list"]));
    assert_eq!(out.code, 0, "{}", out.report);
    let at = ordo_host::versions::utc_minute(0);
    assert!(
        out.report.contains(&format!(
            "build      beta  #4 · 0.2.0  2 tenant(s)  set by ada at {at}: try the new tasks\n"
        )),
        "{}",
        out.report
    );
    assert!(out.report.contains("  tenant   acme\n"), "{}", out.report);
    assert!(out.report.contains("  tenant   globex\n"), "{}", out.report);
    // No ordinal: the bare version.
    assert!(
        out.report.contains("build      empty  0.1.0  0 tenant(s)"),
        "{}",
        out.report
    );
    let call = door.last();
    assert_eq!(call.method, "GET");
    assert_eq!(call.op(), ordo_host::tenant_builds::BUILDS);

    let none = serve(|_| row(json!({ "builds": [] })));
    let out = run(&none.args(&["list"]));
    assert_eq!(out.code, 0, "{}", out.report);
    assert_eq!(
        out.report,
        "no tenant builds; every tenant follows the active version\n"
    );
}

#[test]
fn set_sends_the_name_version_and_reason_and_prints_who_moved() {
    let door = serve(|_| {
        row(json!({
            "build": "beta", "version": "0.2.0", "ordinal": 2,
            "tenants": ["acme", "globex"],
        }))
    });
    let out = run(&door.args(&["set", "beta", "0.2.0", "--reason", "try it"]));
    assert_eq!(out.code, 0, "{}", out.report);
    assert_eq!(
        out.report,
        "build      beta serves #2 · 0.2.0\nmoved      2 tenant(s): acme, globex\n"
    );
    let call = door.last();
    assert_eq!(call.method, "POST");
    assert_eq!(call.op(), ordo_host::tenant_builds::SET_BUILD);
    assert_eq!(call.body["name"], "beta");
    assert_eq!(call.body["version"], "0.2.0");
    assert_eq!(call.body["reason"], "try it");

    let empty = serve(|_| row(json!({ "build": "beta", "version": "0.2.0", "tenants": [] })));
    let out = run(&empty.args(&["set", "beta", "0.2.0", "--reason", "new"]));
    assert_eq!(
        out.report,
        "build      beta serves 0.2.0\nmoved      0 tenant(s)\n"
    );
}

#[test]
fn join_leave_and_remove_send_their_ops_and_print_the_result() {
    let door = serve(|c| {
        if c.op() == ordo_host::tenant_builds::JOIN_BUILD {
            row(json!({ "build": "beta", "version": "0.2.0", "tenants": ["acme"] }))
        } else if c.op() == ordo_host::tenant_builds::LEAVE_BUILD {
            row(json!({
                "build": "beta", "version": "0.3.0", "ordinal": 3, "tenants": ["acme"],
            }))
        } else {
            row(json!({ "build": "beta", "version": "0.2.0" }))
        }
    });
    let out = run(&door.args(&["join", "beta", "acme"]));
    assert_eq!(out.code, 0, "{}", out.report);
    assert_eq!(out.report, "joined     acme to build beta on 0.2.0\n");
    let call = door.last();
    assert_eq!(call.op(), ordo_host::tenant_builds::JOIN_BUILD);
    assert_eq!(call.body["name"], "beta");
    assert_eq!(call.body["tenant"], "acme");

    let out = run(&door.args(&["leave", "acme"]));
    assert_eq!(
        out.report,
        "left       acme out of build beta, now on #3 · 0.3.0 (the active version)\n"
    );
    let call = door.last();
    assert_eq!(call.op(), ordo_host::tenant_builds::LEAVE_BUILD);
    assert_eq!(call.body["tenant"], "acme");

    let out = run(&door.args(&["remove", "beta", "--reason", "done"]));
    assert_eq!(out.report, "removed    build beta (it served 0.2.0)\n");
    let call = door.last();
    assert_eq!(call.op(), ordo_host::tenant_builds::REMOVE_BUILD);
    assert_eq!(call.body["name"], "beta");
    assert_eq!(call.body["reason"], "done");
}

#[test]
fn refusals_before_anything_is_sent_say_what_to_type() {
    let door = serve(|_| row(json!({})));
    let cases: &[(&[&str], &str)] = &[
        (&[], "ordo tenant-builds list"),
        (&["list", "extra"], "takes nothing more"),
        (&["set", "beta"], "ordo tenant-builds set <name> <version>"),
        (&["set", "beta", "0.2.0"], "a change says why: `--reason"),
        (&["join", "beta"], "ordo tenant-builds join <name> <tenant>"),
        (&["leave"], "ordo tenant-builds leave <tenant>"),
        (&["remove", "beta"], "a change says why: `--reason"),
        (&["remove"], "ordo tenant-builds remove <name>"),
        (
            &["frobnicate"],
            "unknown `ordo tenant-builds` subcommand `frobnicate`",
        ),
        (&["list", "--bogus", "x"], "--bogus"),
    ];
    for (rest, expect) in cases {
        let out = run(&door.args(rest));
        assert_eq!(out.code, 2, "{rest:?}: {}", out.report);
        assert!(out.report.contains(expect), "{rest:?}: {}", out.report);
    }
    assert!(
        door.seen().is_empty(),
        "nothing is sent for a refused command: {:?}",
        door.seen()
    );
}

#[test]
fn a_door_refusal_is_printed_with_its_class_and_a_missing_host_is_named() {
    let door = serve(|_| {
        refusal(
            409,
            "conflict",
            "build `beta` still holds 2 tenants; leave them first",
        )
    });
    let out = run(&door.args(&["remove", "beta", "--reason", "x"]));
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(
        out.report
            .contains("REFUSED  [conflict] build `beta` still holds 2 tenants"),
        "{}",
        out.report
    );

    // A door that says presence is needed: the next step is named.
    let door = serve(|_| refusal(403, "access_denied", "not yours"));
    let out = run(&door.args(&["list"]));
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(out.report.contains("next: "), "{}", out.report);
}
