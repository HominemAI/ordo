//! Step 9, the Shares and links screen and the Security log screen
//! (`plan-console.md` 4.7 and 4.8): a tenant's links with their state, its
//! shares, revoking either, the deployment's own security record (G8), a
//! tenant's record and the console's own audit log, all through the
//! console's one client to the door. And the Grantees screen
//! (`plan-federation-service-spaces.md` I8): a tenant's list of the calling
//! spaces it let in, a row turned off and on again.
//!
//! The console is on the identity service (`support/identity.rs`) and calls
//! the door as the person signed in there. The door's check is the real
//! one, served in-process; the answers behind it are stand-ins over
//! memory (`support/tenants_door.rs`, `support/shares_door.rs`);
//! `ordo-host/tests/deployment_security.rs` runs the real G8 against
//! Postgres.
//!
//! Needs the conformance cluster for the console's own database
//! (`scripts/conformance-pg.sh start`).

mod support {
    pub mod identity;
    pub mod people_door;
    pub mod shares_door;
    pub mod tenant_ops_door;
    pub mod tenants_door;
    pub mod usage_door;
}

use axum::http::StatusCode;
use serde_json::{json, Value};
use support::shares_door::{
    BEN, GONE, GRANTEES, LINKS, LIVE, OLD_TEAM, SEAT, SECEVENTS_OP, SETTER, TEAM, USED_UP, VIEWER,
};
use support::tenant_ops_door::boot;
use support::tenants_door::{MINE, THEIRS};

fn find<'a>(rows: &'a [Value], id: &str) -> &'a Value {
    rows.iter()
        .find(|r| r["id"] == id)
        .unwrap_or_else(|| panic!("no {id} in {rows:?}"))
}

fn ids(rows: &Value) -> Vec<u64> {
    rows.as_array()
        .unwrap()
        .iter()
        .map(|r| r["index"].as_u64().unwrap())
        .collect()
}

// ═════════════════════════════════ tests ═════════════════════════════════

#[tokio::test(flavor = "multi_thread")]
async fn a_tenants_links_and_shares_show_with_a_fresh_touch() {
    let h = boot("s", "list").await;
    let path = format!("shares?tenant={MINE}");
    // With an old touch a person stays in the deployment's own space.
    let refused = h.get(&path).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    assert_eq!(refused.body["error"], "step_up_required");

    h.touch();
    let a = h.get(&path).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    let links = a.body["links"].as_array().unwrap();
    assert_eq!(links.len(), 3);
    let live = find(links, LIVE);
    assert_eq!(live["state"], "live");
    assert_eq!(live["opens"], 5);
    assert_eq!(live["devices"], 3);
    assert_eq!(live["locked"], true);
    assert_eq!(live["hasPassword"], true);
    assert_eq!(find(links, USED_UP)["state"], "used-up");
    assert_eq!(find(links, GONE)["state"], "revoked");
    assert_eq!(a.body["shares"][0]["seat"], SEAT);
    // No secret and no hash has a field to arrive in.
    let text = a.body.to_string();
    assert!(!text.contains("hash") && !text.contains("secret"), "{text}");

    // An admin reads every tenant's, a member of it or not (owner,
    // 2026-10-29).
    let theirs = h.get(&format!("shares?tenant={THEIRS}")).await;
    assert_eq!(theirs.status, StatusCode::OK, "{}", theirs.body);
    assert!(h.door.ran(THEIRS, LINKS));
    let bad = h.get("shares?tenant=a%20b").await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}

#[tokio::test(flavor = "multi_thread")]
async fn revoking_a_link_or_a_share_needs_a_fresh_touch_and_leaves_an_audit_row() {
    let h = boot("s", "revoke").await;
    let body = json!({"tenant": MINE, "link": LIVE});
    let refused = h.post("shares/revoke-link", body.clone()).await;
    assert_eq!(refused.body["error"], "step_up_required");
    assert_eq!(h.door.shares.link_state(LIVE).as_deref(), Some("live"));

    h.touch();
    let done = h.post("shares/revoke-link", body).await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(h.door.shares.link_state(LIVE).as_deref(), Some("revoked"));
    let gone = h
        .post("shares/revoke-share", json!({"tenant": MINE, "seat": SEAT}))
        .await;
    assert_eq!(gone.status, StatusCode::OK, "{}", gone.body);
    assert_eq!(h.door.shares.share_count(), 0);
    // The door's own refusal comes back in its words.
    let again = h
        .post("shares/revoke-share", json!({"tenant": MINE, "seat": SEAT}))
        .await;
    assert_eq!(again.body["error"], "deployment_refused", "{}", again.body);

    // The person's touch runs out: a revoke asks again.
    h.console.clock().advance(400);
    let stale = h
        .post(
            "shares/revoke-link",
            json!({"tenant": MINE, "link": USED_UP}),
        )
        .await;
    assert_eq!(stale.body["error"], "step_up_required", "{}", stale.body);

    let audit = h.audit().await;
    for (action, outcome) in [
        ("shares.revoke_link", "ok"),
        ("shares.revoke_share", "ok"),
        ("shares.revoke_link", "refused:step_up_required"),
    ] {
        assert!(
            audit.iter().any(|(a, o)| a == action && o == outcome),
            "{action} {outcome}: {audit:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_security_log_reads_the_deployment_a_tenant_and_the_console() {
    let h = boot("s", "log").await;
    // G8: the deployment's own record, newest first, with no touch.
    let a = h.get("security?source=deployment").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(ids(&a.body["events"]), vec![4, 3, 2, 1, 0]);
    assert!(a.body["before"].is_null(), "one page: {}", a.body);
    let a = h.get("security?source=deployment&limit=2").await;
    assert_eq!(ids(&a.body["events"]), vec![4, 3]);
    assert_eq!(a.body["before"], 3);
    let a = h.get("security?source=deployment&limit=2&before=3").await;
    assert_eq!(ids(&a.body["events"]), vec![2, 1]);
    let a = h.get("security?source=deployment&kind=enrolment").await;
    assert_eq!(ids(&a.body["events"]), vec![4, 2]);
    let a = h
        .get(&format!("security?source=deployment&tenant={MINE}"))
        .await;
    assert_eq!(ids(&a.body["events"]), vec![2, 1]);

    // A tenant's own record leaves the home space: it needs a touch.
    let path = format!("security?source=tenant&tenant={MINE}");
    let refused = h.get(&path).await;
    assert_eq!(refused.body["error"], "step_up_required");
    h.touch();
    let a = h.get(&path).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["events"][0]["count"], 2);
    let theirs = h
        .get(&format!("security?source=tenant&tenant={THEIRS}"))
        .await;
    assert_eq!(theirs.status, StatusCode::OK, "{}", theirs.body);
    assert!(h.door.ran(THEIRS, SECEVENTS_OP));

    // The console's own audit log, newest first, by action.
    h.post("shares/revoke-link", json!({"tenant": MINE, "link": LIVE}))
        .await;
    let a = h.get("security?source=console").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    let events = a.body["events"].as_array().unwrap();
    assert!(!events.is_empty());
    assert!(events
        .windows(2)
        .all(|w| w[0]["id"].as_u64() > w[1]["id"].as_u64()));
    let a = h.get("security?source=console&action=shares.revoke").await;
    let events = a.body["events"].as_array().unwrap();
    assert!(!events.is_empty());
    assert!(events
        .iter()
        .all(|e| e["action"].as_str().unwrap().starts_with("shares.revoke")));

    let bad = h.get("security?source=elsewhere").await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tenants_grantees_show_with_a_fresh_touch() {
    let h = boot("s", "grantees").await;
    let path = format!("grantees?tenant={MINE}");
    // With an old touch a person stays in the deployment's own space.
    let refused = h.get(&path).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    assert_eq!(refused.body["error"], "step_up_required");

    h.touch();
    let a = h.get(&path).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["tenant"], MINE);
    let rows = a.body["grantees"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    let team = rows.iter().find(|r| r["from"] == TEAM).unwrap();
    assert_eq!(team["grantee"], VIEWER);
    assert_eq!(team["on"], true);
    assert_eq!(team["by"], BEN);
    assert!(team["at"].as_u64().unwrap() > 0);
    assert_eq!(
        rows.iter().find(|r| r["from"] == OLD_TEAM).unwrap()["on"],
        false
    );

    let theirs = h.get(&format!("grantees?tenant={THEIRS}")).await;
    assert_eq!(theirs.status, StatusCode::OK, "{}", theirs.body);
    assert!(h.door.ran(THEIRS, GRANTEES));
    let bad = h.get("grantees?tenant=a%20b").await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}

/// The plan's risk for I8: "An owner cannot turn a row off". Here an owner
/// turns off a row another owner set, and on again, with a fresh touch; a
/// refusal comes back in the door's words, with its fix.
#[tokio::test(flavor = "multi_thread")]
async fn an_owner_turns_off_a_row_someone_else_set_and_on_again() {
    let h = boot("s", "grantee_set").await;
    let off = json!({"tenant": MINE, "grantee": VIEWER, "from": TEAM, "on": false});
    let refused = h.post("grantees/set", off.clone()).await;
    assert_eq!(refused.body["error"], "step_up_required");
    assert_eq!(
        h.door.shares.grantee_row(VIEWER, TEAM),
        Some((true, BEN.to_string()))
    );

    h.touch();
    let done = h.post("grantees/set", off).await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(done.body["row"]["outcome"], "turned off");
    assert_eq!(
        h.door.shares.grantee_row(VIEWER, TEAM),
        Some((false, SETTER.to_string()))
    );
    let on = h
        .post(
            "grantees/set",
            json!({"tenant": MINE, "grantee": VIEWER, "from": TEAM, "on": true}),
        )
        .await;
    assert_eq!(on.status, StatusCode::OK, "{}", on.body);
    assert_eq!(on.body["row"]["outcome"], "let in");
    assert!(h.door.shares.grantee_row(VIEWER, TEAM).unwrap().0);

    // The door's refusal comes back in its words, naming the fix.
    let wrong = h
        .post(
            "grantees/set",
            json!({"tenant": MINE, "grantee": "Viewer", "from": TEAM, "on": true}),
        )
        .await;
    assert_eq!(wrong.body["error"], "deployment_refused", "{}", wrong.body);
    assert!(wrong.body.to_string().contains("Fix:"), "{}", wrong.body);
    // A body the console cannot send: refused before the door.
    let bad = h
        .post(
            "grantees/set",
            json!({"tenant": MINE, "grantee": VIEWER, "from": "a b", "on": true}),
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST, "{}", bad.body);

    let audit = h.audit().await;
    for (action, outcome) in [
        ("grantees.set", "ok"),
        ("grantees.set", "refused:step_up_required"),
    ] {
        assert!(
            audit.iter().any(|(a, o)| a == action && o == outcome),
            "{action} {outcome}: {audit:?}"
        );
    }
}

/// The page on a deployment nothing has been applied to names that and the
/// step that applies a program; a busy deployment is still called busy.
#[tokio::test(flavor = "multi_thread")]
async fn a_deployment_with_no_program_is_named_and_a_busy_one_is_busy() {
    let h = boot("s", "noprogram").await;
    h.touch();
    let path = format!("shares?tenant={MINE}");

    *h.door.active.lock().unwrap() = Some(None);
    let none = h.get(&path).await;
    assert_eq!(none.status, StatusCode::CONFLICT, "{}", none.body);
    assert_eq!(none.body["error"], "no_program", "{}", none.body);
    let said = none.body["message"].as_str().unwrap_or_default();
    assert!(
        said.contains("No program has been applied"),
        "{}",
        none.body
    );
    assert!(said.contains("ordo apply"), "{}", none.body);

    *h.door.active.lock().unwrap() = Some(Some("v1"));
    *h.door.busy.lock().unwrap() = true;
    let busy = h.get(&path).await;
    assert_eq!(
        busy.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        busy.body
    );
    assert_eq!(busy.body["error"], "deployment_busy", "{}", busy.body);
}
