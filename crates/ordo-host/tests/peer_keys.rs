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
//! - keys that cannot be read again are served for the grace and no longer;
//! - an op that asks for a reauth is refused to a key unless the setting
//!   lets it through;
//! - a key opens no download, no file and no function its grant does not
//!   name, and its open live read ends when it is revoked;
//! - an op, or a grant, a new version leaves out is refused;
//! - no call with a key reads the database to decide;
//! - a tenant's owner lets a key in with `std.space.setGrantee` and takes it
//!   out with the same op (increment K3). In the tenant the key keeps its
//!   narrowing, its end and the reauth rule, whichever version the tenant is
//!   on, and a tenant that did not let it in answers as no such space.
//!
//! A regression looks like a key past its grant, a revoked key still
//! answered after a refresh, a guess told apart from a bad token, or a key
//! in a tenant that turned it off.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

mod grant_key_support;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use grant_key_support::*;
use ordo_api::download::{DownloadLimits, DownloadOp, DownloadSource, DownloadState};
use ordo_api::functions::{FnInvocation, FunctionRunner};
use ordo_api::{
    router, AccessChecker, AccessDecision, ApiError, BlobBody, BlobLimits, BlobMeta, BlobPort,
    BlobRead, BlobRequest, BlobState, BoundParams, ErrorCode, ExecError, OpSpec, TokenGate,
};
use ordo_host::grant_keys::{FROM_BROWSERS_ENV, PASS_REAUTH_ENV, REVOKE};
use ordo_host::grantee_grants as cg;
use ordo_host::peer_door::PeerDecision;
use ordo_host::peer_ops::{PeerOps, GRANT, RECORD_USE};
use ordo_host::presence::PresencePolicy;
use ordo_host::space_grantees::SET_GRANTEE;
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
    let other = peer_door(&h.pool, &h.clock, &h.vars);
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
    // `Sec-Fetch-Site` alone says it too, as a page's own GET sends no Origin.
    let mut req = request(&k, HOME, LIST);
    req.headers_mut()
        .insert("sec-fetch-site", "same-origin".parse().unwrap());
    let (s, why) = answer(req).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{why}");
    assert!(why.contains(FROM_BROWSERS_ENV), "{why}");
    // A second `Authorization` header hides nothing: this check and the door
    // both read the first.
    let mut req = from_page(&k);
    req.headers_mut()
        .append("authorization", "Bearer other".parse().unwrap());
    let (s, why) = answer(req).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{why}");
    assert!(why.contains(FROM_BROWSERS_ENV), "{why}");
    let mut req = from_page("other");
    req.headers_mut()
        .append("authorization", format!("Bearer {k}").parse().unwrap());
    let (s, why) = answer(req).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{why}");
    assert!(!why.contains("ordo-key"), "{why}");
    // A guess from a browser learns nothing of the setting.
    let (s, why) = answer(from_page("ordo-key-v1:none:none")).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{why}");
    assert!(!why.contains(FROM_BROWSERS_ENV), "{why}");
    // From a server, the same key is admitted.
    let (s, why) = answer(request(&k, HOME, LIST)).await;
    assert_eq!(s, StatusCode::OK, "{why}");

    h.vars
        .lock()
        .unwrap()
        .insert(FROM_BROWSERS_ENV, "on".into());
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

#[tokio::test(flavor = "multi_thread")]
async fn keys_that_cannot_be_read_again_are_served_for_the_grace_and_no_longer() {
    let h = harness("ordo_pk_grace").await;
    let (_, k) = key(&h, json!({ "grant": "billing", "name": "key-a" })).await;
    let allowed = || matches!(h.access.check(&k, HOME, LIST), AccessDecision::Allow { .. });

    // A passing failure: the pool has no connection to read with.
    let mut taken = Vec::new();
    for _ in 0..3 {
        taken.push(h.pool.begin().await.expect("a connection"));
    }
    h.peer.reload_held().await;
    assert!(allowed(), "inside the grace");
    h.peer.advance_grace_clock(Duration::from_secs(61));
    assert!(!allowed(), "past the default 60 s");
    // The caller is asked to try again, not told its key is bad.
    assert!(matches!(
        h.access.token_gate(&k, LIST).await,
        TokenGate::Busy
    ));
    for tx in taken {
        tx.rollback().await.expect("given back");
    }
    h.peer.reload_held().await;
    assert!(allowed(), "read again");

    // A lasting failure passes by no wait, so it has no grace.
    let rename = |from: &str, to: &str| {
        format!(r#"ALTER TABLE "$grantkeys" RENAME COLUMN "{from}" TO "{to}""#)
    };
    h.pool
        .rows(&rename("material", "gone"))
        .await
        .expect("renamed");
    h.peer.reload_held().await;
    assert!(!allowed(), "not a failure that passes");
    h.pool
        .rows(&rename("gone", "material"))
        .await
        .expect("renamed back");
    h.peer.reload_held().await;
    assert!(allowed());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_op_that_asks_for_a_reauth_is_refused_to_a_key_until_the_setting_lets_it_through() {
    let h = harness_asking(
        "ordo_pk_reauth",
        PresencePolicy::standard(),
        SETTINGS,
        &[ADD],
    )
    .await;
    let (_, k) = key(&h, json!({ "grant": "billing", "name": "key-a" })).await;
    let why = denied(&h, &k, HOME, ADD).await;
    assert!(
        why.contains("op `addEntry`") && why.contains(&format!("{PASS_REAUTH_ENV}=on")),
        "{why}"
    );
    assert!(records(&h).contains("StepUpRequired"));
    // The read asks for none.
    let (s, v) = call(&h, &k, HOME, LIST).await;
    assert_eq!(s, StatusCode::OK, "{v}");

    h.vars.lock().unwrap().insert(PASS_REAUTH_ENV, "on".into());
    let (s, v) = call(&h, &k, HOME, ADD).await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_op_or_a_grant_a_new_version_leaves_out_is_refused_to_its_keys() {
    let h = harness("ordo_pk_version").await;
    let (_, k) = key(&h, json!({ "grant": "billing", "name": "key-a" })).await;
    let (s, v) = call(&h, &k, HOME, ADD).await;
    assert_eq!(s, StatusCode::OK, "{v}");

    // 2.0.0 grants `billing` its read alone.
    let mut grants = cg::stored(&h.pool, "1.0.0").await.expect("reads");
    for g in &mut grants {
        g.ops.retain(|o| g.name != "billing" || o == LIST);
    }
    serve(&h, "2.0.0", &grants).await;
    h.peer.reload_held().await;
    denied(&h, &k, HOME, ADD).await;
    let (s, v) = call(&h, &k, HOME, LIST).await;
    assert_eq!(s, StatusCode::OK, "{v}");

    // 3.0.0 has no `grant billing`.
    grants.retain(|g| g.name != "billing");
    serve(&h, "3.0.0", &grants).await;
    h.peer.reload_held().await;
    denied(&h, &k, HOME, LIST).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_records_no_use_and_a_read_only_key_is_shown_its_reads_alone() {
    let h = harness("ordo_pk_shown").await;
    let (_, all) = key(&h, json!({ "grant": "billing", "name": "key-all" })).await;
    key(
        &h,
        json!({ "grant": "billing", "name": "key-reads", "readOnly": true }),
    )
    .await;
    assert!(matches!(
        h.peer.decide(&all, HOME, GRANT, Some(HOME)),
        PeerDecision::AsItself { .. }
    ));
    match h.peer.decide(&all, HOME, RECORD_USE, Some(HOME)) {
        PeerDecision::Refused { why: Some(why), .. } => {
            assert!(why.contains("a key has none"), "{why}")
        }
        other => panic!("{other:?}"),
    }

    h.pool
        .rows(&format!(
            r#"UPDATE "$artifacts" SET "artifact" = '{}'"#,
            json!({ "ops": [
                { "op": LIST, "kind": "read", "params": [] },
                { "op": ADD, "kind": "write", "params": [] },
            ]})
        ))
        .await
        .expect("the serving document");
    let ops = PeerOps::new(h.pool.clone(), HOME, Arc::new(|| NOW));
    let _ = ops.door.set(h.peer.clone());
    for (name, shown) in [("key-all", vec![ADD, LIST]), ("key-reads", vec![LIST])] {
        let got = ops
            .execute(
                GRANT,
                HOME,
                &BoundParams::default(),
                &format!("grantee:{name}"),
            )
            .await
            .expect("its grant");
        let row = &got.rows[0];
        assert_eq!(row["grants"][0]["ops"], json!(shown), "{name}: {row}");
        assert_eq!(row["ops"].as_array().map(Vec::len), Some(shown.len()));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grant_tied_to_a_name_only_a_key_may_have_is_found_at_boot() {
    let h = harness("ordo_pk_tied").await;
    assert_eq!(h.peer.grant_tied_to_a_key_name(), None);
    let tie = |id: &str| {
        h.vars
            .lock()
            .unwrap()
            .insert("ORDO_GRANTEE_BILLING_CLIENT", id.into())
    };
    tie("billing-app");
    assert_eq!(h.peer.grant_tied_to_a_key_name(), None);
    tie("key-report");
    let why = h.peer.grant_tied_to_a_key_name().expect("found");
    assert!(
        why.contains("ORDO_GRANTEE_BILLING_CLIENT=key-report") && why.contains("another handle"),
        "{why}"
    );
}

/// A call into a tenant that has not let the key in.
async fn not_let_in(h: &Harness, key: &str, space: &str, op: &str) -> Value {
    let (s, v) = call(h, key, space, op).await;
    assert_eq!(
        (s, &v["error"]["code"]),
        (StatusCode::FORBIDDEN, &json!("tenant_not_let_in")),
        "{v}"
    );
    v
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tenants_owner_lets_a_key_in_and_takes_it_out_again() {
    let h = harness("ordo_pk_let_in").await;
    let (_, k) = key(&h, json!({ "grant": "billing", "name": "key-a" })).await;
    let (_, b) = key(&h, json!({ "grant": "billing", "name": "key-b" })).await;
    // Another replica, which reads what is written here at its refresh.
    let other = peer_door(&h.pool, &h.clock, &h.vars);
    other.reload_held().await;
    let other_admits = || {
        matches!(
            other.decide(&k, &h.tenant, LIST, Some(HOME)),
            PeerDecision::LetIn { .. }
        )
    };
    not_let_in(&h, &k, &h.tenant, LIST).await;

    // The owner's alone, and from the one calling space every key has.
    let row = |from: &str| json!({ "grantee": "key-a", "from": from, "on": true });
    let (s, v) = write(&h, &h.tenant, TENANT_MANAGER, true, SET_GRANTEE, row("key")).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, v) = write(&h, &h.tenant, TENANT_OWNER, true, SET_GRANTEE, row("spc_x")).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v.to_string().contains("set `$from` to `key`"), "{v}");
    not_let_in(&h, &k, &h.tenant, LIST).await;

    lets_in(&h, "key-a", true).await;
    for op in [ADD, LIST] {
        let (s, v) = call(&h, &k, &h.tenant, op).await;
        assert_eq!(s, StatusCode::OK, "{op}: {v}");
    }
    let record = records(&h);
    assert!(
        record.contains("grantee-let-in") && record.contains("peer-key"),
        "{record}"
    );
    // Its grant still bounds it, and no other key came with it.
    denied(&h, &k, &h.tenant, GET).await;
    not_let_in(&h, &b, &h.tenant, LIST).await;
    assert!(!other_admits(), "not read there yet");
    other.reload_held().await;
    assert!(other_admits());

    lets_in(&h, "key-a", false).await;
    not_let_in(&h, &k, &h.tenant, LIST).await;
    other.reload_held().await;
    assert!(!other_admits(), "refused there from the refresh on");
    // The deployment's own space is not the tenant's to close.
    let (s, v) = call(&h, &k, HOME, LIST).await;
    assert_eq!(s, StatusCode::OK, "{v}");

    // The list that cannot be read again may have lost the key: it is
    // admitted nowhere until it is read.
    lets_in(&h, "key-a", true).await;
    let rename = |from: &str, to: &str| {
        format!(r#"ALTER TABLE "$spacegrantees" RENAME COLUMN "{from}" TO "{to}""#)
    };
    h.pool.rows(&rename("on", "gone")).await.expect("renamed");
    h.peer.reload_held().await;
    assert!(matches!(
        h.access.token_gate(&k, LIST).await,
        TokenGate::Busy
    ));
    h.pool.rows(&rename("gone", "on")).await.expect("renamed");
    h.peer.reload_held().await;
    let (s, v) = call(&h, &k, &h.tenant, LIST).await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_turned_off_on_another_replica_stops_when_it_is_turned_off_here_again() {
    let h = harness("ordo_pk_off_twice").await;
    let (_, k) = key(&h, json!({ "grant": "billing", "name": "key-a" })).await;
    lets_in(&h, "key-a", true).await;
    // As another replica writes it, before this one has read it.
    h.pool
        .rows(r#"UPDATE "$spacegrantees" SET "on" = false"#)
        .await
        .expect("turned off");
    lets_in(&h, "key-a", false).await;
    not_let_in(&h, &k, &h.tenant, LIST).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_narrowed_to_a_tenant_is_admitted_there_alone_once_let_in() {
    let h = harness("ordo_pk_narrow_in").await;
    let (_, k) = key(
        &h,
        json!({ "grant": "billing", "name": "key-a", "tenant": h.tenant }),
    )
    .await;
    // The narrowing opens nothing: the tenant still decides.
    not_let_in(&h, &k, &h.tenant, LIST).await;
    lets_in(&h, "key-a", true).await;
    let (s, v) = call(&h, &k, &h.tenant, ADD).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    for space in [HOME, "spc_other"] {
        let why = denied(&h, &k, space, LIST).await;
        assert!(why.contains(&format!("space `{}` only", h.tenant)), "{why}");
    }

    // A key narrowed to another space gains nothing from the tenant's row,
    // and `callersOf` does not name it.
    let (_, home) = key(
        &h,
        json!({ "grant": "billing", "name": "key-home", "tenant": HOME }),
    )
    .await;
    lets_in(&h, "key-home", true).await;
    let why = denied(&h, &home, &h.tenant, LIST).await;
    assert!(why.contains("space `home` only"), "{why}");
    let callers = callers_of(&h, LIST).await;
    assert!(callers.contains("grantee:key-a"), "{callers}");
    assert!(!callers.contains("grantee:key-home"), "{callers}");
}

/// `std.space.callersOf` for `op`, as the tenant's owner reads it.
async fn callers_of(h: &Harness, op: &str) -> String {
    let uri = format!("/op/{}?op={op}", ordo_host::platform_ops::CALLERS_OF);
    let (s, v) = send(
        h,
        Request::get(uri)
            .header("x-ordo-space", &h.tenant)
            .header(
                "authorization",
                format!("Bearer {}", token(TENANT_OWNER, false)),
            )
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v["rows"].to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_key_stays_read_only_in_a_tenant_on_another_version() {
    // `recent` reads in 1.0.0, which serves, and writes in 0.9.0.
    const MIXED: &str = "grant mixed as itself {\n  std.journal.list\n  addEntry\n  recent\n}\n";
    let h = harness_serving(
        "ordo_pk_versions",
        PresencePolicy::standard(),
        SETTINGS,
        &[],
        &format!("op recent unbounded =\n  journal[title]\n\n{MIXED}"),
        Some(&format!(
            "op recent($title: text) =\n  set journal {{ title: $title }}\n\n{MIXED}"
        )),
    )
    .await;
    let (_, k) = key(
        &h,
        json!({ "grant": "mixed", "name": "key-a", "readOnly": true }),
    )
    .await;
    h.pins
        .lock()
        .unwrap()
        .insert(h.tenant.clone(), "0.9.0".into());

    // Before it is let in, the tenant's version shows in no answer.
    for op in ["recent", ADD, LIST] {
        let here = not_let_in(&h, &k, &h.tenant, op).await;
        let nowhere = not_let_in(&h, &k, "spc_nowhere", op).await;
        assert_eq!(here["error"]["message"], nowhere["error"]["message"]);
    }

    lets_in(&h, "key-a", true).await;
    let (s, v) = call(&h, &k, &h.tenant, LIST).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    for op in ["recent", ADD] {
        let why = denied(&h, &k, &h.tenant, op).await;
        assert!(why.contains("the key is read only"), "{op}: {why}");
    }
    let callers = callers_of(&h, ADD).await;
    assert!(!callers.contains("grantee:key-a"), "{callers}");

    // Where the serving version answers, `recent` reads.
    let (s, v) = call(&h, &k, HOME, "recent").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    h.pins.lock().unwrap().clear();
    let (s, v) = call(&h, &k, &h.tenant, "recent").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    denied(&h, &k, &h.tenant, ADD).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_and_an_expired_key_are_refused_in_a_tenant_that_let_them_in() {
    let h = harness("ordo_pk_ended_in").await;
    let (row, k) = key(&h, json!({ "grant": "billing", "name": "key-a" })).await;
    let (_, week) = key(
        &h,
        json!({ "grant": "billing", "name": "key-week", "expires": "7d" }),
    )
    .await;
    for name in ["key-a", "key-week"] {
        lets_in(&h, name, true).await;
    }
    for k in [&k, &week] {
        let (s, v) = call(&h, k, &h.tenant, LIST).await;
        assert_eq!(s, StatusCode::OK, "{v}");
    }

    let (s, v) = write(&h, HOME, OWNER, true, REVOKE, json!({ "key": row["id"] })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let why = denied(&h, &k, &h.tenant, LIST).await;
    assert!(why.contains("API key `key-a`: it is revoked"), "{why}");
    h.clock.store(NOW + 7 * DAY, Ordering::SeqCst);
    let why = denied(&h, &week, &h.tenant, LIST).await;
    assert!(why.contains("API key `key-week`: it is expired"), "{why}");

    // Without the real secret, a tenant that let the key in and one that does
    // not exist answer as they do to any stranger.
    let id = row["id"].as_str().unwrap();
    let guess = format!("ordo-key-v1:{id}:{}", "0".repeat(64));
    let stranger = denied(&h, "not-a-token", &h.tenant, LIST).await;
    for space in [h.tenant.as_str(), "spc_nowhere"] {
        assert_eq!(denied(&h, &guess, space, LIST).await, stranger, "{space}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn in_a_tenant_an_op_that_asks_for_a_reauth_is_refused_to_a_key_until_the_setting() {
    let h = harness_asking(
        "ordo_pk_reauth_in",
        PresencePolicy::standard(),
        SETTINGS,
        &[ADD],
    )
    .await;
    let (_, k) = key(&h, json!({ "grant": "billing", "name": "key-a" })).await;
    lets_in(&h, "key-a", true).await;
    let why = denied(&h, &k, &h.tenant, ADD).await;
    assert!(
        why.contains("op `addEntry`") && why.contains(&format!("{PASS_REAUTH_ENV}=on")),
        "{why}"
    );
    let (s, v) = call(&h, &k, &h.tenant, LIST).await;
    assert_eq!(s, StatusCode::OK, "{v}");

    h.vars.lock().unwrap().insert(PASS_REAUTH_ENV, "on".into());
    let (s, v) = call(&h, &k, &h.tenant, ADD).await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

struct NoMarkedOps;

impl DownloadSource for NoMarkedOps {
    fn ops(&self) -> Vec<DownloadOp> {
        Vec::new()
    }
    fn record(&self, _: &str, _: &str, _: Option<&str>, _: &[String]) {}
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_downloads_no_persons_data() {
    let h = harness("ordo_pk_download").await;
    let (_, k) = key(&h, json!({ "grant": "everything", "name": "key-a" })).await;
    let app = ordo_api::download::router(
        h.state.clone(),
        None,
        DownloadState::new(Arc::new(NoMarkedOps), DownloadLimits::DEFAULT),
    );
    let resp = app
        .oneshot(
            Request::get("/download")
                .header("x-ordo-space", HOME)
                .header("authorization", format!("Bearer {k}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    let why = String::from_utf8_lossy(&body);
    assert!(why.contains("closed to an API key"), "{why}");
    assert!(records(&h).contains("DownloadNotForCaller"));
}

/// Counts the files the door let through, and stores none.
#[derive(Default)]
struct CountedFiles(AtomicU64);

#[async_trait::async_trait]
impl BlobPort for CountedFiles {
    async fn write(&self, _: &BlobRequest, _: u64, _: &str, _: BlobBody) -> Result<(), ApiError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn meta(&self, _: &BlobRequest) -> Result<BlobMeta, ApiError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(ApiError::new(ErrorCode::NotFound, "none"))
    }
    async fn read(&self, _: &BlobRequest, _: u64, _: Option<u64>) -> Result<BlobRead, ApiError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(ApiError::new(ErrorCode::NotFound, "none"))
    }
}

/// `POST /fn/total` over a runner that counts its runs.
#[derive(Default)]
struct CountedRuns(AtomicU64);

impl FunctionRunner for CountedRuns {
    fn spec(&self, name: &str) -> Option<OpSpec> {
        let mut spec = ordo_host::platform_ops::specs()
            .into_iter()
            .find(|s| s.name == REVOKE)?;
        spec.name = name.into();
        spec.params.clear();
        Some(spec)
    }
    fn call<'a>(
        &'a self,
        _: FnInvocation,
    ) -> futures::future::BoxFuture<'a, Result<Value, ExecError>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(Value::Null) })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_reaches_no_file_and_no_function_its_grant_does_not_name() {
    let h = harness("ordo_pk_files").await;
    let (_, k) = key(&h, json!({ "grant": "billing", "name": "key-a" })).await;
    let files = Arc::new(CountedFiles::default());
    let runs = Arc::new(CountedRuns::default());
    let app = ordo_api::router_with_blobs(
        h.state.clone(),
        BlobState {
            port: files.clone(),
            limits: BlobLimits::DEFAULT,
        },
    )
    .merge(ordo_api::function_routes(h.state.clone(), runs.clone()));
    for (method, uri) in [
        ("PUT", "/blob/journal/title/j_1"),
        ("GET", "/blob/0123456789abcdef0123456789abcdef"),
        ("GET", "/blob/0123456789abcdef0123456789abcdef/meta"),
        ("POST", "/fn/total"),
    ] {
        let body = if method == "GET" { "" } else { "{}" };
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("x-ordo-space", HOME)
                    .header("content-type", "application/json")
                    .header("content-length", body.len().to_string())
                    .header("authorization", format!("Bearer {k}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {uri}");
    }
    assert_eq!(files.0.load(Ordering::SeqCst), 0, "no file was touched");
    assert_eq!(runs.0.load(Ordering::SeqCst), 0, "no function ran");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_open_live_read_ends_when_its_key_is_revoked() {
    use futures::StreamExt;
    let h = harness("ordo_pk_live").await;
    let (row, k) = key(&h, json!({ "grant": "billing", "name": "key-a" })).await;
    let open = |uri: &str| {
        let req = Request::get(uri)
            .header("x-ordo-space", HOME)
            .header("authorization", format!("Bearer {k}"))
            .body(Body::empty())
            .unwrap();
        router(h.state.clone()).oneshot(req)
    };
    // A shared stream names no op, so it opens to no key.
    assert_eq!(open("/live").await.unwrap().status(), StatusCode::FORBIDDEN);

    let resp = open(&format!("/op/{LIST}?live=1")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut frames = resp.into_body().into_data_stream();
    let first = tokio::time::timeout(Duration::from_secs(10), frames.next())
        .await
        .expect("the rows in time")
        .expect("a frame")
        .expect("its bytes");
    assert!(String::from_utf8_lossy(&first).contains("rows"));

    let (s, v) = write(&h, HOME, OWNER, true, REVOKE, json!({ "key": row["id"] })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    h.state.live_streams.recheck_now();
    let rest = tokio::time::timeout(Duration::from_secs(10), async {
        let mut all = String::new();
        while let Some(Ok(frame)) = frames.next().await {
            all.push_str(&String::from_utf8_lossy(&frame));
        }
        all
    })
    .await
    .expect("the feed ends");
    assert!(rest.contains("event: error"), "{rest}");
}
