//! `ordo rollout` against a door that answers what the test says
//! (`support::fake_door`): what each subcommand sends, and what it prints
//! for the answer. The refusals before anything is sent are in
//! `rollout_cli.rs`; what the host does with each call is proved against
//! Postgres in `ordo-host/tests/rollouts.rs`.
//!
//! A regression looks like a subcommand that sends the wrong op or drops a
//! flag, or a status that hides a failed tenant or the gate that holds the
//! rest back.

mod support;
use serde_json::json;
use support::deployment;
use support::fake_door::{refusal, row, serve, FakeDoor};

fn rollout(door: &FakeDoor, rest: &[&str]) -> deployment::Outcome {
    deployment::run("rollout", &door.args(rest))
}

#[test]
fn each_subcommand_sends_its_op_and_its_words() {
    let door = serve(|_| row(json!({ "id": null })));
    let out = rollout(
        &door,
        &[
            "start",
            "0.2.0",
            "--strategy",
            "canary",
            "--batch-size",
            "5",
            "--canary-count",
            "2",
            "--canary-wait",
            "1h",
            "--health-min-calls",
            "20",
            "--limit",
            "7",
            "--failure-threshold",
            "3",
            "--share-partners",
            "--group",
            "a,b",
            "--query",
            "members < 5",
            "--order",
            "members asc",
        ],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    let call = door.last();
    assert_eq!(call.method, "POST");
    assert_eq!(call.op(), ordo_host::rollouts::START);
    assert_eq!(call.body["version"], "0.2.0");
    assert_eq!(call.body["strategy"], "canary");
    assert_eq!(call.body["batchSize"], 5);
    assert_eq!(call.body["canaryCount"], 2);
    assert_eq!(call.body["canaryWait"], "1h");
    assert_eq!(call.body["healthMinCalls"], 20);
    assert_eq!(call.body["limit"], 7);
    assert_eq!(call.body["failureThreshold"], 3);
    assert_eq!(call.body["sharePartners"], true);
    assert_eq!(call.body["group"], "a,b");
    assert_eq!(call.body["query"], "members < 5");
    assert_eq!(call.body["order"], "members asc");

    for (args, op) in [
        (&["resume"][..], ordo_host::rollouts::RESUME),
        (
            &["abort", "--reason", "bad"][..],
            ordo_host::rollouts::ABORT,
        ),
        (
            &["finish", "--reason", "enough"][..],
            ordo_host::rollouts::FINISH,
        ),
    ] {
        let out = rollout(&door, args);
        assert_eq!(out.code, 0, "{args:?}: {}", out.report);
        assert_eq!(door.last().op(), op, "{args:?}");
    }
    assert_eq!(door.last().body["reason"], "enough");

    // A read is a GET with its words in the query.
    rollout(&door, &["status", "--id", "12"]);
    let call = door.last();
    assert_eq!(call.method, "GET");
    assert_eq!(
        call.path,
        format!("/op/{}?id=12", ordo_host::rollouts::STATUS)
    );
}

#[test]
fn skip_retry_and_hold_print_what_happened_to_the_tenant() {
    let door = serve(|c| match c.op() {
        o if o == ordo_host::rollouts::SKIP => row(json!({ "tenant": "acme", "rollout": 3 })),
        o if o == ordo_host::rollouts::RETRY => {
            if c.body["tenant"] == "acme" {
                row(json!({ "tenant": "acme", "rollout": 3 }))
            } else {
                row(json!({ "tenant": "globex", "move": { "to": "0.3.0" } }))
            }
        }
        _ => {
            if c.body["clear"] == true {
                row(json!({ "tenant": "acme", "held": false }))
            } else {
                row(json!({ "tenant": "acme", "held": true, "reason": "audit" }))
            }
        }
    });
    assert_eq!(
        rollout(&door, &["skip", "acme", "--reason", "later"]).report,
        "skipped    acme in rollout 3\n"
    );
    assert_eq!(door.last().body["reason"], "later");
    assert_eq!(
        rollout(&door, &["retry", "acme"]).report,
        "queued     acme again in rollout 3\n"
    );
    assert_eq!(
        rollout(&door, &["retry", "globex"]).report,
        "reopened  globex's move to 0.3.0; the catch-up tries it again\n"
    );
    assert_eq!(
        rollout(&door, &["hold", "acme", "--reason", "audit"]).report,
        "held       acme: audit\n"
    );
    assert_eq!(
        rollout(&door, &["hold", "acme", "--clear"]).report,
        "unheld     acme\n"
    );
    assert_eq!(door.last().body["clear"], true);
}

#[test]
fn status_prints_the_rollout_the_gate_and_the_tenants_that_need_a_look() {
    let none = serve(|_| row(json!({ "id": null })));
    assert_eq!(
        rollout(&none, &["status"]).report,
        "rollout    none yet. `ordo rollout start <version>` starts one\n"
    );

    let door = serve(|_| {
        row(json!({
            "id": 4, "target": "0.3.0", "from": "0.2.0", "strategy": "canary",
            "state": "paused", "reason": "health below the limit",
            "batches": 2, "batchSize": 10, "batchInterval": 300,
            "selection": "members asc, first 3",
            "gate": "pending", "canaryWait": 3600, "healthErrorRate": "1%",
            "healthMinCalls": 20, "health": { "faults": 2, "calls": 40 },
            "deploymentSpace": "first", "deploymentStep": { "state": "moved" },
            "counts": { "moved": 5, "queued": 3, "waiting": 1, "moving": 1,
                        "failed": 1, "skipped": 2 },
            "leader": "node-a",
            "tenants": [
                { "tenant": "ok1", "state": "moved" },
                { "tenant": "q1", "state": "queued" },
                { "tenant": "bad", "state": "failed", "reason": "database refused" },
                { "tenant": "later", "state": "skipped" },
            ],
        }))
    });
    let out = rollout(&door, &["status"]);
    assert_eq!(out.code, 0, "{}", out.report);
    let r = &out.report;
    assert!(
        r.starts_with(
            "rollout    4 to 0.3.0 (from 0.2.0), canary\n\
             state      paused: health below the limit\n\
             batches    2 of up to 10 tenant(s), every 5m\n\
             first      members asc, first 3\n"
        ),
        "{r}"
    );
    assert!(
        r.contains(
            "gate       the rest wait until the first stage has been healthy for 1h \
             (2 of 40 calls failed on the server; the limit is 1%; it needs 20 calls)\n"
        ),
        "{r}"
    );
    assert!(
        r.contains("deployment its own space moves first: moved\n"),
        "{r}"
    );
    assert!(
        r.contains("tenants    5 moved, 3 queued, 1 waiting, 1 moving, 1 failed, 2 skipped\n"),
        "{r}"
    );
    assert!(r.contains("leader     node-a\n"), "{r}");
    assert!(r.contains("  failed   bad: database refused\n"), "{r}");
    assert!(r.contains("  skipped  later\n"), "{r}");
    assert!(
        !r.contains("ok1") && !r.contains("q1"),
        "moved and queued are counted, not listed: {r}"
    );

    let passed = serve(|_| row(json!({ "id": 5, "gate": "passed", "state": "running" })));
    let out = rollout(&passed, &["status"]);
    assert!(
        out.report
            .contains("gate       the first stage was healthy; the rest move\n"),
        "{}",
        out.report
    );
    assert!(out.report.contains("from nothing"), "{}", out.report);
}

#[test]
fn settings_print_every_rollout_setting_and_say_what_an_unset_strategy_means() {
    let door = serve(|_| {
        row(json!({ "rollout": {
            "strategy": null, "strategyDefault": "all",
            "batchInterval": 300, "window": 3600, "failureThreshold": 2,
            "deploymentSpace": "last", "endWhenBehind": "warn",
            "canaryCount": 3, "canaryWait": 7200, "healthErrorRate": "5%",
            "healthMinCalls": 10, "alertChannel": "mail:ops@example.com",
            "sharePartners": true, "group": ["a", "b"], "query": "members < 5",
            "order": "members asc", "limit": 9,
        }}))
    });
    let out = rollout(&door, &["settings"]);
    assert_eq!(out.code, 0, "{}", out.report);
    let r = &out.report;
    assert_eq!(door.last().method, "GET");
    assert!(
        r.contains(
            "rollout.strategy           unset: all here (this deployment is dev, so \
             `ordo apply` moves every tenant at once)\n"
        ),
        "{r}"
    );
    for line in [
        "rollout.batch_interval     5m\n",
        "rollout.window             1h\n",
        "rollout.failure_threshold  2\n",
        "rollout.deployment_space   last\n",
        "rollout.end_when_behind    warn\n",
        "rollout.canary_count       3\n",
        "rollout.canary_wait        2h\n",
        "rollout.health_error_rate  5%\n",
        "rollout.health_min_calls   10\n",
        "rollout.alert_channel      mail:ops@example.com\n",
        "rollout.share_partners     on\n",
        "rollout.group              a,b\n",
        "rollout.query              members < 5\n",
        "rollout.order              members asc\n",
        "rollout.limit              9\n",
    ] {
        assert!(r.contains(line), "{line:?} in {r}");
    }

    // Unset values read as their defaults.
    let bare = serve(|_| row(json!({ "rollout": { "strategyDefault": "rolling" } })));
    let out = rollout(&bare, &["settings"]);
    let r = &out.report;
    assert!(
        r.contains(
            "unset: rolling here (`ordo apply` starts a rolling rollout; dev moves every \
             tenant at once)"
        ),
        "{r}"
    );
    assert!(r.contains("rollout.group              none\n"), "{r}");
    assert!(r.contains("rollout.query              none\n"), "{r}");
    assert!(
        r.contains("rollout.order              by tenant id\n"),
        "{r}"
    );
    assert!(
        r.contains("rollout.limit              none: every tenant the query selects\n"),
        "{r}"
    );
    assert!(r.contains("rollout.share_partners     off\n"), "{r}");
    assert!(r.contains("rollout.alert_channel      stream\n"), "{r}");
    assert!(r.contains("rollout.end_when_behind    wait\n"), "{r}");

    // `set` sends the setting by its full name and prints the settings it left.
    let set = serve(|_| row(json!({ "rollout": { "strategy": "rolling" } })));
    let out = rollout(&set, &["set", "strategy", "rolling", "--reason", "slow"]);
    assert!(
        out.report.contains("rollout.strategy           rolling\n"),
        "{}",
        out.report
    );
    let call = set.last();
    assert_eq!(call.op(), ordo_host::deploy_ops::SET_VERSION_SETTING);
    assert_eq!(call.body["setting"], "rollout.strategy");
    assert_eq!(call.body["value"], "rolling");
    assert_eq!(call.body["reason"], "slow");
    rollout(&set, &["set", "strategy", "--clear", "--reason", "back"]);
    assert_eq!(set.last().body["value"], serde_json::Value::Null);
}

#[test]
fn more_refusals_before_anything_is_sent_name_the_fix() {
    let door = serve(|_| row(json!({})));
    let cases: &[(&[&str], &str)] = &[
        (
            &["status", "--id", "x"],
            "`--id` is a rollout's number, not `x`",
        ),
        (
            &["start", "0.2.0", "--canary-count", "x"],
            "`--canary-count` is a whole number",
        ),
        (
            &["start", "0.2.0", "--limit", "x"],
            "`--limit` is a whole number",
        ),
        (
            &["start", "0.2.0", "--health-min-calls", "x"],
            "`--health-min-calls` is a whole number",
        ),
        (
            &["start", "0.2.0", "--failure-threshold", "x"],
            "`--failure-threshold` is a whole number",
        ),
        (&["skip"], "name the tenant: `ordo rollout skip <tenant>`"),
        (&["retry"], "name the tenant: `ordo rollout retry <tenant>`"),
        (&["hold"], "name the tenant: `ordo rollout hold <tenant>`"),
        (&["set", "strategy"], "or `--clear` with no value"),
        (
            &["set", "strategy", "all", "--clear"],
            "or `--clear` with no value",
        ),
        (&["set", "strategy", "all"], "a change says why"),
        (
            &["set", "nonsense", "1", "--reason", "x"],
            "`nonsense` is not a rollout setting",
        ),
        (&["frobnicate"], "unknown subcommand `frobnicate`"),
        (&["status", "--bogus", "x"], "--bogus"),
    ];
    for (rest, expect) in cases {
        let out = rollout(&door, rest);
        assert_eq!(out.code, 2, "{rest:?}: {}", out.report);
        assert!(out.report.contains(expect), "{rest:?}: {}", out.report);
    }
    assert!(door.seen().is_empty(), "{:?}", door.seen());

    // A refusal from the door keeps its class.
    let refused = serve(|_| refusal(409, "conflict", "a rollout is already running"));
    let out = rollout(&refused, &["start", "0.2.0"]);
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(
        out.report
            .contains("REFUSED  [conflict] a rollout is already running"),
        "{}",
        out.report
    );
}
