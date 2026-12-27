//! API keys under a grant, the record and its ops (`design-public-path.md`
//! §7, increment K1; owner, 2026-12-27), through the real door against real
//! Postgres.
//!
//! The program declares `grant billing as itself`, `grant viewer` (for a
//! person only) and `grant everything as itself { * }`.
//!
//! What it proves:
//!
//! - the deployment owner issues, lists and revokes a key, and nobody else
//!   does, nor in another space; each act is recorded;
//! - the secret is in the issue's answer and nowhere else: the row keeps
//!   its hash, and an `Idempotency-Key`, which would keep the answer, is
//!   refused;
//! - a key may be narrowed when it is made and never widened;
//! - a key ends after the default, its own `$expires`, or never;
//! - issuing and revoking ask a reauth by default, and not when
//!   `ORDO_STEP_UP_EXEMPT_OPS` names them;
//! - the row has room for an Ed25519 public key.
//!
//! A regression looks like a secret in the table, the listing or the
//! record, a key wider than its grant, or a key issued on a bare session at
//! the default level.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ordo_api::{router, ApiState, MemoryBus, MemoryReplayCache, PageKey};
use ordo_conformance::{Fixture, Pg, RunOnPsql, FIXTURE, SEED};
use ordo_host::grant_keys::{
    self, GrantKeyOps, GrantKeys, KeySettings, ISSUE, ISSUED, KEYS, REVOKE, REVOKED,
};
use ordo_host::grantee_grants as cg;
use ordo_host::grants::PgGrantRegistry;
use ordo_host::pause::PausePolicy;
use ordo_host::platform_ops::{self, PlatformExecutor, PlatformOps};
use ordo_host::presence::PresencePolicy;
use ordo_host::tenants;
use ordo_host::FixtureExecutor;
use ordo_identity::principal::{PrincipalId, Timestamp as IStamp};
use ordo_identity::{TokenKey, TokenSpec};
use ordo_secevent::Recorder;
use serde_json::{json, Value};
use tower::util::ServiceExt;

const NOW: u64 = 1_000_000;
const DAY: u64 = 86_400;
const SECRET: [u8; 32] = *b"grant-keys-test-token-secret--32";
/// The deployment owner, an owner of the deployment's own space.
const OWNER: &str = "dep_owner";
/// A manager of the deployment's own space: not the owner.
const MANAGER: &str = "dep_manager";
const HOME: &str = "home";

const GRANTS: &str = r#"
entity journal {
  title: text
}

op addEntry($title: text) =
  set journal { title: $title }

grant billing as itself {
  std.journal.list
  addEntry
}

grant viewer {
  std.journal.list
}

grant everything as itself {
  *
}
"#;

const SETTINGS: KeySettings = KeySettings {
    default_days: 90,
    max_per_grant: 3,
};

struct Harness {
    state: ApiState,
    pool: ordo_exec::Pool,
    stream: Arc<Recorder>,
    /// The conformance tenant's id.
    tenant: String,
}

async fn harness(db: &str) -> Harness {
    harness_with(db, PresencePolicy::standard(), SETTINGS).await
}

async fn harness_with(db: &str, policy: PresencePolicy, settings: KeySettings) -> Harness {
    let f = Arc::new(
        Fixture::from_source(&format!("{FIXTURE}\n{GRANTS}"), SEED).expect("the program compiles"),
    );
    let pg = Pg::named(db);
    f.reset(&pg).expect("seeded");
    let pool = ordo_exec::Pool::connect(ordo_exec::PoolConfig {
        db: db.to_string(),
        size: 3,
        ..ordo_exec::PoolConfig::from_env()
    })
    .await
    .expect("pool");
    pool.ensure_platform_tables()
        .await
        .expect("platform tables");
    tenants::ensure_table(&pool).await.expect("registry");
    let tenant = ordo_conformance::fixture_space().0;
    tenants::reserve(&pool, &tenant, "Conformance", "mem_o", NOW, None)
        .await
        .expect("reserved");
    assert!(tenants::activate(&pool, &tenant, NOW)
        .await
        .expect("active"));

    // Version 1.0.0 serving with its grants, as an apply leaves it.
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
    cg::store(&pool, "1.0.0", &grants).await.expect("stored");
    ordo_exec::registry::ensure_tables(&pool)
        .await
        .expect("registry");
    pool.rows(
        "INSERT INTO \"$artifacts\" (\"version\", \"artifact\", \"source\", \"ddl\", \
         \"applied_at\", \"actor\") VALUES ('1.0.0', '{}', '', '', 0, 'test'); \
         INSERT INTO \"$activations\" (\"version\", \"at\", \"actor\") \
         VALUES ('1.0.0', 0, 'test')",
    )
    .await
    .expect("serving");

    let registry = Arc::new(PgGrantRegistry::new(pool.clone()));
    registry.ensure_table().await.expect("platform table");
    let mut rows = pool.rows(ordo_host::MEMBERS_SQL).await.expect("members");
    for (who, role) in [(OWNER, "owner"), (MANAGER, "manager")] {
        rows.push(vec![
            Some(HOME.into()),
            Some(who.into()),
            Some(role.into()),
            Some("active".into()),
            Some(who.into()),
        ]);
    }
    let engine = Arc::new(
        ordo_host::engine_from_members_with(&f, &rows, &policy, &PausePolicy::deployment_only())
            .expect("engine"),
    );
    let access = Arc::new(ordo_host::IdentityAccess::sharing(
        engine.clone(),
        TokenKey::from_secret(&SECRET),
        Box::new(ordo_host::runtime::now_secs),
        Arc::new(ordo_host::metrics::Metrics::new()),
    ));
    let deployment = platform_ops::pinned_with_platform_ops(
        "grant-keys-test",
        f.clone(),
        ordo_exec::Executor {
            pool: pool.clone(),
            schema: f.schema.clone(),
            registry: f.registry.clone(),
            keys: f.keys.clone(),
            space: ordo_conformance::fixture_space(),
        },
        platform_ops::specs(),
    )
    .expect("the program compiles no platform-op name");
    let spaces = ordo_host::spaces::Spaces::new(deployment.clone());
    let stream = Arc::new(Recorder::default());
    let keys = GrantKeys::new(pool.clone(), settings).with_stream(stream.clone());
    keys.ensure_table().await.expect("$grantkeys");
    keys.ensure_table().await.expect("made once");
    let ops = Arc::new(
        PlatformOps::new(engine, registry, Arc::new(|| NOW)).with_grant_keys(Arc::new(
            GrantKeyOps {
                keys,
                home: HOME.into(),
                now: Arc::new(|| NOW),
            },
        )),
    );
    let state = ApiState {
        registry: deployment.handle(),
        executor: Arc::new(PlatformExecutor::new(
            Arc::new(FixtureExecutor {
                spaces,
                pg: pg.clone(),
                page_size: 50,
            }),
            ops,
        )),
        access,
        quota: Arc::new(ordo_api::NoQuota),
        bus: Arc::new(MemoryBus::new()),
        replay: Arc::new(MemoryReplayCache::new()),
        attest: Arc::new(ordo_api::attest::NoAttestation),
        page_key: PageKey::from_secret(b"grant-keys-test"),
        sync: Default::default(),
        live_streams: Default::default(),
        refine_limits: Default::default(),
        public: Default::default(),
    };
    Harness {
        state,
        pool,
        stream,
        tenant,
    }
}

/// A signed-in person's token; `touched` when they gave a reauth just now.
/// The door names a missing reauth (`presence_required`) to a session only.
fn token(principal: &str, touched: bool) -> String {
    ordo_identity::mint(
        &TokenKey::from_secret(&SECRET),
        &TokenSpec {
            principal: PrincipalId(principal.into()),
            expires: IStamp(9_000_000_000),
            client: None,
            user_presence_at: touched.then(|| IStamp(ordo_host::runtime::now_secs())),
            capability: None,
            delegation: None,
            session: Some(ordo_identity::SessionClaim::starting_at(IStamp(
                ordo_host::runtime::now_secs(),
            ))),
        },
    )
}

async fn send(h: &Harness, req: Request<Body>) -> (StatusCode, Value) {
    let resp = router(h.state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 22)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The write `op` as `who` in `space`, with a reauth just made when
/// `reauth`.
async fn write(
    h: &Harness,
    space: &str,
    who: &str,
    reauth: bool,
    op: &str,
    body: Value,
) -> (StatusCode, Value) {
    send(
        h,
        Request::post(format!("/op/{op}"))
            .header("x-ordo-space", space)
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {}", token(who, reauth)))
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
}

/// The deployment owner issues a key, with a reauth.
async fn issue(h: &Harness, body: Value) -> (StatusCode, Value) {
    write(h, HOME, OWNER, true, ISSUE, body).await
}

async fn issued(h: &Harness, body: Value) -> Value {
    let (s, v) = issue(h, body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v["rows"][0].clone()
}

/// The refusal of an issue, with nothing stored.
async fn refused(h: &Harness, body: Value) -> String {
    let before = listed(h).await.len();
    let (s, v) = issue(h, body).await;
    assert!(s.is_client_error(), "{s} {v}");
    assert_eq!(listed(h).await.len(), before, "{v}");
    v["error"]["message"].as_str().unwrap_or_default().into()
}

async fn list_as(h: &Harness, space: &str, who: &str) -> (StatusCode, Value) {
    send(
        h,
        Request::get(format!("/op/{KEYS}"))
            .header("x-ordo-space", space)
            .header("authorization", format!("Bearer {}", token(who, false)))
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

async fn listed(h: &Harness) -> Vec<Value> {
    let (s, v) = list_as(h, HOME, OWNER).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v["rows"].as_array().unwrap().clone()
}

fn records(h: &Harness) -> String {
    format!(
        "{:?}",
        h.stream
            .drain_all(ordo_commandlog::Timestamp(NOW + 10_000_000_000))
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn the_deployment_owner_issues_lists_and_revokes_a_key_and_each_act_is_recorded() {
    let h = harness("ordo_gk_life").await;
    let made = issued(
        &h,
        json!({ "grant": "billing", "name": "key-nightly", "label": "Nightly report",
                "metadata": { "team": "billing" } }),
    )
    .await;
    assert_eq!(made["state"], "live");
    assert_eq!(made["credential"], "secret-sha256");
    assert_eq!(made["createdBy"], OWNER);
    assert_eq!(made["metadata"]["team"], "billing");
    assert_eq!(
        (&made["tenant"], &made["readOnly"], &made["ops"]),
        (&Value::Null, &json!(false), &Value::Null),
        "not narrowed"
    );
    let id = made["id"].as_str().unwrap().to_string();

    let rows = listed(&h).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], json!(id));
    assert_eq!(rows[0]["label"], "Nightly report");

    // Revoked, it stays in the list as revoked. Twice is once.
    for _ in 0..2 {
        let (s, v) = write(&h, HOME, OWNER, true, REVOKE, json!({ "key": id })).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["rows"][0]["state"], "revoked");
    }
    let rows = listed(&h).await;
    assert_eq!(rows[0]["state"], "revoked");
    assert_eq!(rows[0]["revokedBy"], OWNER);
    let (s, v) = write(&h, HOME, OWNER, true, REVOKE, json!({ "key": "none" })).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");

    // The record's words, as the plan names them.
    assert_eq!(ISSUED, "grant-key-issued");
    assert_eq!(REVOKED, "grant-key-revoked");
    let text = records(&h);
    assert_eq!(
        text.matches("act: \"grant-key-issued\"").count(),
        1,
        "{text}"
    );
    assert_eq!(
        text.matches("act: \"grant-key-revoked\"").count(),
        1,
        "{text}"
    );
    assert!(
        text.contains(&format!("key={id} name=key-nightly")),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_deployment_owner_reaches_the_keys_and_only_in_the_deployments_own_space() {
    let h = harness("ordo_gk_owner").await;
    let ask = json!({ "grant": "billing", "name": "key-a" });
    let (s, v) = write(&h, HOME, MANAGER, true, ISSUE, ask.clone()).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, v) = list_as(&h, HOME, MANAGER).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    // The tenant's own owner, in the tenant.
    let (s, v) = write(&h, &h.tenant, "mem_o", true, ISSUE, ask).await;
    assert!(s.is_client_error(), "{s} {v}");
    let (s, v) = list_as(&h, &h.tenant, "mem_o").await;
    assert!(s.is_client_error(), "{s} {v}");
    assert!(listed(&h).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_secret_is_shown_once_and_only_its_hash_is_stored() {
    let h = harness("ordo_gk_secret").await;
    let made = issued(&h, json!({ "grant": "billing", "name": "key-a" })).await;
    let key = made["key"].as_str().unwrap();
    let id = made["id"].as_str().unwrap();
    let secret = key
        .strip_prefix(&format!("ordo-key-v1:{id}:"))
        .expect("the id, then the secret");
    assert_eq!(secret.len(), 64);

    let stored = format!(
        "{:?}",
        h.pool
            .rows("SELECT \"$grantkeys\"::text FROM \"$grantkeys\"")
            .await
            .unwrap()
    );
    let hash = grant_keys::hash_of(secret);
    assert!(stored.contains(&hash), "{stored}");
    let list = format!("{:?}", listed(&h).await);
    let record = records(&h);
    for (place, text) in [("row", &stored), ("list", &list), ("record", &record)] {
        assert!(!text.contains(secret), "the secret is in the {place}");
    }
    assert!(!list.contains(&hash), "the list shows no hash");

    // An idempotency key would keep the whole answer for a retry.
    let (s, v) = send(
        &h,
        Request::post(format!("/op/{ISSUE}"))
            .header("x-ordo-space", HOME)
            .header("content-type", "application/json")
            .header("idempotency-key", "once")
            .header("authorization", format!("Bearer {}", token(OWNER, true)))
            .body(Body::from(
                json!({ "grant": "billing", "name": "key-b" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v.to_string().contains("Idempotency-Key"), "{v}");
    assert_eq!(listed(&h).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_is_narrowed_when_it_is_made_and_never_wider_than_its_grant() {
    let h = harness("ordo_gk_narrow").await;
    let made = issued(
        &h,
        json!({ "grant": "billing", "name": "key-narrow", "tenant": h.tenant,
                "readOnly": true, "ops": "std.journal.list" }),
    )
    .await;
    assert_eq!(made["tenant"], json!(h.tenant));
    assert_eq!(made["readOnly"], true);
    assert_eq!(made["ops"], json!(["std.journal.list"]));
    let kept = &listed(&h).await[0];
    assert_eq!(kept["ops"], made["ops"], "the narrowing is stored");
    assert_eq!(kept["tenant"], made["tenant"]);
    assert_eq!(kept["readOnly"], true);

    let ask = |ops: &str| json!({ "grant": "billing", "name": "key-wide", "ops": ops });
    let why = refused(&h, ask("addEntry, std.journal.get")).await;
    assert!(
        why.contains("std.journal.get") && !why.contains("addEntry"),
        "names only the op outside: {why}"
    );
    // It comes with `as itself` and acts for a person, so no key has it.
    let why = refused(&h, ask("std.space.setGrantee")).await;
    assert!(why.contains("std.space.setGrantee"), "{why}");
    // Named and empty is not the whole grant.
    refused(&h, ask(" , ")).await;
    let why = refused(
        &h,
        json!({ "grant": "billing", "name": "key-wide", "tenant": "spc_none" }),
    )
    .await;
    assert!(why.contains("std.deployment.tenants"), "{why}");

    // `*` in the grant is every program op, and a key may take one of them.
    issued(
        &h,
        json!({ "grant": "everything", "name": "key-one", "ops": "std.journal.get" }),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_needs_a_grant_as_itself_a_free_name_and_room_under_its_grant() {
    let h = harness("ordo_gk_rules").await;
    let ask = |grant: &str, name: &str| json!({ "grant": grant, "name": name });
    let why = refused(&h, ask("missing", "key-a")).await;
    assert!(why.contains("no `grant missing`"), "{why}");
    let why = refused(&h, ask("viewer", "key-a")).await;
    assert!(why.contains("mark it `grant viewer as itself"), "{why}");
    for bad in ["billing", "key-", "key-Not_One"] {
        let why = refused(&h, ask("billing", bad)).await;
        assert!(why.contains("`key-billing`"), "{why}");
    }

    let first = issued(&h, ask("billing", "key-a")).await;
    let why = refused(&h, ask("billing", "key-a")).await;
    assert!(why.contains("already named `key-a`"), "{why}");
    // Revoked, its name is free again under its own grant only.
    write(&h, HOME, OWNER, true, REVOKE, json!({ "key": first["id"] })).await;
    let why = refused(&h, ask("everything", "key-a")).await;
    assert!(why.contains("a name stays with its grant"), "{why}");
    issued(&h, ask("billing", "key-a")).await;

    // 3 live keys is this harness's most; the revoked one does not count.
    issued(&h, ask("billing", "key-b")).await;
    issued(&h, ask("billing", "key-c")).await;
    let why = refused(&h, ask("billing", "key-d")).await;
    assert!(why.contains("ORDO_GRANT_KEYS_MAX_PER_GRANT"), "{why}");
    issued(&h, ask("everything", "key-d")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_ends_after_90_days_by_default_after_its_own_time_or_never() {
    let h = harness("ordo_gk_expiry").await;
    let ask =
        |name: &str, expires: &str| json!({ "grant": "billing", "name": name, "expires": expires });
    let made = issued(&h, json!({ "grant": "billing", "name": "key-default" })).await;
    assert_eq!(made["expiresAt"], json!(NOW + 90 * DAY));
    let made = issued(&h, ask("key-week", "7d")).await;
    assert_eq!(made["expiresAt"], json!(NOW + 7 * DAY));
    let made = issued(&h, ask("key-forever", "0")).await;
    assert_eq!(made["expiresAt"], Value::Null);
    for bad in ["0d", "soon"] {
        let why = refused(&h, ask("key-bad", bad)).await;
        assert!(why.contains("`0` for a key with no end"), "{why}");
    }

    // Past its end a key lists as expired.
    h.pool
        .rows(&format!(
            "UPDATE \"$grantkeys\" SET \"expires_at\" = {NOW} WHERE \"name\" = 'key-week'"
        ))
        .await
        .unwrap();
    let states: Vec<Value> = listed(&h)
        .await
        .into_iter()
        .filter(|k| k["name"] == "key-week")
        .map(|k| k["state"].clone())
        .collect();
    assert_eq!(states, [json!("expired")]);

    // The setting at 0: no end unless the issuer gives one.
    let h = harness_with(
        "ordo_gk_expiry_off",
        PresencePolicy::standard(),
        KeySettings {
            default_days: 0,
            ..SETTINGS
        },
    )
    .await;
    let made = issued(&h, json!({ "grant": "billing", "name": "key-default" })).await;
    assert_eq!(made["expiresAt"], Value::Null);
    let made = issued(&h, ask("key-week", "7d")).await;
    assert_eq!(made["expiresAt"], json!(NOW + 7 * DAY));
}

#[tokio::test(flavor = "multi_thread")]
async fn issuing_and_revoking_ask_a_reauth_by_default_and_not_when_the_setting_exempts_them() {
    let ask = json!({ "grant": "billing", "name": "key-a" });
    let h = harness("ordo_gk_reauth").await;
    let (s, v) = write(&h, HOME, OWNER, false, ISSUE, ask.clone()).await;
    assert_eq!(
        (s, &v["error"]["code"]),
        (StatusCode::FORBIDDEN, &json!("presence_required")),
        "{v}"
    );
    let made = issued(&h, ask.clone()).await;
    let (s, v) = write(&h, HOME, OWNER, false, REVOKE, json!({ "key": made["id"] })).await;
    assert_eq!(
        (s, &v["error"]["code"]),
        (StatusCode::FORBIDDEN, &json!("presence_required")),
        "{v}"
    );
    assert_eq!(listed(&h).await[0]["state"], "live");

    // ORDO_STEP_UP_EXEMPT_OPS names both.
    let known: Vec<String> = platform_ops::specs().into_iter().map(|s| s.name).collect();
    let exempt = PresencePolicy::parse(&format!("{ISSUE},{REVOKE}"), &known).expect("exemptable");
    let h = harness_with("ordo_gk_exempt", exempt, SETTINGS).await;
    let (s, v) = write(&h, HOME, OWNER, false, ISSUE, ask).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let id = v["rows"][0]["id"].clone();
    let (s, v) = write(&h, HOME, OWNER, false, REVOKE, json!({ "key": id })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

/// Nothing issues a signed key yet. The table and the list already hold
/// one, so the increment that does needs no change to either.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_may_hold_an_ed25519_public_key_in_place_of_a_hash() {
    let h = harness("ordo_gk_signed").await;
    h.pool
        .rows(
            "INSERT INTO \"$grantkeys\" (\"key_id\", \"credential\", \"material\", \"name\", \
             \"grant\", \"label\", \"read_only\", \"metadata\", \"created_by\", \
             \"created_at\") VALUES ('k1', 'ed25519', 'a-public-key', 'key-signed', 'billing', \
             '', false, '{}', 'dep_owner', 0)",
        )
        .await
        .expect("stored");
    let rows = listed(&h).await;
    assert_eq!(rows[0]["credential"], "ed25519");
    assert_eq!(rows[0]["state"], "live");
}
