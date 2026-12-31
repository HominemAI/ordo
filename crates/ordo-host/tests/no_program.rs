//! A deployment nothing has been applied to does not serve the app (owner,
//! 2026-12-27): a plain 503 that says nothing about why, while what acts on
//! the deployment still answers, applying a program first of all.
//!
//! The calls go through the real door of a booted runtime, with a deployment
//! admin's token from a stand-in identity service's key, which is how the one
//! image's console calls.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use ed25519_dalek::SigningKey;
use ordo_conformance::Pg;
use ordo_exec::PoolConfig;
use ordo_host::identity_keys::{IdentityKeyStore, IdentityKeys, IdentitySettings};
use ordo_host::runtime::{self, CustodyChoice, RuntimeConfig};
use ordo_identity::deployment_token::{self, DeploymentClaims, Kind, ROLE_ADMIN};
use serde_json::{json, Value};
use tower::util::ServiceExt;

const SPACE: &str = "acme";
const PASSPHRASE: &str = "the no-program suite's passphrase";

fn pg_cfg(db: &str) -> PoolConfig {
    PoolConfig {
        db: db.to_string(),
        size: 6,
        ..PoolConfig::from_env()
    }
}

/// A `RuntimeConfig` built by hand, as `tests/supervisor.rs` does: custody is
/// a sealed master over files this test writes, because `set_var` is
/// `unsafe` and this workspace forbids `unsafe`. So the environment variable
/// is exercised through the field `RuntimeConfig::from_env` fills from it.
fn config(db: &str) -> RuntimeConfig {
    RuntimeConfig {
        blob_routing: ordo_host::runtime::BlobRouting::Single,
        pg: pg_cfg(db),
        addr: "127.0.0.1:0".parse().expect("addr"),
        shutdown_grace: Duration::from_secs(5),
        space: ordo_crypto::SpaceId(SPACE.into()),
        tightened: Vec::new(),
        custody: CustodyChoice::SealedMaster {
            path: key_file(),
            passphrase: pass_file(),
        },
        token_secret: [7u8; 32],
        page_key: ordo_api::PageKey::from_secret(b"ordo-no-program-test"),
        checkpoint: None,
        security_checkpoint: false,
        apex_domain: None,
        cors: None,
        blob: Some(runtime::BlobBinding {
            store: ordo_blob::FsStore::shared(dir().join("blobs").to_str().expect("utf-8"))
                .expect("a store"),
            label: "fs for the no-program suite".into(),
            own: None,
        }),
        exit_bundles: None,
        import_bundles: None,
        replica: "no-program-test".into(),
        usage_flush: Duration::from_secs(60),
        usage_rollup: Duration::from_secs(3600),
        sync: Default::default(),
        auth: None,
        credentials: None,
        presence: Default::default(),
        pausing: Default::default(),
        version_moves: Default::default(),
        delegable: Default::default(),
        access_template: Default::default(),
        provisioning: Default::default(),
        recovery: Default::default(),
        second_factor: Default::default(),
        mail: None,
    }
}

fn dir() -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("ordo-noprog-{}", std::process::id()));
    std::fs::create_dir_all(&d).expect("tmp");
    d
}

fn key_file() -> std::path::PathBuf {
    dir().join("master.key")
}

/// Written once per test binary. Tests run in parallel, and a rewrite
/// truncates the file before it fills it, so a second test could read it
/// empty while the first was writing.
fn pass_file() -> std::path::PathBuf {
    static ONCE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    ONCE.get_or_init(|| {
        let p = dir().join("pass");
        std::fs::write(&p, PASSPHRASE).expect("write");
        p
    })
    .clone()
}

fn seal() {
    static ONCE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    ONCE.get_or_init(|| {
        let path = key_file();
        let _ = std::fs::remove_file(&path);
        ordo_crypto::master::seal_master(&path, "no-program-suite", PASSPHRASE.as_bytes())
            .expect("sealed");
    });
}

const ISS: &str = "https://identity.example.com";

/// The identity service's keys, and nothing else of it.
async fn issuer(key: &SigningKey) -> Arc<IdentityKeys> {
    let jwks = json!({ "keys": [deployment_token::public_jwk(
        &deployment_token::key_id(&key.verifying_key()),
        &key.verifying_key(),
    )] })
    .to_string();
    let app = axum::Router::new().route(
        ordo_host::identity_keys::JWKS_PATH,
        axum::routing::get(move || std::future::ready(jwks.clone())),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    tokio::spawn(async move { axum::serve(listener, app).await });
    Arc::new(IdentityKeys::new(
        IdentitySettings {
            url: ordo_host::identity_keys::service_url(&url, false).expect("url"),
            issuer: ISS.into(),
            audience: deployment_token::audience("main"),
        },
        IdentityKeyStore::memory(),
        Arc::new(ordo_host::runtime::now_secs),
    ))
}

fn admin_token(key: &SigningKey) -> String {
    let now = ordo_host::runtime::now_secs();
    let claims = DeploymentClaims {
        iss: ISS.into(),
        aud: deployment_token::audience("main"),
        sub: "p_ada".into(),
        kind: Kind::Person,
        role: ROLE_ADMIN.into(),
        client: "console".into(),
        sid: "s_1".into(),
        touched_at: Some(now),
        grants: Vec::new(),
        iat: now,
        exp: now + 600,
        jti: "j_1".into(),
    };
    deployment_token::sign(
        &claims,
        &deployment_token::key_id(&key.verifying_key()),
        key,
    )
}

const PROGRAM: &str = r#"
entity note {
  title: text
}

op listNotes unbounded =
  note[title]
"#;

/// Sign-in is read from the environment, which this workspace cannot set in
/// its own process (`set_var` is `unsafe`): the test runs itself again with
/// passkeys on, which is what gives a deployment its recovery cases.
#[test]
fn a_deployment_with_no_program_refuses_the_app_until_one_is_applied() {
    const CHILD: &str = "ORDO_NOPROG_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return tokio::runtime::Runtime::new()
            .expect("a runtime")
            .block_on(with_passkeys());
    }
    let ran = std::process::Command::new(std::env::current_exe().expect("this test"))
        .args([
            "--exact",
            "a_deployment_with_no_program_refuses_the_app_until_one_is_applied",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("ORDO_AUTH_METHODS", "passkey")
        .env("ORDO_APEX_DOMAIN", "example.com")
        .env("ORDO_AUTH_ORIGINS", "https://app.example.com")
        .status()
        .expect("runs");
    assert!(ran.success(), "{ran}");
}

/// `db`, made again with nothing in it. The answer talks to the server.
fn empty_database(db: &str) -> Pg {
    let admin = Pg {
        db: "postgres".into(),
        ..Pg::default()
    };
    let _ = admin.exec(&format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)"));
    admin
        .exec(&format!("CREATE DATABASE {db}"))
        .expect("an empty database");
    admin
}

/// Wait until the server on `db` hears notices: `ordo_pins` is the last
/// channel it listens on.
async fn listens(admin: &Pg, db: &str) {
    let listening = format!(
        "SELECT count(*) FROM pg_stat_activity \
         WHERE datname = '{db}' AND query = 'LISTEN \"ordo_pins\"'"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while admin.query(&listening).expect("activity")[0][0].as_deref() == Some("0") {
        assert!(std::time::Instant::now() < deadline, "no deploy channel");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A key rotated by another process, as `ordo keys rotate` is, reaches a
/// server that is running. It hears the notice: the refresh
/// (`ORDO_KEYS_REFRESH_SECS`) is 30 seconds away. It went on sealing under
/// the old epoch until a restart.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_server_hears_a_key_rotation() {
    use ordo_crypto::KeyProvider;
    const DB: &str = "ordo_noprog_rotation";
    let admin = empty_database(DB);
    seal();
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let keys = rt.keys.clone();
    let space = ordo_crypto::SpaceId(ordo_host::provision::SYSTEM_SPACE.into());
    assert_eq!(keys.current_epoch(&space).expect("custody"), 1);
    tokio::spawn(runtime::serve(rt));
    listens(&admin, DB).await;

    let master = ordo_crypto::master::open_sealed_master(&key_file(), PASSPHRASE.as_bytes());
    let store = ordo_exec::keystore::PgKeyStore::open(pg_cfg(DB)).expect("store");
    let command =
        ordo_crypto::LocalKeyProvider::from_master(master.expect("opens"), Box::new(store));
    assert_eq!(command.rotate(&space, "test").expect("rotates"), 2);

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while keys.current_epoch(&space).expect("custody") != 2 {
        assert!(std::time::Instant::now() < deadline, "still on epoch 1");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A key rotated and destroyed while a server is still starting: after it
/// opened its custody, and before it listens or has a row that `ordo keys
/// destroy` would wait for. It reads the keys once more before anything seals.
/// It went on under the destroyed epoch until its next refresh.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_destroyed_while_a_server_starts_is_not_sealed_under() {
    use ordo_crypto::KeyProvider;
    const DB: &str = "ordo_noprog_boot_rotation";
    let admin = empty_database(DB);
    seal();
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let keys = rt.keys.clone();
    let space = ordo_crypto::SpaceId(ordo_host::provision::SYSTEM_SPACE.into());
    assert_eq!(keys.current_epoch(&space).expect("custody"), 1);

    let master = ordo_crypto::master::open_sealed_master(&key_file(), PASSPHRASE.as_bytes());
    let store = ordo_exec::keystore::PgKeyStore::open(pg_cfg(DB)).expect("store");
    let command =
        ordo_crypto::LocalKeyProvider::from_master(master.expect("opens"), Box::new(store));
    assert_eq!(command.rotate(&space, "test").expect("rotates"), 2);
    let pg = Pg::named(DB);
    // The announcement is over before the server listens.
    let table = pg
        .query("SELECT to_regclass('\"$nodes\"') IS NULL")
        .expect("asked");
    assert_eq!(
        table[0][0].as_deref(),
        Some("t"),
        "no destruction waits for it"
    );
    command.destroy_epoch(&space, 1).expect("destroyed");
    assert_eq!(keys.current_epoch(&space).expect("custody"), 1);

    tokio::spawn(runtime::serve(rt));
    listens(&admin, DB).await;
    assert_eq!(keys.current_epoch(&space).expect("custody"), 2);
}

/// The notice connection is cut and cannot be opened for a while. A key
/// rotated and a program applied in that time are announced to nobody. The
/// server hears neither, opens the connection again by itself, and catches up
/// on both. One lost connection made it deaf until a restart.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_lost_its_notice_connection_catches_up() {
    use ordo_crypto::KeyProvider;
    const DB: &str = "ordo_noprog_relisten";
    let admin = empty_database(DB);
    seal();
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let (keys, deployment) = (rt.keys.clone(), rt.platform.deployment.clone());
    let space = ordo_crypto::SpaceId(ordo_host::provision::SYSTEM_SPACE.into());
    assert_eq!(keys.current_epoch(&space).expect("custody"), 1);
    tokio::spawn(runtime::serve(rt));
    listens(&admin, DB).await;

    // Everything this test needs is dialled before the door is shut.
    let master = ordo_crypto::master::open_sealed_master(&key_file(), PASSPHRASE.as_bytes());
    let store = ordo_exec::keystore::PgKeyStore::open(pg_cfg(DB)).expect("store");
    let command =
        ordo_crypto::LocalKeyProvider::from_master(master.expect("opens"), Box::new(store));
    let pool = ordo_exec::Pool::connect(pg_cfg(DB)).await.expect("pool");
    let warm = || pool.rows("SELECT pg_sleep(0.3)");
    for dialled in futures::future::join_all((0..5).map(|_| warm())).await {
        dialled.expect("a connection");
    }

    let open = |yes: bool| {
        admin
            .exec(&format!("ALTER DATABASE {DB} WITH ALLOW_CONNECTIONS {yes}"))
            .expect("the door");
    };
    open(false);
    let cut = format!(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE datname = '{DB}' AND query = 'LISTEN \"ordo_pins\"'"
    );
    assert_eq!(admin.query(&cut).expect("cut").len(), 1);
    assert_eq!(command.rotate(&space, "test").expect("rotates"), 2);
    let program = ordo_host::schema_apply::Program::compile(PROGRAM).expect("compiles");
    ordo_host::apply_op::run_program(
        &pool,
        &ordo_exec::route::SinglePool::new(pool.clone()),
        &program,
        vec![],
        "dev:ada",
        "t",
        true,
    )
    .await
    .expect("applies");
    assert_eq!(keys.current_epoch(&space).expect("custody"), 1, "not heard");
    assert_eq!(deployment.current().version, "", "not heard");
    open(true);

    // Sooner than the key refresh, which is 30 seconds.
    let deadline = std::time::Instant::now() + Duration::from_secs(28);
    while keys.current_epoch(&space).expect("custody") != 2
        || deployment.current().version.is_empty()
    {
        assert!(std::time::Instant::now() < deadline, "it never caught up");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn with_passkeys() {
    const DB: &str = "ordo_noprog_door";
    let admin = empty_database(DB);
    seal();
    let mut cfg = config(DB);
    cfg.auth = RuntimeConfig::auth_from_env().expect("passkey sign-in");
    let rt = runtime::assemble(cfg).await.expect("assembles");
    let key = SigningKey::from_bytes(&[3; 32]);
    rt.access.wire_identity_keys(issuer(&key).await);
    let token = admin_token(&key);
    let app = runtime::door(&rt);
    // The served process beside it: its listener is what swaps an applied
    // program into this same deployment.
    let deployment = rt.platform.deployment.clone();
    tokio::spawn(runtime::serve(rt));
    // An apply is heard only once the channel is open, which over HTTP is
    // before the first request is answered.
    listens(&admin, DB).await;

    let call = |method: &'static str, path: &'static str, body: Option<Value>| {
        let (app, token) = (app.clone(), token.clone());
        async move {
            let mut request = Request::builder()
                .method(method)
                .uri(path)
                .header("x-ordo-space", SPACE)
                .header("authorization", format!("Bearer {token}"));
            if body.is_some() {
                request = request
                    .header("content-type", "application/json")
                    .header("idempotency-key", "no-program-apply");
            }
            let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
            let resp = app
                .oneshot(request.body(body).expect("request"))
                .await
                .expect("an answer");
            let status = resp.status().as_u16();
            let retry = resp.headers().contains_key("retry-after");
            // A live stream that opens never ends: its status is enough.
            let body = axum::body::to_bytes(resp.into_body(), 1 << 20);
            let body = match tokio::time::timeout(Duration::from_secs(2), body).await {
                Ok(bytes) => String::from_utf8_lossy(&bytes.expect("a body")).into_owned(),
                Err(_) => String::new(),
            };
            (status, retry, body)
        }
    };

    // An app op (a public one is the same request with no token), the
    // tenant's own ops, the live stream, a blob and a function.
    let served = [
        ("GET", "/op/listNotes"),
        ("GET", "/op/std.space.members"),
        ("GET", "/live"),
        ("GET", "/blob/nothing"),
        ("POST", "/fn/nothing"),
    ];
    for (method, path) in served {
        let (status, retry, body) = call(method, path, None).await;
        assert_eq!(status, 503, "{path}: {body}");
        assert!(!retry, "{path}");
        let said: Value = serde_json::from_str(&body).expect("an envelope");
        assert_eq!(said["error"]["code"], "space_unavailable", "{path}: {body}");
        assert_eq!(said["error"]["message"], "service unavailable", "{path}");
        for word in ["program", "apply", "deploy"] {
            assert!(!body.contains(word), "{path}: {body}");
        }
    }

    // The two deployment-wide reads of tables a program brings are empty.
    for path in ["/op/std.deployment.tenants", "/op/std.identity.openCases"] {
        let (status, _, body) = call("GET", path, None).await;
        assert_eq!(status, 200, "{path}: {body}");
        let said: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(said["rows"], json!([]), "{path}: {body}");
    }

    let apply = json!({ "program": PROGRAM });
    let (status, _, body) = call("POST", "/op/std.deployment.apply", Some(apply)).await;
    assert_eq!(status, 200, "apply: {body}");
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while deployment.current().version.is_empty() {
        assert!(std::time::Instant::now() < deadline, "no version served");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // The same calls now reach what answers them.
    for (method, path) in served {
        let (status, _, body) = call(method, path, None).await;
        assert!(
            !body.contains("\"service unavailable\""),
            "{path}: {status} {body}"
        );
    }
}
