//! The door admits an API key (`design-public-path.md` §7, increment K2;
//! owner, 2026-12-27), through the real door against real Postgres.
//!
//! The deployment has no identity service: a key needs none.
//!
//! What it proves:
//!
//! - a key reads and writes what its grant names, in the deployment's own
//!   space, and nothing else;
//! - a key narrowed to a tenant, to reads or to patterns stays inside the
//!   narrowing and inside its grant;
//! - a revoked key stops at once on the replica that revoked it and at the
//!   next refresh on the others; an expired key stops at its end;
//! - a key from a browser is refused by default, naming the setting;
//! - an unknown secret is answered as any refused caller is;
//! - no call with a key reads the database to decide.
//!
//! A regression looks like a key past its grant, a revoked key still
//! answered after a refresh, or a guess told apart from a bad token.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

mod grant_key_support;

use std::sync::atomic::Ordering;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use grant_key_support::*;
use ordo_api::{router, AccessChecker, AccessDecision, TokenGate};
use ordo_host::grant_keys::{FROM_BROWSERS_ENV, REVOKE};
use ordo_host::peer_door::PeerDecision;
use serde_json::{json, Value};
use tower::util::ServiceExt;

const LIST: &str = "std.journal.list";
const GET: &str = "std.journal.get";
const ADD: &str = "addEntry";

/// Issue a key as asked, and give its row and what a caller presents.
async fn key(h: &Harness, ask: Value) -> (Value, String) {
    let row = issued(h, ask).await;
    let presented = row["key"].as_str().expect("the key, once").to_string();
    (row, presented)
}

fn request(key: &str, space: &str, op: &str) -> Request<Body> {
    let (method, body) = match op {
        ADD => ("POST", Body::from(json!({ "title": "by key" }).to_string())),
        _ => ("GET", Body::empty()),
    };
    Request::builder()
        .method(method)
        .uri(format!("/op/{op}"))
        .header("x-ordo-space", space)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {key}"))
        .body(body)
        .unwrap()
}

async fn call(h: &Harness, key: &str, space: &str, op: &str) -> (StatusCode, Value) {
    send(h, request(key, space, op)).await
}

/// The refusal of a call: 403 `access_denied`, and its message.
async fn denied(h: &Harness, key: &str, space: &str, op: &str) -> String {
    let (s, v) = call(h, key, space, op).await;
    assert_eq!(
        (s, &v["error"]["code"]),
        (StatusCode::FORBIDDEN, &json!("access_denied")),
        "{v}"
    );
    v["error"]["message"].as_str().unwrap_or_default().into()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_reads_and_writes_a_granted_op_in_the_deployments_own_space() {
    let h = harness("ordo_pk_calls").await;
    let (_, k) = key(&h, json!({ "grant": "billing", "name": "key-a" })).await;
    let (s, v) = call(&h, &k, HOME, ADD).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = call(&h, &k, HOME, LIST).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["rows"].to_string().contains("by key"), "{v}");

    let record = records(&h);
    assert!(
        record.contains("peer-key") && record.contains("grantee:key-a"),
        "the key is named: {record}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_op_the_grant_does_not_name_is_refused_as_for_a_grantee() {
    let h = harness("ordo_pk_ungranted").await;
    let (_, k) = key(&h, json!({ "grant": "billing", "name": "key-a" })).await;
    let why = denied(&h, &k, HOME, GET).await;
    assert!(
        why.contains("grantee `key-a`, op `std.journal.get`: no grant marked `as itself`"),
        "{why}"
    );
    // A tenant is reached only once it let the caller in, as for a grantee.
    let (s, v) = call(&h, &k, &h.tenant, LIST).await;
    assert_eq!(
        (s, &v["error"]["code"]),
        (StatusCode::FORBIDDEN, &json!("tenant_not_let_in")),
        "{v}"
    );
    // `*` is every op of the program, and no op of the deployment.
    let (_, all) = key(&h, json!({ "grant": "everything", "name": "key-all" })).await;
    let (s, v) = call(&h, &all, HOME, LIST).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    denied(&h, &all, HOME, "std.deployment.keys").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_key_and_an_expired_key_stop_within_the_refresh() {
    let h = harness("ordo_pk_ends").await;
    let (row, k) = key(&h, json!({ "grant": "billing", "name": "key-a" })).await;
    // Another replica, which read the key as it booted.
    let other = peer_door(&h.pool, &h.clock, &h.browsers);
    let admits = || {
        matches!(
            other.decide(&k, HOME, LIST, Some(HOME)),
            PeerDecision::AsItself { .. }
        )
    };
    assert!(!admits(), "not read yet");
    other.reload_held().await;
    assert!(admits());

    let (s, v) = write(&h, HOME, OWNER, true, REVOKE, json!({ "key": row["id"] })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let why = denied(&h, &k, HOME, LIST).await;
    assert!(why.contains("API key `key-a`: it is revoked"), "{why}");
    other.reload_held().await;
    assert!(!admits(), "refused from the refresh on");

    // Expiry is read from the clock on every call.
    let (_, k) = key(
        &h,
        json!({ "grant": "billing", "name": "key-week", "expires": "7d" }),
    )
    .await;
    h.clock.store(NOW + 7 * DAY - 1, Ordering::SeqCst);
    let (s, v) = call(&h, &k, HOME, LIST).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    h.clock.store(NOW + 7 * DAY, Ordering::SeqCst);
    let why = denied(&h, &k, HOME, LIST).await;
    assert!(why.contains("API key `key-week`: it is expired"), "{why}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_key_is_refused_a_write() {
    let h = harness("ordo_pk_reads").await;
    let (_, k) = key(
        &h,
        json!({ "grant": "billing", "name": "key-a", "readOnly": true }),
    )
    .await;
    let (s, v) = call(&h, &k, HOME, LIST).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let why = denied(&h, &k, HOME, ADD).await;
    assert!(why.contains("the key is read only"), "{why}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_narrowed_to_a_tenant_reaches_no_other_space() {
    let h = harness("ordo_pk_tenant").await;
    let (_, k) = key(
        &h,
        json!({ "grant": "billing", "name": "key-a", "tenant": h.tenant }),
    )
    .await;
    let why = denied(&h, &k, HOME, LIST).await;
    assert!(why.contains(&format!("space `{}` only", h.tenant)), "{why}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_narrowed_by_a_pattern_reaches_only_what_the_pattern_and_its_type_both_allow() {
    let h = harness("ordo_pk_patterns").await;
    // The pattern leaves out what its type opens.
    let (row, k) = key(
        &h,
        json!({ "grant": "everything", "name": "key-a", "ops": "*, !/std\\..*/" }),
    )
    .await;
    assert_eq!(row["ops"], json!(["*", "!/std\\..*/"]));
    let (s, v) = call(&h, &k, HOME, ADD).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let why = denied(&h, &k, HOME, LIST).await;
    assert!(why.contains("the key was narrowed to `*, !/std"), "{why}");

    // The pattern matches more than its type opens, and gains nothing.
    let (_, k) = key(
        &h,
        json!({ "grant": "billing", "name": "key-b", "ops": "/std\\.journal\\..*/" }),
    )
    .await;
    let (s, v) = call(&h, &k, HOME, LIST).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    denied(&h, &k, HOME, GET).await;
    denied(&h, &k, HOME, ADD).await;

    for (ops, says) in [
        ("/edit.*/", "matches no op `grant billing` gives"),
        ("/(/", "`$ops` line `/(/`"),
        ("*, !*", "opens no op"),
    ] {
        let why = refused(
            &h,
            json!({ "grant": "billing", "name": "key-c", "ops": ops }),
        )
        .await;
        assert!(why.contains(says), "{ops}: {why}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_from_a_browser_is_refused_by_default_and_admitted_with_the_setting() {
    let h = harness("ordo_pk_browser").await;
    let (_, k) = key(&h, json!({ "grant": "billing", "name": "key-a" })).await;
    let from_page = |key: &str| {
        let mut req = request(key, HOME, LIST);
        req.headers_mut()
            .insert("origin", "https://shop.example".parse().unwrap());
        req
    };
    let answer = |req: Request<Body>| {
        let app = ordo_host::grant_key_browsers::apply(router(h.state.clone()), h.access.clone());
        async move {
            let resp = app.oneshot(req).await.unwrap();
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap();
            (status, String::from_utf8_lossy(&body).into_owned())
        }
    };
    let (s, why) = answer(from_page(&k)).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{why}");
    assert!(why.contains(&format!("{FROM_BROWSERS_ENV}=on")), "{why}");
    assert!(records(&h).contains("KeyFromBrowser"));
    // A guess from a browser learns nothing of the setting.
    let (s, why) = answer(from_page("ordo-key-v1:none:none")).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{why}");
    assert!(!why.contains(FROM_BROWSERS_ENV), "{why}");
    // From a server, the same key is admitted.
    let (s, why) = answer(request(&k, HOME, LIST)).await;
    assert_eq!(s, StatusCode::OK, "{why}");

    h.browsers.store(true, Ordering::SeqCst);
    let (s, why) = answer(from_page(&k)).await;
    assert_eq!(s, StatusCode::OK, "{why}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_secret_is_answered_as_any_refused_caller_is() {
    let h = harness("ordo_pk_unknown").await;
    let (row, _) = key(&h, json!({ "grant": "billing", "name": "key-a" })).await;
    let id = row["id"].as_str().unwrap();
    let stranger = denied(&h, "not-a-token", HOME, LIST).await;
    for guess in [
        format!("ordo-key-v1:{id}:{}", "0".repeat(64)),
        format!("ordo-key-v1:none:{}", "0".repeat(64)),
        "ordo-key-v1:".to_string(),
    ] {
        assert_eq!(denied(&h, &guess, HOME, LIST).await, stranger, "{guess}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_call_with_a_key_reads_the_database_to_decide() {
    let h = harness("ordo_pk_memory").await;
    let (_, k) = key(&h, json!({ "grant": "billing", "name": "key-a" })).await;
    // Every connection is taken, so a read by the door would not answer.
    let mut taken = Vec::new();
    for _ in 0..3 {
        taken.push(h.pool.begin().await.expect("a connection"));
    }
    let e = h.peer.grants_for("key-a").await.expect_err("no connection");
    assert!(e.is_busy(), "{e}");
    assert!(matches!(
        h.access.token_gate(&k, LIST).await,
        TokenGate::Pass
    ));
    assert!(matches!(
        h.access.check(&k, HOME, LIST),
        AccessDecision::Allow { .. }
    ));
}
