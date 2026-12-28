//! Step 6, the settings screens' route (`plan-console.md` 4.2, 4.6 and
//! 4.10): every setting as the running deployment took it, beside what
//! the console's live revision gives it, with drift where they differ, and
//! a change through a runtime revision.
//!
//! The supervisor is a stand-in for its socket
//! (`support/fake_supervisor.rs`), which writes the environment the
//! deployment would start each live revision with to a file. The console is
//! on the identity service (`support/identity.rs`) and the door's check is
//! the real one, served in-process; its `std.deployment.settings` is `ordo-host`'s own answer
//! over that file (`support/settings_door.rs`). So what the door says is
//! what the running child took.
//!
//! Needs the conformance cluster for the console's own database
//! (`scripts/conformance-pg.sh start`).

mod support {
    pub mod fake_supervisor;
    pub mod identity;
    pub mod settings_door;
}

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::{Json, Router};
use ordo_console::config::{LISTEN_ENV, MODE_ENV, SUPERVISOR_SOCKET_ENV};
use ordo_identity::AccessEngine;
use serde_json::{json, Value};
use support::fake_supervisor::FakeSupervisor;
use support::identity::{self, console, door_error, header, key, serve, Gate, Issuer, START};
use support::settings_door::{SettingsDoor, SETTINGS};

const HOME: &str = "home";
/// A secret the container hands the console, which must never be shown.
const TOKEN: &str = "ef56ef56ef56ef56ef56ef56ef56ef56ef56ef56ef56ef56ef56ef56ef56ef56";

struct Door {
    gate: Gate,
    settings: SettingsDoor,
}

async fn op(
    State(d): State<Arc<Door>>,
    UrlPath(name): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    let space = header(&headers, "x-ordo-space");
    let allowed = d
        .gate
        .admit(AccessEngine::new(), HOME, &headers, &space, &name)
        .await;
    match allowed {
        Err(refused) => refused,
        Ok(_) if name == SETTINGS => Json(json!({"rows": d.settings.rows()})).into_response(),
        Ok(_) => door_error(StatusCode::NOT_FOUND, "not_found", &name),
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The file the stand-in supervisor writes the deployment's environment to.
fn env_file(dir: &Path) -> PathBuf {
    dir.join("child.env")
}

struct H {
    h: identity::H<Door>,
    dir: PathBuf,
    /// Kept running for as long as the console.
    _sup: FakeSupervisor,
}

impl std::ops::Deref for H {
    type Target = identity::H<Door>;
    fn deref(&self) -> &Self::Target {
        &self.h
    }
}

/// A console in `mode` on the identity service, a person signed in there
/// with a fresh touch. In supervise mode it talks to a stand-in supervisor
/// whose revision 1 is built from `container`.
async fn boot(name: &str, mode: &str, container: &[(&str, &str)]) -> H {
    let (db, dir) = identity::place("st", name).await;
    std::fs::create_dir_all(dir.join("page")).unwrap();
    std::fs::write(
        dir.join("page/index.html"),
        "<!doctype html><title>t</title>",
    )
    .unwrap();
    let supervise = mode == "supervise";
    let signer = key(1);
    let issuer = Issuer::start(&[&signer]).await;
    let door = Arc::new(Door {
        gate: Gate::new(&issuer).await,
        settings: SettingsDoor::new(supervise.then(|| env_file(&dir))),
    });
    let url = serve(
        Router::new()
            .route("/op/{name}", any(op))
            .with_state(door.clone()),
    )
    .await;
    let mut container_env = vec![(
        "ORDO_HOST_ADDR".to_string(),
        format!("127.0.0.1:{}", free_port()),
    )];
    for (k, v) in container {
        container_env.push((k.to_string(), v.to_string()));
    }
    let pairs: Vec<(&str, &str)> = container_env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let sup = FakeSupervisor::start(&format!("st-{name}"), &pairs, Some(env_file(&dir))).await;
    let mut vars = identity::vars(&db, &dir, &url, HOME, &issuer);
    vars.insert(LISTEN_ENV.to_string(), format!("127.0.0.1:{}", free_port()));
    if supervise {
        // The mode follows the socket.
        vars.remove(MODE_ENV);
        vars.insert(
            SUPERVISOR_SOCKET_ENV.to_string(),
            sup.socket.display().to_string(),
        );
    }
    let console = console(&vars).await;
    if supervise {
        assert!(console.runtime().expect("supervise mode").synced());
    }
    let h = identity::H::new(console, door, signer);
    h.touch();
    H { h, dir, _sup: sup }
}

impl H {
    async fn settings(&self) -> Value {
        let a = self.get("settings").await;
        assert_eq!(a.status, StatusCode::OK, "{}", a.body);
        a.body
    }

    async fn done(self) {
        self.console.shutdown().await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn row<'a>(body: &'a Value, name: &str) -> &'a Value {
    body["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .find(|r| r["name"] == name)
        .unwrap_or_else(|| panic!("no row {name} in {body}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_show_value_source_and_drift_and_a_change_goes_through_a_revision() {
    let h = boot(
        "drift",
        "supervise",
        &[
            ("ORDO_PG_PORT", "6543"),
            ("ORDO_TOKEN_KEY", TOKEN),
            ("ORDO_AUTH_GUEST", "on"),
        ],
    )
    .await;
    // `std.deployment.setGuest` stored `off`, which wins over the variable.
    h.door
        .settings
        .store("auth_guest", "off", "dep_owner", START);

    let body = h.settings().await;
    assert_eq!(body["mode"], "supervise");
    assert_eq!(body["editable"], true);
    assert_eq!(body["revision"], 1);
    assert!(body["doorError"].is_null(), "{body}");
    let port = row(&body, "ORDO_PG_PORT");
    assert_eq!(port["value"], "6543");
    assert_eq!(port["source"], "environment");
    assert_eq!(port["default"], "5432");
    assert_eq!(port["console"]["value"], "6543");
    assert!(port["drift"].is_null(), "{port}");
    let token = row(&body, "ORDO_TOKEN_KEY");
    assert_eq!(token["source"], "file", "{token}");
    assert_eq!(token["console"]["secret"], "managed");
    assert!(token["drift"].is_null(), "{token}");
    let guest = row(&body, "ORDO_AUTH_GUEST");
    assert_eq!(guest["drift"]["kind"], "stored", "{guest}");
    let idle = row(&body, "ORDO_PG_IDLE_SECS");
    assert_eq!(idle["source"], "default");
    assert!(idle["drift"].is_null());
    // A secret is never shown, nor the file that holds it.
    let text = body.to_string();
    assert!(!text.contains(TOKEN), "{text}");
    assert!(!text.contains("/secrets/"), "{text}");

    // The deployment keeps running what it started with while the console
    // moves on: drift.
    let frozen = h.dir.join("frozen.env");
    std::fs::copy(env_file(&h.dir), &frozen).unwrap();
    h.door.settings.read_from(frozen);
    let applied = h
        .post(
            "runtime/apply",
            json!({"set": {"ORDO_PG_PORT": "7000"}, "reason": "move the port"}),
        )
        .await;
    assert_eq!(applied.status, StatusCode::OK, "{}", applied.body);
    assert_eq!(applied.body["revision"], 2);
    let body = h.settings().await;
    let port = row(&body, "ORDO_PG_PORT");
    assert_eq!(port["console"]["value"], "7000");
    assert_eq!(port["value"], "6543");
    assert_eq!(port["drift"]["kind"], "not-taken", "{port}");

    // The running child, as it really is: it took the change.
    h.door.settings.read_from(env_file(&h.dir));
    let body = h.settings().await;
    let port = row(&body, "ORDO_PG_PORT");
    assert_eq!(port["value"], "7000");
    assert!(port["drift"].is_null(), "{port}");
    assert_eq!(body["revision"], 2);
    h.done().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_claim_code_is_sealed_and_no_revision_row_holds_it() {
    let h = boot(
        "claim",
        "supervise",
        &[("ORDO_AUTH_CLAIM_CODE", "required")],
    )
    .await;
    let rows = h
        .console
        .store()
        .pool()
        .rows("SELECT settings::text, secret_refs::text FROM revisions")
        .await
        .unwrap();
    for r in &rows {
        let settings = r[0].clone().unwrap_or_default();
        assert!(!settings.contains("ORDO_AUTH_CLAIM_CODE"), "{settings}");
        assert!(
            r[1].clone()
                .unwrap_or_default()
                .contains("ORDO_AUTH_CLAIM_CODE"),
            "sealed and referenced: {r:?}"
        );
    }
    let env = std::fs::read_to_string(env_file(&h.dir)).unwrap();
    assert!(env.contains("ORDO_AUTH_CLAIM_CODE_FILE="), "{env}");
    assert!(!env.contains("ORDO_AUTH_CLAIM_CODE=required"), "{env}");
    let body = h.settings().await;
    let claim = row(&body, "ORDO_AUTH_CLAIM_CODE");
    assert_eq!(claim["secret"], true);
    assert_eq!(claim["source"], "file");
    assert!(claim["value"].is_null() && claim["console"].get("value").is_none());
    // Sent as a setting, it is refused, naming where it goes.
    let refused = h
        .post(
            "runtime/apply",
            json!({"set": {"ORDO_AUTH_CLAIM_CODE": "off"}}),
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    assert!(refused.body["message"]
        .as_str()
        .unwrap_or_default()
        .contains("secrets"));
    h.done().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn in_door_only_mode_the_settings_are_read_only() {
    let h = boot("door_only", "door-only", &[]).await;
    h.door
        .settings
        .store("auth_guest", "on", "dep_owner", START);
    let body = h.settings().await;
    assert_eq!(body["mode"], "door-only");
    assert_eq!(body["editable"], false);
    assert!(body["revision"].is_null());
    let guest = row(&body, "ORDO_AUTH_GUEST");
    assert_eq!(guest["value"], "on");
    assert!(guest.get("console").is_none() && guest.get("drift").is_none());
    let refused = h
        .post("runtime/apply", json!({"set": {"ORDO_PG_PORT": "1"}}))
        .await;
    assert_ne!(refused.status, StatusCode::OK, "{}", refused.body);
    h.done().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_settings_answer_only_a_signed_in_person() {
    let h = boot("signed_out", "door-only", &[]).await;
    h.sign_out();
    let a = h.get("settings").await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED, "{}", a.body);
    assert!(a.body.get("rows").is_none());
    h.done().await;
}
