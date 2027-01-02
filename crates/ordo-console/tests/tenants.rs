//! Step 5, the Tenants screen's routes (`plan-console.md` 4.4): list,
//! create, reap, pause and resume in the home space, and a tenant's own
//! export, delete and bucket ops, all through the console's one client to
//! the door.
//!
//! The console is on the identity service (`support/identity.rs`) and calls
//! the door as the person signed in there. The door's check is the real
//! one, served in-process; the tenant ops behind it are a stand-in over
//! memory (`support/tenants_door.rs`); `ordo-host/tests/deployment_tenants.rs`
//! runs the real ones against Postgres.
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
use support::tenant_ops_door::{boot, H};
use support::tenants_door::{self, CASE_MATURED, CASE_PAUSED, HELD, MINE, STUCK, THEIRS};

async fn tenants(h: &H) -> Vec<Value> {
    let a = h.get("tenants").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    a.body["tenants"].as_array().unwrap().clone()
}

fn find<'a>(rows: &'a [Value], id: &str) -> &'a Value {
    rows.iter()
        .find(|r| r["id"] == id)
        .unwrap_or_else(|| panic!("no {id} in {rows:?}"))
}

// ═════════════════════════════════ tests ═════════════════════════════════

#[tokio::test(flavor = "multi_thread")]
async fn the_list_shows_status_usage_and_the_tenants_held_closed() {
    let h = boot("t", "tenants_list").await;
    let rows = tenants(&h).await;
    assert_eq!(rows.len(), 4);
    let mine = find(&rows, MINE);
    assert_eq!(mine["status"], "active");
    // The person signed in is a deployment person: no role in any tenant,
    // and the door's word on what they may call there.
    for id in [MINE, THEIRS] {
        let t = find(&rows, id);
        assert!(t["yourRole"].is_null(), "{t}");
        assert!(t["yourDeploymentOps"]
            .as_array()
            .unwrap()
            .contains(&json!(tenants_door::EXPORT)));
    }
    assert_eq!(find(&rows, STUCK)["yourDeploymentOps"], json!([]));
    assert_eq!(mine["usage"]["writes"], 42);
    assert_eq!(find(&rows, STUCK)["status"], "provisioning");
    // `/health/ready` names a tenant held closed, and the list says why.
    assert_eq!(
        find(&rows, HELD)["quarantined"],
        "the chain moved backwards"
    );
    assert!(find(&rows, THEIRS)["quarantined"].is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn create_pause_resume_and_reap_need_a_fresh_touch_and_leave_audit_rows() {
    let h = boot("t", "tenants_writes").await;

    // A touch too old: the page is asked for a new one.
    let refused = h.post("tenants/create", json!({"name": "New Co"})).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    assert_eq!(refused.body["error"], "step_up_required");
    h.touch();

    // The owner is required, as at the door, and the refusal says what to
    // enter.
    let unowned = h.post("tenants/create", json!({"name": "New Co"})).await;
    assert_eq!(unowned.status, StatusCode::BAD_REQUEST, "{}", unowned.body);
    assert!(unowned.body["message"]
        .as_str()
        .unwrap()
        .contains("`owner` is required: enter the id"));
    let blank = h
        .post("tenants/create", json!({"name": "New Co", "owner": "  "}))
        .await;
    assert_eq!(blank.status, StatusCode::BAD_REQUEST, "{}", blank.body);
    let made = h
        .post(
            "tenants/create",
            json!({"name": "New Co", "owner": "prn_new"}),
        )
        .await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.body);
    let id = made.body["created"]["space"].as_str().unwrap().to_string();
    let rows = tenants(&h).await;
    assert_eq!(find(&rows, &id)["name"], "New Co");
    assert!(find(&rows, &id)["yourRole"].is_null(), "not theirs");

    // A name of nothing is refused at the console.
    let bad = h.post("tenants/create", json!({"name": "  "})).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST, "{}", bad.body);

    // Pause with a reason from the closed list, then resume.
    let paused = h
        .post("tenants/pause", json!({"tenant": MINE, "note": "billing"}))
        .await;
    assert_eq!(paused.status, StatusCode::OK, "{}", paused.body);
    let rows = tenants(&h).await;
    assert_eq!(find(&rows, MINE)["status"], "paused");
    assert_eq!(find(&rows, MINE)["pausedNote"], "billing");
    let free_text = h
        .post("tenants/pause", json!({"tenant": THEIRS, "note": "late"}))
        .await;
    assert_eq!(
        free_text.status,
        StatusCode::FORBIDDEN,
        "{}",
        free_text.body
    );
    assert_eq!(free_text.body["error"], "deployment_refused");
    let resumed = h.post("tenants/resume", json!({"tenant": MINE})).await;
    assert_eq!(resumed.status, StatusCode::OK, "{}", resumed.body);
    assert_eq!(find(&tenants(&h).await, MINE)["status"], "active");

    // Reap the one stuck in provisioning; a serving one is refused.
    let reaped = h.post("tenants/reap", json!({"tenant": STUCK})).await;
    assert_eq!(reaped.status, StatusCode::OK, "{}", reaped.body);
    assert!(tenants(&h).await.iter().all(|r| r["id"] != STUCK));
    let serving = h.post("tenants/reap", json!({"tenant": MINE})).await;
    assert_eq!(
        serving.body["error"], "deployment_refused",
        "{}",
        serving.body
    );

    // An id the door would not take never leaves the console.
    let odd = h.post("tenants/pause", json!({"tenant": "a/b"})).await;
    assert_eq!(odd.status, StatusCode::BAD_REQUEST, "{}", odd.body);

    // The person's touch runs out: writes ask again.
    h.console.clock().advance(400);
    let stale = h.post("tenants/resume", json!({"tenant": MINE})).await;
    assert_eq!(stale.body["error"], "step_up_required", "{}", stale.body);

    let audit = h.audit().await;
    for action in [
        "tenants.create",
        "tenants.pause",
        "tenants.resume",
        "tenants.reap",
    ] {
        assert!(
            audit.iter().any(|(a, o)| a == action && o == "ok"),
            "{action}: {audit:?}"
        );
    }
    assert!(audit
        .iter()
        .any(|(a, o)| a == "tenants.create" && o == "refused:step_up_required"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tenants_own_ops_reach_it_with_a_fresh_touch() {
    let h = boot("t", "tenants_own").await;
    // Without a fresh touch, the console never calls the tenant.
    let refused = h.post("tenants/export", json!({"tenant": MINE})).await;
    assert_eq!(refused.body["error"], "step_up_required");
    h.touch();

    let exported = h.post("tenants/export", json!({"tenant": MINE})).await;
    assert_eq!(exported.status, StatusCode::OK, "{}", exported.body);
    assert_eq!(exported.body["exported"]["space"], MINE);
    assert_eq!(exported.body["exported"]["bundle"], "0001");
    // An admin holds these ops in every tenant, a member of it or not
    // (owner, 2026-10-29).
    let theirs = h.post("tenants/export", json!({"tenant": THEIRS})).await;
    assert_eq!(theirs.status, StatusCode::OK, "{}", theirs.body);
    assert!(h.door.ran(THEIRS, tenants_door::EXPORT));

    let attached = h
        .post(
            "tenants/attach-bucket",
            json!({"tenant": MINE, "endpoint": "https://s3.example.com", "region": "eu-1",
                   "bucket": "acme-files", "credential": "acme", "platformSealed": true}),
        )
        .await;
    assert_eq!(attached.status, StatusCode::OK, "{}", attached.body);
    assert_eq!(attached.body["attached"]["bucket"], "acme-files");
    let detached = h
        .post("tenants/detach-bucket", json!({"tenant": MINE}))
        .await;
    assert_eq!(detached.status, StatusCode::OK, "{}", detached.body);

    // Delete needs the id typed back.
    let wrong = h
        .post("tenants/delete", json!({"tenant": MINE, "confirm": "Acme"}))
        .await;
    assert_eq!(wrong.status, StatusCode::BAD_REQUEST, "{}", wrong.body);
    assert_eq!(h.door.tenants.status_of(MINE).as_deref(), Some("active"));
    let deleted = h
        .post("tenants/delete", json!({"tenant": MINE, "confirm": MINE}))
        .await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.body);
    assert_eq!(h.door.tenants.status_of(MINE).as_deref(), Some("deleted"));
}

/// **Owner succession from the console** (owner, 2026-10-24): the open
/// cases with their maturity and objections, a succession opened from the
/// successor's typed id, a paused case resolved, a matured one completed.
/// Every write needs a fresh touch and leaves an audit row; succession runs in
/// the home space, so every tenant is reached.
#[tokio::test(flavor = "multi_thread")]
async fn succession_lists_opens_resolves_and_completes_with_a_fresh_touch() {
    let h = boot("t", "tenants_succession").await;
    let listed = h.get("tenants/successions").await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.body);
    let cases = listed.body["cases"].as_array().unwrap().clone();
    let paused = cases
        .iter()
        .find(|c| c["case"] == CASE_PAUSED)
        .expect("the paused case");
    assert_eq!(paused["paused"], true);
    assert_eq!(paused["objections"][0]["objector"], "prn_mia");
    assert_eq!(
        cases.iter().find(|c| c["case"] == CASE_MATURED).unwrap()["mature"],
        true
    );

    // Writes ask for a fresh touch.
    let refused = h
        .post(
            "tenants/succession/open",
            json!({"tenant": THEIRS, "principal": "prn_new", "evidence": "contract-holder",
                   "departed": ["prn_gone"]}),
        )
        .await;
    assert_eq!(refused.body["error"], "step_up_required");
    h.touch();

    // Open, from the successor's typed id; the door checks the evidence.
    let opened = h
        .post(
            "tenants/succession/open",
            json!({"tenant": THEIRS, "principal": "prn_new", "evidence": "contract-holder",
                   "reference": "MSA-2", "departed": ["prn_gone"]}),
        )
        .await;
    assert_eq!(opened.status, StatusCode::OK, "{}", opened.body);
    assert_eq!(opened.body["opened"]["outcome"], "opened");
    let bad = h
        .post(
            "tenants/succession/open",
            json!({"tenant": THEIRS, "principal": "prn_new", "evidence": "a hunch",
                   "departed": ["prn_gone"]}),
        )
        .await;
    assert_eq!(bad.body["error"], "deployment_refused", "{}", bad.body);
    let nobody = h
        .post(
            "tenants/succession/open",
            json!({"tenant": THEIRS, "principal": "prn_new", "evidence": "contract-holder",
                   "departed": []}),
        )
        .await;
    assert_eq!(nobody.status, StatusCode::BAD_REQUEST, "{}", nobody.body);
    let odd = h
        .post(
            "tenants/succession/open",
            json!({"tenant": THEIRS, "principal": "a b", "evidence": "contract-holder",
                   "departed": ["prn_gone"]}),
        )
        .await;
    assert_eq!(odd.status, StatusCode::BAD_REQUEST, "{}", odd.body);

    // A paused case cannot be completed until it is resolved.
    let blocked = h
        .post(
            "tenants/succession/complete",
            json!({"tenant": HELD, "case": CASE_PAUSED}),
        )
        .await;
    assert_eq!(
        blocked.body["error"], "deployment_refused",
        "{}",
        blocked.body
    );
    let resumed = h
        .post(
            "tenants/succession/resolve",
            json!({"case": CASE_PAUSED, "decision": "resume", "reason": "evidence-rechecked"}),
        )
        .await;
    assert_eq!(resumed.status, StatusCode::OK, "{}", resumed.body);
    assert_eq!(resumed.body["resolved"]["decision"], "resume");

    // The matured one completes, keeping grants when asked.
    let done = h
        .post(
            "tenants/succession/complete",
            json!({"tenant": THEIRS, "case": CASE_MATURED, "endGrants": false}),
        )
        .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(done.body["succeeded"]["outcome"], "succeeded");
    assert_eq!(done.body["succeeded"]["endsGrants"], false);
    let done = h
        .post(
            "tenants/succession/complete",
            json!({"tenant": HELD, "case": CASE_PAUSED}),
        )
        .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(
        done.body["succeeded"]["delegationsEnded"][0],
        "dlg_1@agent_x"
    );
    let left = h.get("tenants/successions").await.body["cases"]
        .as_array()
        .unwrap()
        .clone();
    assert!(left
        .iter()
        .all(|c| c["case"] != CASE_MATURED && c["case"] != CASE_PAUSED));

    let audit = h.audit().await;
    for action in [
        "tenants.succession_open",
        "tenants.succession_resolve",
        "tenants.succession_complete",
    ] {
        assert!(
            audit.iter().any(|(a, o)| a == action && o == "ok"),
            "{action}: {audit:?}"
        );
    }
}

/// With nothing applied the list of tenants still answers, empty.
#[tokio::test(flavor = "multi_thread")]
async fn a_deployment_with_no_program_shows_an_empty_list_of_tenants() {
    let h = boot("t", "noprogram").await;
    h.touch();
    *h.door.active.lock().unwrap() = Some(None);
    let a = h.get("tenants").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["tenants"], serde_json::json!([]), "{}", a.body);
}
