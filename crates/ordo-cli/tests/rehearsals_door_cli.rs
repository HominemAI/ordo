//! `ordo rehearsals` and the rendering of `ordo clones` against a door that
//! answers what the test says (`support::fake_door`). What these pin:
//!
//! - `rehearse`, `accept`, `break-glass` and `list` send their op with the
//!   step and the words given, and print the signed digest, the key, the
//!   warnings and the window in the words a person reads;
//! - each refusal made before anything is sent says what to type;
//! - `clones` prints the key, the sink, the settings, a clone made and the
//!   clones listed, and a clone from an environment the deployment holds no
//!   identity handle for is refused naming the command that records it.
//!
//! A regression looks like an accepted rehearsal printed without the key
//! that signed it, or a break-glass without its window.

mod support;
use serde_json::json;
use support::deployment;
use support::fake_door::{refusal, row, serve, FakeDoor};

fn rehearsals(door: &FakeDoor, rest: &[&str]) -> deployment::Outcome {
    deployment::run("rehearsals", &door.args(rest))
}

fn clones(door: &FakeDoor, rest: &[&str]) -> deployment::Outcome {
    deployment::run("clones", &door.args(rest))
}

#[test]
fn rehearse_sends_the_step_and_the_clones_and_prints_the_attestation() {
    let door = serve(|_| {
        row(json!({ "rehearsal": { "attestation": {
            "from": "0.1.0", "to": "0.2.0", "digest": "sha256:d", "env": "staging",
            "key": "k1", "release": "0.5.1", "clones": ["c1", "c2"],
            "notReproducible": [{ "entity": "task", "field": "note", "function": "fillNote" }],
        }}}))
    });
    let out = rehearsals(
        &door,
        &[
            "rehearse",
            "--from",
            "0.1.0",
            "--to",
            "0.2.0",
            "--clone",
            "c1,c2",
            "--reason",
            "before friday",
        ],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    assert_eq!(
        out.report,
        "rehearsed   0.1.0 to 0.2.0 on 2 clone(s), green\ndigest      sha256:d\n\
         signed by   staging (key k1)\nrelease     0.5.1\n\
         not reproducible  task.note by function fillNote: it declares secrets or hosts\n\
         Accept it on production: `ordo rehearsals accept --from 0.1.0 --to 0.2.0`\n"
    );
    let call = door.last();
    assert_eq!(call.method, "POST");
    assert_eq!(call.op(), ordo_host::rehearsals::REHEARSE);
    assert_eq!(call.body["from"], "0.1.0");
    assert_eq!(call.body["to"], "0.2.0");
    assert_eq!(call.body["tenants"], "c1,c2");
    assert_eq!(call.body["reason"], "before friday");
}

#[test]
fn accept_prints_who_signed_and_what_was_recorded() {
    let door = serve(|_| {
        row(json!({
            "from": "0.1.0", "to": "0.2.0", "env": "staging", "digest": "sha256:d",
            "key": "k1", "keyRecorded": true, "planStored": false,
            "warnings": ["staging ran release 0.5.0"],
        }))
    });
    let out = rehearsals(
        &door,
        &[
            "accept",
            "--from",
            "0.1.0",
            "--to",
            "0.2.0",
            "--from-token",
            "tok",
            "--trust-key",
            "k1",
        ],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    assert_eq!(
        out.report,
        "accepted    0.1.0 to 0.2.0, rehearsed on staging\ndigest      sha256:d\n\
         key         k1 (recorded)\nplan        already stored here\n\
         warning     staging ran release 0.5.0\n"
    );
    let call = door.last();
    assert_eq!(call.op(), ordo_host::rehearsals::ACCEPT);
    assert_eq!(call.body["fromToken"], "tok");
    assert_eq!(call.body["trustKey"], "k1");

    let fresh = serve(|_| {
        row(json!({
            "from": "0.1.0", "to": "0.2.0", "env": "staging", "digest": "d",
            "key": "k1", "keyRecorded": false, "planStored": true,
        }))
    });
    let out = rehearsals(
        &fresh,
        &[
            "accept",
            "--from",
            "0.1.0",
            "--to",
            "0.2.0",
            "--from-token",
            "t",
        ],
    );
    assert!(
        out.report
            .contains("key         k1\nplan        stored here\n"),
        "{}",
        out.report
    );
}

#[test]
fn accept_without_a_token_asks_for_the_identity_handle_of_staging() {
    // The deployment records no door for staging: no token can be asked of
    // the sign-in, and the refusal names both ways out.
    let door = serve(|_| row(json!({})));
    let out = rehearsals(&door, &["accept", "--from", "0.1.0", "--to", "0.2.0"]);
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(
        out.report.starts_with(
            "REFUSED  the clone is read from `staging` as you, and this deployment records no \
             identity handle for `staging`"
        ),
        "{}",
        out.report
    );
    assert!(
        out.report.contains("ordo environments door staging"),
        "{}",
        out.report
    );
    assert!(out.report.contains("`--from-token <t>`"), "{}", out.report);
    // Only the environments read was sent.
    assert_eq!(door.seen().len(), 1);
    assert_eq!(door.last().op(), ordo_host::deploy_ops::ENVIRONMENTS);
}

#[test]
fn break_glass_prints_the_window_and_list_prints_each_record() {
    let door = serve(|c| {
        if c.op() == ordo_host::rehearsals::BREAK_GLASS {
            row(json!({
                "from": "0.1.0", "to": "0.2.0", "env": "staging", "digest": "d",
                "stagingSaid": "connection refused", "reason": "outage", "until": 1234,
            }))
        } else {
            row(json!({
                "env": "production", "key": null,
                "rehearsals": [{ "attestation": {
                    "from": "0.1.0", "to": "0.2.0", "digest": "d1", "clones": ["a"],
                    "actor": "ada", "at": 99 }}],
                "accepted": [{ "from": "0.1.0", "to": "0.2.0", "digest": "d1",
                               "env": "staging", "actor": "bob" }],
                "brokenGlass": [
                    { "from": "0.2.0", "to": "0.3.0", "digest": "d2", "actor": "ada",
                      "until": 5, "active": true, "reason": "outage" },
                    { "from": "0.3.0", "to": "0.4.0", "digest": "d3", "actor": "ada",
                      "until": 6, "active": false, "reason": "again" },
                ],
            }))
        }
    });
    let out = rehearsals(
        &door,
        &[
            "break-glass",
            "--from",
            "0.1.0",
            "--to",
            "0.2.0",
            "--reason",
            "outage",
        ],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    assert_eq!(
        out.report,
        "broke glass 0.1.0 to 0.2.0: staging is down\ndigest      d\n\
         staging     connection refused\nreason      outage\nuntil       1234 (1 hour)\n\
         The step's stored plan runs here until then, without a rehearsal. \
         The deployment's stream marks it.\n"
    );
    assert_eq!(door.last().body["reason"], "outage");

    let out = rehearsals(&door, &["list", "--from", "0.1.0"]);
    assert_eq!(out.code, 0, "{}", out.report);
    assert_eq!(
        out.report,
        "environment production\nsigning key none yet\nSIGNED\n\
         \x20 0.1.0 to 0.2.0  d1  1 clone(s)  by ada  at 99\n\
         ACCEPTED\n  0.1.0 to 0.2.0  d1  from staging  by bob\n\
         BREAK-GLASS\n\
         \x20 0.2.0 to 0.3.0  d2  by ada  until 5 (active)  reason: outage\n\
         \x20 0.3.0 to 0.4.0  d3  by ada  until 6 (ended)  reason: again\n"
    );
    let call = door.last();
    assert_eq!(call.method, "GET");
    assert_eq!(
        call.path,
        format!("/op/{}?from=0.1.0", ordo_host::rehearsals::REHEARSALS)
    );
}

#[test]
fn rehearsals_refusals_before_anything_is_sent_say_what_to_type() {
    let door = serve(|_| row(json!({})));
    let cases: &[(&[&str], &str)] = &[
        (&[], "ordo rehearsals rehearse --from <v> --to <v>"),
        (
            &["frobnicate"],
            "unknown `ordo rehearsals` subcommand `frobnicate`",
        ),
        (
            &["rehearse", "--to", "0.2.0"],
            "`--from <version> --to <version>` name the step",
        ),
        (
            &["rehearse", "--from", "0.1.0", "--to", "0.2.0"],
            "`--clone <clone>` names the clones to rehearse on; `ordo clones list` names them",
        ),
        (
            &[
                "rehearse", "--from", "0.1.0", "--to", "0.2.0", "--clone", "c",
            ],
            "`--reason \"<text>\"` says why, and is kept with the rehearsal",
        ),
        (
            &["break-glass", "--from", "0.1.0", "--to", "0.2.0"],
            "says why staging is passed by",
        ),
        (&["break-glass", "--from", "0.1.0"], "name the step"),
        (&["accept", "--from", "0.1.0"], "name the step"),
        (&["list", "extra"], "ordo rehearsals list"),
        (&["list", "--bogus", "x"], "--bogus"),
    ];
    for (rest, expect) in cases {
        let out = rehearsals(&door, rest);
        assert_eq!(out.code, 2, "{rest:?}: {}", out.report);
        assert!(out.report.contains(expect), "{rest:?}: {}", out.report);
    }
    assert!(door.seen().is_empty(), "{:?}", door.seen());

    let refused = serve(|_| refusal(409, "conflict", "staging holds no rehearsal of that step"));
    let out = rehearsals(
        &refused,
        &[
            "accept",
            "--from",
            "0.1.0",
            "--to",
            "0.2.0",
            "--from-token",
            "t",
        ],
    );
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(
        out.report
            .contains("REFUSED  [conflict] staging holds no rehearsal of that step"),
        "{}",
        out.report
    );
}

// ── clones: what each answer prints ─────────────────────────────────────

#[test]
fn clones_print_the_key_the_sink_the_settings_and_the_list() {
    let door = serve(|c| match c.op() {
        o if o == ordo_host::clones::CLONE_KEY => {
            row(json!({ "key": "abc123", "env": "production" }))
        }
        o if o == ordo_host::clones::SINKS => row(json!({ "entries": [
            { "at": 7, "space": "spc_a", "kind": "mail", "target": "x@example.com",
              "summary": "welcome", "bytes": 120 }] })),
        o if o == ordo_host::clones::SET_CLONE_KEY => row(json!({ "env": "staging" })),
        o if o == ordo_host::clones::SET_CLONE_SETTING => {
            row(json!({ "mask": "notes.title", "readers": ["ada", "bob"] }))
        }
        _ => row(json!({
            "mask": "notes.title", "readers": [], "sinks": "off",
            "clones": [{ "space": "spc_c", "name": "acme-copy", "fromEnv": "production",
                         "fromTenant": "acme", "version": "0.2.0", "actor": "ada",
                         "reason": "rehearse" }],
        })),
    });
    let out = clones(&door, &["key"]);
    assert_eq!(
        out.report,
        "clone key   abc123\nenvironment production\nRecord it on the deployment clones come \
         from: `ordo clones set-key production abc123 --reason \"...\"`\n"
    );

    let out = clones(&door, &["sink", "spc_a", "--limit", "5"]);
    assert_eq!(out.code, 0, "{}", out.report);
    assert_eq!(
        out.report,
        "SINK  what staging would have sent, newest first\n  \
         7  spc_a  mail  to x@example.com  \"welcome\"  120 bytes\n"
    );
    let call = door.last();
    assert_eq!(call.method, "GET");
    assert_eq!(
        call.path,
        format!("/op/{}?limit=5&tenant=spc_a", ordo_host::clones::SINKS)
    );
    let empty = serve(|_| row(json!({ "entries": [] })));
    assert_eq!(
        clones(&empty, &["sink"]).report,
        "SINK  empty: nothing in staging has sent anything\n"
    );

    let out = clones(&door, &["set-key", "staging", "abc123", "--reason", "pair"]);
    assert_eq!(out.report, "recorded    the clone key of staging\n");
    assert_eq!(door.last().body["env"], "staging");
    assert_eq!(door.last().body["key"], "abc123");

    let out = clones(&door, &["set", "readers", "ada,bob", "--reason", "support"]);
    assert_eq!(
        out.report,
        "clone.mask notes.title\nclone.readers ada, bob\n"
    );
    let call = door.last();
    assert_eq!(call.body["setting"], "clone.readers");
    assert_eq!(call.body["value"], "ada,bob");
    // A setting name that is neither is sent as typed, for the door to refuse.
    clones(&door, &["set", "other.thing", "x", "--reason", "r"]);
    assert_eq!(door.last().body["setting"], "other.thing");

    let out = clones(&door, &["list"]);
    assert_eq!(
        out.report,
        "clone.mask notes.title\nclone.readers none\nclone.sinks off\nCLONES\n  \
         spc_c  acme-copy  from production acme on 0.2.0  by ada  \"rehearse\"\n"
    );
}

#[test]
fn a_clone_prints_where_it_landed_and_what_did_not_come() {
    let door = serve(|_| {
        row(json!({
            "clone": { "fromTenant": "acme", "fromEnv": "production", "name": "acme-copy",
                       "space": "spc_c", "version": "0.2.0", "rows": 40,
                       "opensAs": "acme-admin" },
            "report": { "masked": ["notes.title", "notes.body"] },
            "arrived": "0.2.0",
            "notCloned": ["ledger", "audit"],
        }))
    });
    let out = clones(
        &door,
        &[
            "clone",
            "acme",
            "--from-token",
            "tok",
            "--name",
            "acme-copy",
            "--reason",
            "rehearse",
        ],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    assert_eq!(
        out.report,
        "cloned      acme from production into acme-copy (spc_c)\nversion     0.2.0\n\
         rows        40, 2 field(s) masked\nopens as    acme-admin for a staging admin\n\
         arrived     0.2.0 came down with the clone, through the promotion gate: stored, \
         not activated\n\
         not cloned  ledger, audit (foreign tables: staging needs its own copy and peer)\n"
    );
    let call = door.last();
    assert_eq!(call.op(), ordo_host::clones::CLONE_IN);
    assert_eq!(call.body["tenant"], "acme");
    assert_eq!(call.body["fromToken"], "tok");
    assert_eq!(call.body["name"], "acme-copy");
    assert_eq!(call.body["from"], ordo_host::environments::DEFAULT_OWN);

    // No handle recorded and no token given: the refusal names both fixes.
    let none = serve(|_| row(json!({})));
    let out = clones(&none, &["clone", "acme", "--reason", "x"]);
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(
        out.report.contains("records no identity handle for"),
        "{}",
        out.report
    );
    assert!(out.report.contains("--from-token <t>"), "{}", out.report);
}

#[test]
fn clones_refusals_before_anything_is_sent_say_what_to_type() {
    let door = serve(|_| row(json!({})));
    let cases: &[(&[&str], &str)] = &[
        (&[], "ordo clones key"),
        (
            &["frobnicate"],
            "unknown `ordo clones` subcommand `frobnicate`",
        ),
        (
            &["sink", "--limit", "many"],
            "`--limit <n>` takes a whole number",
        ),
        (
            &["set-key", "staging", "k"],
            "`--reason \"<text>\"` says why",
        ),
        (&["set", "mask", "x"], "`--reason \"<text>\"` says why"),
        (&["clone", "acme"], "`--reason \"<text>\"` says why"),
        (&["key", "extra"], "ordo clones key"),
        (&["sink", "a", "b"], "ordo clones key"),
    ];
    for (rest, expect) in cases {
        let out = clones(&door, rest);
        assert_eq!(out.code, 2, "{rest:?}: {}", out.report);
        assert!(out.report.contains(expect), "{rest:?}: {}", out.report);
    }
    assert!(door.seen().is_empty(), "{:?}", door.seen());
}
