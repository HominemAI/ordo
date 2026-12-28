//! The Rollouts and Moves screens' routes (`plan-versions.md` §3.7): what
//! the console passes to the door, what it refuses before the door sees it,
//! and what it shows of the door's own refusal.
//!
//! The door's check is the real one; the ops behind it are a recording
//! stand-in (`support/deployment_door.rs`). The rollout controls ask for a
//! touch at the console only; a soak ends only with one the deployment takes
//! as fresh too (owner, 2026-11-05).
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

mod support {
    pub mod deployment_door;
    pub mod identity;
}

use std::sync::atomic::Ordering;

use axum::http::StatusCode;
use serde_json::{json, Value};
use support::deployment_door::{boot, H};
use support::identity::Answer;

const STATUS: &str = "std.deployment.rollout.status";
const START: &str = "std.deployment.rollout.start";
const RESUME: &str = "std.deployment.rollout.resume";
const SKIP: &str = "std.deployment.rollout.skip";
const RETRY: &str = "std.deployment.rollout.retry";
const ABORT: &str = "std.deployment.rollout.abort";
const FINISH: &str = "std.deployment.rollout.finish";
const HOLD: &str = "std.deployment.rollout.hold";
const CHECK: &str = "std.deployment.rollbackCheck";
const CLOSE_SOAK: &str = "std.deployment.closeSoak";
const REVERT_SOAK: &str = "std.deployment.revertSoak";

fn message(a: &Answer) -> String {
    a.body["message"].as_str().unwrap_or_default().to_string()
}

async fn bad(h: &H, path: &str, body: Value, names: &str) {
    let a = h.post(path, body).await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST, "{path}: {}", a.body);
    assert_eq!(a.body["error"], "bad_request", "{path}");
    assert!(message(&a).contains(names), "{path}: {}", a.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_status_is_the_first_row_the_door_answers_and_needs_a_session() {
    let h = boot("roll_status").await;
    let a = h.get("rollouts").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["open"]["id"], "rol_1");
    assert_eq!(a.body["open"]["state"], "running");
    assert_eq!(h.door.ops.calls_to(STATUS).len(), 1);

    let signed_out = boot("roll_status_out").await;
    signed_out.sign_out();
    let a = signed_out.get("rollouts").await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED, "{}", a.body);
    assert_eq!(a.body["error"], "not_signed_in");
    assert!(signed_out.door.ops.calls_to(STATUS).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_check_passes_the_trimmed_version_and_refuses_one_that_is_not_a_name() {
    let h = boot("roll_check").await;
    let a = h.get("rollouts/check?version=%20v2%20").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["version"], "v2");
    assert_eq!(h.door.ops.calls_to(CHECK), vec![json!({"version": "v2"})]);

    let hash = h.get("rollouts/check?version=%232").await;
    assert_eq!(hash.status, StatusCode::OK, "{}", hash.body);
    assert_eq!(hash.body["version"], "#2");

    for query in ["", "?version=", "?version=%20%20", "?version=a%0Ab"] {
        let a = h.get(&format!("rollouts/check{query}")).await;
        assert_eq!(a.status, StatusCode::BAD_REQUEST, "{query}: {}", a.body);
        assert!(
            message(&a).contains("`version` must name a stored version"),
            "{query}: {}",
            a.body
        );
    }
    let long = "v".repeat(129);
    let a = h.get(&format!("rollouts/check?version={long}")).await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST, "{}", a.body);
    // The refused ones never reached the door.
    assert_eq!(h.door.ops.calls_to(CHECK).len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_sends_only_the_options_given() {
    let h = boot("roll_start").await;
    h.touch();
    let a = h
        .post(
            "rollouts/start",
            json!({"version": " v3 ", "strategy": "canary", "batchInterval": "5m",
                   "batchSize": 10, "window": "  ", "failureThreshold": 2,
                   "canaryCount": 1, "canaryWait": "1m", "healthErrorRate": "5%",
                   "healthMinCalls": 20, "group": "eu", "query": "plan = 'pro'",
                   "order": "created", "limit": 50}),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["id"], "rol_1");
    let sent = h.door.ops.calls_to(START);
    assert_eq!(
        sent,
        vec![
            json!({"version": "v3", "strategy": "canary", "batchInterval": "5m",
                    "batchSize": 10, "failureThreshold": 2, "canaryCount": 1,
                    "canaryWait": "1m", "healthErrorRate": "5%", "healthMinCalls": 20,
                    "group": "eu", "query": "plan = 'pro'", "order": "created",
                    "limit": 50})
        ]
    );

    // Everything left out takes the deployment's setting: only the version goes.
    let a = h.post("rollouts/start", json!({"version": "v4"})).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(h.door.ops.calls_to(START)[1], json!({"version": "v4"}));

    let audit = h.audit().await;
    assert_eq!(
        audit
            .iter()
            .filter(|(a, o)| a == "rollouts.start" && o == "ok")
            .count(),
        2,
        "{audit:?}"
    );
}

/// `rollouts.rs` says a rollout control asks "the console's touch; no touch
/// at the deployment" (owner, 2026-11-05), and the door here asks for none.
/// Until 2026-12-05 the routes called `op_present`, which refused without
/// the deployment touch. The deployment's clock is ahead here, so the touch
/// is stale there and fresh at the console: a regression is
/// `step_up_required`.
#[tokio::test(flavor = "multi_thread")]
async fn a_rollout_control_asks_no_touch_at_the_deployment() {
    let h = boot("roll_no_dep_touch").await;
    h.touch();
    h.door.gate.clock.fetch_add(400, Ordering::SeqCst);
    for (path, body) in [
        ("rollouts/start", json!({"version": "v3"})),
        ("rollouts/resume", json!({})),
        ("rollouts/skip", json!({"tenant": "spc_a"})),
        ("rollouts/hold", json!({"tenant": "spc_a", "reason": "x"})),
    ] {
        let a = h.post(path, body).await;
        assert_eq!(a.status, StatusCode::OK, "{path}: {}", a.body);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_is_refused_at_the_console_without_a_version_or_a_fresh_touch() {
    let h = boot("roll_start_refused").await;
    h.touch();
    bad(
        &h,
        "rollouts/start",
        json!({"version": "  "}),
        "`version` must name",
    )
    .await;
    let a = h
        .post("rollouts/start", json!({"strategy": "canary"}))
        .await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST, "{}", a.body);
    let a = h
        .post("rollouts/start", json!({"version": "v\u{7}1"}))
        .await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST, "{}", a.body);
    assert!(h.door.ops.calls_to(START).is_empty());

    // The person's touch runs out: the door is not reached.
    h.console.clock().advance(400);
    let stale = h.post("rollouts/start", json!({"version": "v3"})).await;
    assert_eq!(stale.body["error"], "step_up_required", "{}", stale.body);
    assert!(h.door.ops.calls_to(START).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_doors_refusal_of_a_start_reaches_the_screen_as_given() {
    let h = boot("roll_start_door").await;
    h.touch();
    let said = "a rollout is open; abort it or finish it first";
    h.door.ops.refuse(START, "rollout_open", said);
    let a = h.post("rollouts/start", json!({"version": "v3"})).await;
    assert_eq!(a.status, StatusCode::FORBIDDEN, "{}", a.body);
    assert_eq!(a.body["error"], "deployment_refused");
    assert_eq!(a.body["doorError"], "rollout_open");
    assert!(message(&a).contains(said), "{}", a.body);
    let audit = h.audit().await;
    assert!(
        audit
            .iter()
            .any(|(a, o)| a == "rollouts.start" && o == "refused:deployment_refused"),
        "{audit:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_abort_and_finish_pass_a_reason_within_the_doors_bound() {
    let h = boot("roll_controls").await;
    h.touch();
    let a = h.post("rollouts/resume", json!({})).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(h.door.ops.calls_to(RESUME), vec![json!({})]);

    // An abort with no reason still asks: the door says why one is needed.
    let a = h.post("rollouts/abort", json!({})).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    let a = h
        .post("rollouts/abort", json!({"reason": "  error rate rose  "}))
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(
        h.door.ops.calls_to(ABORT),
        vec![json!({"reason": ""}), json!({"reason": "error rate rose"})]
    );
    h.door
        .ops
        .refuse(ABORT, "reason_needed", "an abort needs a reason: say why");
    let a = h.post("rollouts/abort", json!({})).await;
    assert_eq!(a.body["error"], "deployment_refused", "{}", a.body);
    assert!(
        message(&a).contains("an abort needs a reason"),
        "{}",
        a.body
    );

    // A finish sends a reason only when there is one.
    let a = h.post("rollouts/finish", json!({"reason": "   "})).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    let a = h
        .post("rollouts/finish", json!({"reason": "done by hand"}))
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(
        h.door.ops.calls_to(FINISH),
        vec![json!({}), json!({"reason": "done by hand"})]
    );

    let long = "r".repeat(4097);
    for path in ["rollouts/abort", "rollouts/finish"] {
        bad(&h, path, json!({"reason": long}), "4096 characters at most").await;
    }
    // Exactly the bound is taken.
    let at_bound = "r".repeat(4096);
    let a = h.post("rollouts/finish", json!({"reason": at_bound})).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn skip_retry_and_hold_name_a_tenant_and_pass_a_reason() {
    let h = boot("roll_tenant").await;
    h.touch();
    let a = h
        .post(
            "rollouts/skip",
            json!({"tenant": " spc_a ", "reason": "  slow  "}),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["tenant"], "spc_a");
    let a = h.post("rollouts/skip", json!({"tenant": "spc_b"})).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(
        h.door.ops.calls_to(SKIP),
        vec![
            json!({"tenant": "spc_a", "reason": "slow"}),
            json!({"tenant": "spc_b"})
        ]
    );

    let a = h
        .post(
            "rollouts/retry",
            json!({"tenant": "spc_a", "reason": "ignored"}),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(h.door.ops.calls_to(RETRY), vec![json!({"tenant": "spc_a"})]);

    // A hold carries its reason; lifting one carries `clear` and no reason.
    let a = h
        .post(
            "rollouts/hold",
            json!({"tenant": "spc_a", "reason": "audit"}),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    let a = h
        .post(
            "rollouts/hold",
            json!({"tenant": "spc_a", "reason": "audit", "clear": true}),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(
        h.door.ops.calls_to(HOLD),
        vec![
            json!({"tenant": "spc_a", "reason": "audit"}),
            json!({"tenant": "spc_a", "clear": true})
        ]
    );
    let audit = h.audit().await;
    assert!(audit.iter().any(|(a, o)| a == "rollouts.hold" && o == "ok"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_the_door_would_not_take_never_leaves_the_console() {
    let h = boot("roll_tenant_bad").await;
    h.touch();
    let long = "t".repeat(129);
    for path in [
        "rollouts/skip",
        "rollouts/retry",
        "rollouts/hold",
        "moves/close-soak",
        "moves/revert-soak",
    ] {
        for tenant in ["", "   ", "a b", "a\tb", "a\u{7}b", long.as_str()] {
            bad(
                &h,
                path,
                json!({"tenant": tenant}),
                "`tenant` must name a tenant",
            )
            .await;
        }
        // A body that is not the shape is refused too.
        let a = h.post(path, json!({"reason": "x"})).await;
        assert_eq!(a.status, StatusCode::BAD_REQUEST, "{path}: {}", a.body);
    }
    for path in ["rollouts/skip", "rollouts/hold"] {
        bad(
            &h,
            path,
            json!({"tenant": "spc_a", "reason": "r".repeat(4097)}),
            "4096 characters at most",
        )
        .await;
    }
    // A reason is not read when a hold is lifted.
    let a = h
        .post(
            "rollouts/hold",
            json!({"tenant": "spc_a", "reason": "r".repeat(4097), "clear": true}),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    for op in [SKIP, RETRY, CLOSE_SOAK, REVERT_SOAK] {
        assert!(h.door.ops.calls_to(op).is_empty(), "{op}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ending_a_soak_needs_a_touch_the_deployment_takes_as_fresh() {
    let h = boot("roll_soak").await;
    // Fresh at the console, stale by the deployment's own clock.
    h.touch();
    h.door.gate.clock.fetch_add(400, Ordering::SeqCst);
    let both = [
        ("moves/close-soak", CLOSE_SOAK),
        ("moves/revert-soak", REVERT_SOAK),
    ];
    for (path, op) in both {
        let a = h.post(path, json!({"tenant": "spc_a"})).await;
        assert_eq!(a.status, StatusCode::FORBIDDEN, "{path}: {}", a.body);
        assert_eq!(a.body["error"], "step_up_required", "{path}");
        assert!(h.door.ops.calls_to(op).is_empty(), "{path}");
    }
    h.door.gate.clock.fetch_sub(400, Ordering::SeqCst);
    for (path, op) in both {
        let a = h.post(path, json!({"tenant": " spc_a "})).await;
        assert_eq!(a.status, StatusCode::OK, "{path}: {}", a.body);
        assert_eq!(a.body["tenant"], "spc_a");
        assert_eq!(h.door.ops.calls_to(op), vec![json!({"tenant": "spc_a"})]);
    }
    h.door.ops.refuse(
        CLOSE_SOAK,
        "not_soaking",
        "spc_a is not in a soak; nothing to close",
    );
    let a = h.post("moves/close-soak", json!({"tenant": "spc_a"})).await;
    assert_eq!(a.body["error"], "deployment_refused", "{}", a.body);
    assert!(message(&a).contains("is not in a soak"), "{}", a.body);
    let audit = h.audit().await;
    for action in ["moves.close_soak", "moves.revert_soak"] {
        assert!(
            audit.iter().any(|(a, o)| a == action && o == "ok"),
            "{audit:?}"
        );
    }
}
