//! The Deploys and Maintenance windows screens' routes (`plan-console.md`
//! 4.3, `plan-versions.md` 3.4): preview, apply, wait, roll back, revoke,
//! the version settings, the touches tenants may choose, and the windows.
//!
//! The console is on the identity service (`support/identity.rs`) and calls
//! the door as the person signed in there. The door's check is the real
//! one, and the ops behind it are `ordo-host`'s own, over a database of the
//! test's own.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

mod support {
    pub mod identity;
}

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Json, Router};
use ordo_api::BoundParams;
use ordo_exec::PoolConfig;
use ordo_host::deploy_ops::{ACTIVATE, PLAN};
use ordo_host::window_ops::OPS as WINDOW_OPS;
use ordo_identity::AccessEngine;
use serde_json::{json, Value};
use support::identity::{self, console, door_error, header, key, serve, Gate, Issuer};

const HOME: &str = "home";
const APPLY: &str = ordo_host::apply_op::APPLY;
/// The touches tenants may choose (owner, 2026-11-05). A deployment write:
/// no touch below `ORDO_SECURITY_LEVEL=high`.
const TOUCH_OPS: [&str; 2] = [
    ordo_host::tenant_touches::TOUCHES,
    ordo_host::tenant_touches::EXPOSE,
];

struct Door {
    gate: Gate,
    deploys: Arc<ordo_host::apply_op::DeploymentOps>,
    /// One node, which serves whatever is active when asked.
    node: Arc<ordo_host::node_status::NodeStatus>,
}

/// The writes that ask for a touch by the deployment's default. The version
/// settings and a version move ask for none (owner, 2026-11-05).
fn engine() -> AccessEngine {
    let mut engine = AccessEngine::new();
    for change in [
        APPLY,
        ACTIVATE,
        PLAN,
        ordo_host::deploy_ops::REVOKE,
        ordo_host::deploy_ops::UNREVOKE,
    ] {
        engine.require_step_up(change);
    }
    for change in WINDOW_OPS {
        if change != ordo_host::window_ops::WINDOWS {
            engine.require_step_up(change);
        }
    }
    engine
}

async fn op(
    State(d): State<Arc<Door>>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let space = header(&headers, "x-ordo-space");
    let who = match d.gate.admit(engine(), HOME, &headers, &space, &name).await {
        Ok(who) => who,
        Err(refused) => return refused,
    };
    let params: serde_json::Map<String, Value> = if body.is_empty() {
        query.into_iter().map(|(k, v)| (k, json!(v))).collect()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    let bound = BoundParams(params);
    let done = if name == APPLY {
        ordo_host::apply_op::apply(&d.deploys, None, &space, &bound, &who).await
    } else if WINDOW_OPS.contains(&name.as_str()) {
        ordo_host::window_ops::execute(&d.deploys, &name, &space, &bound, &who).await
    } else if TOUCH_OPS.contains(&name.as_str()) {
        ordo_host::tenant_touches::TouchOps::on_pool(&d.deploys.pool, HOME)
            .execute(&name, &space, &bound, &who, None)
            .await
    } else {
        ordo_host::deploy_ops::execute(&d.deploys, None, &name, &space, &bound, &who).await
    };
    match done {
        Ok(r) => Json(json!({"rows": r.rows})).into_response(),
        Err(e) => door_error(StatusCode::CONFLICT, e.code.as_str(), &e.message),
    }
}

/// `/health/deploy`, as the deployment answers it, with its one node
/// serving whatever is active.
async fn health_deploy(State(d): State<Arc<Door>>) -> Response {
    let pool = &d.deploys.pool;
    let active = ordo_exec::registry::active_version(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    d.node.serving(&active).await;
    d.node.swept(&active, Vec::new(), false, 0).await;
    let nodes = ordo_exec::nodes::live(pool).await.unwrap_or_default();
    Json(ordo_host::serve::deploy_status(&active, &nodes)).into_response()
}

async fn serve_door(name: &str, issuer: &Issuer) -> (Arc<Door>, String) {
    // The app's own database, which the deploy ops apply to.
    let app_db = format!("ordo_console_dep_{name}_app");
    let c = PoolConfig::from_env();
    ordo_exec::drop_database(&c, &app_db).await.expect("drop");
    ordo_exec::create_database(&c, &app_db)
        .await
        .expect("create");
    let app = ordo_exec::Pool::connect(PoolConfig {
        db: app_db,
        // An apply holds one connection for its lock and works on another.
        size: 3,
        ..PoolConfig::from_env()
    })
    .await
    .expect("app pool");
    // With `rollout.strategy` unset, a deployment that is not dev rolls an
    // apply out a batch at a time (ruled 2026-11-25). These tests apply and
    // expect every node on the new version at once.
    ordo_host::rollouts::Rollouts::on(&app)
        .set_setting(
            "rollout.strategy",
            Some("all"),
            "test",
            "every tenant at once",
            0,
        )
        .await
        .expect("rollout.strategy all");
    let deploys = ordo_host::apply_op::DeploymentOps::new(
        app.clone(),
        Arc::new(ordo_exec::route::SinglePool::new(app.clone())),
        HOME,
    );
    let node = ordo_host::node_status::NodeStatus::new(
        app,
        "node-1".into(),
        std::time::Duration::from_secs(5),
    );
    let door = Arc::new(Door {
        gate: Gate::new(issuer).await,
        deploys,
        node,
    });
    let app = Router::new()
        .route("/op/{name}", any(op))
        .route(
            "/health/ready",
            get(|| async { Json(json!({"status": "ready"})) }),
        )
        .route("/health/deploy", get(health_deploy))
        .with_state(door.clone());
    let url = serve(app).await;
    (door, url)
}

type H = identity::H<Door>;

/// A console on the identity service, a person signed in there with a touch
/// too old for a write. `door_url` puts another address in the door's place.
async fn boot(name: &str, door_url: Option<&str>) -> H {
    let signer = key(1);
    let issuer = Issuer::start(&[&signer]).await;
    let (door, url) = serve_door(name, &issuer).await;
    let (db, dir) = identity::place("dep", name).await;
    let url = door_url.unwrap_or(&url);
    let console = console(&identity::vars(&db, &dir, url, HOME, &issuer)).await;
    H::new(console, door, signer)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deployment_that_does_not_answer_is_said_plainly_and_may_be_retried() {
    // A port nothing listens on.
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let h = boot("down", Some(&format!("http://{closed}"))).await;
    let down = h.get("deploys").await;
    assert_eq!(
        down.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        down.body
    );
    assert_eq!(down.body["error"], "deployment_not_answering");
    assert_eq!(down.body["retry"], true);
}

const APP_V1: &str = r#"
entity note {
  title: text
}

op listNotes unbounded =
  note[title]
"#;

/// V1 plus an optional field: a safe change the apply makes itself.
const APP_V2: &str = r#"
entity note {
  title: text
  body:  text?
}

op listNotes unbounded =
  note[title, body]
"#;

/// The Deploys screen's routes: read the history, preview (nothing
/// stored), apply with a fresh touch, wait until the node serves it, and
/// roll the app back. Every change is in the console's audit.
#[tokio::test(flavor = "multi_thread")]
async fn deploys_preview_apply_wait_and_roll_back_the_app() {
    let h = boot("deploys", None).await;

    // Nothing applied yet: an empty history, read with no touch.
    let empty = h.get("deploys").await;
    assert_eq!(empty.status, StatusCode::OK, "{}", empty.body);
    assert_eq!(empty.body["active"], Value::Null);
    // The revoked list answers on a deployment with nothing applied: the
    // screen reads it on open.
    let none = h.get("deploys/revoked").await;
    assert_eq!(none.status, StatusCode::OK, "{}", none.body);
    assert_eq!(none.body["versions"], json!([]), "{}", none.body);

    // A preview is a POST at the deployment, so it asks for a touch.
    let refused = h.post("deploys/preview", json!({"program": APP_V1})).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    assert_eq!(refused.body["error"], "step_up_required");
    h.touch();

    let preview = h.post("deploys/preview", json!({"program": APP_V1})).await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.body);
    assert_eq!(preview.body["would"]["state"], "create");
    assert_eq!(preview.body["alreadyStored"], false);
    assert_eq!(
        h.get("deploys").await.body["stored"],
        json!([]),
        "a preview stores nothing"
    );

    // A broken program: the deployment's refusal, with its own word.
    let broken = h
        .post("deploys/preview", json!({"program": "entity {"}))
        .await;
    assert_eq!(broken.status, StatusCode::FORBIDDEN, "{}", broken.body);
    assert_eq!(broken.body["error"], "deployment_refused");
    assert_eq!(broken.body["doorError"], "apply_refused");

    // Apply V1, then V2.
    let v1 = h
        .post(
            "deploys/apply",
            json!({"program": APP_V1, "activate": true}),
        )
        .await;
    assert_eq!(v1.status, StatusCode::OK, "{}", v1.body);
    assert_eq!(v1.body["activation"]["state"], "switched");
    let v1 = v1.body["version"].as_str().unwrap().to_string();
    let preview = h.post("deploys/preview", json!({"program": APP_V2})).await;
    assert_eq!(
        preview.body["would"]["state"], "migrate",
        "{}",
        preview.body
    );
    let v2 = h.post("deploys/apply", json!({"program": APP_V2})).await;
    assert_eq!(v2.status, StatusCode::OK, "{}", v2.body);
    let v2 = v2.body["version"].as_str().unwrap().to_string();

    // The wait: the node serves the active version and has caught up.
    let serving = h.get("deploys/serving").await;
    assert_eq!(serving.status, StatusCode::OK, "{}", serving.body);
    assert_eq!(serving.body["version"], v2.as_str());
    assert_eq!(serving.body["pending"], json!([]), "{}", serving.body);

    let history = h.get("deploys").await.body;
    assert_eq!(history["active"], v2.as_str());
    assert_eq!(history["stored"].as_array().unwrap().len(), 2, "{history}");

    // Roll the app back to V1.
    let back = h.post("deploys/activate", json!({"version": v1})).await;
    assert_eq!(back.status, StatusCode::OK, "{}", back.body);
    assert_eq!(back.body["state"], "switched");
    assert_eq!(back.body["from"], v2.as_str());
    assert_eq!(h.get("deploys").await.body["active"], v1.as_str());

    // An unknown version is the deployment's `not_found`.
    let unknown = h
        .post("deploys/activate", json!({"version": "v-none"}))
        .await;
    assert_eq!(unknown.body["doorError"], "not_found", "{}", unknown.body);

    let audit: Vec<String> = h
        .console
        .store()
        .pool()
        .rows("SELECT action || ' ' || outcome FROM audit ORDER BY id")
        .await
        .unwrap()
        .into_iter()
        .filter_map(|r| r[0].clone())
        .filter(|a| a.starts_with("deploys."))
        .collect();
    assert!(
        audit.contains(&"deploys.preview ok".to_string()),
        "{audit:?}"
    );
    assert!(audit.contains(&"deploys.apply ok".to_string()), "{audit:?}");
    assert!(
        audit.contains(&"deploys.activate ok".to_string()),
        "{audit:?}"
    );
}

/// A change to the app's program needs a touch the console takes as fresh
/// as well as the deployment, and a page from another origin is refused before anything.
#[tokio::test(flavor = "multi_thread")]
async fn a_deploy_needs_a_touch_fresh_at_the_console_too() {
    let h = boot("deploys_touch", None).await;
    h.touch();
    // The touch lapses after 300 seconds by the console's clock; by the
    // deployment's own it was taken just now.
    h.console.clock().advance(400);
    let refused = h.post("deploys/apply", json!({"program": APP_V1})).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    assert_eq!(refused.body["error"], "step_up_required");
    let refused = h.post("deploys/activate", json!({"version": "x"})).await;
    assert_eq!(refused.body["error"], "step_up_required");

    let foreign = h
        .send(
            Request::post("/d/main/api/deploys/apply")
                .header("origin", "https://elsewhere.test")
                .header("authorization", format!("Bearer {}", h.bearer()))
                .header("content-type", "application/json")
                .body(Body::from(json!({"program": APP_V1}).to_string()))
                .unwrap(),
        )
        .await;
    assert_eq!(foreign.body["error"], "origin_refused", "{}", foreign.body);
    assert_eq!(h.get("deploys").await.body["stored"], json!([]));
}

// ═══════════════ versions 2b: revoke, and maintenance windows ═════════════

/// The audit rows of `prefix`'s actions, as `action outcome`.
async fn audit_of(h: &H, prefix: &str) -> Vec<String> {
    h.console
        .store()
        .pool()
        .rows("SELECT action || ' ' || outcome FROM audit ORDER BY id")
        .await
        .unwrap()
        .into_iter()
        .filter_map(|r| r[0].clone())
        .filter(|a| a.starts_with(prefix))
        .collect()
}

/// The Deploys screen's revoke and unrevoke, against the deployment's real
/// ops: a reason is required, revoking the version that serves is refused
/// without somewhere to move to (the door's words reach the page), and the
/// versions list carries the mark, the label, the commit and `#n`.
#[tokio::test(flavor = "multi_thread")]
async fn revoke_needs_a_reason_and_somewhere_to_move_and_unrevoke_lifts_it() {
    let h = boot("revoke", None).await;
    h.touch();
    let v1 = h.post("deploys/apply", json!({"program": APP_V1})).await;
    assert_eq!(v1.status, StatusCode::OK, "{}", v1.body);
    let v1 = v1.body["version"].as_str().unwrap().to_string();
    let v2 = h.post("deploys/apply", json!({"program": APP_V2})).await;
    let v2 = v2.body["version"].as_str().unwrap().to_string();

    // The versions list carries each version's order number and its mark.
    let history = h.get("deploys").await.body;
    let row = |hist: &Value, v: &str| {
        hist["stored"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["version"] == v)
            .cloned()
            .unwrap()
    };
    assert_eq!(row(&history, &v1)["ordinal"], 1, "{history}");
    assert_eq!(row(&history, &v2)["revoked"], Value::Null, "{history}");
    assert!(row(&history, &v2).get("label").is_some(), "{history}");
    assert!(row(&history, &v2).get("gitCommit").is_some(), "{history}");

    // No reason: the console refuses before the door.
    let blank = h
        .post("deploys/revoke", json!({"version": v2, "reason": "  "}))
        .await;
    assert_eq!(blank.status, StatusCode::BAD_REQUEST, "{}", blank.body);
    assert!(blank.body["message"].as_str().unwrap().contains("reason"));

    // The version that serves, with nowhere to move: the door's refusal,
    // its message passed on for the page to show.
    let refused = h
        .post(
            "deploys/revoke",
            json!({"version": v2, "reason": "bad build"}),
        )
        .await;
    assert_eq!(
        refused.body["error"], "deployment_refused",
        "{}",
        refused.body
    );
    let message = refused.body["message"].as_str().unwrap();
    assert!(message.contains("active version"), "{message}");

    // With somewhere to move: revoked, and the deployment moved.
    let revoked = h
        .post(
            "deploys/revoke",
            json!({"version": v2, "reason": "bad build", "moveTo": v1}),
        )
        .await;
    assert_eq!(revoked.status, StatusCode::OK, "{}", revoked.body);
    assert_eq!(revoked.body["revoked"]["reason"], "bad build");
    let history = h.get("deploys").await.body;
    assert_eq!(history["active"], v1.as_str());
    assert_eq!(row(&history, &v2)["revoked"]["reason"], "bad build");

    // The warning list: revoked versions and the tenants still on them.
    let warn = h.get("deploys/revoked").await;
    assert_eq!(warn.status, StatusCode::OK, "{}", warn.body);
    assert!(warn.body["versions"].is_array(), "{}", warn.body);

    // Unrevoke: a reason is required here too.
    let blank = h
        .post("deploys/unrevoke", json!({"version": v2, "reason": ""}))
        .await;
    assert_eq!(blank.status, StatusCode::BAD_REQUEST, "{}", blank.body);
    let lifted = h
        .post(
            "deploys/unrevoke",
            json!({"version": v2, "reason": "fixed"}),
        )
        .await;
    assert_eq!(lifted.status, StatusCode::OK, "{}", lifted.body);
    assert_eq!(lifted.body["revoked"], Value::Null, "{}", lifted.body);
    assert_eq!(
        row(&h.get("deploys").await.body, &v2)["revoked"],
        Value::Null
    );

    // The version settings (owner, 2026-11-05: stored in Ordo): read,
    // changed with a reason, and a refusal in the door's words.
    let settings = h.get("deploys/settings").await;
    assert_eq!(settings.status, StatusCode::OK, "{}", settings.body);
    assert_eq!(settings.body["newTenant"], Value::Null, "{}", settings.body);
    let set = h
        .post(
            "deploys/setting",
            json!({"setting": "versions.new_tenant", "value": v1, "reason": "start here"}),
        )
        .await;
    assert_eq!(set.status, StatusCode::OK, "{}", set.body);
    assert_eq!(set.body["newTenant"], v1.as_str(), "{}", set.body);
    assert_eq!(set.body["changed"], true, "{}", set.body);
    let bad = h
        .post(
            "deploys/setting",
            json!({"setting": "versions.minimum", "value": "9.9.9", "reason": "x"}),
        )
        .await;
    assert_ne!(bad.status, StatusCode::OK, "{}", bad.body);
    let message = bad.body["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("versions.minimum") && message.contains("9.9.9"),
        "{}",
        bad.body
    );
    let after = h.get("deploys/settings").await.body;
    assert_eq!(after["history"][0]["reason"], "start here", "{after}");

    // Pin, move and target reach the door's ops and its refusals come back
    // in the door's words (no tenant by that id here).
    for (route, body) in [
        ("deploys/pin", json!({"tenant": "spc_none", "version": v1})),
        ("deploys/move", json!({"tenant": "spc_none"})),
        (
            "deploys/target",
            json!({"tenant": "spc_none", "version": v1}),
        ),
    ] {
        let r = h.post(route, body).await;
        assert_ne!(r.status, StatusCode::OK, "{route}: {}", r.body);
        let message = r.body["message"].as_str().unwrap_or_default();
        assert!(message.contains("spc_none"), "{route}: {}", r.body);
    }

    // The touches tenants may choose (owner, 2026-11-05): nothing exposed,
    // one exposed with a reason, and an act on the deployment refused in
    // the door's words.
    let touches = h.get("deploys/touches").await;
    assert_eq!(touches.status, StatusCode::OK, "{}", touches.body);
    assert_eq!(touches.body["history"], json!([]), "{}", touches.body);
    let exposed = h
        .post(
            "deploys/touch",
            json!({"situation": "membership", "exposed": "both", "reason": "teams"}),
        )
        .await;
    assert_eq!(exposed.status, StatusCode::OK, "{}", exposed.body);
    assert_eq!(exposed.body["changed"], true, "{}", exposed.body);
    let never = h
        .post(
            "deploys/touch",
            json!({"situation": "deploying", "exposed": "lower", "reason": "x"}),
        )
        .await;
    assert_ne!(never.status, StatusCode::OK, "{}", never.body);
    let message = never.body["message"].as_str().unwrap_or_default();
    assert!(message.contains("deploying"), "{}", never.body);
    let after = h.get("deploys/touches").await.body;
    assert_eq!(after["history"][0]["reason"], "teams", "{after}");

    let audit = audit_of(&h, "deploys.").await;
    assert!(
        audit.contains(&"deploys.setting ok".to_string()),
        "{audit:?}"
    );
    assert!(audit.contains(&"deploys.touch ok".to_string()), "{audit:?}");
    assert!(
        audit.contains(&"deploys.revoke ok".to_string()),
        "{audit:?}"
    );
    assert!(
        audit.contains(&"deploys.unrevoke ok".to_string()),
        "{audit:?}"
    );
}

/// The Maintenance windows screen's routes, against the deployment's real
/// ops: set a one-off window and a cron one, skip a range of the cron one
/// and remove the skip, delete both. Refusals carry the door's words.
#[tokio::test(flavor = "multi_thread")]
async fn windows_set_skip_and_delete_with_the_doors_refusals() {
    let h = boot("windows", None).await;

    // Nothing set yet: an empty list, read with no touch.
    let empty = h.get("windows").await;
    assert_eq!(empty.status, StatusCode::OK, "{}", empty.body);
    assert_eq!(empty.body["windows"], json!([]), "{}", empty.body);

    let now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();
    let at = ordo_host::windows::format_utc;
    let one_off = json!({
        "target": "all",
        "starts": at(now + 86_400),
        "ends": at(now + 86_400 + 3_600),
        "message": "Upgrade. <b>Not</b> markdown.",
    });

    // A change asks for a fresh touch.
    let refused = h.post("windows/set", one_off.clone()).await;
    assert_eq!(
        refused.body["error"], "step_up_required",
        "{}",
        refused.body
    );
    h.touch();

    let set = h.post("windows/set", one_off).await;
    assert_eq!(set.status, StatusCode::OK, "{}", set.body);
    assert_eq!(set.body["target"], "all");
    assert_eq!(set.body["message"], "Upgrade. <b>Not</b> markdown.");
    let once = set.body["id"].as_str().unwrap().to_string();

    // The door's refusals, as given: an end before the start, and a tenant
    // that does not exist.
    let backwards = h
        .post(
            "windows/set",
            json!({"target": "all", "starts": at(now + 7_200), "ends": at(now + 3_600),
                   "message": "x"}),
        )
        .await;
    assert_eq!(
        backwards.body["error"], "deployment_refused",
        "{}",
        backwards.body
    );
    assert!(
        backwards.body["message"]
            .as_str()
            .unwrap()
            .contains("ends after it starts"),
        "{}",
        backwards.body
    );
    let unknown = h
        .post(
            "windows/set",
            json!({"target": "only", "tenants": ["spc_none"], "cron": "0 3 * * 0",
                   "lengthSecs": 3600, "message": "x"}),
        )
        .await;
    assert_eq!(unknown.body["doorError"], "not_found", "{}", unknown.body);
    assert!(
        unknown.body["message"]
            .as_str()
            .unwrap()
            .contains("spc_none"),
        "{}",
        unknown.body
    );

    // A cron window, then edited in place under its id.
    let cron = h
        .post(
            "windows/set",
            json!({"target": "all", "cron": "0 3 * * 0", "lengthSecs": 3600,
                   "message": "Weekly"}),
        )
        .await;
    assert_eq!(cron.status, StatusCode::OK, "{}", cron.body);
    let weekly = cron.body["id"].as_str().unwrap().to_string();
    let edited = h
        .post(
            "windows/set",
            json!({"id": weekly, "target": "all", "cron": "0 4 * * 0", "lengthSecs": 1800,
                   "message": "Weekly, later"}),
        )
        .await;
    assert_eq!(edited.status, StatusCode::OK, "{}", edited.body);
    assert_eq!(edited.body["id"], weekly.as_str());

    // Skip the next 8 days of it.
    let skip = h
        .post(
            "windows/skip",
            json!({"window": weekly, "starts": at(now), "ends": at(now + 8 * 86_400),
                   "reason": "Holiday"}),
        )
        .await;
    assert_eq!(skip.status, StatusCode::OK, "{}", skip.body);
    let skip_id = skip.body["id"].as_str().unwrap().to_string();
    let list = h.get("windows").await.body;
    assert_eq!(list["windows"].as_array().unwrap().len(), 2, "{list}");
    assert_eq!(list["skips"].as_array().unwrap().len(), 1, "{list}");
    let occurrences = list["occurrences"].as_array().unwrap();
    assert!(
        occurrences.iter().any(|o| o["window"] == once.as_str()),
        "{list}"
    );
    assert!(
        occurrences
            .iter()
            .any(|o| o["window"] == weekly.as_str() && o["skippedBy"] == skip_id.as_str()),
        "{list}"
    );

    // Remove the skip, then both windows; an unknown id is the door's.
    let gone = h.post("windows/delete-skip", json!({"id": skip_id})).await;
    assert_eq!(gone.status, StatusCode::OK, "{}", gone.body);
    for id in [&once, &weekly] {
        let gone = h.post("windows/delete", json!({"id": id})).await;
        assert_eq!(gone.status, StatusCode::OK, "{}", gone.body);
    }
    let missing = h.post("windows/delete", json!({"id": "win_none"})).await;
    assert_eq!(missing.body["doorError"], "not_found", "{}", missing.body);
    assert!(
        missing.body["message"]
            .as_str()
            .unwrap()
            .contains("win_none"),
        "{}",
        missing.body
    );
    assert_eq!(h.get("windows").await.body["windows"], json!([]));

    let audit = audit_of(&h, "windows.").await;
    for want in [
        "windows.set ok",
        "windows.skip ok",
        "windows.delete_skip ok",
        "windows.delete ok",
    ] {
        assert!(audit.contains(&want.to_string()), "{want}: {audit:?}");
    }
}
