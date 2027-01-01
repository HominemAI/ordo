//! The granter's door for other Ordo deployments
//! (`plan-federation-grants.md` 2, 3, 5, 7, step G3), against a real
//! identity service and a real door over Postgres.
//!
//! `notes` is the granter: its file grants `note_viewer` (on behalf of a
//! person), `billing as itself`, and `provider ids` (every deployment the
//! service vouches for, on behalf of a person). `viewer` and `billing` are
//! grantees tied to those grants by `ORDO_GRANTEE_<NAME>_CLIENT`;
//! `stranger` is registered at the service and tied to nothing. Each
//! grantee is a test-built one: it signs its client assertions with the
//! G2 helpers (`ordo_identity::peer_token`), since the real grantee is G4.
//!
//! What it proves:
//!
//! - on behalf of a person, an op in the grant runs as that person's member
//!   here, under this deployment's own access rules, and the call is
//!   recorded with the person and the grantee;
//! - as itself, an op in a grant marked `as itself` runs, in the
//!   deployment's own space only;
//! - each refusal names the grantee, the op and the fix: an op outside the
//!   grant, a call as itself under a grant without `as itself`, an unknown
//!   grantee, another audience, an expired token, a loop in the chain;
//! - `grant provider ids` covers a grantee with no grant of its own, on
//!   behalf of a person, for its ops only;
//! - a token the service did not sign gets the door's uniform denial.
//!
//! A regression looks like a grantee reaching an op no grant opens, a
//! call as itself under a person-only grant, a call that loops, or a
//! refusal that does not say what to change.
//!
//! Needs the conformance cluster. Its own databases, prefixed `ordo_peer_`.

mod oidc_support;
mod refine_support;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ed25519_dalek::SigningKey;
use ordo_api::AccessChecker;
use ordo_conformance::{Fixture, Pg, FIXTURE, SEED};
use ordo_exec::PoolConfig;
use ordo_host::auth::AuthState;
use ordo_host::grantee_grants as cg;
use ordo_host::identity_keys::{IdentityKeyStore, IdentityKeys, IdentitySettings};
use ordo_host::metrics::Metrics;
use ordo_host::peer_door::PeerDoor;
use ordo_host::principal_directory::PgDirectoryStore;
use ordo_host::{IdentityAccess, DEFAULT_SPACE};
use ordo_identity::clock::Clock;
use ordo_identity::directory::{Directory, Provisioning};
use ordo_identity::federation::form_encode;
use ordo_identity::peer_token::{
    self, ASSERTION_TYPE, CHAIN_PARAM, GRANT_CLIENT_CREDENTIALS, GRANT_TOKEN_EXCHANGE,
    TOKEN_TYPE_ID_TOKEN,
};
use ordo_identity::software_authenticator::{TestAuthenticator, TestKey};
use ordo_identity::webauthn::b64url_encode;
use ordo_identity::{
    Argon2idHasher, AuthenticatorId, CompleteRequest, PrincipalKind, ProviderRegistry, Timestamp,
    TokenKey,
};
use ordo_identity_service::config::{DATABASE_URL_ENV, DATA_DIR_ENV, ORIGIN_ENV};
use ordo_identity_service::deployments::{Registration, SignUp};
use ordo_identity_service::people::Actor;
use ordo_identity_service::{BootOptions, IdentityConfig, Service};
use ordo_secevent::{EventKind, RecordedDecision};
use refine_support::{call_as, door_over};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const NOW: u64 = 1_800_000_000;
const MASTER: [u8; 32] = [21; 32];
const VERIFIER: &str = "a-verifier-of-at-least-forty-three-characters-0123456789";
const HOST: Actor<'static> = Actor {
    id: "unix:test",
    client: "host",
};

/// The granter's program: the conformance fixture, one entity and its ops,
/// and the grants.
const GRANTER: &str = r#"
entity journal {
  title: text
}

op addEntry($title: text) =
  set journal { title: $title }

op archiveEntry($id: id) =
  del journal { id: $id }

grant note_viewer {
  std.journal.list
  addEntry
}

grant billing as itself {
  std.journal.list
}

grant provider ids {
  std.journal.get
}
"#;

// ───────────────────────── the identity service ─────────────────────────

struct Ids {
    svc: Service,
    /// Its public origin and the `iss` of its tokens.
    issuer: String,
    /// Where the door fetches its keys: plain loopback.
    url: String,
}

fn callback(issuer: &str, handle: &str) -> String {
    format!("{issuer}/{handle}/auth/callback/ids")
}

fn key_of(handle: &str) -> SigningKey {
    peer_token::grantee_key(&MASTER, handle)
}

impl Ids {
    /// A service on a fresh database with `notes`, `viewer`, `billing`,
    /// `stranger` and `hal` registered, open; all but `notes` with a
    /// grantee key.
    async fn start(name: &str) -> Ids {
        let c = PoolConfig::from_env();
        let db = format!("ordo_peer_ids_{name}");
        ordo_exec::drop_database(&c, &db).await.expect("drop");
        ordo_exec::create_database(&c, &db).await.expect("create");
        let mut url = format!(
            "host={} port={} user={} dbname={db}",
            c.host, c.port, c.user
        );
        if let Some(p) = &c.password {
            url.push_str(&format!(" password={}", p.reveal()));
        }
        let dir = std::env::temp_dir().join(format!("ordo-peer-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().unwrap().port();
        let issuer = format!("http://localhost:{port}");
        let vars: HashMap<&str, String> = HashMap::from([
            (DATABASE_URL_ENV, url),
            (ORIGIN_ENV, issuer.clone()),
            (DATA_DIR_ENV, dir.display().to_string()),
        ]);
        let cfg = IdentityConfig::from_vars(&|k| vars.get(k).cloned()).expect("settings");
        let svc = Service::boot(
            cfg,
            BootOptions {
                clock: Clock::manual(NOW),
                hasher: Arc::new(Argon2idHasher::weak_for_tests()),
            },
        )
        .await
        .expect("boot");
        for handle in ["notes", "viewer", "billing", "stranger", "hal"] {
            svc.register_deployment(
                HOST,
                &Registration {
                    handle: handle.into(),
                    client_origins: vec![issuer.clone()],
                    return_urls: vec![callback(&issuer, handle)],
                    sign_up: SignUp::Open,
                    grantee_key: (handle != "notes")
                        .then(|| peer_token::public_text(&key_of(handle).verifying_key())),
                },
            )
            .await
            .expect("registered");
        }
        // As a running service does: without it the keys count as too old
        // after ORDO_IDENTITY_KEY_MAX_AGE_SECS.
        let follower = svc.clone();
        tokio::spawn(async move { follower.follow_keys().await });
        let app = svc
            .router()
            .into_make_service_with_connect_info::<std::net::SocketAddr>();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ids {
            svc,
            issuer,
            url: format!("http://127.0.0.1:{port}"),
        }
    }

    async fn browser(
        &self,
        method: &str,
        path: &str,
        cookie: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Option<String>, Value, Option<String>) {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("origin", &self.issuer);
        if let Some(c) = cookie {
            req = req.header("cookie", c);
        }
        let mut req = match body {
            Some(v) => req
                .header("content-type", "application/json")
                .body(Body::from(v.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [198, 51, 100, 9],
                40000,
            ))));
        let res = self.svc.router().oneshot(req).await.unwrap();
        let status = res.status();
        let header = |n: &str| {
            res.headers()
                .get(n)
                .map(|v| v.to_str().unwrap().to_string())
        };
        let (location, set) = (header("location"), header("set-cookie"));
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, location, v, set)
    }

    /// Open sign-up into `deployment`: the session cookie and the person.
    async fn sign_up(&self, deployment: &str, name: &str, seed: u8) -> (String, String) {
        let (s, _, opts, _) = self
            .browser(
                "POST",
                "/sign-up/begin",
                None,
                Some(json!({ "deployment": deployment })),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{opts}");
        let challenge = opts["publicKey"]["challenge"].as_str().unwrap().to_string();
        let auth = TestAuthenticator {
            key: TestKey::es256(seed),
            credential_id: vec![seed; 16],
            rp_id: "localhost".to_string(),
            origin: self.issuer.clone(),
            ..TestAuthenticator::es256()
        };
        let CompleteRequest::PasskeyRegistration {
            client_data_json,
            attestation_object,
            ..
        } = auth.register(&challenge)
        else {
            unreachable!()
        };
        let body = json!({
            "challenge": challenge,
            "clientDataJSON": b64url_encode(&client_data_json),
            "attestationObject": b64url_encode(&attestation_object),
            "deployment": deployment,
            "displayName": name,
        });
        let (s, _, done, set) = self
            .browser("POST", "/sign-up/finish", None, Some(body))
            .await;
        assert_eq!(s, StatusCode::OK, "{done}");
        let cookie = set.unwrap().split(';').next().unwrap().to_string();
        (cookie, done["person"].as_str().unwrap().to_string())
    }

    async fn join(&self, cookie: &str, deployment: &str) {
        let (s, _, v, _) = self
            .browser(
                "POST",
                "/sign-up/join",
                Some(cookie),
                Some(json!({ "deployment": deployment })),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{v}");
    }

    /// `POST /oidc/token` with a form body.
    async fn token(&self, pairs: &[(&str, &str)]) -> (StatusCode, Value) {
        let req = Request::builder()
            .method("POST")
            .uri("/oidc/token")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(form_encode(pairs)))
            .unwrap();
        let res = self.svc.router().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// The ID token `client` holds for the browser `cookie`, through the
    /// authorization code flow.
    async fn id_token(&self, client: &str, cookie: &str) -> String {
        let challenge = b64url_encode(&Sha256::digest(VERIFIER.as_bytes()));
        let redirect = callback(&self.issuer, client);
        let query = form_encode(&[
            ("response_type", "code"),
            ("client_id", client),
            ("redirect_uri", &redirect),
            ("scope", "openid"),
            ("nonce", "n-1"),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ]);
        let (_, location, _, _) = self
            .browser(
                "GET",
                &format!("/oidc/authorize?{query}"),
                Some(cookie),
                None,
            )
            .await;
        let location = location.expect("a redirect");
        let code =
            oidc_support::param(&location, "code").unwrap_or_else(|| panic!("a code: {location}"));
        let (s, v) = self
            .token(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", &redirect),
                ("client_id", client),
                ("code_verifier", VERIFIER),
            ])
            .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        v["id_token"].as_str().unwrap().to_string()
    }

    /// A fresh client assertion for `client`, signed with its grantee key:
    /// what a grantee sends (built here; the real grantee is G4).
    fn assertion(&self, client: &str, jti: &str) -> String {
        peer_token::client_assertion(
            client,
            &format!("{}/oidc/token", self.issuer),
            &key_of(client),
            NOW,
            NOW + 60,
            jti,
        )
    }

    /// A token for `audience` on behalf of the person `id_token` names,
    /// with the grantee's incoming `chain`.
    async fn on_behalf(&self, client: &str, id_token: &str, audience: &str, chain: &str) -> String {
        let jti = format!(
            "{client}-{audience}-{chain}-{}",
            &id_token[id_token.len() - 8..]
        );
        let a = self.assertion(client, &jti);
        let mut form = vec![
            ("grant_type", GRANT_TOKEN_EXCHANGE),
            ("client_assertion_type", ASSERTION_TYPE),
            ("client_assertion", a.as_str()),
            ("subject_token", id_token),
            ("subject_token_type", TOKEN_TYPE_ID_TOKEN),
            ("audience", audience),
        ];
        if !chain.is_empty() {
            form.push((CHAIN_PARAM, chain));
        }
        let (s, v) = self.token(&form).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        v["access_token"].as_str().unwrap().to_string()
    }

    /// A token for `audience` for `client` as itself.
    async fn as_itself(&self, client: &str, audience: &str) -> String {
        let a = self.assertion(client, &format!("{client}-{audience}-itself"));
        let (s, v) = self
            .token(&[
                ("grant_type", GRANT_CLIENT_CREDENTIALS),
                ("client_assertion_type", ASSERTION_TYPE),
                ("client_assertion", &a),
                ("audience", audience),
            ])
            .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        v["access_token"].as_str().unwrap().to_string()
    }
}

// ─────────────────────────────── the granter ───────────────────────────────

struct Granter {
    state: ordo_api::ApiState,
    door: Arc<IdentityAccess>,
    clock: Arc<AtomicU64>,
    pool: ordo_exec::Pool,
    /// What a door over this database is built from, so a test can build
    /// it again after a membership change, as the server rebuilds it.
    fixture: Arc<Fixture>,
    pg: Pg,
    keys: Arc<IdentityKeys>,
    peer: Arc<PeerDoor>,
}

fn granter_fixture() -> Fixture {
    Fixture::from_source(&format!("{FIXTURE}\n{GRANTER}"), SEED).expect("the granter compiles")
}

impl Granter {
    /// `notes`'s door over its own database, signing people in through
    /// the connection `ids` to the service, with `ada` (the service's
    /// person id) a member here as `mem_ada`.
    async fn start(name: &str, ids: &Ids, ada: &str, sign_up: Provisioning) -> Granter {
        Granter::start_with(name, ids, ada, sign_up, &[]).await
    }

    /// [`Granter::start`], with `extra` settings beside the usual ones.
    async fn start_with(
        name: &str,
        ids: &Ids,
        ada: &str,
        sign_up: Provisioning,
        extra: &[(&str, &str)],
    ) -> Granter {
        let db = format!("ordo_peer_granter_{name}");
        let f = Arc::new(granter_fixture());
        let (state, f, pool) = door_over(f, &db, 50, PoolConfig::from_env(), |k| k).await;
        let pg = Pg::named(&db);
        ordo_host::principal_directory::ensure_table(&pool)
            .await
            .expect("a directory");

        // The grants of the serving version, expanded as an apply does.
        let ops: Vec<String> = ordo_host::build_specs(&f)
            .into_iter()
            .map(|s| s.name)
            .collect();
        let grants: Vec<cg::Expanded> = f
            .schema
            .grants
            .iter()
            .map(|g| cg::expand(g, &ops).expect("expands").grant)
            .collect();
        assert_eq!(grants.len(), 3);
        cg::store(&pool, "1.0.0", &grants).await.expect("stored");
        ordo_exec::registry::ensure_tables(&pool)
            .await
            .expect("registry");
        // Version 1.0.0 serving, as an apply leaves it.
        pool.rows(
            "INSERT INTO \"$artifacts\" (\"version\", \"artifact\", \"source\", \"ddl\", \
             \"applied_at\", \"actor\") VALUES ('1.0.0', '{}', '', '', 0, 'test'); \
             INSERT INTO \"$activations\" (\"version\", \"at\", \"actor\") \
             VALUES ('1.0.0', 0, 'test')",
        )
        .await
        .expect("active");

        // Ada: linked to the connection, a member of the space.
        let store = Arc::new(
            PgDirectoryStore::open(PoolConfig {
                db: pg.db.clone(),
                size: 3,
                ..PoolConfig::from_env()
            })
            .expect("directory store"),
        );
        let auth = Arc::new(AuthState::new(
            ProviderRegistry::new(),
            Directory::with_store(sign_up, store),
            TokenKey::from_secret(b"peer-door-granter"),
        ));
        let principal = {
            let mut dir = auth.lock_directory();
            let p = dir
                .create_principal(PrincipalKind::Human, "Ada", Timestamp(NOW))
                .expect("a principal");
            dir.link_first(
                &p,
                &AuthenticatorId(format!("oidc:ids:{ada}")),
                Timestamp(NOW),
            )
            .expect("linked");
            p
        };
        pg.exec(&format!(
            "INSERT INTO members (\"$space\", id, principal, \"displayName\", kind, \
             \"memberCount\", role, status, joined) VALUES ('{DEFAULT_SPACE}', 'mem_ada', \
             '{}', 'Ada', 'principal', 1, 'manager', 'active', '2026-11-26'); \
             INSERT INTO journal (\"$space\", id, title) VALUES ('{DEFAULT_SPACE}', 'j_1', \
             'first');",
            principal.0
        ))
        .expect("seed");

        let clock = Arc::new(AtomicU64::new(NOW));
        let read = clock.clone();
        let now: Arc<dyn Fn() -> u64 + Send + Sync> = Arc::new(move || read.load(Ordering::SeqCst));
        let keys = Arc::new(IdentityKeys::new(
            IdentitySettings {
                url: ordo_host::identity_keys::service_url(&ids.url, false).unwrap(),
                issuer: ids.issuer.clone(),
                audience: ordo_identity::deployment_token::audience("notes"),
            },
            IdentityKeyStore::memory(),
            now.clone(),
        ));
        keys.boot().await.expect("the service's keys");
        let mut vars: HashMap<String, String> = HashMap::from([
            ("ORDO_AUTH_METHODS".into(), "passkey,ids".into()),
            ("ORDO_AUTH_IDS_KIND".into(), "oidc".into()),
            ("ORDO_AUTH_IDS_ISSUER".into(), ids.issuer.clone()),
            ("ORDO_IDENTITY_ORIGIN".into(), ids.issuer.clone()),
            ("ORDO_IDENTITY_DEPLOYMENT".into(), "notes".into()),
            ("ORDO_GRANTEE_NOTE_VIEWER_CLIENT".into(), "viewer".into()),
            ("ORDO_GRANTEE_BILLING_CLIENT".into(), "billing".into()),
        ]);
        vars.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let peer = PeerDoor::new(
            keys.clone(),
            Some(auth),
            Some(pool.clone()),
            Arc::new(move |k: &str| vars.get(k).cloned()),
            now.clone(),
        );
        assert!(peer.settings().is_ok(), "{:?}", peer.settings());
        let mut granter = Granter {
            door: Arc::new(IdentityAccess::new(
                ordo_host::deployment_engine(&f, &pg).expect("an engine"),
                TokenKey::from_secret(b"peer-door-granter"),
                Box::new(|| NOW),
                Arc::new(Metrics::new()),
            )),
            state,
            clock,
            pool,
            fixture: f,
            pg,
            keys,
            peer: Arc::new(peer),
        };
        granter.door = Arc::new(granter.fresh_door());
        granter.state.access = granter.door.clone();
        granter
    }

    /// A door over this database as it is now, with this granter's peer
    /// door, so what the peer door remembers carries over.
    fn fresh_door(&self) -> IdentityAccess {
        let engine = ordo_host::deployment_engine(&self.fixture, &self.pg).expect("an engine");
        let read = self.clock.clone();
        IdentityAccess::new(
            engine,
            TokenKey::from_secret(b"peer-door-granter"),
            Box::new(move || read.load(Ordering::SeqCst)),
            Arc::new(Metrics::new()),
        )
        .with_console_home(DEFAULT_SPACE)
        .with_identity_keys(self.keys.clone())
        .with_peer(self.peer.clone())
    }

    /// Serve through the door the server serves with
    /// ([`ordo_host::runtime::SwappableAccess`]), over a door built now.
    fn served_through_the_swappable_door(&mut self) {
        let swappable = Arc::new(ordo_host::runtime::SwappableAccess::new(self.fresh_door()));
        self.door = swappable.current();
        self.state.access = swappable;
    }

    async fn call(&self, token: &str, op: &str) -> (StatusCode, Value) {
        let (method, body) = if op.starts_with("std.") {
            ("GET", None)
        } else if op == "addEntry" {
            ("POST", Some(json!({ "title": "from a peer" })))
        } else {
            ("DELETE", Some(json!({ "id": "j_1" })))
        };
        call_as(&self.state, Some(token), method, &format!("/op/{op}"), body).await
    }

    /// Every security record: (subject, token kind and client, decision).
    fn record(&self) -> Vec<(String, String, Option<RecordedDecision>)> {
        self.door
            .take_events()
            .into_iter()
            .flat_map(|e| {
                let who = e.subject.render();
                let facts = e
                    .subject
                    .token()
                    .map(|t| format!("{} {}", t.kind, t.client))
                    .unwrap_or_default();
                match e.kind {
                    EventKind::Denied(ds) => ds
                        .into_iter()
                        .map(|d| (who.clone(), facts.clone(), Some(d)))
                        .collect(),
                    EventKind::Authenticated => vec![(who, facts, None)],
                    _ => Vec::new(),
                }
            })
            .collect()
    }
}

/// The error message of a refused call.
fn refused(got: &(StatusCode, Value)) -> String {
    assert_eq!(got.0, StatusCode::FORBIDDEN, "{}", got.1);
    assert_eq!(got.1["error"]["code"], "access_denied", "{}", got.1);
    got.1["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// A service with Ada signed up to `viewer` and joined to `stranger`, and
/// the granter.
async fn stage(name: &str) -> (Ids, Granter, String, String) {
    stage_with(name, Provisioning::AutoOnboard).await
}

async fn stage_with(name: &str, sign_up: Provisioning) -> (Ids, Granter, String, String) {
    let ids = Ids::start(name).await;
    let (cookie, ada) = ids.sign_up("viewer", "Ada", 71).await;
    ids.join(&cookie, "stranger").await;
    let granter = Granter::start(name, &ids, &ada, sign_up).await;
    (ids, granter, cookie, ada)
}

/// **A call made for a person carries no second step** (owner, 2026-12-09:
/// "Agreed for now. Document it."). A space that requires one refuses it,
/// recorded as the direct door records the same refusal; a space with no
/// requirement answers it.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_for_a_person_is_refused_in_a_space_that_requires_a_second_step() {
    use ordo_host::second_factors::SecondStepLevels;
    use ordo_identity::second_step::{DeploymentMode, TenantMode};
    let (ids, granter, cookie, _ada) = stage("behalf_second").await;
    let levels = Arc::new(SecondStepLevels::new(DeploymentMode::Enabled));
    granter.door.wire_second_step(levels.clone());
    let id_token = ids.id_token("viewer", &cookie).await;
    let t = ids.on_behalf("viewer", &id_token, "notes", "").await;

    // No requirement: answered.
    let got = granter.call(&t, "std.journal.list").await;
    assert_eq!(got.0, StatusCode::OK, "{}", got.1);
    granter.record();

    // The space requires a second step: refused, and recorded.
    levels.set(DEFAULT_SPACE, TenantMode::Required);
    let got = granter.call(&t, "std.journal.list").await;
    assert_eq!(got.0, StatusCode::FORBIDDEN, "{}", got.1);
    let record = granter.record();
    assert!(
        record
            .iter()
            .any(|r| r.2 == Some(RecordedDecision::SecondStepRequired)),
        "{record:?}"
    );

    // Lifted again: answered.
    levels.set(DEFAULT_SPACE, TenantMode::Inherit);
    let got = granter.call(&t, "std.journal.list").await;
    assert_eq!(got.0, StatusCode::OK, "{}", got.1);
}

/// A deleted space refuses a call for a person as it refuses a direct one.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_for_a_person_is_refused_in_an_erased_space() {
    let (ids, granter, cookie, _ada) = stage("behalf_erased").await;
    let gone = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let g = gone.clone();
    granter
        .door
        .wire_custody(Arc::new(move |_| !g.load(Ordering::SeqCst)));
    let id_token = ids.id_token("viewer", &cookie).await;
    let t = ids.on_behalf("viewer", &id_token, "notes", "").await;
    let got = granter.call(&t, "std.journal.list").await;
    assert_eq!(got.0, StatusCode::OK, "{}", got.1);
    granter.record();

    gone.store(true, Ordering::SeqCst);
    let got = granter.call(&t, "std.journal.list").await;
    assert_eq!(got.0, StatusCode::FORBIDDEN, "{}", got.1);
    let record = granter.record();
    assert!(
        record
            .iter()
            .any(|r| r.2 == Some(RecordedDecision::NoProfileForSpace)),
        "{record:?}"
    );

    // The deletion itself goes through there for the owner alone, at this
    // deployment's own door, and never for another deployment.
    let path = format!("/op/std.space.delete?confirm={DEFAULT_SPACE}");
    let got = call_as(&granter.state, Some(&t), "DELETE", &path, None).await;
    assert_eq!(got.0, StatusCode::FORBIDDEN, "{}", got.1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grantee_calls_on_behalf_of_a_person_within_its_grant_and_no_further() {
    let (ids, granter, cookie, _ada) = stage("behalf").await;
    let id_token = ids.id_token("viewer", &cookie).await;
    let t = ids.on_behalf("viewer", &id_token, "notes", "").await;

    // In the grant: runs as Ada's member here, under the granter's rules.
    let got = granter.call(&t, "std.journal.list").await;
    assert_eq!(got.0, StatusCode::OK, "{}", got.1);
    assert_eq!(got.1["rows"][0]["title"], "first", "{}", got.1);
    let got = granter.call(&t, "addEntry").await;
    assert_eq!(got.0, StatusCode::OK, "{}", got.1);

    // Outside the grant: named, with the line to add.
    let why = refused(&granter.call(&t, "archiveEntry").await);
    assert!(why.contains("grantee `viewer`, op `archiveEntry`"), "{why}");
    assert!(
        why.contains("add the line `archiveEntry` to `grant note_viewer`"),
        "{why}"
    );

    // Recorded with the person and the grantee.
    let record = granter.record();
    let allowed: Vec<_> = record.iter().filter(|r| r.2.is_none()).collect();
    assert_eq!(allowed.len(), 2, "{record:?}");
    assert!(
        allowed.iter().all(|r| r.1 == "peer-person viewer"),
        "{record:?}"
    );
    assert!(
        record.iter().any(
            |r| r.1 == "peer-person viewer" && r.2 == Some(RecordedDecision::GranteeNotGranted)
        ),
        "{record:?}"
    );

    // `grant provider ids` covers a deployment with no grant of its own, on
    // behalf of a person, for its own ops.
    let id_token = ids.id_token("stranger", &cookie).await;
    let t = ids.on_behalf("stranger", &id_token, "notes", "").await;
    let got = granter.call(&t, "std.journal.get?id=j_1").await;
    assert_eq!(got.0, StatusCode::OK, "{}", got.1);
    let why = refused(&granter.call(&t, "std.journal.list").await);
    assert!(
        why.contains("`grant provider ids` does not grant it"),
        "{why}"
    );

    // As itself, `stranger` is nobody's grantee here: named, with the
    // setting.
    let t = ids.as_itself("stranger", "notes").await;
    let why = refused(&granter.call(&t, "std.journal.list").await);
    assert!(
        why.contains("`stranger` is not a grantee of this deployment"),
        "{why}"
    );
    assert!(why.contains("ORDO_GRANTEE_<NAME>_CLIENT=stranger"), "{why}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grantee_calls_as_itself_only_under_a_grant_marked_as_itself() {
    let (ids, granter, _cookie, _ada) = stage("itself").await;

    let t = ids.as_itself("billing", "notes").await;
    let got = granter.call(&t, "std.journal.list").await;
    assert_eq!(got.0, StatusCode::OK, "{}", got.1);
    assert!(
        granter
            .record()
            .iter()
            .any(|r| r.0.contains("grantee:billing") && r.1 == "peer-client billing"),
        "recorded as the grantee"
    );
    // As itself, with no calling space, it reaches the deployment's own
    // space only. What a tenant's row admits is `peer_door_check.rs` (I3).
    assert!(matches!(
        granter.door.check(&t, "elsewhere", "std.journal.list"),
        ordo_api::AccessDecision::Deny
    ));
    let why = granter
        .door
        .peer_refused(&t, "elsewhere", "std.journal.list")
        .expect("named")
        .why;
    assert!(why.contains("upgrade the identity service"), "{why}");
    // Not in its grant.
    let why = refused(&granter.call(&t, "addEntry").await);
    assert!(why.contains("grantee `billing`, op `addEntry`"), "{why}");

    // `viewer`'s grant has no `as itself`.
    let t = ids.as_itself("viewer", "notes").await;
    let why = refused(&granter.call(&t, "std.journal.list").await);
    assert!(
        why.contains("`grant note_viewer` allows calls on behalf of a person only"),
        "{why}"
    );
    assert!(
        why.contains("write `grant note_viewer as itself { … }`"),
        "{why}"
    );
}

/// A caller at this door needs a registered key and a grant tied to its
/// name, and no Ordo deployment behind it. `nightly-report` is a program
/// that runs none: its key comes from no master key, and it signs its own
/// client assertion. Its registration by route is
/// `ordo-identity-service/tests/federation_exchange.rs`.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_that_is_no_ordo_deployment_calls_a_granted_op_as_itself_and_no_other() {
    const PROGRAM: &str = "nightly-report";
    let ids = Ids::start("outside_program").await;
    let (_cookie, ada) = ids.sign_up("viewer", "Ada", 71).await;
    let key = SigningKey::from_bytes(&[77; 32]);
    ids.svc
        .register_deployment(
            HOST,
            &Registration {
                handle: PROGRAM.into(),
                client_origins: vec![],
                return_urls: vec![],
                sign_up: SignUp::Invite,
                grantee_key: Some(peer_token::public_text(&key.verifying_key())),
            },
        )
        .await
        .expect("registered");
    // The granter's owner ties `grant billing as itself` to the program.
    let granter = Granter::start_with(
        "outside_program",
        &ids,
        &ada,
        Provisioning::AutoOnboard,
        &[("ORDO_GRANTEE_BILLING_CLIENT", PROGRAM)],
    )
    .await;

    let signed = peer_token::client_assertion(
        PROGRAM,
        &format!("{}/oidc/token", ids.issuer),
        &key,
        NOW,
        NOW + 60,
        "nightly-1",
    );
    let (s, v) = ids
        .token(&[
            ("grant_type", GRANT_CLIENT_CREDENTIALS),
            ("client_assertion_type", ASSERTION_TYPE),
            ("client_assertion", &signed),
            ("audience", "notes"),
        ])
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let t = v["access_token"].as_str().unwrap().to_string();

    // The op its grant names.
    let got = granter.call(&t, "std.journal.list").await;
    assert_eq!(got.0, StatusCode::OK, "{}", got.1);
    // One it does not.
    let why = refused(&granter.call(&t, "addEntry").await);
    assert!(
        why.contains("grantee `nightly-report`, op `addEntry`"),
        "{why}"
    );
    // A tenant's space: it names no calling space, so none let it in.
    assert!(matches!(
        granter.door.check(&t, "elsewhere", "std.journal.list"),
        ordo_api::AccessDecision::Deny
    ));
}

/// A name that begins `key-` is an API key's. A deployment registered under
/// one is refused by name, whatever the setting ties it to. And no grantee
/// deployment is a person: `/download` is closed to its token.
#[tokio::test(flavor = "multi_thread")]
async fn a_deployment_named_as_a_key_is_refused_by_name_and_no_deployment_downloads() {
    const PROGRAM: &str = "key-report";
    let ids = Ids::start("key_handle").await;
    let (_cookie, ada) = ids.sign_up("viewer", "Ada", 72).await;
    let key = SigningKey::from_bytes(&[78; 32]);
    ids.svc
        .register_deployment(
            HOST,
            &Registration {
                handle: PROGRAM.into(),
                client_origins: vec![],
                return_urls: vec![],
                sign_up: SignUp::Invite,
                grantee_key: Some(peer_token::public_text(&key.verifying_key())),
            },
        )
        .await
        .expect("registered");
    let granter = Granter::start_with(
        "key_handle",
        &ids,
        &ada,
        Provisioning::AutoOnboard,
        &[("ORDO_GRANTEE_BILLING_CLIENT", PROGRAM)],
    )
    .await;
    let signed = peer_token::client_assertion(
        PROGRAM,
        &format!("{}/oidc/token", ids.issuer),
        &key,
        NOW,
        NOW + 60,
        "key-report-1",
    );
    let (s, v) = ids
        .token(&[
            ("grant_type", GRANT_CLIENT_CREDENTIALS),
            ("client_assertion_type", ASSERTION_TYPE),
            ("client_assertion", &signed),
            ("audience", "notes"),
        ])
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let t = v["access_token"].as_str().unwrap().to_string();
    let why = refused(&granter.call(&t, "std.journal.list").await);
    assert!(
        why.contains("grantee `key-report`") && why.contains("under another handle"),
        "{why}"
    );

    struct NoMarkedOps;
    impl ordo_api::download::DownloadSource for NoMarkedOps {
        fn ops(&self) -> Vec<ordo_api::download::DownloadOp> {
            Vec::new()
        }
        fn record(&self, _: &str, _: &str, _: Option<&str>, _: &[String]) {}
    }
    let app = ordo_api::download::router(
        granter.state.clone(),
        None,
        ordo_api::download::DownloadState::new(
            Arc::new(NoMarkedOps),
            ordo_api::download::DownloadLimits::DEFAULT,
        ),
    );
    let t = ids.as_itself("viewer", "notes").await;
    let resp = app
        .oneshot(
            Request::get("/download")
                .header("x-ordo-space", DEFAULT_SPACE)
                .header("authorization", format!("Bearer {t}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    let why = String::from_utf8_lossy(&body);
    assert!(why.contains("another deployment"), "{why}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_for_another_deployment_an_expired_one_a_loop_and_a_forgery_are_refused() {
    let (ids, granter, cookie, _ada) = stage("refusals").await;
    let id_token = ids.id_token("viewer", &cookie).await;

    // For another deployment.
    let t = ids.on_behalf("viewer", &id_token, "hal", "").await;
    let why = refused(&granter.call(&t, "std.journal.list").await);
    assert!(why.contains("the token is for `ordo-peer:hal`"), "{why}");
    assert!(why.contains("audience `notes`"), "{why}");

    // A loop: the call already came through `notes`.
    let t = ids.on_behalf("viewer", &id_token, "notes", "notes").await;
    let why = refused(&granter.call(&t, "std.journal.list").await);
    assert!(
        why.contains("already passed through `notes` (chain notes → viewer → notes)"),
        "{why}"
    );
    assert!(granter
        .record()
        .iter()
        .any(|r| r.2 == Some(RecordedDecision::PeerLoop)));

    // A chain that does not reach `notes` passes.
    let t = ids.on_behalf("viewer", &id_token, "notes", "hal").await;
    let got = granter.call(&t, "std.journal.list").await;
    assert_eq!(got.0, StatusCode::OK, "{}", got.1);

    // Expired: the same token, once its life is over.
    granter.clock.store(NOW + 3_600, Ordering::SeqCst);
    let why = refused(&granter.call(&t, "std.journal.list").await);
    assert!(why.contains("the token expired at"), "{why}");
    granter.clock.store(NOW, Ordering::SeqCst);

    // A forgery: the right shape, signed by somebody else. The uniform
    // denial, naming nothing.
    let forged = peer_token::sign_jwt(
        &json!({ "alg": "EdDSA", "kid": "x", "typ": peer_token::TYP_ON_BEHALF }),
        &json!({ "iss": ids.issuer, "sub": "p", "aud": "ordo-peer:notes",
                 "act": { "sub": "viewer" }, "client_id": "viewer", "kind": "person",
                 "iat": NOW, "exp": NOW + 60, "jti": "f" }),
        &SigningKey::from_bytes(&[9; 32]),
    );
    let got = granter.call(&forged, "std.journal.list").await;
    assert_eq!(got.0, StatusCode::FORBIDDEN, "{}", got.1);
    assert!(
        !got.1["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("grantee"),
        "{}",
        got.1
    );
    assert!(granter
        .door
        .peer_refused(&forged, DEFAULT_SPACE, "std.journal.list")
        .is_none());
}

/// **`ORDO_PEER_MAX_CHAIN` bounds the chain at the granter's door.** With 2
/// set, a call that passed through 1 deployment before the grantee (2 in
/// all) is taken, and one through 2 (3 in all) is refused, naming the
/// setting. The refusal is recorded as a peer token refusal.
#[tokio::test(flavor = "multi_thread")]
async fn a_chain_longer_than_the_setting_is_refused_at_the_door() {
    let ids = Ids::start("chainmax").await;
    let (cookie, ada) = ids.sign_up("viewer", "Ada", 73).await;
    let granter = Granter::start_with(
        "chainmax",
        &ids,
        &ada,
        Provisioning::AutoOnboard,
        &[("ORDO_PEER_MAX_CHAIN", "2")],
    )
    .await;
    let id_token = ids.id_token("viewer", &cookie).await;

    // `hal` then `viewer`: 2 deployments, at the setting.
    let t = ids.on_behalf("viewer", &id_token, "notes", "hal").await;
    let got = granter.call(&t, "std.journal.list").await;
    assert_eq!(got.0, StatusCode::OK, "{}", got.1);

    // `hal`, `mill`, then `viewer`: 3, one past it.
    let t = ids
        .on_behalf("viewer", &id_token, "notes", "hal mill")
        .await;
    let why = refused(&granter.call(&t, "std.journal.list").await);
    assert!(
        why.contains("the call passed through 3 deployments, and this deployment takes at most 2"),
        "{why}"
    );
    assert!(why.contains("ORDO_PEER_MAX_CHAIN"), "{why}");
    assert!(granter
        .record()
        .iter()
        .any(|r| r.2 == Some(RecordedDecision::PeerTokenRefused)));
}

/// **`ORDO_PEER_DOOR_LEEWAY_SECS` is how far a token's `iat` may be ahead
/// of the granter's clock, and nothing else.** With 10 set, a token issued
/// 10 seconds ahead of the granter's clock is taken and one 11 ahead is
/// refused, naming the setting. The leeway does not stretch a token's life:
/// the call at `exp` is refused as expired though it is inside the leeway
/// (`peer_token::verify` checks `now >= exp` alone, so the setting's name,
/// a leeway, reads wider than what it does).
#[tokio::test(flavor = "multi_thread")]
async fn a_token_issued_ahead_of_the_granters_clock_is_taken_inside_the_leeway_only() {
    let ids = Ids::start("leeway").await;
    let (cookie, ada) = ids.sign_up("viewer", "Ada", 74).await;
    let granter = Granter::start_with(
        "leeway",
        &ids,
        &ada,
        Provisioning::AutoOnboard,
        &[("ORDO_PEER_DOOR_LEEWAY_SECS", "10")],
    )
    .await;
    let id_token = ids.id_token("viewer", &cookie).await;
    // A token of its own for each probe: the door remembers what it
    // decided for a token.
    let inside = ids.on_behalf("viewer", &id_token, "notes", "a").await;
    let outside = ids.on_behalf("viewer", &id_token, "notes", "b").await;
    let lived = ids.on_behalf("viewer", &id_token, "notes", "c").await;
    let claims = |t: &str| -> Value {
        let payload = t.split('.').nth(1).expect("a JWT");
        serde_json::from_slice(&ordo_identity::webauthn::b64url_decode(payload).unwrap()).unwrap()
    };
    let iat = claims(&inside)["iat"].as_u64().unwrap();
    let exp = claims(&lived)["exp"].as_u64().unwrap();
    assert!(iat <= exp - 2, "a token with a life: {iat} to {exp}");

    granter.clock.store(iat - 10, Ordering::SeqCst);
    let got = granter.call(&inside, "std.journal.list").await;
    assert_eq!(got.0, StatusCode::OK, "10 ahead is inside: {}", got.1);

    granter.clock.store(iat - 11, Ordering::SeqCst);
    let why = refused(&granter.call(&outside, "std.journal.list").await);
    assert!(why.contains("issued in the future"), "{why}");
    assert!(why.contains("ORDO_PEER_DOOR_LEEWAY_SECS"), "{why}");
    assert!(why.contains("(10 seconds)"), "{why}");

    // The other end of the token's life takes no leeway.
    granter.clock.store(exp - 1, Ordering::SeqCst);
    let got = granter.call(&lived, "std.journal.list").await;
    assert_eq!(got.0, StatusCode::OK, "{}", got.1);
    granter.clock.store(exp, Ordering::SeqCst);
    let why = refused(&granter.call(&lived, "std.journal.list").await);
    assert!(why.contains("the token expired at"), "{why}");
}

/// The links in the granter's directory for `authenticator`.
async fn linked(granter: &Granter, authenticator: &str) -> usize {
    granter
        .pool
        .rows(&format!(
            "SELECT principal FROM \"$authenticator\" WHERE authenticator = {}",
            ordo_exec::sql_lit(authenticator)
        ))
        .await
        .expect("read")
        .len()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_new_to_the_granter_follows_its_sign_up_rules() {
    // Invite-only: Bo, unknown here, is refused by name, and nothing is
    // made for him.
    let (ids, granter, _cookie, _ada) = stage_with("invite", Provisioning::InviteOnly).await;
    let (bo_cookie, bo) = ids.sign_up("viewer", "Bo", 72).await;
    let id_token = ids.id_token("viewer", &bo_cookie).await;
    let t = ids.on_behalf("viewer", &id_token, "notes", "").await;
    let why = refused(&granter.call(&t, "std.journal.list").await);
    assert!(why.contains("sign-up is invite-only"), "{why}");
    assert_eq!(linked(&granter, &format!("oidc:ids:{bo}")).await, 0);

    // Open sign-up: Bo is made a person here, through the same link a
    // direct sign-in makes, with no membership and so no data: the
    // granter's own rules give him the uniform denial.
    let (ids, granter, _cookie, _ada) = stage_with("open", Provisioning::AutoOnboard).await;
    let (bo_cookie, bo) = ids.sign_up("viewer", "Bo", 73).await;
    let id_token = ids.id_token("viewer", &bo_cookie).await;
    let t = ids.on_behalf("viewer", &id_token, "notes", "").await;
    let got = granter.call(&t, "std.journal.list").await;
    assert_eq!(got.0, StatusCode::FORBIDDEN, "{}", got.1);
    assert!(granter
        .door
        .peer_refused(&t, DEFAULT_SPACE, "std.journal.list")
        .is_none());
    assert_eq!(linked(&granter, &format!("oidc:ids:{bo}")).await, 1);
}

/// The grant is checked before a person new here is made (owner,
/// 2026-11-30, ask 25): a call for an op the grantee's grant does not
/// cover leaves no record of the person (and so counts no sign-up, which
/// is counted in the same step); a covered op makes the record once.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_person_is_made_here_only_for_an_op_the_grant_covers() {
    let (ids, granter, _cookie, _ada) = stage_with("order", Provisioning::AutoOnboard).await;
    let (bo_cookie, bo) = ids.sign_up("viewer", "Bo", 74).await;
    ids.join(&bo_cookie, "stranger").await;
    let bo_link = format!("oidc:ids:{bo}");
    let id_token = ids.id_token("viewer", &bo_cookie).await;
    let t = ids.on_behalf("viewer", &id_token, "notes", "").await;

    // Not in `grant note_viewer`: refused by name, nothing made.
    let why = refused(&granter.call(&t, "archiveEntry").await);
    assert!(why.contains("does not grant it"), "{why}");
    assert_eq!(linked(&granter, &bo_link).await, 0);

    // In it: the same token makes Bo a person here, once.
    let got = granter.call(&t, "std.journal.list").await;
    assert_eq!(got.0, StatusCode::FORBIDDEN, "{}", got.1);
    assert_eq!(linked(&granter, &bo_link).await, 1);
    let _ = granter.call(&t, "std.journal.list").await;
    assert_eq!(linked(&granter, &bo_link).await, 1);

    // Through `grant provider ids`: an op outside it makes nothing for a
    // grantee no grant names.
    let (cy_cookie, cy) = ids.sign_up("viewer", "Cy", 75).await;
    ids.join(&cy_cookie, "stranger").await;
    let id_token = ids.id_token("stranger", &cy_cookie).await;
    let t = ids.on_behalf("stranger", &id_token, "notes", "").await;
    let cy_link = format!("oidc:ids:{cy}");
    let _ = refused(&granter.call(&t, "std.journal.list").await);
    assert_eq!(linked(&granter, &cy_link).await, 0);
    let _ = granter.call(&t, "std.journal.get").await;
    assert_eq!(linked(&granter, &cy_link).await, 1);
}

/// `GET /op/{op}?live=1` as `token`: the status, and the first frame when
/// the read streams (the error body when it does not).
async fn subscribe(state: &ordo_api::ApiState, token: &str, op: &str) -> (StatusCode, String) {
    use futures::StreamExt;
    let req = Request::builder()
        .method("GET")
        .uri(format!("/op/{op}?live=1"))
        .header("x-ordo-space", DEFAULT_SPACE)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let resp = ordo_api::router(state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let streams = resp
        .headers()
        .get("content-type")
        .is_some_and(|v| v.as_bytes().starts_with(b"text/event-stream"));
    if !streams {
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        return (status, String::from_utf8_lossy(&bytes).into_owned());
    }
    let mut frames = resp.into_body().into_data_stream();
    let first = tokio::time::timeout(std::time::Duration::from_secs(10), frames.next())
        .await
        .expect("a first frame in time")
        .expect("a frame")
        .expect("its bytes");
    (status, String::from_utf8_lossy(&first).into_owned())
}

/// **A live read is its op, subscribed** (owner, 2026-11-30, ask 27).
/// Through the door the server serves with (`SwappableAccess`), a live
/// read on behalf of a person new here is gated with the op it names: one
/// the grantee's grant does not cover makes no record of the person; one
/// it covers makes the record, and, once the person is a member here, the
/// same token's live read streams. Before, the swappable door forwarded the
/// gate without the op, so no on-behalf call through it made a record.
#[tokio::test(flavor = "multi_thread")]
async fn a_live_read_on_behalf_of_a_new_person_is_gated_with_its_op() {
    let (ids, mut granter, _cookie, _ada) = stage_with("live", Provisioning::AutoOnboard).await;
    granter.served_through_the_swappable_door();
    let (bo_cookie, bo) = ids.sign_up("viewer", "Bo", 76).await;
    ids.join(&bo_cookie, "stranger").await;
    let bo_link = format!("oidc:ids:{bo}");

    // `stranger` is covered by `grant provider ids` for `std.journal.get`
    // only: its live read of the list makes nothing.
    let id_token = ids.id_token("stranger", &bo_cookie).await;
    let t = ids.on_behalf("stranger", &id_token, "notes", "").await;
    let (status, body) = subscribe(&granter.state, &t, "std.journal.list").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("does not grant it"), "{body}");
    assert_eq!(linked(&granter, &bo_link).await, 0);

    // `grant note_viewer` covers it: the live read makes Bo a person here.
    // Not a member yet, so the granter's own rules refuse the read.
    let id_token = ids.id_token("viewer", &bo_cookie).await;
    let t = ids.on_behalf("viewer", &id_token, "notes", "").await;
    let (status, body) = subscribe(&granter.state, &t, "std.journal.list").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(linked(&granter, &bo_link).await, 1);

    // Made a member, and the door rebuilt as a membership change rebuilds
    // it: the same token's live read streams the rows.
    let principal = granter
        .pool
        .rows(&format!(
            "SELECT principal FROM \"$authenticator\" WHERE authenticator = {}",
            ordo_exec::sql_lit(&bo_link)
        ))
        .await
        .expect("read")
        .into_iter()
        .next()
        .and_then(|r| r.into_iter().next().flatten())
        .expect("Bo's principal");
    granter
        .pg
        .exec(&format!(
            "INSERT INTO members (\"$space\", id, principal, \"displayName\", kind, \
             \"memberCount\", role, status, joined) VALUES ('{DEFAULT_SPACE}', 'mem_bo', \
             '{principal}', 'Bo', 'principal', 1, 'manager', 'active', '2026-11-30')"
        ))
        .expect("Bo a member");
    granter.served_through_the_swappable_door();
    let (status, frame) = subscribe(&granter.state, &t, "std.journal.list").await;
    assert_eq!(status, StatusCode::OK, "{frame}");
    assert!(frame.contains("first"), "the rows stream: {frame}");
    assert_eq!(linked(&granter, &bo_link).await, 1, "made once");
}

/// A flood of tokens does not cost a caller its admission: tokens the
/// service did not sign are never remembered, and at
/// `ORDO_PEER_DOOR_MAX_TOKENS` the door forgets a refusal before an
/// admission, never everything at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_flood_of_bad_tokens_does_not_cost_a_caller_its_admission() {
    let ids = Ids::start("flood").await;
    let (cookie, ada) = ids.sign_up("viewer", "Ada", 72).await;
    let granter = Granter::start_with(
        "flood",
        &ids,
        &ada,
        Provisioning::AutoOnboard,
        &[("ORDO_PEER_DOOR_MAX_TOKENS", "16")],
    )
    .await;

    let t = ids.as_itself("billing", "notes").await;
    let got = granter.call(&t, "std.journal.list").await;
    assert_eq!(got.0, StatusCode::OK, "{}", got.1);

    // 200 forgeries, each a token of its own, all past the cap.
    for i in 0..200 {
        let forged = peer_token::sign_jwt(
            &json!({ "alg": "EdDSA", "kid": "x", "typ": peer_token::TYP_AS_ITSELF }),
            &json!({ "iss": ids.issuer, "sub": "billing", "aud": "ordo-peer:notes",
                     "client_id": "billing", "kind": "client",
                     "iat": NOW, "exp": NOW + 60, "jti": format!("f{i}") }),
            &SigningKey::from_bytes(&[9; 32]),
        );
        let got = granter.call(&forged, "std.journal.list").await;
        assert_eq!(got.0, StatusCode::FORBIDDEN, "{}", got.1);
    }
    // 20 signed tokens the door refuses, for another deployment: past the
    // cap too, and each forgets a refusal, not the admission.
    let id_token = ids.id_token("viewer", &cookie).await;
    for i in 0..20 {
        // A chain of its own makes each assertion and token new.
        let chain = format!("c{i}");
        let other = ids.on_behalf("viewer", &id_token, "hal", &chain).await;
        let why = refused(&granter.call(&other, "std.journal.list").await);
        assert!(why.contains("the token is for `ordo-peer:hal`"), "{why}");
    }

    // The admission still stands: decided without asking the gate again.
    assert!(
        !matches!(
            granter.door.check(&t, DEFAULT_SPACE, "std.journal.list"),
            ordo_api::AccessDecision::Deny
        ),
        "the caller lost its admission"
    );
    let got = granter.call(&t, "std.journal.list").await;
    assert_eq!(got.0, StatusCode::OK, "{}", got.1);
}

/// **A full pool at the peer door is busy** (AGENTS.md rule 9): the
/// serving version and its grants are read through the pool, and a busy
/// read keeps its class. `std.peer.grant` answers it `server_busy`, and the
/// token gate answers `Busy`, never a denial.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_pool_at_the_peer_door_is_busy() {
    let pg = Pg::scoped("ordo_peer_door_busy");
    pg.exec("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .expect("reset");
    let pool = ordo_exec::Pool::connect(PoolConfig {
        db: pg.db.clone(),
        size: 1,
        acquire_timeout: std::time::Duration::from_millis(200),
        ..PoolConfig::from_env()
    })
    .await
    .expect("a pool");
    let now: Arc<dyn Fn() -> u64 + Send + Sync> = Arc::new(|| NOW);
    let keys = Arc::new(IdentityKeys::new(
        IdentitySettings {
            url: ordo_host::identity_keys::service_url("https://ids.invalid", false).unwrap(),
            issuer: "https://ids.invalid".into(),
            audience: ordo_identity::deployment_token::audience("notes"),
        },
        IdentityKeyStore::memory(),
        now.clone(),
    ));
    let peer = PeerDoor::new(
        keys,
        None,
        Some(pool.clone()),
        Arc::new(|_: &str| None),
        now,
    );
    let held = pool.begin().await.expect("the one connection");
    let e = peer
        .grants_for("billing")
        .await
        .expect_err("no connection to read the grants on");
    assert!(e.is_busy(), "{e}");
    let answer = ordo_host::op_store_unavailable(e);
    assert_eq!(answer.code, ordo_api::ErrorCode::ServerBusy, "{answer:?}");
    assert!(matches!(
        peer.admit("any token", Some("std.journal.list")).await,
        ordo_api::TokenGate::Busy
    ));
    drop(held);
}

/// **A broken store at the peer door is `space_unavailable`** (AGENTS.md
/// rule 9, PR 229 and 230): a grant read the store cannot answer is not
/// busy. `std.peer.grant` answers it `space_unavailable`, which a caller
/// retries later, never `server_busy`.
#[tokio::test(flavor = "multi_thread")]
async fn a_broken_store_at_the_peer_door_is_space_unavailable() {
    let pg = Pg::scoped("ordo_peer_door_broken");
    pg.exec("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .expect("reset");
    let pool = ordo_exec::Pool::connect(PoolConfig {
        db: pg.db.clone(),
        size: 2,
        ..PoolConfig::from_env()
    })
    .await
    .expect("a pool");
    let now: Arc<dyn Fn() -> u64 + Send + Sync> = Arc::new(|| NOW);
    let keys = Arc::new(IdentityKeys::new(
        IdentitySettings {
            url: ordo_host::identity_keys::service_url("https://ids.invalid", false).unwrap(),
            issuer: "https://ids.invalid".into(),
            audience: ordo_identity::deployment_token::audience("notes"),
        },
        IdentityKeyStore::memory(),
        now.clone(),
    ));
    let peer = PeerDoor::new(
        keys,
        None,
        Some(pool.clone()),
        Arc::new(|_: &str| None),
        now,
    );
    // The versions table is gone: the read fails, and it is not busy.
    let e = peer
        .grants_for("billing")
        .await
        .expect_err("no versions table to read the serving version from");
    assert!(!e.is_busy(), "{e}");
    let answer = ordo_host::op_store_unavailable(e);
    assert_eq!(
        answer.code,
        ordo_api::ErrorCode::SpaceUnavailable,
        "{answer:?}"
    );
}
