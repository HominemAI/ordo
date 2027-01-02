//! Peer entities served through the granter's door
//! (`plan-federation-grants.md` §4, step G5), against a real identity
//! service and 2 real deployments.
//!
//! `notes` is the granter: a door on a loopback socket over its own
//! database, holding `memo` and `secret`, granting `note_viewer`
//! `std.memo.list` on behalf of a person, tied to the grantee `viewer`.
//! Every call to its door that reads `memo` is counted.
//!
//! `viewer` is the grantee: its own database, `peer notes` with
//! `ORDO_PEER_NOTES_URL` set, externals over `notes.memo`, and a native
//! `bookmark` whose `note` refs one. Its reads run through its own
//! executor ([`FixtureExecutor`]), as the door runs them.
//!
//! What it proves:
//!
//! - a read of a peer entity is one call to the granter's `std.memo.list`,
//!   with the filter, sort, `take` and fields sent whole, and the granter's
//!   answer is the read's answer;
//! - 100 native rows joined to the peer through a ref make 1 call;
//! - `$caller` on a peer entity is the granter's: a guard `owner ==
//!   $caller` is decided by the granter for the person, and the call is
//!   made for that person past their 10-minute ID token;
//! - a granter that does not answer in `ORDO_PEER_TIMEOUT_SECS` refuses the
//!   op with `peer_unavailable`;
//! - a read the granter does not grant is refused with `peer_refused`,
//!   naming the grant line;
//!
//! A regression looks like one call per row, a filter run here over every
//! granter row, a `$caller` read through the peer's system tables, or a
//! granter outage that hangs or answers 500.
//!
//! Needs the conformance cluster. Its own databases, prefixed `ordo_peerr_`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ed25519_dalek::SigningKey;
use ordo_api::{
    router, ApiState, BoundParams, ErrorCode, ExecOutcome, MemoryBus, MemoryReplayCache,
    OpExecutor, OpSpec, PageKey,
};
use ordo_conformance::{Fixture, Pg, RunOnPsql, FIXTURE, SEED};
use ordo_crypto::SpaceId;
use ordo_exec::route::PoolResolver;
use ordo_exec::{Pool, PoolConfig};
use ordo_host::auth::AuthState;
use ordo_host::grantee_grants as cg;
use ordo_host::grants::PgGrantRegistry;
use ordo_host::identity_keys::{IdentityKeyStore, IdentityKeys, IdentitySettings};
use ordo_host::metrics::Metrics;
use ordo_host::peer_client::PeerClient;
use ordo_host::peer_door::PeerDoor;
use ordo_host::peer_ops::PeerOps;
use ordo_host::peer_reads::DoorReads;
use ordo_host::platform_ops::{self, PlatformExecutor, PlatformOps};
use ordo_host::principal_directory::PgDirectoryStore;
use ordo_host::schema_apply::Program;
use ordo_host::{FixtureExecutor, IdentityAccess, DEFAULT_SPACE};
use ordo_identity::clock::Clock;
use ordo_identity::directory::{Directory, Provisioning};
use ordo_identity::peer_token;
use ordo_identity::software_authenticator::{TestAuthenticator, TestKey};
use ordo_identity::webauthn::b64url_encode;
use ordo_identity::{
    Argon2idHasher, AuthenticatorId, CompleteRequest, PrincipalKind, ProviderRegistry, Timestamp,
    TokenKey,
};
use ordo_identity_service::config::{DATABASE_URL_ENV, DATA_DIR_ENV, ORIGIN_ENV};
use ordo_identity_service::deployments::{Registration, SignUp};
use ordo_identity_service::{BootOptions, IdentityConfig, Service};
use serde_json::{json, Value};
use tower::ServiceExt;

include!("peer_support/sign_in.rs");

const NOW: u64 = 1_800_000_000;
const MASTER: [u8; 32] = [44; 32];

/// The granter's program: 2 entities, one granted on behalf of a person.
const GRANTER: &str = r#"
entity memo {
  title: text
  owner: text
  rank: int
}

entity secret {
  body: text
}

entity diary {
  body: text sealed
  std sealed
}

op addDiary($body: text) =
  set diary { body: $body }

op rankedMemos =
  memo(rank >= 5)[id, title, owner, rank]
  sort -rank
  take 50

grant note_viewer {
  std.memo.list
  std.diary.list
  rankedMemos
  std.person.tenants
}
"#;

/// The grantee's program, after the conformance fixture.
const GRANTEE: &str = r#"
peer notes {
  std.memo.list
  rankedMemos
  std.person.tenants
}

# The person's spaces at notes: its `std.person.tenants`, asked for them.
external theirSpaces from notes."std.person.tenants" shared {
  id: text <- space
  tenant: text <- space
  name: text? <- name
  role: text? <- role
  status: text <- status
}

op notesSpaces =
  theirSpaces[tenant, name, role, status]
  sort tenant
  take 50

# An `or` goes to no granter, so the whole of `memo` is read, page by page.
op orEntries =
  entries(rank >= 6 or owner == "mem_bob")[id, title]
  sort title
  take 200

op allEntries =
  entries[id, title]
  sort title
  take 50

# A pin may be set only on a memo of rank 1: a guard that reads the
# peer while the write runs.
entity pin {
  note -> entries
  label: text
  owner: text
  access read   owner == $caller
  access write  owner == $caller and note.rank == 1
}

op addPin($note: id, $label: text) =
  set pin { note: $note, label: $label, owner: $caller }

external entries from notes.memo shared {
  id: text <- id
  title: text <- title
  owner: text <- owner
  rank: int <- rank
}

external mine from notes.memo shared {
  id: text <- id
  title: text <- title
  owner: text <- owner
  access read owner == $caller
}

external secrets from notes.secret shared {
  id: text <- id
  body: text <- body
}

entity bookmark {
  note -> entries
  label: text
}

op topEntries =
  entries(rank >= 2, owner == "mem_ada")[id, title, rank]
  sort -rank
  take 3

op myEntries =
  mine[id, title]
  sort title
  take 50

op marks =
  bookmark[label, title: note.title]
  sort label
  take 100

op marksNotFirst =
  bookmark(note.title != "memo 001")[label]
  sort label
  take 100

op allSecrets =
  secrets[id, body]
  take 10

external diaries from notes.diary shared {
  id: text <- id
  body: text <- body
}

op allDiaries =
  diaries[id, body]
  sort id
  take 10

external ranked from notes.rankedMemos shared {
  id: text <- id
  title: text <- title
  rank: int <- rank
}

op topRanked =
  ranked[id, title, rank]
  sort title
  take 5
"#;

fn key_of(handle: &str) -> SigningKey {
    peer_token::grantee_key(&MASTER, handle)
}

// ───────────────────────── the identity service ─────────────────────────

struct Ids {
    svc: Service,
    clock: Clock,
    issuer: String,
    url: String,
}

impl Ids {
    /// A service with `notes` and `viewer` registered, open, `viewer` with
    /// its grantee key.
    async fn start(name: &str) -> Ids {
        let c = PoolConfig::from_env();
        let db = format!("ordo_peerr_ids_{name}");
        ordo_exec::drop_database(&c, &db).await.expect("drop");
        ordo_exec::create_database(&c, &db).await.expect("create");
        let mut url = format!(
            "host={} port={} user={} dbname={db}",
            c.host, c.port, c.user
        );
        if let Some(p) = &c.password {
            url.push_str(&format!(" password={}", p.reveal()));
        }
        let dir = std::env::temp_dir().join(format!("ordo-peerr-{name}-{}", std::process::id()));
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
        let clock = Clock::manual(NOW);
        let svc = Service::boot(
            cfg,
            BootOptions {
                clock: clock.clone(),
                hasher: Arc::new(Argon2idHasher::weak_for_tests()),
            },
        )
        .await
        .expect("boot");
        for handle in ["notes", "viewer"] {
            svc.register_deployment(
                ordo_identity_service::people::Actor {
                    id: "unix:test",
                    client: "host",
                },
                &Registration {
                    handle: handle.into(),
                    client_origins: vec![issuer.clone()],
                    return_urls: vec![format!("{issuer}/{handle}/auth/callback/ids")],
                    sign_up: SignUp::Open,
                    grantee_key: (handle == "viewer")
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
            clock,
            issuer,
            url: format!("http://127.0.0.1:{port}"),
        }
    }

    async fn browser(&self, path: &str, body: Value) -> (StatusCode, Value, Option<String>) {
        let mut req = Request::builder()
            .method("POST")
            .uri(path)
            .header("origin", &self.issuer)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [198, 51, 100, 9],
                40000,
            ))));
        let res = self.svc.router().oneshot(req).await.unwrap();
        let status = res.status();
        let set = res
            .headers()
            .get("set-cookie")
            .map(|v| v.to_str().unwrap().to_string());
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            set,
        )
    }

    /// Open sign-up into `deployment`, then the person's own sign-in to it:
    /// their id at the service.
    async fn sign_up(&self, deployment: &str, name: &str, seed: u8) -> String {
        let (s, opts, _) = self
            .browser("/sign-up/begin", json!({ "deployment": deployment }))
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
        let (s, done, cookie) = self
            .browser(
                "/sign-up/finish",
                json!({
                    "challenge": challenge,
                    "clientDataJSON": b64url_encode(&client_data_json),
                    "attestationObject": b64url_encode(&attestation_object),
                    "deployment": deployment,
                    "displayName": name,
                }),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{done}");
        // Then the sign-in completes, as in a browser: only the person's own
        // sign-in lets `deployment` act for them.
        let cookie = cookie.expect("a session cookie");
        let cookie = cookie.split(';').next().unwrap();
        let back = format!("{}/{deployment}/auth/callback/ids", self.issuer);
        sign_in_to(&self.svc, deployment, &back, cookie).await;
        done["person"].as_str().unwrap().to_string()
    }
}

// ─────────────────────────────── a deployment ───────────────────────────────

/// A person here: a principal linked to the identity service's `sub`, and
/// a member of the space.
async fn person(pg: &Pg, pool: &Pool, sub: &str, member: &str, name: &str) -> String {
    ordo_host::principal_directory::ensure_table(pool)
        .await
        .expect("a directory");
    let store = Arc::new(
        PgDirectoryStore::open(PoolConfig {
            db: pg.db.clone(),
            size: 2,
            ..PoolConfig::from_env()
        })
        .expect("directory store"),
    );
    let auth = AuthState::new(
        ProviderRegistry::new(),
        Directory::with_store(Provisioning::AutoOnboard, store),
        TokenKey::from_secret(b"peer-reads"),
    );
    let principal = {
        let mut dir = auth.lock_directory();
        let p = dir
            .create_principal(PrincipalKind::Human, name, Timestamp(NOW))
            .expect("a principal");
        dir.link_first(
            &p,
            &AuthenticatorId(format!("oidc:ids:{sub}")),
            Timestamp(NOW),
        )
        .expect("linked");
        p
    };
    pg.exec(&format!(
        "INSERT INTO members (\"$space\", id, principal, \"displayName\", kind, \
         \"memberCount\", role, status, joined) VALUES ('{DEFAULT_SPACE}', '{member}', \
         '{}', '{name}', 'principal', 1, 'manager', 'active', '2026-11-26')",
        principal.0
    ))
    .expect("a member");
    principal.0
}

fn executor_for(f: &Arc<Fixture>, pool: &Pool) -> ordo_exec::Executor {
    ordo_exec::Executor {
        pool: pool.clone(),
        schema: f.schema.clone(),
        registry: f.registry.clone(),
        keys: f.keys.clone(),
        space: ordo_conformance::fixture_space(),
    }
}

// ─────────────────────────────── the granter ───────────────────────────────

/// The `$refine` of each call to the granter's door that reads `memo`.
type Seen = Arc<Mutex<Vec<Value>>>;

/// Each call to the granter's door: the op and the space it named.
type Addressed = Arc<Mutex<Vec<(String, String)>>>;

async fn note_space(
    axum::extract::State(seen): axum::extract::State<Addressed>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if let Some(op) = req.uri().path().strip_prefix("/op/") {
        let space = req
            .headers()
            .get("x-ordo-space")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        seen.lock().unwrap().push((op.to_string(), space));
    }
    next.run(req).await
}

/// Each call to the granter's door: the op, the bearer token, and the
/// token's `from` claim, read without checking the signature (the door
/// checks it).
type Tokens = Arc<Mutex<Vec<(String, String, Option<String>)>>>;

async fn note_token(
    axum::extract::State(seen): axum::extract::State<Tokens>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if let Some(op) = req.uri().path().strip_prefix("/op/") {
        let token = req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or_default()
            .to_string();
        let from = token
            .split('.')
            .nth(1)
            .and_then(|p| ordo_identity::webauthn::b64url_decode(p).ok())
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|c| c[peer_token::FROM_CLAIM].as_str().map(str::to_string));
        seen.lock().unwrap().push((op.to_string(), token, from));
    }
    next.run(req).await
}

/// The tenants in the granter deployment: Ada owns red and blue, Bob owns gray. Each holds
/// memos of its own, named for it.
const RED: &str = "spc_red";
const BLUE: &str = "spc_blue";
const GRAY: &str = "spc_gray";
/// Bob's, where Ada holds a guest seat: a seat with no role, as a share's
/// accept makes.
const LENT: &str = "spc_lent";

/// Every space over its quota.
struct OverQuota;

impl ordo_api::QuotaGate for OverQuota {
    fn check(&self, _: &str, _: &OpSpec) -> ordo_api::QuotaDecision {
        ordo_api::QuotaDecision::Exceeded {
            quantity: "requests",
            used: 10,
            limit: 1,
            grace: 0,
        }
    }
}

struct Granter {
    /// While set, the door answers every `std.memo.list` with an empty
    /// page that carries a `next`.
    empty_pages: Arc<AtomicBool>,
    address: String,
    memo_calls: Seen,
    addressed: Addressed,
    tokens: Tokens,
    /// Its own executor, for its own writes, and its database.
    executor: Arc<dyn OpExecutor>,
    specs: Vec<OpSpec>,
    pg: Pg,
    pool: Pool,
}

async fn count_memo(
    axum::extract::State(seen): axum::extract::State<Seen>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = req.uri().path();
    if path.ends_with("/op/std.memo.list") || path.ends_with("/op/rankedMemos") {
        let refine = req
            .uri()
            .query()
            .unwrap_or_default()
            .split('&')
            .find_map(|kv| {
                let (k, v) = kv.split_once('=')?;
                let k = ordo_identity::federation::percent_decode(k)?;
                (k == "$refine")
                    .then(|| ordo_identity::federation::percent_decode(&v.replace('+', " ")))
                    .flatten()
            })
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Value::Null);
        seen.lock().unwrap().push(refine);
    }
    next.run(req).await
}

/// A granter gone wrong: empty pages, each with a `next`. Under
/// [`count_memo`], so the call is counted.
async fn answer_empty_pages(
    axum::extract::State(on): axum::extract::State<Arc<AtomicBool>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if on.load(Ordering::SeqCst) && req.uri().path().ends_with("/op/std.memo.list") {
        return axum::response::IntoResponse::into_response(axum::Json(
            json!({ "op": "std.memo.list", "rows": [], "next": "more" }),
        ));
    }
    next.run(req).await
}

impl Granter {
    /// `notes`'s door over its own database. Ada (`ada`, `mem_ada`) and Bob
    /// (`bob`, `mem_bob`) are members. 120 memos: `m001` to `m120`, Ada's
    /// but each 5th, which is Bob's; `rank` is the number mod 7.
    async fn start(name: &str, ids: &Ids, ada: &str, bob: &str) -> Granter {
        Granter::start_seated(name, ids, ada, bob, 0).await
    }

    /// [`Granter::start`], with Ada given `seats` more viewer seats, in
    /// spaces `spc_seat001` and on, before the door reads its members.
    async fn start_seated(name: &str, ids: &Ids, ada: &str, bob: &str, seats: usize) -> Granter {
        Granter::start_with(name, ids, ada, bob, seats, true, None).await
    }

    /// [`Granter::start`], with Ada holding no seat in the default space,
    /// only her tenants' and her guest seat, and every space over its quota
    /// but for what the deployment exempts (ask 38).
    async fn start_away(name: &str, ids: &Ids, ada: &str, bob: &str) -> Granter {
        Granter::start_with(name, ids, ada, bob, 0, false, None).await
    }

    /// [`Granter::start`], with `ORDO_PROVISION_SELF_SERVE` as `mode` and
    /// the hour's ceiling `per_hour`, and the hook wired as a deployment
    /// wires it, so a first call for a new person can start their tenant.
    async fn start_self_serve(
        name: &str,
        ids: &Ids,
        ada: &str,
        bob: &str,
        mode: ordo_host::self_serve::SelfServe,
        per_hour: &str,
    ) -> Granter {
        Granter::start_with(name, ids, ada, bob, 0, true, Some((mode, per_hour))).await
    }

    async fn start_with(
        name: &str,
        ids: &Ids,
        ada: &str,
        bob: &str,
        seats: usize,
        ada_at_home: bool,
        self_serve: Option<(ordo_host::self_serve::SelfServe, &str)>,
    ) -> Granter {
        let source = format!("{FIXTURE}\n{GRANTER}");
        let f = Arc::new(Fixture::from_source(&source, SEED).expect("the granter compiles"));
        let pg = Pg::scoped(&format!("ordo_peerr_granter_{name}"));
        f.reset(&pg).expect("seeded");
        let pool = Pool::connect(PoolConfig {
            db: pg.db.clone(),
            size: 4,
            ..PoolConfig::from_env()
        })
        .await
        .expect("a pool");

        let program = Program::compile(&source).expect("compiles");
        let ops: Vec<String> = cg::program_ops(&program.doc);
        let grants: Vec<cg::Expanded> = f
            .schema
            .grants
            .iter()
            .map(|g| cg::expand(g, &ops).expect("expands").grant)
            .collect();
        cg::store(&pool, "1.0.0", &grants).await.expect("stored");
        ordo_exec::registry::ensure_tables(&pool)
            .await
            .expect("registry");
        pool.rows(&format!(
            "INSERT INTO \"$artifacts\" (\"version\", \"artifact\", \"source\", \"ddl\", \
             \"applied_at\", \"actor\") VALUES ('1.0.0', {}, {}, '', 0, 'test'); \
             INSERT INTO \"$activations\" (\"version\", \"at\", \"actor\") \
             VALUES ('1.0.0', 0, 'test')",
            ordo_exec::sql_lit(&ordo_plan::artifact::to_bytes(&program.doc)),
            ordo_exec::sql_lit(&source),
        ))
        .await
        .expect("active");

        let ada_here = person(&pg, &pool, ada, "mem_ada", "Ada").await;
        let bob_here = person(&pg, &pool, bob, "mem_bob", "Bob").await;
        // 3 tenants, each with memos of its own.
        for (space, member, principal, name) in [
            (RED, "mem_ada_red", &ada_here, "Ada"),
            (BLUE, "mem_ada_blue", &ada_here, "Ada"),
            (GRAY, "mem_bob_gray", &bob_here, "Bob"),
            (LENT, "mem_bob_lent", &bob_here, "Bob"),
        ] {
            ordo_host::provision::provision_space(
                &pool,
                f.keys.as_ref(),
                space,
                &ordo_host::provision::FoundingOwner {
                    member_id: member,
                    principal,
                    display_name: name,
                },
            )
            .await
            .expect("the tenant provisions");
            let color = space.trim_start_matches("spc_");
            pg.exec(&format!(
                "INSERT INTO memo (\"$space\", id, title, owner, rank) VALUES \
                 ('{space}', '{color}1', '{color} 1', '{member}', 1), \
                 ('{space}', '{color}2', '{color} 2', '{member}', 2)"
            ))
            .expect("the tenant's memos");
        }
        pg.exec(&format!(
            "INSERT INTO members (\"$space\", id, principal, \"displayName\", kind, \
             \"memberCount\", role, status, joined) VALUES ('{LENT}', 'mem_ada_guest', \
             '{ada_here}', 'Ada', 'principal', 1, NULL, 'active', '2026-11-26')"
        ))
        .expect("Ada's guest seat");
        if !ada_at_home {
            pg.exec(&format!(
                "DELETE FROM members WHERE \"$space\" = '{DEFAULT_SPACE}' AND id = 'mem_ada'"
            ))
            .expect("Ada leaves the default space");
        }
        if seats > 0 {
            pg.exec(&format!(
                "INSERT INTO members (\"$space\", id, principal, \"displayName\", kind, \
                 \"memberCount\", role, status, joined) SELECT \
                 'spc_seat' || lpad(g::text, 3, '0'), 'mem_seat' || g, '{ada_here}', 'Ada', \
                 'principal', 1, 'viewer', 'active', '2026-11-26' \
                 FROM generate_series(1, {seats}) g"
            ))
            .expect("Ada's extra seats");
        }
        let mut rows = Vec::new();
        for i in 1..=120 {
            let owner = if i % 5 == 0 { "mem_bob" } else { "mem_ada" };
            rows.push(format!(
                "('{DEFAULT_SPACE}', 'm{i:03}', 'memo {i:03}', '{owner}', {})",
                i % 7
            ));
        }
        pg.exec(&format!(
            "INSERT INTO memo (\"$space\", id, title, owner, rank) VALUES {}; \
             INSERT INTO secret (\"$space\", id, body) VALUES ('{DEFAULT_SPACE}', 's1', 'x');",
            rows.join(", ")
        ))
        .expect("memos");

        let now: Arc<dyn Fn() -> u64 + Send + Sync> = {
            let clock = ids.clock.clone();
            Arc::new(move || clock.now())
        };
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
        let vars: HashMap<String, String> = HashMap::from([
            ("ORDO_AUTH_METHODS".into(), "passkey,ids".into()),
            ("ORDO_AUTH_IDS_KIND".into(), "oidc".into()),
            ("ORDO_AUTH_IDS_ISSUER".into(), ids.issuer.clone()),
            ("ORDO_IDENTITY_ORIGIN".into(), ids.issuer.clone()),
            ("ORDO_IDENTITY_DEPLOYMENT".into(), "notes".into()),
            ("ORDO_GRANTEE_NOTE_VIEWER_CLIENT".into(), "viewer".into()),
        ]);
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
            Directory::with_store(Provisioning::AutoOnboard, store),
            TokenKey::from_secret(b"peer-reads-granter"),
        ));
        let peer = Arc::new(PeerDoor::new(
            keys.clone(),
            Some(auth.clone()),
            Some(pool.clone()),
            Arc::new(move |k: &str| vars.get(k).cloned()),
            now.clone(),
        ));
        assert!(peer.settings().is_ok(), "{:?}", peer.settings());
        let engine = ordo_host::deployment_engine(&f, &pg).expect("an engine");
        let door = Arc::new(
            IdentityAccess::new(
                engine,
                TokenKey::from_secret(b"peer-reads-granter"),
                Box::new(|| NOW),
                Arc::new(Metrics::new()),
            )
            .with_console_home(DEFAULT_SPACE)
            .with_identity_keys(keys)
            .with_peer(peer.clone()),
        );
        let peer_ops = PeerOps::new(pool.clone(), DEFAULT_SPACE, now.clone());
        let _ = peer_ops.door.set(peer);
        let registry = Arc::new(PgGrantRegistry::new(pool.clone()));
        registry.ensure_table().await.expect("platform table");
        let mut platform = PlatformOps::new(
            // The members as the door reads them, so
            // `std.person.tenants` lists each person's tenants.
            Arc::new(ordo_host::deployment_engine(&f, &pg).expect("engine")),
            registry,
            now.clone(),
        )
        .with_peer(peer_ops);
        if self_serve.is_some() {
            // A tenant made while the test runs is read at once, as a
            // deployment's refreshed door reads it.
            // The tenant's members are in its own database, so the engine
            // is built over every space's, as the deployment builds it.
            let (f, pool) = (f.clone(), pool.clone());
            let credentials = ordo_exec::route::WithOwnCredential::wrapping(
                Arc::new(ordo_exec::route::Installed::new().as_configured("local")),
                PoolConfig::from_env().password.clone(),
            );
            let template = PoolConfig {
                size: 2,
                ..PoolConfig::from_env()
            };
            let source: Arc<dyn Fn() -> Arc<ordo_identity::AccessEngine> + Send + Sync> =
                Arc::new(move || {
                    let built = tokio::task::block_in_place(|| {
                        tokio::runtime::Handle::current().block_on(
                            ordo_host::directory::routed_engine(
                                &f,
                                &pool,
                                credentials.as_ref(),
                                &template,
                            ),
                        )
                    });
                    Arc::new(built.expect("the routed directory").engine)
                });
            // The in-memory set the door gates a later call on.
            auth.wire_spaces(Arc::new(ordo_host::auth::spaces::TenantLister {
                engine: source.clone(),
                pool: None,
            }));
            platform = platform.with_engine_source(source);
        }
        let ops = Arc::new(platform);
        let deployment = ordo_host::platform_ops::pinned_with_platform_ops(
            // A tenant starts on the active version, which must be loaded.
            if self_serve.is_some() {
                "1.0.0"
            } else {
                "peer-granter"
            },
            f.clone(),
            executor_for(&f, &pool),
            platform_ops::specs(),
        )
        .expect("platform specs");
        if let Some((mode, per_hour)) = self_serve {
            use ordo_host::self_serve::{Limit, SelfServeStore, Signup};
            use ordo_host::tenant_ops::{Routing, TenantCluster, TenantOps};
            ordo_host::self_serve::ensure_table(&pool)
                .await
                .expect("self-serve tables");
            ordo_host::tenants::ensure_table(&pool)
                .await
                .expect("$spaces");
            ordo_exec::spacedb::ensure_table(&pool)
                .await
                .expect("$spacedb");
            let store = SelfServeStore::new(pool.clone());
            store
                .set(Some(mode), Some(Limit::parse(per_hour).unwrap()), "test", 1)
                .await
                .expect("the setting");
            let tenants = TenantOps::with_routing(
                pool.clone(),
                f.keys.clone(),
                DEFAULT_SPACE,
                Routing {
                    serving: deployment.clone(),
                    credentials: ordo_exec::route::WithOwnCredential::wrapping(
                        Arc::new(ordo_exec::route::Installed::new().as_configured("local")),
                        PoolConfig::from_env().password.clone(),
                    ),
                    template: PoolConfig {
                        size: 2,
                        ..PoolConfig::from_env()
                    },
                    hosts: ordo_host::provision::HostAllowlist::of(&PoolConfig::from_env().host),
                    default_cluster: TenantCluster::from_env(&PoolConfig::from_env()),
                    stream: None,
                },
            );
            auth.wire_signup(Arc::new(Signup::new(store, tenants)));
        }
        let executor: Arc<dyn OpExecutor> = Arc::new(PlatformExecutor::new(
            Arc::new(FixtureExecutor {
                spaces: ordo_host::spaces::Spaces::new(deployment.clone()),
                pg: pg.clone(),
                page_size: 50,
            }),
            ops,
        ));
        let state = ApiState {
            registry: deployment.handle(),
            executor: executor.clone(),
            access: door,
            quota: if ada_at_home {
                Arc::new(ordo_api::NoQuota)
            } else {
                Arc::new(ordo_host::quotas::ExemptingGate {
                    inner: Arc::new(OverQuota),
                    exempt: ordo_host::quotas::QuotaExemption::at_home(DEFAULT_SPACE),
                })
            },
            bus: Arc::new(MemoryBus::new()),
            replay: Arc::new(MemoryReplayCache::new()),
            attest: Arc::new(ordo_api::attest::NoAttestation),
            page_key: PageKey::from_secret(b"peer-reads"),
            sync: Default::default(),
            live_streams: Default::default(),
            refine_limits: Default::default(),
            public: Default::default(),
        };
        let memo_calls: Seen = Arc::default();
        let addressed: Addressed = Arc::default();
        let empty_pages: Arc<AtomicBool> = Arc::default();
        let tokens: Tokens = Arc::default();
        let app = router(state)
            .layer(axum::middleware::from_fn_with_state(
                empty_pages.clone(),
                answer_empty_pages,
            ))
            .layer(axum::middleware::from_fn_with_state(
                memo_calls.clone(),
                count_memo,
            ))
            .layer(axum::middleware::from_fn_with_state(
                addressed.clone(),
                note_space,
            ))
            .layer(axum::middleware::from_fn_with_state(
                tokens.clone(),
                note_token,
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Granter {
            empty_pages,
            address: format!("http://{addr}"),
            memo_calls,
            addressed,
            tokens,
            executor,
            specs: ordo_host::build_specs(&f),
            pg,
            pool,
        }
    }

    /// The tenants the hook made, one row for each, with their owner.
    async fn own_tenants(&self) -> Vec<String> {
        self.pool
            .rows("SELECT \"own_of\" FROM \"$spaces\" WHERE \"own_of\" IS NOT NULL")
            .await
            .expect("$spaces")
            .into_iter()
            .map(|r| r[0].clone().unwrap_or_default())
            .collect()
    }

    /// How many tenant starts the hook has counted this hour.
    async fn provisions_counted(&self) -> usize {
        self.pool
            .rows("SELECT 1 FROM \"$signup\" WHERE \"kind\" = 'provision'")
            .await
            .expect("$signup")
            .len()
    }

    /// Wait for the tenant the hook started to be active.
    async fn wait_for_own_tenant(&self) {
        for _ in 0..200 {
            let rows = self
                .pool
                .rows(
                    "SELECT 1 FROM \"$spaces\" WHERE \"own_of\" IS NOT NULL \
                     AND \"state\" = 'active'",
                )
                .await
                .expect("$spaces");
            if !rows.is_empty() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("the tenant did not become active");
    }

    /// Run the granter's own write `op` as Ada, in its own space.
    async fn write(&self, op: &str, params: Value) {
        let spec = self
            .specs
            .iter()
            .find(|s| s.name == op)
            .unwrap_or_else(|| panic!("no op {op}"));
        let mut bound = params.as_object().unwrap().clone();
        bound.insert("$caller".into(), json!("mem_ada"));
        match self
            .executor
            .execute(spec, DEFAULT_SPACE, BoundParams(bound), None, None, None)
            .await
        {
            Ok(ExecOutcome::Ran(_)) => {}
            other => panic!("{op}: {other:?}"),
        }
    }

    fn calls(&self) -> usize {
        self.memo_calls.lock().unwrap().len()
    }

    /// The spaces the calls to `op` named, in order.
    fn spaces_of(&self, op: &str) -> Vec<String> {
        self.addressed
            .lock()
            .unwrap()
            .iter()
            .filter(|(o, _)| o == op)
            .map(|(_, s)| s.clone())
            .collect()
    }

    /// Each call to `op`: its bearer token and the token's `from`, in order.
    fn tokens_of(&self, op: &str) -> Vec<(String, Option<String>)> {
        self.tokens
            .lock()
            .unwrap()
            .iter()
            .filter(|(o, _, _)| o == op)
            .map(|(_, t, f)| (t.clone(), f.clone()))
            .collect()
    }

    /// The `$refine` the granter was sent, call by call.
    fn refines(&self) -> Vec<Value> {
        self.memo_calls.lock().unwrap().clone()
    }
}

// ─────────────────────────────── the grantee ───────────────────────────────

struct Grantee {
    exec: FixtureExecutor,
    specs: Vec<OpSpec>,
    /// The same program and database through `Executor::read_as`, which
    /// has no client to another deployment's door.
    plain: ordo_exec::Executor,
    /// The deployment's own database, held for as long as the grantee.
    _pg: Pg,
}

/// A tenant of `viewer` kept in a database of its own (step G7), Ada its
/// member as `mem_twin`.
const TWIN: &str = "spc_twin";

/// [`TWIN`] in its own database, every other space in the deployment's.
struct TwinApart {
    default: Pool,
    twin: Pool,
}

impl PoolResolver for TwinApart {
    fn resolve<'a>(&'a self, space: &'a SpaceId) -> ordo_exec::route::Resolving<'a> {
        let pool = if space.0 == TWIN {
            self.twin.clone()
        } else {
            self.default.clone()
        };
        Box::pin(async move { Ok(pool) })
    }

    fn targets<'a>(&'a self) -> ordo_exec::route::Targets<'a> {
        let (default, twin) = (self.default.clone(), self.twin.clone());
        Box::pin(async move {
            Ok(vec![
                ordo_exec::route::Target {
                    label: "default".into(),
                    pool: Ok(default),
                },
                ordo_exec::route::Target {
                    label: "twin".into(),
                    pool: Ok(twin),
                },
            ])
        })
    }
}

impl Grantee {
    /// `viewer` over its own database, its peer `notes` at `door`, Ada a
    /// member as `mem_ann` and 100 bookmarks, one on each of `m001` to
    /// `m100`.
    async fn start(name: &str, ids: &Ids, door: &str, ada: &str, extra: &[(&str, &str)]) -> Self {
        Grantee::start_with(name, ids, door, ada, extra, false).await
    }

    /// [`Grantee::start`], with [`TWIN`] in a database of its own when
    /// `twin` is set.
    async fn start_with(
        name: &str,
        ids: &Ids,
        door: &str,
        ada: &str,
        extra: &[(&str, &str)],
        twin: bool,
    ) -> Self {
        let source = format!("{FIXTURE}\n{GRANTEE}");
        let mut f = Fixture::from_source(&source, SEED).expect("the grantee compiles");
        let mut vars: HashMap<String, String> = HashMap::from([
            ("ORDO_IDENTITY_URL".into(), ids.url.clone()),
            ("ORDO_IDENTITY_ORIGIN".into(), ids.issuer.clone()),
            ("ORDO_IDENTITY_DEPLOYMENT".into(), "viewer".into()),
            ("ORDO_AUTH_METHODS".into(), "passkey,ids".into()),
            ("ORDO_AUTH_IDS_KIND".into(), "oidc".into()),
            ("ORDO_AUTH_IDS_ISSUER".into(), ids.issuer.clone()),
            ("ORDO_PEER_NOTES_SPACE".into(), DEFAULT_SPACE.into()),
            ("ORDO_PEER_NOTES_URL".into(), door.into()),
        ]);
        for (k, v) in extra {
            vars.insert(k.to_string(), v.to_string());
        }
        let lookup = vars.clone();
        ordo_exec::peer::resolve_with(&mut f.schema, |k| lookup.get(k).cloned())
            .expect("the peer resolves");
        let f = Arc::new(f);
        let pg = Pg::scoped(&format!("ordo_peerr_viewer_{name}"));
        f.reset(&pg).expect("seeded");
        let pool = Pool::connect(PoolConfig {
            db: pg.db.clone(),
            size: 4,
            ..PoolConfig::from_env()
        })
        .await
        .expect("a pool");
        let principal = person(&pg, &pool, ada, "mem_ann", "Ada").await;
        let marks: Vec<String> = (1..=100)
            .map(|i| format!("('{DEFAULT_SPACE}', 'b{i:03}', 'entr_m{i:03}', 'mark {i:03}')"))
            .collect();
        pg.exec(&format!(
            "INSERT INTO bookmark (\"$space\", id, note, label) VALUES {}",
            marks.join(", ")
        ))
        .expect("bookmarks");

        let now: Arc<dyn Fn() -> u64 + Send + Sync> = {
            let clock = ids.clock.clone();
            Arc::new(move || clock.now())
        };
        let settings: ordo_host::peer_client::Settings =
            Arc::new(move |k: &str| vars.get(k).cloned());
        let client = Arc::new(PeerClient::new(key_of("viewer"), settings.clone(), now));
        let deployment =
            ordo_host::deploy::Deployment::pinned("viewer", f.clone(), executor_for(&f, &pool));
        deployment.set_peer_reads(Arc::new(
            DoorReads::new(client, settings).with_directory(pool.clone()),
        ));
        let spaces = if twin {
            // The tenant: custody and its owner through the one entry
            // point, its rows in a database of its own. Ada's sign-in link
            // stays in the deployment's database, as a deployment keeps it.
            ordo_host::provision::provision_space(
                &pool,
                f.keys.as_ref(),
                TWIN,
                &ordo_host::provision::FoundingOwner {
                    member_id: "mem_twin",
                    principal: &principal,
                    display_name: "Ada",
                },
            )
            .await
            .expect("the tenant provisions");
            let twin_pg = Pg::scoped(&format!("ordo_peerr_twin_{name}"));
            f.reset(&twin_pg).expect("the tenant's database");
            let twin_pool = Pool::connect(PoolConfig {
                db: twin_pg.db.clone(),
                size: 3,
                ..PoolConfig::from_env()
            })
            .await
            .expect("a pool on the tenant's database");
            twin_pg
                .exec(&format!(
                    "INSERT INTO members (\"$space\", id, principal, \"displayName\", kind, \
                     \"memberCount\", role, status, joined) VALUES ('{TWIN}', 'mem_twin', \
                     '{principal}', 'Ada', 'principal', 1, 'manager', 'active', '2026-11-26')"
                ))
                .expect("Ada in the tenant");
            ordo_host::spaces::Spaces::routed(
                deployment,
                Arc::new(TwinApart {
                    default: pool.clone(),
                    twin: twin_pool,
                }),
                ordo_exec::witness::Witness::new(pool.clone()),
            )
        } else {
            ordo_host::spaces::Spaces::new(deployment)
        };
        Grantee {
            exec: FixtureExecutor {
                spaces,
                pg: pg.clone(),
                page_size: 100,
            },
            specs: ordo_host::build_specs(&f),
            plain: executor_for(&f, &pool),
            _pg: pg,
        }
    }

    /// Read `op` as `caller`: the rows, or the refusal.
    async fn read(&self, op: &str, caller: &str) -> Result<Vec<Value>, ordo_api::ExecError> {
        self.read_in(op, DEFAULT_SPACE, caller).await
    }

    /// Read `op` in `space` as `caller`.
    async fn read_in(
        &self,
        op: &str,
        space: &str,
        caller: &str,
    ) -> Result<Vec<Value>, ordo_api::ExecError> {
        self.read_at(op, space, caller, None).await
    }

    /// Read `op` as `caller`, naming `peer_space` at `notes` as the door
    /// hands it on (`$peerSpace`).
    async fn read_at(
        &self,
        op: &str,
        space: &str,
        caller: &str,
        peer_space: Option<&str>,
    ) -> Result<Vec<Value>, ordo_api::ExecError> {
        let spec = self
            .specs
            .iter()
            .find(|s| s.name == op)
            .unwrap_or_else(|| panic!("no op {op}"));
        let mut bound = BoundParams(json!({ "$caller": caller }).as_object().unwrap().clone());
        if let Some(s) = peer_space {
            bound
                .0
                .insert(ordo_api::PEER_SPACE_PARAM.into(), json!({ "notes": s }));
        }
        match self
            .exec
            .execute(spec, space, bound, None, None, None)
            .await?
        {
            ExecOutcome::Ran(r) => Ok(r.rows),
            other => panic!("{other:?}"),
        }
    }
}

async fn stage(name: &str) -> (Ids, Granter, Grantee) {
    stage_with(name, &[]).await
}

/// [`stage`], with `extra` settings on the grantee.
async fn stage_with(name: &str, extra: &[(&str, &str)]) -> (Ids, Granter, Grantee) {
    let ids = Ids::start(name).await;
    let ada = ids.sign_up("viewer", "Ada", 91).await;
    let bob = ids.sign_up("notes", "Bob", 92).await;
    let granter = Granter::start(name, &ids, &ada, &bob).await;
    let viewer = Grantee::start(name, &ids, &granter.address, &ada, extra).await;
    (ids, granter, viewer)
}

fn titles(rows: &[Value], field: &str) -> Vec<String> {
    rows.iter()
        .map(|r| r[field].as_str().unwrap_or_default().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_read_sends_its_filter_sort_and_take_whole_in_one_call() {
    let (_ids, granter, viewer) = stage("pushdown").await;
    let rows = viewer
        .read("topEntries", "mem_ann")
        .await
        .expect("read through the granter's door");
    // rank >= 2 and Ada's, highest rank first, then the id: rank 6 is
    // m006, m013, m027 … (m020 and m034 are Bob's).
    assert_eq!(
        titles(&rows, "title"),
        ["memo 006", "memo 013", "memo 027"],
        "{rows:?}"
    );
    assert_eq!(rows[0]["rank"], 6);
    assert_eq!(rows[0]["id"], "entr_m006");
    assert_eq!(granter.calls(), 1, "one call for the whole read");
    // Sent whole: the filter, the order with the id after it, the `take`,
    // the fields. The granter ran it as its own SQL.
    let sent = &granter.refines()[0];
    assert_eq!(sent["limit"], 3, "{sent}");
    assert_eq!(
        sent["sort"],
        json!([{ "field": "rank", "desc": true }, { "field": "id", "desc": false }]),
        "{sent}"
    );
    let conds = sent["where"].as_array().unwrap();
    assert!(
        conds.contains(&json!({ "field": "rank", "op": "ge", "value": 2 })),
        "{sent}"
    );
    assert!(
        conds.contains(&json!({ "field": "owner", "op": "eq", "value": "mem_ada" })),
        "{sent}"
    );
    assert_eq!(sent["pick"], json!(["id", "title", "owner", "rank"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_join_of_100_native_rows_to_the_peer_is_one_call() {
    let (_ids, granter, viewer) = stage("join").await;
    let rows = viewer.read("marks", "mem_ann").await.expect("the marks");
    assert_eq!(rows.len(), 100);
    assert_eq!(rows[0]["label"], "mark 001");
    assert_eq!(rows[0]["title"], "memo 001");
    assert_eq!(rows[99]["title"], "memo 100");
    assert_eq!(granter.calls(), 1, "one batched call for 100 refs");
    let sent = &granter.refines()[0];
    let refs = sent["where"][0]["value"].as_array().expect("an `in`");
    assert_eq!(sent["where"][0]["op"], "in", "{sent}");
    assert_eq!(refs.len(), 100);
    assert_eq!(sent["limit"], 100);

    // A condition through the ref that holds on null (`!=`) stays here:
    // sent to the granter, the row it left out would join as null and pass.
    let rows = viewer
        .read("marksNotFirst", "mem_ann")
        .await
        .expect("the marks");
    assert_eq!(rows.len(), 99, "{rows:?}");
    assert_eq!(rows[0]["label"], "mark 002");
    assert_eq!(granter.calls(), 2);
    let sent = &granter.refines()[1];
    assert_eq!(sent["where"].as_array().unwrap().len(), 1, "{sent}");
}

/// **`ORDO_PEER_BATCH_KEYS` splits a join into calls.** 100 refs with 30 to
/// a call make 4 calls of 30, 30, 30 and 10 keys, and the read still joins
/// every row.
#[tokio::test(flavor = "multi_thread")]
async fn a_join_over_more_keys_than_the_batch_setting_is_split_into_calls() {
    let (_ids, granter, viewer) = stage_with("batchkeys", &[("ORDO_PEER_BATCH_KEYS", "30")]).await;
    let rows = viewer.read("marks", "mem_ann").await.expect("the marks");
    assert_eq!(rows.len(), 100);
    assert_eq!(rows[99]["title"], "memo 100");
    let keys: Vec<usize> = granter
        .refines()
        .iter()
        .map(|r| r["where"][0]["value"].as_array().expect("an `in`").len())
        .collect();
    assert_eq!(keys, [30, 30, 30, 10]);
}

/// **`ORDO_PEER_READ_MAX_ROWS` bounds a whole read.** The granter has 120
/// memos in pages of 50. With 60 set, the read is refused at the 2nd page
/// (100 rows), naming the peer, the op and the setting; with the default
/// the same read takes all 3 pages.
#[tokio::test(flavor = "multi_thread")]
async fn a_whole_read_past_the_row_cap_is_refused_naming_the_setting() {
    let (_ids, granter, viewer) = stage_with("maxrows", &[("ORDO_PEER_READ_MAX_ROWS", "60")]).await;
    let e = viewer
        .read("orEntries", "mem_ann")
        .await
        .expect_err("120 rows are past 60");
    assert_eq!(e.code, ErrorCode::PeerRefused, "{e:?}");
    assert!(
        e.message
            .contains("this read takes more than 60 rows from `std.memo.list` of peer `notes`"),
        "{}",
        e.message
    );
    assert!(
        e.message.contains("raise ORDO_PEER_READ_MAX_ROWS"),
        "{}",
        e.message
    );
    assert_eq!(granter.calls(), 2, "refused at the 2nd page, 100 rows");

    let (_ids, granter, viewer) = stage("maxrows_default").await;
    let rows = viewer.read("orEntries", "mem_ann").await.expect("all rows");
    assert_eq!(granter.calls(), 3, "3 pages of 50, 50 and 20");
    assert_eq!(rows.len(), 38, "rank 6, or Bob's, of the 120");
}

/// **A granter that pages for ever is refused.** Every page it answers is
/// empty and carries a `next`; no row ever reaches the row cap. The read
/// ends after 3 such pages in a row, naming the peer and the op.
#[tokio::test(flavor = "multi_thread")]
async fn a_granter_answering_empty_pages_with_a_next_is_refused() {
    let (_ids, granter, viewer) = stage("emptypages").await;
    granter.empty_pages.store(true, Ordering::SeqCst);
    let e = viewer
        .read("orEntries", "mem_ann")
        .await
        .expect_err("a read that cannot end");
    assert_eq!(e.code, ErrorCode::PeerRefused, "{e:?}");
    assert!(
        e.message
            .contains("peer `notes` answered 3 pages of `std.memo.list` in a row"),
        "{}",
        e.message
    );
    assert_eq!(granter.calls(), 3, "it stopped at the 3rd empty page");
}

/// **`ORDO_PEER_MAX_ANSWER_BYTES` bounds what one answer may carry.** A
/// page of 50 memos is more than 2048 bytes, so with that set the read is
/// refused as `peer_refused`. The caller cannot change the setting, so the
/// refusal says what they can do, and the log names it.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_past_the_byte_cap_is_refused_and_says_what_to_do() {
    let (_ids, _granter, viewer) =
        stage_with("maxbytes", &[("ORDO_PEER_MAX_ANSWER_BYTES", "2048")]).await;
    let e = viewer
        .read("allEntries", "mem_ann")
        .await
        .expect_err("a page of 50 memos is past 2048 bytes");
    assert_eq!(e.code, ErrorCode::PeerRefused, "{e:?}");
    assert!(e.message.contains("Ask for less"), "{}", e.message);
    assert!(
        !e.message.contains("2048") && !e.message.contains("ORDO_PEER_MAX_ANSWER_BYTES"),
        "{}",
        e.message
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn caller_on_a_peer_entity_is_the_granters_and_holds_past_the_id_token() {
    let (ids, granter, viewer) = stage("caller").await;
    let rows = viewer.read("myEntries", "mem_ann").await.expect("Ada's");
    // Ada is `mem_ada` in the granter: 96 of the 120 are hers; the read
    // takes 50, sorted by title.
    assert_eq!(rows.len(), 50, "{rows:?}");
    assert_eq!(rows[0]["title"], "memo 001");
    assert!(
        !titles(&rows, "title").contains(&"memo 005".to_string()),
        "memo 005 is Bob's"
    );
    assert_eq!(granter.calls(), 1);
    // `$caller` went to the granter as a condition it decides; this
    // deployment never read the granter's members.
    let sent = &granter.refines()[0];
    assert!(
        sent["where"]
            .as_array()
            .unwrap()
            .contains(&json!({ "field": "owner", "op": "caller" })),
        "{sent}"
    );
    assert_eq!(sent["limit"], 50, "{sent}");

    // 20 minutes on: Ada's ID token would have expired twice over. The
    // grantee's own session statement still buys a token for her.
    ids.clock.advance(20 * 60);
    let again = viewer
        .read("myEntries", "mem_ann")
        .await
        .expect("still Ada's");
    assert_eq!(again.len(), 50);

    // Anonymous: `$caller` matches nothing, and the granter is not asked.
    let none = viewer
        .read("myEntries", ordo_api::ANONYMOUS)
        .await
        .expect("nothing");
    assert!(none.is_empty(), "{none:?}");
    assert_eq!(granter.calls(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_the_granter_does_not_grant_is_refused_by_name() {
    let (_ids, _granter, viewer) = stage("ungranted").await;
    let e = viewer
        .read("allSecrets", "mem_ann")
        .await
        .expect_err("std.secret.list is not granted");
    assert_eq!(e.code, ErrorCode::PeerRefused, "{e:?}");
    assert!(
        e.message.contains("peer `notes` refused `std.secret.list`"),
        "{}",
        e.message
    );
    assert!(e.message.contains("std.secret.list"), "{}", e.message);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_granter_that_does_not_answer_refuses_the_op_after_the_timeout() {
    let ids = Ids::start("timeout").await;
    let ada = ids.sign_up("viewer", "Ada", 93).await;
    // A door that takes the connection and never answers.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = silent.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = silent.accept().await {
            held.push(s);
        }
    });
    let viewer = Grantee::start(
        "timeout",
        &ids,
        &format!("http://{addr}"),
        &ada,
        &[("ORDO_PEER_TIMEOUT_SECS", "1")],
    )
    .await;
    let started = std::time::Instant::now();
    let e = viewer
        .read("topEntries", "mem_ann")
        .await
        .expect_err("the granter is silent");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert_eq!(e.code, ErrorCode::PeerUnavailable, "{e:?}");
    assert!(
        e.message.contains("try again") && !e.message.contains("ORDO_PEER_TIMEOUT_SECS"),
        "{}",
        e.message
    );
    assert!(e.message.contains("peer `notes`"), "{}", e.message);
}

/// G8 (G5 left it): `Executor::read_as` has no client to another
/// deployment's door. A read of a peer there is refused by name,
/// `peer_refused`, naming the op, the peer and the fix. Before, the
/// statement ran without the granter's rows and failed on the database as a
/// 500 that named a relation.
#[tokio::test(flavor = "multi_thread")]
async fn read_as_refuses_a_peer_read_by_name_and_never_runs_it() {
    let (_ids, granter, viewer) = stage("readas").await;
    let e = viewer
        .plain
        .read_as("topEntries", Some("mem_ann"))
        .await
        .expect_err("no client to the granter's door");
    let ordo_exec::ExecFail::Peer { code, message } = &e else {
        panic!("not a named refusal: {e:?}");
    };
    assert_eq!(*code, "peer_refused", "{message}");
    for want in [
        "`topEntries` reads peer `notes` through its door",
        "ORDO_IDENTITY_URL",
    ] {
        assert!(message.contains(want), "{want}: {message}");
    }
    assert!(!message.contains("relation"), "{message}");
    assert_eq!(granter.calls(), 0, "the granter was never asked");
    // A read of this deployment's own rows on the same path still answers.
    let own = viewer
        .plain
        .read_as("bookmark[label]\nsort label\ntake 2", Some("mem_ann"))
        .await
        .expect("a native read");
    assert_eq!(own.len(), 2, "{own:?}");
    // And the same op through the door answers.
    let rows = viewer.read("topEntries", "mem_ann").await.expect("served");
    assert_eq!(rows.len(), 3, "{rows:?}");
}

/// G8: an external named like an op of the `peer` block reads that op, not
/// `std.<table>.list`: the granter's own read, under its own conditions,
/// refined and sorted there. What note_viewer's public list reads
/// (`publicNotes`, examples/notes-v2).
#[tokio::test(flavor = "multi_thread")]
async fn an_external_named_like_an_op_of_the_block_reads_that_op() {
    let (_ids, granter, viewer) = stage("namedop").await;
    let rows = viewer
        .read("topRanked", "mem_ann")
        .await
        .expect("read through the granter's op");
    assert_eq!(
        titles(&rows, "title"),
        ["memo 005", "memo 006", "memo 012", "memo 013", "memo 019"],
        "{rows:?}"
    );
    assert!(
        rows.iter().all(|r| r["rank"].as_i64() >= Some(5)),
        "{rows:?}"
    );
    assert_eq!(granter.calls(), 1, "one call to the op");
    let sent = &granter.refines()[0];
    assert_eq!(sent["limit"], 5, "the take was sent: {sent}");
    assert_eq!(
        sent["sort"][0]["field"], "title",
        "the sort was sent: {sent}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sealed_field_is_opened_by_the_granter_and_never_stored_plain() {
    let (_ids, granter, viewer) = stage("sealed").await;
    granter
        .write("addDiary", json!({ "body": "plain words" }))
        .await;

    // The grantee reads the plain value through the door: the granter
    // opened it in its own answer, under its own rules for Ada.
    let rows = viewer
        .read("allDiaries", "mem_ann")
        .await
        .expect("read through the granter's door");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["body"], "plain words", "{rows:?}");

    // The granter's table holds no plaintext, and no key left it: the
    // grantee was handed text, never a seal.
    let stored = granter
        .pg
        .query("SELECT body::text FROM diary")
        .expect("the granter's table");
    assert_eq!(stored.len(), 1, "{stored:?}");
    let cell = stored[0][0].clone().unwrap_or_default();
    assert!(!cell.is_empty(), "a sealed value is stored");
    assert!(!cell.contains("plain words"), "plaintext stored: {cell}");
    let anywhere = granter
        .pg
        .query("SELECT count(*) FROM diary WHERE diary::text LIKE '%plain words%'")
        .expect("the granter's row");
    assert_eq!(anywhere[0][0].as_deref(), Some("0"), "plaintext in the row");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_in_its_own_database_reaches_the_peer_through_the_door() {
    let ids = Ids::start("tenantdb").await;
    let ada = ids.sign_up("viewer", "Ada", 94).await;
    let bob = ids.sign_up("notes", "Bob", 95).await;
    let granter = Granter::start("tenantdb", &ids, &ada, &bob).await;
    let viewer = Grantee::start_with("tenantdb", &ids, &granter.address, &ada, &[], true).await;

    // From the tenant's own database: the granter decides `$caller` for
    // Ada, whose sign-in link is in the deployment's database.
    let rows = viewer
        .read_in("myEntries", TWIN, "mem_twin")
        .await
        .expect("the tenant reads through the door");
    assert_eq!(rows.len(), 50, "{rows:?}");
    assert_eq!(rows[0]["title"], "memo 001");
    assert!(!titles(&rows, "title").contains(&"memo 005".to_string()));
    // And from the deployment's own space, as before.
    let rows = viewer
        .read("topEntries", "mem_ann")
        .await
        .expect("the own space reads");
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(granter.calls(), 2);
}

// ───────────────────── the space at the granter (`$peerSpace`) ─────────────────────
//
// Owner, 2026-12-06 (`federation-build-5-choices-from-steps` asks 34 and
// 35): a call names the space at the other deployment, provided by the
// app; the setting stays the default. Permission is never space to space:
// the granter decides for the person in the named space.

/// Ada's own memos in a tenant of notes are read in that tenant, each time
/// the app names it; with none named, in notes' default space as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_named_peer_space_reaches_that_tenant_and_the_default_still_works() {
    let (_ids, granter, viewer) = stage("named").await;
    let rows = viewer
        .read("allEntries", "mem_ann")
        .await
        .expect("the default space");
    assert_eq!(rows.len(), 50, "{rows:?}");
    assert_eq!(rows[0]["title"], "memo 001");
    let red = viewer
        .read_at("allEntries", DEFAULT_SPACE, "mem_ann", Some(RED))
        .await
        .expect("red");
    assert_eq!(titles(&red, "title"), ["red 1", "red 2"]);
    let blue = viewer
        .read_at("allEntries", DEFAULT_SPACE, "mem_ann", Some(BLUE))
        .await
        .expect("blue");
    assert_eq!(titles(&blue, "title"), ["blue 1", "blue 2"]);
    // Naming the default is the default.
    let named_default = viewer
        .read_at("allEntries", DEFAULT_SPACE, "mem_ann", Some(DEFAULT_SPACE))
        .await
        .expect("the default, named");
    assert_eq!(named_default, rows);
    assert_eq!(
        granter.spaces_of("std.memo.list"),
        [DEFAULT_SPACE, RED, BLUE, DEFAULT_SPACE]
    );
}

/// A space Ada is not a member of, and one that does not exist, are both
/// refused with the granter's one answer for a stranger, naming the peer
/// and the fix. The 2 refusals differ only in the space named, so the
/// caller learns nothing about whether it exists.
#[tokio::test(flavor = "multi_thread")]
async fn a_space_the_person_is_not_in_is_refused_by_name_as_a_stranger_is() {
    let (_ids, granter, viewer) = stage("stranger").await;
    let mut said = Vec::new();
    for space in [GRAY, "spc_nowhere"] {
        let e = viewer
            .read_at("allEntries", DEFAULT_SPACE, "mem_ann", Some(space))
            .await
            .expect_err("not Ada's");
        assert_eq!(e.code, ErrorCode::PeerRefused, "{e:?}");
        for part in [
            "peer `notes` refused `std.memo.list` (403 access_denied)",
            &format!("space `{space}` at peer `notes`"),
            "Fix: name a space there this person is a member of",
        ] {
            assert!(e.message.contains(part), "{part}: {}", e.message);
        }
        said.push(e.message.replace(space, "<space>"));
    }
    assert_eq!(said[0], said[1], "the 2 refusals tell nothing apart");
    assert_eq!(granter.calls(), 2, "the granter decided both");
}

/// With nobody signed in, the call would be made as the grantee itself,
/// which reaches only the granter's default space: naming another is
/// refused here, by name, before the granter is asked.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_as_itself_may_not_name_another_space() {
    let (_ids, granter, viewer) = stage("asitself").await;
    let e = viewer
        .read_at("allEntries", DEFAULT_SPACE, "$anonymous", Some(RED))
        .await
        .expect_err("as itself");
    assert_eq!(e.code, ErrorCode::PeerRefused, "{e:?}");
    for part in [
        "names space `spc_red` at peer `notes`",
        "made as this deployment itself",
        "ORDO_PEER_NOTES_SPACE",
        "Fix: sign in",
    ] {
        assert!(e.message.contains(part), "{part}: {}", e.message);
    }
    assert!(granter.spaces_of("std.memo.list").is_empty());
}

/// 2 spaces never share an answer: reads of red and blue interleaved and
/// at once each see their own tenant, and a batched join (100 bookmarks to
/// the peer, one call) is made in the named space too. Nothing caches a
/// granter's answer; a batch is one call's.
#[tokio::test(flavor = "multi_thread")]
async fn two_spaces_never_share_an_answer() {
    let (_ids, granter, viewer) = stage("isolated").await;
    let viewer = Arc::new(viewer);
    let mut tasks = Vec::new();
    for i in 0..8 {
        let v = viewer.clone();
        let (space, color) = if i % 2 == 0 {
            (RED, "red")
        } else {
            (BLUE, "blue")
        };
        tasks.push(tokio::spawn(async move {
            let rows = v
                .read_at("allEntries", DEFAULT_SPACE, "mem_ann", Some(space))
                .await
                .expect("read");
            (color, titles(&rows, "title"))
        }));
    }
    for t in tasks {
        let (color, got) = t.await.expect("joined");
        assert_eq!(got, [format!("{color} 1"), format!("{color} 2")]);
    }
    // The join: bookmarks here point at m001 to m100 of the default space.
    // In red those refs find nothing; in the default, all 100.
    let before = granter.calls();
    let marks = viewer
        .read_at("marks", DEFAULT_SPACE, "mem_ann", Some(RED))
        .await
        .expect("marks in red");
    assert_eq!(marks.len(), 100);
    assert!(marks.iter().all(|r| r["title"].is_null()), "{:?}", marks[0]);
    let marks = viewer.read("marks", "mem_ann").await.expect("marks");
    assert_eq!(marks[0]["title"], "memo 001");
    assert_eq!(granter.calls(), before + 2, "one batched call each");
    let spaces = granter.spaces_of("std.memo.list");
    assert_eq!(spaces[spaces.len() - 2..], [RED, DEFAULT_SPACE]);
}

/// A write's guard that reads the peer reads it in the named space: a pin
/// on red's memo passes the guard in red, and is refused by the guard in
/// the default space, where that memo is not.
#[tokio::test(flavor = "multi_thread")]
async fn a_guard_in_a_write_reads_the_named_space() {
    let (_ids, granter, viewer) = stage("guarded").await;
    let spec = viewer
        .specs
        .iter()
        .find(|s| s.name == "addPin")
        .expect("addPin")
        .clone();
    let write = |peer_space: Option<&str>| {
        let mut bound = json!({ "$caller": "mem_ann", "note": "entr_red1", "label": "a pin" })
            .as_object()
            .unwrap()
            .clone();
        if let Some(s) = peer_space {
            bound.insert(ordo_api::PEER_SPACE_PARAM.into(), json!({ "notes": s }));
        }
        BoundParams(bound)
    };
    let e = viewer
        .exec
        .execute(&spec, DEFAULT_SPACE, write(None), None, None, None)
        .await
        .expect_err("red's memo is not in the default space");
    assert_eq!(e.code, ErrorCode::AccessGuard, "{e:?}");
    viewer
        .exec
        .execute(&spec, DEFAULT_SPACE, write(Some(RED)), None, None, None)
        .await
        .expect("the guard read red");
    let spaces = granter.spaces_of("std.memo.list");
    assert_eq!(spaces.last().map(String::as_str), Some(RED), "{spaces:?}");
}

// ───────────────────── the calling space (`from`, I1) ─────────────────────
//
// `plan-federation-service-spaces.md` I1: the grantee sends the space a
// call is made from, the identity service writes it as `from` under its
// signature. Nothing at the granter acts on it yet.

/// 2 calling spaces in one grantee deployment get tokens with their own
/// `from`, and never share one: a read in the tenant [`TWIN`] and reads in
/// the default space (a plain read, a batched join, a guard's read in a
/// write) each carry the space they run in. A request naming another
/// calling space in its parameters changes nothing: the space comes from
/// where the host executes the call.
#[tokio::test(flavor = "multi_thread")]
async fn each_calling_space_gets_its_own_from_and_a_request_cannot_set_it() {
    let ids = Ids::start("fromclaim").await;
    let ada = ids.sign_up("viewer", "Ada", 96).await;
    let bob = ids.sign_up("notes", "Bob", 97).await;
    let granter = Granter::start("fromclaim", &ids, &ada, &bob).await;
    let viewer = Grantee::start_with("fromclaim", &ids, &granter.address, &ada, &[], true).await;

    // A read from the tenant, then one from the default space.
    viewer
        .read_in("myEntries", TWIN, "mem_twin")
        .await
        .expect("from the tenant");
    viewer
        .read("myEntries", "mem_ann")
        .await
        .expect("from the default space");
    let calls = granter.tokens_of("std.memo.list");
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[0].1.as_deref(), Some(TWIN));
    assert_eq!(calls[1].1.as_deref(), Some(DEFAULT_SPACE));
    assert_ne!(calls[0].0, calls[1].0, "2 calling spaces, 2 tokens");

    // The request tries to name the calling space every way a parameter
    // could: none reaches the token.
    let spec = viewer
        .specs
        .iter()
        .find(|s| s.name == "myEntries")
        .expect("myEntries")
        .clone();
    let mut bound = json!({ "$caller": "mem_twin" })
        .as_object()
        .unwrap()
        .clone();
    for k in ["$from", "from", "ordo_space", "$ordo_space", "$fromSpace"] {
        bound.insert(k.into(), json!(DEFAULT_SPACE));
    }
    viewer
        .exec
        .execute(&spec, TWIN, BoundParams(bound), None, None, None)
        .await
        .expect("read from the tenant");
    let calls = granter.tokens_of("std.memo.list");
    assert_eq!(
        calls[2].1.as_deref(),
        Some(TWIN),
        "the request did not move it"
    );

    // A batched join from the default space: 100 refs, 1 call, 1 `from`.
    viewer.read("marks", "mem_ann").await.expect("the marks");
    let calls = granter.tokens_of("std.memo.list");
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert_eq!(calls[3].1.as_deref(), Some(DEFAULT_SPACE));

    // A guard's read inside a write, from the default space, the request
    // again naming the tenant.
    let pin = viewer
        .specs
        .iter()
        .find(|s| s.name == "addPin")
        .expect("addPin")
        .clone();
    let mut bound = json!({ "$caller": "mem_ann", "note": "entr_m001", "label": "a pin" })
        .as_object()
        .unwrap()
        .clone();
    bound.insert("ordo_space".into(), json!(TWIN));
    viewer
        .exec
        .execute(&pin, DEFAULT_SPACE, BoundParams(bound), None, None, None)
        .await
        .expect("the guard read memo 001");
    let calls = granter.tokens_of("std.memo.list");
    assert_eq!(calls.len(), 5, "{calls:?}");
    assert_eq!(calls[4].1.as_deref(), Some(DEFAULT_SPACE));

    // No token served 2 calls, so none was used from another space.
    let distinct: std::collections::BTreeSet<&String> = calls.iter().map(|(t, _)| t).collect();
    assert_eq!(distinct.len(), calls.len(), "a token is minted per call");
}

/// Ada lists her spaces at notes through `std.person.tenants`, which notes
/// grants by name and the viewer's block lists: the default space and the
/// tenants she is in, her guest seat with no role, and not Bob's gray. The
/// call is made in the default space, as a direct call is made in any
/// space the person is in.
#[tokio::test(flavor = "multi_thread")]
async fn the_person_lists_their_spaces_at_the_granter() {
    let (_ids, granter, viewer) = stage("listed").await;
    let rows = viewer
        .read("notesSpaces", "mem_ann")
        .await
        .expect("Ada's spaces at notes");
    let listed: Vec<(String, Value)> = rows
        .iter()
        .map(|r| (r["tenant"].as_str().unwrap().to_string(), r["role"].clone()))
        .collect();
    let mut want = vec![
        (BLUE.to_string(), json!("owner")),
        (LENT.to_string(), Value::Null),
        (RED.to_string(), json!("owner")),
        (DEFAULT_SPACE.to_string(), json!("manager")),
    ];
    want.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(listed, want, "{rows:?}");
    assert_eq!(granter.spaces_of("std.person.tenants"), [DEFAULT_SPACE]);
}

/// **Ask 37 (owner, 2026-12-08).** Ada holds no seat in notes' own space,
/// only her tenants and a guest seat. Through the peer she still lists
/// them: notes' own space answers any signed-in person with their own
/// seats. Before the ruling the engine refused her there for want of a
/// role. A call as the viewer itself is still refused: it is made for
/// nobody.
///
/// **Ask 38 (owner, 2026-12-08).** Here notes' every space is over its
/// quota, and the listing is answered anyway: the op is exempt from the
/// own space's quota, through a peer as directly.
#[tokio::test(flavor = "multi_thread")]
async fn a_person_with_seats_only_in_tenants_lists_them_through_the_peer() {
    let ids = Ids::start("away").await;
    let ada = ids.sign_up("viewer", "Ada", 91).await;
    let bob = ids.sign_up("notes", "Bob", 92).await;
    let granter = Granter::start_away("away", &ids, &ada, &bob).await;
    let viewer = Grantee::start("away", &ids, &granter.address, &ada, &[]).await;
    let rows = viewer
        .read("notesSpaces", "mem_ann")
        .await
        .expect("Ada's spaces at notes, with no seat in its own space");
    let listed: Vec<(String, Value)> = rows
        .iter()
        .map(|r| (r["tenant"].as_str().unwrap().to_string(), r["role"].clone()))
        .collect();
    let mut want = vec![
        (BLUE.to_string(), json!("owner")),
        (LENT.to_string(), Value::Null),
        (RED.to_string(), json!("owner")),
    ];
    want.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(listed, want, "{rows:?}");
    assert_eq!(granter.spaces_of("std.person.tenants"), [DEFAULT_SPACE]);
    // Her tenant data is still hers alone: the default space's memos are
    // not opened to her by the ruling.
    let e = viewer
        .read("allEntries", "mem_ann")
        .await
        .expect_err("no seat in the default space");
    assert_eq!(e.code, ErrorCode::PeerRefused, "{e:?}");
    // In her own tenant the quota is met as before: the exemption is the
    // listing's, in the own space.
    let e = viewer
        .read_at("allEntries", DEFAULT_SPACE, "mem_ann", Some(RED))
        .await
        .expect_err("red is over its quota");
    assert!(e.message.contains("quota_exceeded"), "{e:?}");
    // As itself: refused, by the granter's door or before it.
    viewer
        .read("notesSpaces", "$anonymous")
        .await
        .expect_err("a call as itself lists nobody's spaces");
}

/// More spaces than one page of the granter's (50) and than the op's
/// `take 50`: the 50 listed are the first 50 of all 64 by `tenant`, never
/// the first 50 the granter happened to send. No sort or take is sent for
/// `std.person.tenants`, so the grantee reads every page of it and sorts
/// and takes here (review of PR 192, finding 7).
#[tokio::test(flavor = "multi_thread")]
async fn more_spaces_than_a_page_are_listed_in_the_right_top_n() {
    let ids = Ids::start("many").await;
    let ada = ids.sign_up("viewer", "Ada", 91).await;
    let bob = ids.sign_up("notes", "Bob", 92).await;
    let granter = Granter::start_seated("many", &ids, &ada, &bob, 60).await;
    let viewer = Grantee::start("many", &ids, &granter.address, &ada, &[]).await;
    let rows = viewer
        .read("notesSpaces", "mem_ann")
        .await
        .expect("Ada's spaces at notes");
    let mut all: Vec<String> = [BLUE, LENT, RED, DEFAULT_SPACE]
        .iter()
        .map(|s| s.to_string())
        .chain((1..=60).map(|i| format!("spc_seat{i:03}")))
        .collect();
    all.sort();
    all.truncate(50);
    assert_eq!(titles(&rows, "tenant"), all);
}

/// No read of a peer is ever followed live, so no live stream or sync
/// re-read carries a peer space at all, and 2 subscribers naming
/// different spaces cannot share one. Both `?live=1` and `POST
/// /live/{stream}` refuse an op that is not live-capable
/// (`ordo_api` router, `live_checks`), and the catalog marks every read
/// that reaches an external not live-capable (`op_catalog`). This pins
/// it for each op of the grantee that reads `notes` (review of PR 192,
/// finding 10).
#[tokio::test(flavor = "multi_thread")]
async fn no_read_of_a_peer_is_followed_live() {
    let (_ids, _granter, viewer) = stage("notlive").await;
    for op in ["allEntries", "notesSpaces"] {
        let spec = viewer
            .specs
            .iter()
            .find(|s| s.name == op)
            .unwrap_or_else(|| panic!("no op {op}"));
        assert!(!spec.live_capable, "{op} reads a peer and is not live");
    }
}

// ───────────────── a first call starts the person's tenant ─────────────────

/// **Owner, 2026-12-15 (`federation-service-calls-past-own-space` ask 3).**
/// Where `ORDO_PROVISION_SELF_SERVE` is on, a person's first call through a
/// grantee is their sign-up at the granter and starts their tenant, as a
/// direct sign-in does, under the same hourly ceilings. Off, it starts none.
/// A person known there already gets nothing new.
async fn eve_at(
    name: &str,
    mode: ordo_host::self_serve::SelfServe,
    per_hour: &str,
) -> (Granter, Grantee) {
    let ids = Ids::start(name).await;
    let ada = ids.sign_up("viewer", "Ada", 91).await;
    let bob = ids.sign_up("notes", "Bob", 92).await;
    let eve = ids.sign_up("viewer", "Eve", 93).await;
    let granter = Granter::start_self_serve(name, &ids, &ada, &bob, mode, per_hour).await;
    let viewer = Grantee::start(name, &ids, &granter.address, &ada, &[]).await;
    // Eve is a person at the grantee, never seen at the granter.
    person(&viewer._pg, &viewer.plain.pool, &eve, "mem_eve", "Eve").await;
    (granter, viewer)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_first_call_starts_the_persons_tenant_once_when_self_serve_is_on() {
    let (granter, viewer) =
        eve_at("fc_on", ordo_host::self_serve::SelfServe::OnSignup, "100").await;
    // The first call starts the tenant, which is set up on a task of its
    // own, as after a direct sign-in. Once it is active the person lists it.
    viewer
        .read("notesSpaces", "mem_eve")
        .await
        .expect("the first call");
    granter.wait_for_own_tenant().await;
    let rows = viewer
        .read("notesSpaces", "mem_eve")
        .await
        .expect("Eve's spaces");
    let owned = rows.iter().filter(|r| r["role"] == json!("owner")).count();
    assert_eq!(owned, 1, "{rows:?}");
    assert_eq!(granter.own_tenants().await.len(), 1);
    viewer
        .read("notesSpaces", "mem_eve")
        .await
        .expect("a second call");
    assert_eq!(granter.own_tenants().await.len(), 1, "no second tenant");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_first_call_starts_no_tenant_when_self_serve_is_off() {
    let (granter, viewer) = eve_at("fc_off", ordo_host::self_serve::SelfServe::Off, "100").await;
    let rows = viewer
        .read("notesSpaces", "mem_eve")
        .await
        .expect("Eve's spaces");
    assert!(rows.iter().all(|r| r["role"] != json!("owner")), "{rows:?}");
    assert!(granter.own_tenants().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_first_call_over_the_hours_ceiling_is_refused_naming_the_fix() {
    let (granter, viewer) =
        eve_at("fc_full", ordo_host::self_serve::SelfServe::OnSignup, "1").await;
    // The hour's one tenant is spent; the registration is not.
    granter
        .pool
        .rows(&format!(
            "INSERT INTO \"$signup\" (\"at\", \"kind\") VALUES ({NOW}, 'provision')"
        ))
        .await
        .expect("a provision counted");
    let err = viewer
        .read("notesSpaces", "mem_eve")
        .await
        .expect_err("refused");
    let said = format!("{err:?}");
    assert!(
        said.contains("Fix:") && said.contains(ordo_host::self_serve::PER_HOUR_ENV),
        "{said}"
    );
    assert!(granter.own_tenants().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_known_person_who_owns_a_tenant_gets_nothing_new() {
    let (granter, viewer) = eve_at(
        "fc_known",
        ordo_host::self_serve::SelfServe::OnSignup,
        "100",
    )
    .await;
    viewer.read("notesSpaces", "mem_eve").await.expect("first");
    granter.wait_for_own_tenant().await;
    let counted = granter.provisions_counted().await;
    for _ in 0..3 {
        viewer.read("notesSpaces", "mem_eve").await.expect("later");
    }
    assert_eq!(granter.own_tenants().await.len(), 1);
    // The in-memory gate stops the hook: it counted nothing more.
    assert_eq!(granter.provisions_counted().await, counted);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_refused_at_the_ceiling_gets_their_tenant_on_a_later_call() {
    let (granter, viewer) =
        eve_at("fc_retry", ordo_host::self_serve::SelfServe::OnSignup, "1").await;
    granter
        .pool
        .rows(&format!(
            "INSERT INTO \"$signup\" (\"at\", \"kind\") VALUES ({NOW}, 'provision')"
        ))
        .await
        .expect("a provision counted");
    viewer
        .read("notesSpaces", "mem_eve")
        .await
        .expect_err("refused");
    assert!(granter.own_tenants().await.is_empty());
    // The hour allows again.
    granter
        .pool
        .rows("DELETE FROM \"$signup\" WHERE \"kind\" = 'provision'")
        .await
        .expect("the hour passes");
    viewer
        .read("notesSpaces", "mem_eve")
        .await
        .expect("a later call");
    granter.wait_for_own_tenant().await;
    assert_eq!(granter.own_tenants().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_first_calls_start_exactly_one_tenant() {
    let (granter, viewer) =
        eve_at("fc_race", ordo_host::self_serve::SelfServe::OnSignup, "100").await;
    let (a, b, c, d) = tokio::join!(
        viewer.read("notesSpaces", "mem_eve"),
        viewer.read("notesSpaces", "mem_eve"),
        viewer.read("notesSpaces", "mem_eve"),
        viewer.read("notesSpaces", "mem_eve"),
    );
    for r in [a, b, c, d] {
        r.expect("a call");
    }
    granter.wait_for_own_tenant().await;
    viewer.read("notesSpaces", "mem_eve").await.expect("after");
    assert_eq!(granter.own_tenants().await.len(), 1);
}
