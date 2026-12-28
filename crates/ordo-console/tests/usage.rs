//! Step 7, the Usage screen's routes (`plan-console.md` 4.9 and 4.11):
//! usage per tenant and for the whole deployment over a range, the quotas
//! and a change to one, and the slow ops table, all through the console's
//! one client to the door.
//!
//! The console is on the identity service (`support/identity.rs`) and calls
//! the door as the person signed in there. The door's check is the real
//! one, served in-process; the answers behind it are stand-ins over
//! memory (`support/tenants_door.rs`, `support/usage_door.rs`);
//! `ordo-host/tests/deployment_quotas.rs` runs the real quota ops against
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
use support::tenant_ops_door::{boot, H, HOME};
use support::tenants_door::{HELD, MINE, THEIRS};
use support::usage_door::PERIODS;

async fn quotas(h: &H) -> Vec<Value> {
    let a = h.get("usage/quotas").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    a.body["quotas"].as_array().unwrap().clone()
}

fn find<'a>(rows: &'a [Value], id: &str) -> &'a Value {
    rows.iter()
        .find(|r| r["id"] == id)
        .unwrap_or_else(|| panic!("no {id} in {rows:?}"))
}

/// A day ending at the door's clock.
const DAY: &str = "from=1799913600&to=1800000000";

// ═════════════════════════════════ tests ═════════════════════════════════

#[tokio::test(flavor = "multi_thread")]
async fn usage_reads_one_tenant_and_the_whole_deployment_with_each_tenants_share() {
    let h = boot("u", "usage_read").await;

    // One tenant: its periods, oldest first.
    let one = h.get(&format!("usage?{DAY}&tenant={MINE}")).await;
    assert_eq!(one.status, StatusCode::OK, "{}", one.body);
    assert_eq!(one.body["scope"], "tenant");
    let periods = one.body["periods"].as_array().unwrap();
    assert_eq!(periods.len() as u64, PERIODS);
    assert!(periods[0]["start"].as_u64() < periods[1]["start"].as_u64());
    assert_eq!(periods[0]["requests"], 10);
    assert_eq!(periods[0]["rowsReturned"], 20);
    assert_eq!(one.body["total"]["requests"], 10 * PERIODS);

    // The deployment: its own space and every tenant, summed, with each
    // one's share, and the period a tenant's database did not answer.
    let all = h.get(&format!("usage?{DAY}")).await;
    assert_eq!(all.status, StatusCode::OK, "{}", all.body);
    assert_eq!(all.body["scope"], "deployment");
    assert_eq!(all.body["home"], HOME);
    assert_eq!(all.body["total"]["requests"], (10 + 5 + 1) * PERIODS);
    let by = all.body["byTenant"].as_array().unwrap();
    assert_eq!(find(by, MINE)["requests"], 10 * PERIODS);
    assert_eq!(find(by, MINE)["name"], "Acme");
    assert_eq!(find(by, THEIRS)["requests"], 5 * PERIODS);
    assert_eq!(find(by, HOME)["requests"], PERIODS);
    let gaps = all.body["gaps"].as_array().unwrap();
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert_eq!(gaps[0]["space"], HELD);
    assert!(all.body["missing"].as_array().unwrap().is_empty());

    // What the console would never send to the door.
    for bad in [
        "usage?from=10&to=5".to_string(),
        "usage?from=0&to=99999999".to_string(),
        format!("usage?{DAY}&tenant=a/b"),
        "usage".to_string(),
    ] {
        let a = h.get(&bad).await;
        assert_eq!(a.status, StatusCode::BAD_REQUEST, "{bad}: {}", a.body);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quota_change_needs_a_fresh_touch_and_leaves_an_audit_row() {
    let h = boot("u", "usage_quota").await;
    let before = quotas(&h).await;
    assert_eq!(before.len(), 1);
    assert_eq!(before[0]["space"], MINE);
    assert_eq!(before[0]["used"], 40);

    let change = json!({"space": MINE, "quantity": "rows_returned", "limit": 5000,
                        "grace": 500, "periodSecs": 86400});
    // A touch too old: the page is asked for a new one.
    let refused = h.post("usage/quotas/set", change.clone()).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    assert_eq!(refused.body["error"], "step_up_required");
    assert!(h.door.usage.quota_of(MINE, "rows_returned").is_none());

    h.touch();
    let set = h.post("usage/quotas/set", change.clone()).await;
    assert_eq!(set.status, StatusCode::OK, "{}", set.body);
    assert_eq!(set.body["quota"]["limit"], 5000);
    assert_eq!(quotas(&h).await.len(), 2);
    assert_eq!(
        h.door.usage.quota_of(MINE, "rows_returned").unwrap()["periodSecs"],
        86400
    );

    // The door's own refusal comes back in its words.
    let writes = h
        .post(
            "usage/quotas/set",
            json!({"space": MINE, "quantity": "writes", "limit": 1, "grace": 0,
                   "periodSecs": 60}),
        )
        .await;
    assert_eq!(
        writes.body["error"], "deployment_refused",
        "{}",
        writes.body
    );
    // What the console checks itself.
    for bad in [
        json!({"space": "a b", "quantity": "requests", "limit": 1, "grace": 0, "periodSecs": 60}),
        json!({"space": MINE, "quantity": "requests", "limit": -1, "grace": 0, "periodSecs": 60}),
        json!({"space": MINE, "quantity": "requests"}),
    ] {
        let a = h.post("usage/quotas/set", bad.clone()).await;
        assert_eq!(a.status, StatusCode::BAD_REQUEST, "{bad}: {}", a.body);
    }

    // The person's touch runs out: a change asks again.
    h.console.clock().advance(400);
    let stale = h.post("usage/quotas/set", change).await;
    assert_eq!(stale.body["error"], "step_up_required", "{}", stale.body);

    let audit = h.audit().await;
    assert!(
        audit
            .iter()
            .any(|(a, o)| a == "usage.set_quota" && o == "ok"),
        "{audit:?}"
    );
    assert!(
        audit
            .iter()
            .any(|(a, o)| a == "usage.set_quota" && o == "refused:step_up_required"),
        "{audit:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_ops_name_the_node_and_carry_mean_time_and_tier() {
    let h = boot("u", "usage_slow").await;
    let a = h.get("usage/slow-ops").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["node"], "node-a");
    assert_eq!(a.body["since"], support::identity::START - 7200);
    let ops = a.body["ops"].as_array().unwrap();
    assert_eq!(ops.len(), 3);
    let op = |name: &str| ops.iter().find(|o| o["op"] == name).unwrap().clone();
    assert_eq!(op("listTasks")["meanMicros"], 5_000);
    assert_eq!(op("listTasks")["tier"], "sql");
    assert_eq!(op("searchNotes")["meanMicros"], 200_000);
    assert_eq!(op("searchNotes")["tier"], "bounded-host");

    // With no session, nothing.
    h.sign_out();
    let a = h.get("usage/slow-ops").await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED, "{}", a.body);
}

/// The page on a deployment nothing has been applied to names that and the
/// step that applies a program; a busy deployment is still called busy.
#[tokio::test(flavor = "multi_thread")]
async fn a_deployment_with_no_program_is_named_and_a_busy_one_is_busy() {
    let h = boot("u", "noprogram").await;
    h.touch();
    let path = format!("usage?{DAY}");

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
