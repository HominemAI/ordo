//! The Tenant builds screen's routes (`plan-versions.md` §3.8): what the
//! console passes to the door, what it refuses before the door sees it, and
//! what it shows of the door's own refusal.
//!
//! The door's check is the real one; the ops behind it are a recording
//! stand-in (`support/deployment_door.rs`). Every write asks for both
//! touches.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

mod support {
    pub mod deployment_door;
    pub mod link_owner;
}

use axum::http::StatusCode;
use serde_json::{json, Value};
use support::deployment_door::{boot, Answer, H};

const BUILDS: &str = "std.deployment.tenantBuilds";
const SET: &str = "std.deployment.setTenantBuild";
const JOIN: &str = "std.deployment.joinTenantBuild";
const LEAVE: &str = "std.deployment.leaveTenantBuild";
const REMOVE: &str = "std.deployment.removeTenantBuild";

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
async fn the_list_is_the_door_answer_and_needs_a_session() {
    let h = boot("builds_list").await;
    let a = h.get("builds").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["builds"][0]["name"], "beta");
    assert_eq!(a.body["builds"][0]["tenants"], json!(["spc_a"]));
    assert_eq!(h.door.ops.calls_to(BUILDS).len(), 1);

    let mut out = boot("builds_list_out").await;
    out.cookie.clear();
    let a = out.get("builds").await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED, "{}", a.body);
    assert_eq!(a.body["error"], "not_signed_in");
}

#[tokio::test(flavor = "multi_thread")]
async fn every_write_asks_for_both_touches_and_leaves_an_audit_row() {
    let h = boot("builds_writes").await;
    let writes = [
        (
            "builds/set",
            json!({"name": "beta", "version": "v2", "reason": "try"}),
            SET,
        ),
        (
            "builds/join",
            json!({"name": "beta", "tenant": "spc_a"}),
            JOIN,
        ),
        ("builds/leave", json!({"tenant": "spc_a"}), LEAVE),
        (
            "builds/remove",
            json!({"name": "beta", "reason": "done"}),
            REMOVE,
        ),
    ];
    for (path, body, op) in &writes {
        let a = h.post(path, body.clone()).await;
        assert_eq!(a.status, StatusCode::FORBIDDEN, "{path}: {}", a.body);
        assert_eq!(a.body["error"], "deployment_touch_required", "{path}");
        assert!(h.door.ops.calls_to(op).is_empty(), "{path}");
    }
    h.touch_deployment().await;
    for (path, body, op) in &writes {
        let a = h.post(path, body.clone()).await;
        assert_eq!(a.status, StatusCode::OK, "{path}: {}", a.body);
        assert_eq!(h.door.ops.calls_to(op).len(), 1, "{path}");
    }
    let audit = h.audit().await;
    for action in ["builds.set", "builds.join", "builds.leave", "builds.remove"] {
        assert!(
            audit.iter().any(|(a, o)| a == action && o == "ok"),
            "{audit:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn set_and_remove_pass_trimmed_fields_and_a_reason_within_the_bound() {
    let h = boot("builds_set").await;
    h.touch_deployment().await;
    let a = h
        .post(
            "builds/set",
            json!({"name": " beta ", "version": " v2 ", "reason": "  trying it  "}),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["name"], "beta");
    assert_eq!(
        h.door.ops.calls_to(SET),
        vec![json!({"name": "beta", "version": "v2", "reason": "trying it"})]
    );
    let a = h
        .post(
            "builds/remove",
            json!({"name": " beta ", "reason": " empty "}),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(
        h.door.ops.calls_to(REMOVE),
        vec![json!({"name": "beta", "reason": "empty"})]
    );

    // The door says what a name may be; the console says only how long.
    let a = h
        .post(
            "builds/set",
            json!({"name": "", "version": "v2", "reason": "x"}),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);

    let long_reason = "r".repeat(2049);
    for (path, body) in [
        (
            "builds/set",
            json!({"name": "b", "version": "v", "reason": long_reason}),
        ),
        ("builds/remove", json!({"name": "b", "reason": long_reason})),
    ] {
        bad(&h, path, body, "a reason is 2048 characters at most").await;
    }
    bad(
        &h,
        "builds/set",
        json!({"name": "n".repeat(65), "version": "v", "reason": "x"}),
        "`name` is 64 characters at most, on one line",
    )
    .await;
    bad(
        &h,
        "builds/set",
        json!({"name": "b", "version": "v".repeat(257), "reason": "x"}),
        "`version` is 256 characters at most",
    )
    .await;
    bad(
        &h,
        "builds/set",
        json!({"name": "a\nb", "version": "v", "reason": "x"}),
        "`name` is 64 characters at most, on one line",
    )
    .await;
    bad(
        &h,
        "builds/remove",
        json!({"name": "n".repeat(65), "reason": "x"}),
        "`name` is 64 characters",
    )
    .await;
    // A body missing a field is not the shape.
    let a = h
        .post("builds/set", json!({"name": "b", "version": "v"}))
        .await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST, "{}", a.body);
    let a = h.post("builds/remove", json!({"name": "b"})).await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST, "{}", a.body);
    assert_eq!(h.door.ops.calls_to(SET).len(), 2);
    assert_eq!(h.door.ops.calls_to(REMOVE).len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn join_and_leave_name_a_tenant_and_join_a_build() {
    let h = boot("builds_members").await;
    h.touch_deployment().await;
    let a = h
        .post(
            "builds/join",
            json!({"name": " beta ", "tenant": " spc_a "}),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(
        h.door.ops.calls_to(JOIN),
        vec![json!({"name": "beta", "tenant": "spc_a"})]
    );
    // A join with no name is the door's to refuse: the console sends it blank.
    let a = h.post("builds/join", json!({"tenant": "spc_a"})).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(
        h.door.ops.calls_to(JOIN)[1],
        json!({"name": "", "tenant": "spc_a"})
    );
    // A leave names only the tenant; any name sent with it is dropped.
    let a = h
        .post("builds/leave", json!({"name": "beta", "tenant": " spc_a "}))
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(h.door.ops.calls_to(LEAVE), vec![json!({"tenant": "spc_a"})]);

    bad(
        &h,
        "builds/join",
        json!({"name": "beta", "tenant": "t".repeat(129)}),
        "`tenant` is 128 characters at most, on one line",
    )
    .await;
    bad(
        &h,
        "builds/leave",
        json!({"tenant": "a\u{7}b"}),
        "`tenant` is 128 characters at most, on one line",
    )
    .await;
    bad(
        &h,
        "builds/join",
        json!({"name": "n".repeat(65), "tenant": "spc_a"}),
        "`name` is 64 characters",
    )
    .await;
    let a = h.post("builds/join", json!({"name": "beta"})).await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST, "{}", a.body);
    let a = h.post("builds/leave", json!({})).await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST, "{}", a.body);
    assert_eq!(h.door.ops.calls_to(JOIN).len(), 2);
    assert_eq!(h.door.ops.calls_to(LEAVE).len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_doors_refusal_of_a_build_write_reaches_the_screen_as_given() {
    let h = boot("builds_refused").await;
    h.touch_deployment().await;
    let cases = [
        (
            "builds/set",
            json!({"name": "beta", "version": "nope", "reason": "x"}),
            SET,
            "no stored version `nope`; list them on the Deploys screen",
        ),
        (
            "builds/join",
            json!({"name": "beta", "tenant": "spc_a"}),
            JOIN,
            "no build `beta`; create it with set first",
        ),
        (
            "builds/leave",
            json!({"tenant": "spc_a"}),
            LEAVE,
            "spc_a is in no build",
        ),
        (
            "builds/remove",
            json!({"name": "beta", "reason": "x"}),
            REMOVE,
            "build `beta` still holds 1 tenant; take it out first",
        ),
    ];
    for (path, body, op, said) in cases {
        h.door.ops.refuse(op, "build_refused", said);
        let a = h.post(path, body).await;
        assert_eq!(a.status, StatusCode::FORBIDDEN, "{path}: {}", a.body);
        assert_eq!(a.body["error"], "deployment_refused", "{path}");
        assert_eq!(a.body["doorError"], "build_refused", "{path}");
        assert!(message(&a).contains(said), "{path}: {}", a.body);
    }
    let audit = h.audit().await;
    assert!(
        audit
            .iter()
            .any(|(a, o)| a == "builds.remove" && o == "refused:deployment_refused"),
        "{audit:?}"
    );
}
