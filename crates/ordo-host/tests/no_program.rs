//! A deployment nothing has been applied to says so (reported fix,
//! 2026-11-12). The console's pages read the program's tables through the
//! door; with none, the database answered a missing table, the door a 503,
//! and the console "the deployment is busy".
//!
//! The reads go through the real door of a booted runtime, with a deployment
//! admin's token from a stand-in identity service's key, which is how the one
//! image's console calls. A regression looks like a 503 here.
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
fn config(db: &str, owners: &[&str]) -> RuntimeConfig {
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
        blob: None,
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
        deployment_owners: owners.iter().map(|o| o.to_string()).collect(),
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

#[tokio::test(flavor = "multi_thread")]
async fn a_read_on_a_deployment_with_no_program_says_so_and_is_not_busy() {
    const DB: &str = "ordo_noprog_door";
    let admin = Pg {
        db: "postgres".into(),
        ..Pg::default()
    };
    let _ = admin.exec(&format!("DROP DATABASE IF EXISTS {DB} WITH (FORCE)"));
    admin
        .exec(&format!("CREATE DATABASE {DB}"))
        .expect("an empty database");
    seal();
    let rt = runtime::assemble(config(DB, &[])).await.expect("assembles");
    let key = SigningKey::from_bytes(&[3; 32]);
    rt.access.current().wire_identity_keys(issuer(&key).await);
    let token = admin_token(&key);
    let app = runtime::door(&rt);

    let read = |op: &'static str| {
        let (app, token) = (app.clone(), token.clone());
        async move {
            let request = Request::builder()
                .uri(format!("/op/{op}"))
                .header("x-ordo-space", SPACE)
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .expect("request");
            let resp = app.oneshot(request).await.expect("an answer");
            let status = resp.status().as_u16();
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .expect("a body");
            let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            (status, body)
        }
    };

    // The first read of the People, Tenants, Usage and Shares pages.
    for op in [
        "std.space.members",
        "std.deployment.tenants",
        "std.space.links",
        "std.space.shares",
    ] {
        let (status, body) = read(op).await;
        assert_eq!(status, 409, "{op}: {body}");
        assert_eq!(body["error"]["code"], "no_program", "{op}: {body}");
        let said = body["error"]["message"].as_str().unwrap_or("");
        assert!(said.contains("ordo apply"), "{op}: {body}");
    }
    // What needs no program still answers, and nothing else those pages go
    // on to read is taken for a busy store.
    for op in [
        "std.space.grants",
        "std.space.grantees",
        "std.deployment.quotas",
        "std.deployment.observedCost",
        "std.deployment.settings",
    ] {
        let (status, body) = read(op).await;
        assert!(status < 500, "{op}: {status} {body}");
    }
}
