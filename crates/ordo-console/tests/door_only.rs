//! Door-only mode (`plan-identity-service.md` 3.2, step 7): a console
//! without `ORDO_CONSOLE_SUPERVISOR_SOCKET` has no runtime routes. Its
//! Runtime screen is read-only, what the deployment reports through its
//! door, and every runtime write is refused, naming the setting.
//!
//! The console binary starts no process in either mode: the supervisor
//! (`ordo-supervisor`) runs the deployment. The scans below hold it to
//! that.
//!
//! The Runtime cases need the conformance cluster (`ORDO_PG_*`); each has
//! its own database.

use ordo_console::identity::{ISSUER_ENV, URL_ENV};

mod support {
    pub mod identity;
}

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use ordo_console::config::{
    DATABASE_URL_ENV, DOOR_URL_ENV, MODE_ENV, ORIGIN_ENV, SUPERVISOR_SOCKET_ENV,
};
use ordo_console::{ConsoleConfig, Mode};
use serde_json::json;
use support::identity::{self, console, key, serve, Answer, Issuer};

/// Strings only a spawn path holds: the supervisor's launcher argument and
/// its log prefixes. The console's binary carries none.
const SPAWN_PATH_MARKERS: &[&str] = &[
    "--supervised-child",
    "ordo-console launcher: ",
    "ordo-supervisor launcher: ",
];

fn contains(hay: &[u8], needle: &str) -> bool {
    hay.windows(needle.len()).any(|w| w == needle.as_bytes())
}

#[test]
fn the_console_binary_holds_no_spawn_path() {
    let bin = std::fs::read(env!("CARGO_BIN_EXE_ordo-console")).expect("the ordo-console binary");
    for m in SPAWN_PATH_MARKERS {
        assert!(!contains(&bin, m), "`{m}` is in the console's binary");
    }
}

/// No source file of the console can start a process.
#[test]
fn no_console_source_can_start_a_process() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    walk(&src, &mut files);
    assert!(files.len() > 10, "found only {} files", files.len());
    for f in &files {
        let text = std::fs::read_to_string(f).unwrap();
        for p in [
            "Command::new",
            "tokio::process",
            "process::Command",
            "fork(",
            "execv",
        ] {
            assert!(
                !text.contains(p),
                "{} holds `{p}`: the console starts no process",
                f.display()
            );
        }
    }
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            walk(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

fn base_vars() -> HashMap<&'static str, String> {
    HashMap::from([
        (
            DATABASE_URL_ENV,
            "host=/tmp user=console dbname=c".to_string(),
        ),
        (ORIGIN_ENV, "https://console.example.com".to_string()),
        (URL_ENV, "http://127.0.0.1:8082".to_string()),
        (ISSUER_ENV, "https://console.example.com:8082".to_string()),
    ])
}

/// The mode follows the socket setting alone. `ORDO_CONSOLE_MODE`, which
/// an old compose file may still set, is no longer read and refuses
/// nothing.
#[test]
fn the_mode_follows_the_socket_setting() {
    let v = base_vars();
    let cfg = ConsoleConfig::from_vars(&|k| v.get(k).cloned()).expect("config");
    assert_eq!(cfg.mode, Mode::DoorOnly);
    assert!(cfg.runtime.socket.is_none());

    let mut v = base_vars();
    v.insert(SUPERVISOR_SOCKET_ENV, "/run/ordo/supervisor.sock".into());
    let cfg = ConsoleConfig::from_vars(&|k| v.get(k).cloned()).expect("supervise");
    assert_eq!(cfg.mode, Mode::Supervise);

    for old in ["supervise", "door-only", "anything"] {
        let mut v = base_vars();
        v.insert(MODE_ENV, old.into());
        let cfg = ConsoleConfig::from_vars(&|k| v.get(k).cloned()).expect("an old mode boots");
        assert_eq!(cfg.mode, Mode::DoorOnly, "{old}");
    }
}

// ── the Runtime screen in door-only mode ─────────────────────────────────

type H = identity::H<()>;

/// A console on the identity service, a person signed in there with a
/// fresh touch.
async fn boot(name: &str, door: Option<String>) -> H {
    let (db, dir) = identity::place("t_dooronly", name).await;
    std::fs::create_dir_all(dir.join("page")).expect("page dir");
    std::fs::write(dir.join("page/index.html"), "<div id=\"root\"></div>").expect("index");
    let signer = key(1);
    let issuer = Issuer::start(&[&signer]).await;
    let url = door.clone().unwrap_or_default();
    let mut vars = identity::vars(&db, &dir, &url, "home", &issuer);
    vars.remove(MODE_ENV);
    if door.is_none() {
        vars.remove(DOOR_URL_ENV);
    }
    let h = H::new(console(&vars).await, Arc::new(()), signer);
    h.touch();
    h
}

/// A door that answers `/health/ready`, as a deployment the console does
/// not run would.
async fn stub_door() -> String {
    serve(Router::new().route(
        "/health/ready",
        get(|| async { Json(json!({ "status": "ready", "program_active": false })) }),
    ))
    .await
}

/// A loopback address with nothing listening.
async fn silent_door() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    format!("http://{addr}")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_runtime_screen_shows_what_the_deployment_reports_and_changes_nothing() {
    let h = boot("reports", Some(stub_door().await)).await;
    assert!(h.console.runtime().is_none());

    let ready = h
        .send(Request::get("/health/ready").body(Body::empty()).unwrap())
        .await;
    assert_eq!(ready.status, StatusCode::OK);
    assert_eq!(ready.body["deployment"], "door-only");

    let Answer {
        status: s,
        body: rt,
    } = h.get("runtime").await;
    assert_eq!(s, StatusCode::OK, "{rt}");
    assert_eq!(rt["mode"], "door-only");
    assert_eq!(rt["answering"], true, "{rt}");
    assert_eq!(rt["reported"]["ready"]["status"], "ready", "{rt}");
    // This deployment answers no deep health: the screen says why and the
    // rest still shows.
    assert!(rt["reported"]["deep"]["error"].is_string(), "{rt}");
    assert!(rt["reported"]["boot"].is_null(), "{rt}");
    assert!(
        rt["message"].as_str().unwrap().contains("door-only"),
        "{rt}"
    );

    // Every runtime write is refused with the setting named.
    for (path, body) in [
        (
            "runtime/apply",
            json!({ "set": {}, "unset": [], "secrets": {}, "reason": "x" }),
        ),
        ("runtime/rollback", json!({ "revision": 1 })),
        ("runtime/restart", json!({})),
    ] {
        let Answer {
            status: s,
            body: refused,
        } = h.post(path, body).await;
        assert_ne!(s, StatusCode::OK, "{path} answered {refused}");
        assert_eq!(refused["error"], "door_only", "{path}: {refused}");
        assert_eq!(refused["setting"], SUPERVISOR_SOCKET_ENV, "{refused}");
    }
    let revs = h.get("runtime/revisions").await.body;
    assert_eq!(
        revs["revisions"],
        json!([]),
        "door-only mode keeps no revisions"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_silent_door_is_not_answering_and_no_more() {
    let h = boot("silent", Some(silent_door().await)).await;
    let Answer {
        status: s,
        body: rt,
    } = h.get("runtime").await;
    assert_eq!(s, StatusCode::OK, "{rt}");
    assert_eq!(rt["answering"], false, "{rt}");
    assert_eq!(
        rt["reported"]["ready"]["error"], "deployment_not_answering",
        "{rt}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_door_address_the_screen_names_the_setting() {
    let h = boot("nodoor", None).await;
    let Answer {
        status: s,
        body: rt,
    } = h.get("runtime").await;
    assert_eq!(s, StatusCode::OK, "{rt}");
    assert_eq!(rt["answering"], false);
    assert!(
        rt["doorError"].as_str().unwrap().contains(DOOR_URL_ENV),
        "{rt}"
    );
}
