//! The console's own process: health, the page it serves, its database and
//! its boot refusals. Signing in is `identity_signin.rs`.
//!
//! Each test has its own database on the conformance cluster
//! (`scripts/conformance-pg.sh start`; CI's service container), read from
//! `ORDO_PG_*`.

mod support {
    pub mod identity;
}

use std::collections::HashMap;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ordo_console::config::{DATABASE_URL_ENV, ORIGIN_ENV};
use ordo_console::identity::{ISSUER_ENV, URL_ENV};
use ordo_console::{ConsoleConfig, ConsoleError, DatabaseSettings};
use ordo_identity::software_authenticator::DEFAULT_ORIGIN;
use support::identity::{self, console, key, Issuer};
use tower::ServiceExt;

const PAGE_INDEX: &str = "<!doctype html><title>Ordo console</title><div id=\"root\"></div>";

fn vars(url: &str) -> HashMap<String, String> {
    HashMap::from([
        (DATABASE_URL_ENV.to_string(), url.to_string()),
        (ORIGIN_ENV.to_string(), DEFAULT_ORIGIN.to_string()),
        (URL_ENV.to_string(), "http://127.0.0.1:8082".to_string()),
        (ISSUER_ENV.to_string(), identity::ISS.to_string()),
    ])
}

fn config(v: &HashMap<String, String>) -> Result<ConsoleConfig, ConsoleError> {
    ConsoleConfig::from_vars(&|k| v.get(k).cloned())
}

type H = identity::H<()>;

/// A console on the identity service with a stand-in for the built page:
/// an index and one hashed asset. No deployment answers at its address.
async fn boot(name: &str) -> H {
    let (db, dir) = identity::place("own", name).await;
    std::fs::create_dir_all(dir.join("page/assets")).expect("page dir");
    std::fs::write(dir.join("page/index.html"), PAGE_INDEX).expect("index");
    std::fs::write(dir.join("page/assets/index-abc.js"), "export {};").expect("asset");
    let signer = key(1);
    let issuer = Issuer::start(&[&signer]).await;
    let vars = identity::vars(&db, &dir, "http://127.0.0.1:9", "home", &issuer);
    H::new(console(&vars).await, std::sync::Arc::new(()), signer)
}

#[tokio::test(flavor = "multi_thread")]
async fn health_answers_with_strict_headers() {
    let h = boot("health").await;
    let live = raw(&h, "/health/live").await;
    assert_eq!(live.0, StatusCode::OK);
    let ready = raw(&h, "/health/ready").await;
    assert_eq!(ready.0, StatusCode::OK);
    let body: serde_json::Value = serde_json::from_str(&ready.2).unwrap();
    assert_eq!(body["status"], "ready");
    assert_eq!(body["consoleDatabase"], "ok");
    for (_, headers, _) in [&live, &ready] {
        let csp = headers["content-security-policy"].to_str().unwrap();
        assert!(csp.contains("default-src 'self'"), "{csp}");
        assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
        assert_eq!(headers["referrer-policy"], "no-referrer");
    }
    let (status, headers, _) = raw(&h, "/").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(headers["location"], "/d/main/");
}

/// Raw bytes of an answer that is not JSON.
async fn raw(h: &H, path: &str) -> (StatusCode, axum::http::HeaderMap, String) {
    let res = h
        .router
        .clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .expect("answer");
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn the_page_is_served_under_the_handle_with_strict_headers() {
    let h = boot("page").await;
    for path in ["/d/main/", "/d/main/owners", "/d/main/owners/deeper"] {
        let (status, headers, body) = raw(&h, path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(body, PAGE_INDEX, "{path}");
        assert!(headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/html"));
        assert!(headers["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("default-src 'self'"));
        assert_eq!(headers["cache-control"], "no-store");
    }
    // An unknown handle and an unknown call are refusals, not the page.
    assert_eq!(raw(&h, "/d/other/").await.0, StatusCode::NOT_FOUND);
    let (status, _, body) = raw(&h, "/d/main/api/nothing-here").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("not_found"), "{body}");
    // Hashed assets are cached for good; nothing outside assets/ is served.
    let (status, headers, body) = raw(&h, "/assets/index-abc.js").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "export {};");
    assert!(headers["content-type"]
        .to_str()
        .unwrap()
        .starts_with("text/javascript"));
    assert!(headers["cache-control"]
        .to_str()
        .unwrap()
        .contains("immutable"));
    for bad in [
        "/assets/../index.html",
        "/assets/missing.js",
        "/assets/index.html",
    ] {
        assert_eq!(raw(&h, bad).await.0, StatusCode::NOT_FOUND, "{bad}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_console_database_gets_no_deployment_tables() {
    let h = boot("own_tables").await;
    let rows = h
        .console
        .store()
        .pool()
        .rows(
            "SELECT count(*) FROM information_schema.tables \
             WHERE table_schema = 'public' AND table_name LIKE '$%'",
        )
        .await
        .unwrap();
    assert_eq!(rows[0][0].as_deref(), Some("0"));
}

#[tokio::test(flavor = "multi_thread")]
async fn boot_refuses_without_a_console_database() {
    let mut v = vars("unused");
    v.remove(DATABASE_URL_ENV);
    let e = config(&v).unwrap_err();
    assert_eq!(e.setting_name(), Some(DATABASE_URL_ENV));
    assert!(e.to_string().contains(DATABASE_URL_ENV), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn boot_refuses_the_deployments_own_database() {
    let mut v = vars("postgres://console@localhost:5432/ordo_app");
    v.insert("ORDO_PG_HOST".into(), "127.0.0.1".into());
    v.insert("ORDO_PG_DB".into(), "ordo_app".into());
    let e = config(&v).unwrap_err();
    assert_eq!(e.setting_name(), Some(DATABASE_URL_ENV));
    assert!(e.to_string().contains("deployment's own database"), "{e}");

    v.insert("ORDO_PG_DB".into(), "ordo_other".into());
    assert!(config(&v).is_ok(), "a different database boots");
    v.insert("ORDO_PG_DB".into(), "ordo_app".into());
    v.insert("ORDO_PG_PORT".into(), "5433".into());
    assert!(config(&v).is_ok(), "another cluster boots");
}

/// A console database nobody listens on is a boot refusal that names the
/// setting, the host and the port, and never the password.
#[tokio::test]
async fn an_unreachable_console_database_names_host_and_port() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let url = format!("postgres://console:s3cretpw@127.0.0.1:{port}/ordo_console");
    let db =
        DatabaseSettings::from_vars(&|k| (k == DATABASE_URL_ENV).then(|| url.clone())).unwrap();
    let err = ordo_console::store::Store::open(&db)
        .await
        .err()
        .expect("refused");
    let m = err.to_string();
    assert!(m.contains(DATABASE_URL_ENV), "{m}");
    assert!(m.contains(&format!("127.0.0.1:{port}")), "{m}");
    assert!(m.contains("listening on"), "{m}");
    assert!(!m.contains("s3cretpw"), "{m}");
}
