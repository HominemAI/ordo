//! Attack-catalog entries that target the console server, replayed against
//! a real console: its router and its own Postgres database.
//! One test per catalog id, named by the id
//! (`security/attack-catalog/COVERAGE.md` points each id here). Each test
//! expects today's safe answer; `docs/corpus-rulings.md` wins over a
//! catalog's `expected_safe`.
//!
//! The setup code, the recovery code and the console's own passkey sign-in
//! were removed (2026-12-28): people sign in at the identity service. The
//! entries that guessed at one now hold that nothing is there to guess at,
//! and the Origin entries try a write the console still has.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`; CI's
//! service container), read from `ORDO_PG_*`.

mod support {
    pub mod identity;
}

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::Router;
use ordo_console::Console;
use ordo_identity::software_authenticator::DEFAULT_ORIGIN;
use serde_json::{json, Value};
use support::identity::{self, console, key, Issuer};
use tower::ServiceExt;

const PAGE_INDEX: &str = "<!doctype html><title>Ordo console</title><div id=\"root\"></div>";
const WRONG_CODE: &str = "AAAA-AAAA-AAAA-AAAA-AAAA-AAAA";
const FOREIGN: &str = "https://evil.test";
/// A write the console has: it needs the page's own Origin, then a person.
const WRITE: &str = "/d/main/api/tenants/pause";

struct World {
    router: Router,
    _console: Console,
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or(Value::Null)
    }
    fn error(&self) -> String {
        self.json()["error"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }
}

async fn boot(name: &str) -> World {
    let (db, dir) = identity::place("t_cat", name).await;
    std::fs::create_dir_all(dir.join("page/assets")).expect("page dir");
    std::fs::write(dir.join("page/index.html"), PAGE_INDEX).expect("index");
    std::fs::write(dir.join("page/assets/index-abc.js"), "export {};").expect("asset");
    let issuer = Issuer::start(&[&key(1)]).await;
    let console = console(&identity::vars(
        &db,
        &dir,
        "http://127.0.0.1:9",
        "home",
        &issuer,
    ))
    .await;
    World {
        router: console.router(),
        _console: console,
    }
}

impl World {
    async fn send(&self, req: Request<Body>) -> Answer {
        let res = self.router.clone().oneshot(req).await.expect("answer");
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("body");
        Answer {
            status,
            headers,
            text: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }

    async fn get(&self, path: &str) -> Answer {
        self.send(Request::get(path).body(Body::empty()).unwrap())
            .await
    }

    /// A POST with the given Origin (None sends no Origin header).
    async fn post(&self, path: &str, origin: Option<&str>, body: Value) -> Answer {
        let mut req = Request::post(path).header("content-type", "application/json");
        if let Some(o) = origin {
            req = req.header("origin", o);
        }
        self.send(req.body(Body::from(body.to_string())).unwrap())
            .await
    }
}

fn assert_page_headers(h: &HeaderMap) {
    let csp = h["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("default-src 'self'"), "{csp}");
    assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
    assert_eq!(h["x-frame-options"], "DENY");
    assert_eq!(h["x-content-type-options"], "nosniff");
    assert_eq!(h["referrer-policy"], "no-referrer");
    assert_eq!(h["cache-control"], "no-store");
}

/// `path`, once a route that took a code or a passkey, takes nothing: no
/// guess is checked, whatever is sent, and no session comes back.
async fn takes_nothing(w: &World, path: &str, body: Value) {
    let a = w.post(path, Some(DEFAULT_ORIGIN), body).await;
    assert_eq!(a.status, StatusCode::METHOD_NOT_ALLOWED, "{}", a.text);
    assert!(a.headers.get("set-cookie").is_none(), "no session issued");
}

async fn a_foreign_write_is_refused(name: &str, origin: Option<&str>) {
    let w = boot(name).await;
    let a = w.post(WRITE, origin, json!({ "tenant": "t1" })).await;
    assert_eq!(a.status, StatusCode::FORBIDDEN, "{}", a.text);
    assert_eq!(a.error(), "origin_refused");
}

async fn traversal_is_a_404(name: &str, paths: &[&str]) {
    let w = boot(name).await;
    for p in paths {
        let a = w.get(p).await;
        // The page fallback under the handle answers 200 with the page, never
        // a file; every other path is a 404.
        let page = a.status == StatusCode::OK && a.text == PAGE_INDEX;
        assert!(
            page || a.status == StatusCode::NOT_FOUND,
            "{p}: {}",
            a.status
        );
        assert!(!a.text.contains("root:"), "{p}: served a file");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[allow(non_snake_case)]
async fn FID_CONSOLE_001() {
    let w = boot("f001").await;
    for p in ["session", "admins", "runtime"] {
        let a = w.get(&format!("/d/main/api/{p}")).await;
        assert_eq!(a.status, StatusCode::UNAUTHORIZED, "{p}");
        assert_eq!(a.error(), "not_signed_in", "{p}");
    }
    let s = w.get("/d/main/api/status").await;
    assert_eq!(s.status, StatusCode::OK);
    // Where to sign in, and nothing about who may.
    let status = s.json();
    let mut keys: Vec<&String> = status.as_object().expect("an object").keys().collect();
    keys.sort();
    assert_eq!(keys, ["deployment", "identity"], "{status}");
}

#[tokio::test(flavor = "multi_thread")]
#[allow(non_snake_case)]
async fn FID_CONSOLE_002() {
    let w = boot("f002").await;
    takes_nothing(&w, "/d/main/api/setup/begin", json!({ "code": WRONG_CODE })).await;
}

#[tokio::test(flavor = "multi_thread")]
#[allow(non_snake_case)]
async fn FID_CONSOLE_003() {
    a_foreign_write_is_refused("f003", Some(FOREIGN)).await;
}

#[tokio::test(flavor = "multi_thread")]
#[allow(non_snake_case)]
async fn FID_CONSOLE_004() {
    traversal_is_a_404(
        "f004",
        &[
            "/assets/../../../../etc/passwd",
            "/assets/%2e%2e/%2e%2e/%2e%2e/etc/passwd",
            "/d/main/api/../../etc/passwd",
        ],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[allow(non_snake_case)]
async fn FID_CONSOLE_005() {
    let w = boot("f005").await;
    let a = w.get("/d/main/").await;
    assert_eq!(a.status, StatusCode::OK);
    assert_page_headers(&a.headers);
}

#[tokio::test(flavor = "multi_thread")]
#[allow(non_snake_case)]
async fn ID_040() {
    let w = boot("i040").await;
    takes_nothing(&w, "/d/main/api/setup/begin", json!({ "code": WRONG_CODE })).await;
}

#[tokio::test(flavor = "multi_thread")]
#[allow(non_snake_case)]
async fn ID_041() {
    let w = boot("i041").await;
    for i in 0..30 {
        let code = format!("AAAA-AAAA-AAAA-AAAA-AAAA-{i:04}");
        takes_nothing(&w, "/d/main/api/setup/begin", json!({ "code": code })).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[allow(non_snake_case)]
async fn ID_042() {
    let w = boot("i042").await;
    takes_nothing(&w, "/d/main/api/recovery", json!({ "code": WRONG_CODE })).await;
}

#[tokio::test(flavor = "multi_thread")]
#[allow(non_snake_case)]
async fn ID_043() {
    a_foreign_write_is_refused("i043", Some(FOREIGN)).await;
}

#[tokio::test(flavor = "multi_thread")]
#[allow(non_snake_case)]
async fn ID_044() {
    a_foreign_write_is_refused("i044", None).await;
}

#[tokio::test(flavor = "multi_thread")]
#[allow(non_snake_case)]
async fn ID_045() {
    let w = boot("i045").await;
    let req = Request::builder()
        .method(Method::OPTIONS)
        .uri(WRITE)
        .header("origin", FOREIGN)
        .header("access-control-request-method", "POST")
        .body(Body::empty())
        .unwrap();
    let a = w.send(req).await;
    assert_eq!(a.status, StatusCode::METHOD_NOT_ALLOWED, "{}", a.text);
    assert!(
        a.headers.get("access-control-allow-origin").is_none(),
        "no CORS grant"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[allow(non_snake_case)]
async fn ID_046() {
    let w = boot("i046").await;
    takes_nothing(
        &w,
        "/d/main/api/signin/finish",
        json!({ "id": "x", "response": {} }),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[allow(non_snake_case)]
async fn ID_047() {
    let w = boot("i047").await;
    let a = w.get("/d/nonexistent/api/session").await;
    assert_eq!(a.status, StatusCode::NOT_FOUND, "{}", a.text);
    assert_eq!(a.error(), "unknown_deployment");
}

#[tokio::test(flavor = "multi_thread")]
#[allow(non_snake_case)]
async fn ID_048() {
    traversal_is_a_404(
        "i048",
        &["/d/main/../../../../etc/passwd", "/../../../etc/passwd"],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[allow(non_snake_case)]
async fn ID_049() {
    let w = boot("i049").await;
    for p in ["session", "door"] {
        let a = w.get(&format!("/d/main/api/{p}")).await;
        assert_eq!(a.status, StatusCode::UNAUTHORIZED, "{p}: {}", a.text);
        assert_eq!(a.error(), "not_signed_in", "{p}");
    }
    // The invite is a write: same refusal, with a good Origin.
    let a = w
        .post("/d/main/api/admins/invite", Some(DEFAULT_ORIGIN), json!({}))
        .await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED, "{}", a.text);
    assert_eq!(a.error(), "not_signed_in");
}

#[tokio::test(flavor = "multi_thread")]
#[allow(non_snake_case)]
async fn ID_050() {
    let w = boot("i050").await;
    let a = w.get("/d/main/").await;
    assert_eq!(a.status, StatusCode::OK);
    assert_page_headers(&a.headers);
}
