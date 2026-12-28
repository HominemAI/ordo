//! Step 8, the People screen's routes (`plan-console.md` 4.5): a
//! tenant's members, groups, grants, who can call an op and what a member
//! can call, and the writes (invite, change a role, remove, add to a
//! group), all through the console's one client to the door, in the
//! tenant's own space.
//!
//! The console is on the identity service (`support/identity.rs`) and calls
//! the door as the person signed in there. The door's check is the real
//! one, served in-process; the People ops behind it are a stand-in over
//! memory (`support/people_door.rs`); `ordo-host/tests/people_reads.rs` runs
//! the real ones against Postgres.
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

use std::sync::atomic::Ordering;

use axum::http::StatusCode;
use serde_json::{json, Value};
use support::people_door::{EDITOR, GROUP, MANAGER, MEMBERS, VIEWER, YOU};
use support::tenant_ops_door::boot;
use support::tenants_door::{MINE, THEIRS};

// ═════════════════════════════════ tests ═════════════════════════════════

fn ids(rows: &Value, field: &str) -> Vec<String> {
    rows.as_array()
        .unwrap_or_else(|| panic!("not a list: {rows}"))
        .iter()
        .filter_map(|r| r[field].as_str().map(str::to_string))
        .collect()
}

/// The reads need a fresh touch, as every call into a tenant does; then
/// they answer members, groups, grants, one group,
/// what a member can call and who can call an op, in any tenant. Past the door's 300 seconds the
/// door refuses again.
#[tokio::test(flavor = "multi_thread")]
async fn the_reads_answer_with_a_fresh_touch() {
    let h = boot("p", "reads").await;
    let first = h.get(&format!("people?tenant={MINE}")).await;
    assert_eq!(first.status, StatusCode::FORBIDDEN, "{}", first.body);
    assert_eq!(first.body["error"], "step_up_required");
    h.touch();

    let all = h.get(&format!("people?tenant={MINE}")).await;
    assert_eq!(all.status, StatusCode::OK, "{}", all.body);
    assert_eq!(
        ids(&all.body["members"], "member"),
        [YOU, MANAGER, EDITOR, VIEWER]
    );
    assert_eq!(ids(&all.body["groups"], "group"), [GROUP]);
    assert_eq!(ids(&all.body["grants"], "grant"), ["grt_mail"]);

    let group = h
        .get(&format!("people/group?tenant={MINE}&group={GROUP}"))
        .await;
    assert_eq!(group.status, StatusCode::OK, "{}", group.body);
    assert_eq!(ids(&group.body["members"], "member"), [EDITOR]);

    let can = h
        .get(&format!("people/callable?tenant={MINE}&member={EDITOR}"))
        .await;
    assert_eq!(can.status, StatusCode::OK, "{}", can.body);
    assert!(ids(&can.body["ops"], "via").contains(&"token".to_string()));

    let who = h
        .get(&format!("people/callers?tenant={MINE}&op=notes.delete"))
        .await;
    assert_eq!(who.status, StatusCode::OK, "{}", who.body);
    assert_eq!(
        ids(&who.body["callers"], "principal"),
        ["usr_you", "usr_bea"]
    );

    // A tenant the person is no member of: the door lets the read run
    // there, and the stand-in holds nobody's people but Acme's.
    let theirs = h.get(&format!("people?tenant={THEIRS}")).await;
    assert_eq!(theirs.body["doorError"], "not_found", "{}", theirs.body);
    assert!(h.door.ran(THEIRS, MEMBERS));

    // What the door would not take never leaves the console.
    for bad in [
        "people?tenant=a/b",
        "people/callers?tenant=spc_mine&op=a%20b",
    ] {
        let a = h.get(bad).await;
        assert_eq!(a.status, StatusCode::BAD_REQUEST, "{bad}: {}", a.body);
    }

    // The door's own window: 300 seconds after the touch, it refuses.
    h.door.gate.clock.fetch_add(301, Ordering::SeqCst);
    let late = h.get(&format!("people?tenant={MINE}")).await;
    assert_eq!(late.status, StatusCode::FORBIDDEN, "{}", late.body);
    assert_eq!(late.body["error"], "step_up_required");
}

/// Invite, change a role, add to a group and remove: each needs a
/// fresh touch and leaves an audit row. The last owner cannot be demoted.
#[tokio::test(flavor = "multi_thread")]
async fn the_writes_need_a_fresh_touch_and_leave_audit_rows() {
    let h = boot("p", "writes").await;
    let refused = h
        .post("people/invite", json!({"tenant": MINE, "role": "editor"}))
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    assert_eq!(refused.body["error"], "step_up_required");
    h.touch();

    let invited = h
        .post(
            "people/invite",
            json!({"tenant": MINE, "role": "editor", "expires": "7d", "label": "Eve"}),
        )
        .await;
    assert_eq!(invited.status, StatusCode::OK, "{}", invited.body);
    assert!(invited.body["invited"]["ticket"]
        .as_str()
        .unwrap()
        .starts_with("inv_"));
    for bad in [
        json!({"tenant": MINE, "role": "guest"}),
        json!({"tenant": MINE, "expires": "soon"}),
    ] {
        let a = h.post("people/invite", bad.clone()).await;
        assert_eq!(a.status, StatusCode::BAD_REQUEST, "{bad}: {}", a.body);
    }

    let changed = h
        .post(
            "people/set-role",
            json!({"tenant": MINE, "member": VIEWER, "role": "editor"}),
        )
        .await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
    assert_eq!(h.door.people.role_of(VIEWER).as_deref(), Some("editor"));
    let last = h
        .post(
            "people/set-role",
            json!({"tenant": MINE, "member": YOU, "role": "viewer"}),
        )
        .await;
    assert_eq!(last.body["error"], "deployment_refused", "{}", last.body);

    let added = h
        .post(
            "people/add-to-group",
            json!({"tenant": MINE, "group": GROUP, "member": VIEWER}),
        )
        .await;
    assert_eq!(added.status, StatusCode::OK, "{}", added.body);
    assert_eq!(added.body["added"]["outcome"], "added");

    let removed = h
        .post("people/remove", json!({"tenant": MINE, "member": VIEWER}))
        .await;
    assert_eq!(removed.status, StatusCode::OK, "{}", removed.body);
    assert_eq!(h.door.people.role_of(VIEWER), None);

    // The person's touch runs out: writes ask again.
    h.console.clock().advance(400);
    let stale = h
        .post("people/remove", json!({"tenant": MINE, "member": MANAGER}))
        .await;
    assert_eq!(stale.body["error"], "step_up_required", "{}", stale.body);
    assert_eq!(h.door.people.role_of(MANAGER).as_deref(), Some("manager"));

    let audit = h.audit().await;
    for action in [
        "people.invite",
        "people.set_role",
        "people.add_to_group",
        "people.remove",
    ] {
        assert!(
            audit.iter().any(|(a, o)| a == action && o == "ok"),
            "{action}: {audit:?}"
        );
    }
    assert!(audit
        .iter()
        .any(|(a, o)| a == "people.invite" && o == "refused:step_up_required"));
}

/// Step 8b: suspend and reinstate, make a group, take a member out, delete
/// it, an op's access and one member's, invitations listed and revoked,
/// admission read and set, a member's recovery and its approval, and the
/// tenant's recovery settings. Each write needs a fresh touch and leaves an
/// audit row; a recovery ticket is answered once and never audited.
#[tokio::test(flavor = "multi_thread")]
async fn the_rest_of_the_people_screen_goes_through_the_door() {
    let h = boot("p", "rest").await;
    let refused = h
        .post("people/suspend", json!({"tenant": MINE, "member": VIEWER}))
        .await;
    assert_eq!(refused.body["error"], "step_up_required");
    h.touch();

    // Suspend and reinstate; the last owner is not suspended.
    let s = h
        .post("people/suspend", json!({"tenant": MINE, "member": VIEWER}))
        .await;
    assert_eq!(s.status, StatusCode::OK, "{}", s.body);
    assert_eq!(
        h.door.people.status_of(VIEWER).as_deref(),
        Some("suspended")
    );
    let r = h
        .post(
            "people/reinstate",
            json!({"tenant": MINE, "member": VIEWER}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(h.door.people.status_of(VIEWER).as_deref(), Some("active"));
    let last = h
        .post("people/suspend", json!({"tenant": MINE, "member": YOU}))
        .await;
    assert_eq!(last.body["error"], "deployment_refused", "{}", last.body);

    // Groups.
    let made = h
        .post(
            "people/create-group",
            json!({"tenant": MINE, "name": "Night shift"}),
        )
        .await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.body);
    let night = made.body["created"]["group"].as_str().unwrap().to_string();
    let added = h
        .post(
            "people/add-to-group",
            json!({"tenant": MINE, "group": night, "member": EDITOR}),
        )
        .await;
    assert_eq!(added.status, StatusCode::OK, "{}", added.body);
    let out = h
        .post(
            "people/remove-from-group",
            json!({"tenant": MINE, "group": night, "member": EDITOR}),
        )
        .await;
    assert_eq!(out.status, StatusCode::OK, "{}", out.body);
    let gone = h
        .post(
            "people/delete-group",
            json!({"tenant": MINE, "group": night}),
        )
        .await;
    assert_eq!(gone.status, StatusCode::OK, "{}", gone.body);
    assert_eq!(h.door.people.group_names(), ["Support"]);
    let unnamed = h
        .post("people/create-group", json!({"tenant": MINE, "name": "  "}))
        .await;
    assert_eq!(unnamed.status, StatusCode::BAD_REQUEST);

    // Access: an op's roles and groups, back to default, one member's own.
    let set = h
        .post(
            "people/set-op-access",
            json!({"tenant": MINE, "op": "notes.delete", "roles": "owner", "groups": GROUP}),
        )
        .await;
    assert_eq!(set.status, StatusCode::OK, "{}", set.body);
    let p = h
        .get(&format!("people/profile?tenant={MINE}&op=notes.delete"))
        .await;
    assert_eq!(p.status, StatusCode::OK, "{}", p.body);
    assert_eq!(p.body["ops"][0]["roles"], json!(["owner"]));
    assert_eq!(p.body["ops"][0]["groups"], json!([GROUP]));
    let reset = h
        .post(
            "people/reset-op-access",
            json!({"tenant": MINE, "op": "notes.delete"}),
        )
        .await;
    assert_eq!(reset.status, StatusCode::OK, "{}", reset.body);
    let own = h
        .post(
            "people/set-member-access",
            json!({"tenant": MINE, "member": VIEWER, "op": "notes.create", "effect": "allow"}),
        )
        .await;
    assert_eq!(own.status, StatusCode::OK, "{}", own.body);
    let p = h.get(&format!("people/profile?tenant={MINE}")).await;
    let create = p.body["ops"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["op"] == "notes.create")
        .unwrap()
        .clone();
    assert_eq!(create["allow"], json!([VIEWER]));
    for bad in [
        json!({"tenant": MINE, "op": "notes.delete", "roles": "guest"}),
        json!({"tenant": MINE, "op": "a b"}),
    ] {
        let a = h.post("people/set-op-access", bad.clone()).await;
        assert_eq!(a.status, StatusCode::BAD_REQUEST, "{bad}: {}", a.body);
    }
    let a = h
        .post(
            "people/set-member-access",
            json!({"tenant": MINE, "member": VIEWER, "op": "notes.list", "effect": "maybe"}),
        )
        .await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST);

    // Invitations: listed by id, never the ticket, and revoked.
    let invited = h
        .post(
            "people/invite",
            json!({"tenant": MINE, "role": "viewer", "label": "Quinn"}),
        )
        .await;
    let ticket = invited.body["invited"]["ticket"]
        .as_str()
        .unwrap()
        .to_string();
    let list = h.get(&format!("people/invitations?tenant={MINE}")).await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);
    assert!(!list.body.to_string().contains(&ticket));
    let id = list.body["invitations"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let revoked = h
        .post(
            "people/revoke-invitation",
            json!({"tenant": MINE, "id": id}),
        )
        .await;
    assert_eq!(revoked.status, StatusCode::OK, "{}", revoked.body);
    let list = h.get(&format!("people/invitations?tenant={MINE}")).await;
    assert_eq!(list.body["invitations"], json!([]));

    // Admission: the four ways in.
    let adm = h.get(&format!("people/admission?tenant={MINE}")).await;
    assert_eq!(adm.status, StatusCode::OK, "{}", adm.body);
    assert_eq!(adm.body["admission"]["open"], false);
    let changed = h
        .post(
            "people/set-admission",
            json!({"tenant": MINE, "open": true, "role": "editor", "firstComer": true}),
        )
        .await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
    assert_eq!(h.door.people.admission()["open"], true);
    assert_eq!(h.door.people.admission()["role"], "editor");
    let nothing = h
        .post("people/set-admission", json!({"tenant": MINE}))
        .await;
    assert_eq!(nothing.status, StatusCode::BAD_REQUEST);

    // Recovery settings, then a member's recovery with two approvals.
    let pol = h
        .post(
            "people/recovery-policy",
            json!({"tenant": MINE, "approvals": 2, "codesEnabled": false}),
        )
        .await;
    assert_eq!(pol.status, StatusCode::OK, "{}", pol.body);
    assert_eq!(h.door.people.recovery_policy()["approvals"], 2);
    let none = h
        .post("people/recovery-policy", json!({"tenant": MINE}))
        .await;
    assert_eq!(none.status, StatusCode::BAD_REQUEST);
    let opened = h
        .post(
            "people/recover-member",
            json!({"tenant": MINE, "member": EDITOR}),
        )
        .await;
    assert_eq!(opened.status, StatusCode::OK, "{}", opened.body);
    assert_eq!(opened.body["recovery"]["state"], "pending");
    let case = opened.body["recovery"]["case"]
        .as_str()
        .unwrap()
        .to_string();
    let approved = h
        .post(
            "people/approve-recovery",
            json!({"tenant": MINE, "member": EDITOR, "case": case}),
        )
        .await;
    assert_eq!(approved.status, StatusCode::OK, "{}", approved.body);
    assert_eq!(approved.body["approval"]["outcome"], "approved");
    let collected = h
        .post(
            "people/recover-member",
            json!({"tenant": MINE, "member": EDITOR, "case": case}),
        )
        .await;
    assert_eq!(collected.status, StatusCode::OK, "{}", collected.body);
    let rticket = collected.body["recovery"]["ticket"]
        .as_str()
        .unwrap()
        .to_string();
    let owner = h
        .post(
            "people/recover-member",
            json!({"tenant": MINE, "member": YOU}),
        )
        .await;
    assert_eq!(owner.body["error"], "deployment_refused", "{}", owner.body);

    let audit = h.audit().await;
    for action in [
        "people.suspend",
        "people.reinstate",
        "people.create_group",
        "people.remove_from_group",
        "people.delete_group",
        "people.set_op_access",
        "people.reset_op_access",
        "people.set_member_access",
        "people.revoke_invitation",
        "people.set_admission",
        "people.recovery_policy",
        "people.recover_member",
        "people.approve_recovery",
    ] {
        assert!(
            audit.iter().any(|(a, o)| a == action && o == "ok"),
            "{action}: {audit:?}"
        );
    }
    // Neither ticket is in the console's own record.
    let all: Vec<Option<String>> = h
        .console
        .store()
        .pool()
        .rows("SELECT detail FROM audit")
        .await
        .expect("audit")
        .into_iter()
        .map(|r| r[0].clone())
        .collect();
    let text = format!("{all:?}");
    assert!(
        !text.contains(&rticket) && !text.contains(&ticket),
        "{text}"
    );
}

/// The page on a deployment nothing has been applied to names that and the
/// step that applies a program; a busy deployment is still called busy.
#[tokio::test(flavor = "multi_thread")]
async fn a_deployment_with_no_program_is_named_and_a_busy_one_is_busy() {
    let h = boot("p", "noprogram").await;
    h.touch();
    let path = format!("people?tenant={MINE}");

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
