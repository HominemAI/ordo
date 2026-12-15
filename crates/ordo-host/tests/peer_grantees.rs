//! A tenant's list of the calling spaces it lets in
//! (`plan-federation-service-spaces.md` increment I2; owner, 2026-12-15,
//! board `federation-service-calls-past-own-space` asks 1, 2 and 7),
//! against a real identity service and a real granter door over Postgres.
//!
//! `notes` is the granter. Ada owns its tenants `spc_acme` and `spc_beta`
//! and is a manager of its own space; Bob owns `spc_gray`. The grantee is
//! `stranger` (the harness gives it a key), tied to `grant note_viewer as
//! itself`, which in [`LISTED`] has the line `std.space.setGrantee` and in
//! the harness's own program does not.
//!
//! What it proves:
//!
//! - only a space's owner writes its list; its owners and managers read it;
//! - an owner lets a calling space in, reads it back, turns it off and on,
//!   and each act is recorded on the deployment's stream and the tenant's;
//! - through the grantee, for the person: without the line, refused naming
//!   it; with it, the row's grantee and `from` are the token's, and another
//!   `$from` is refused;
//! - no reauth is asked at the default level; at High one is, directly, and
//!   through the grantee the call is refused by name;
//! - on a paused space a row is turned off and not let in;
//! - a second tenant's list is never seen;
//! - and the rule before I2 holds: a call as the grantee itself is refused
//!   outside the granter's own space, even with a row on.
//!
//! A regression looks like a row written for a person who is not the
//! space's owner, a reauth asked at the default level, a row whose `from`
//! is not the caller's, or a call with no person reaching a tenant.
//!
//! Erasing a space deletes its rows: `exit_ops.rs`
//! `deletion_needs_the_spaces_own_id_and_then_ends_the_space`.
//!
//! Needs the conformance cluster. Its own databases, prefixed `ordo_peerc_`
//! (the harness's) and `ordo_peerg_`.

#![allow(dead_code, unused_imports)]

include!("peer_support/harness.rs");

use ordo_host::presence::PresencePolicy;
use ordo_host::security_level::SecurityLevel;
use ordo_host::space_grantees::{GRANTEES, LET_IN, SET_GRANTEE, TURNED_OFF};
use ordo_identity::principal::PrincipalId;
use ordo_identity::TokenSpec;
use ordo_secevent::EventKind;

/// The granter's program with the opt-in line.
const LISTED: &str = r#"
entity journal {
  title: text
}

grant note_viewer as itself {
  std.journal.list
  std.space.setGrantee
}
"#;

const ACME: &str = "spc_acme";
const BETA: &str = "spc_beta";
const GRAY: &str = "spc_gray";
/// A space in the grantee deployment, the one a call is made from.
const X: &str = "spc_x";
const Y: &str = "spc_y";
/// The grantee, as the identity service names it.
const GRANTEE: &str = "stranger";
const SECRET: &[u8] = b"peer-grantees-granter";

struct ListGranter {
    address: String,
    app: axum::Router,
    stream: Arc<ordo_secevent::Recorder>,
    /// The pause register the platform ops' gate reads.
    spaces: Arc<ordo_host::spaces::Spaces>,
    pool: Pool,
    ada: String,
    bob: String,
}

/// A principal linked to the connection `ids` as `sub`.
fn person_in(auth: &AuthState, name: &str, sub: &str) -> String {
    let mut dir = auth.lock_directory();
    let p = dir
        .create_principal(PrincipalKind::Human, name, Timestamp(now0()))
        .expect("a principal");
    dir.link_first(
        &p,
        &AuthenticatorId(format!("oidc:ids:{sub}")),
        Timestamp(now0()),
    )
    .expect("linked");
    p.0
}

impl ListGranter {
    /// `notes`'s door on a loopback socket over its own database, its file
    /// `program` after the fixture, at security `level`.
    async fn start(name: &str, ids: &Ids, ada: &str, program: &str, level: SecurityLevel) -> Self {
        let source = format!("{FIXTURE}\n{program}");
        let f = Arc::new(Fixture::from_source(&source, SEED).expect("the granter compiles"));
        let pg = Pg::scoped(&format!("ordo_peerg_{name}"));
        f.reset(&pg).expect("seeded");
        let pool = Pool::connect(PoolConfig {
            db: pg.db.clone(),
            size: 4,
            ..PoolConfig::from_env()
        })
        .await
        .expect("a pool");
        ordo_host::principal_directory::ensure_table(&pool)
            .await
            .expect("a directory");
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
            TokenKey::from_secret(SECRET),
        ));
        let ada_here = person_in(&auth, "Ada", ada);
        let bob_here = person_in(&auth, "Bob", "bob-at-the-service");
        pg.exec(&format!(
            "INSERT INTO members (\"$space\", id, principal, \"displayName\", kind, \
             \"memberCount\", role, status, joined) VALUES ('{DEFAULT_SPACE}', 'mem_ada', \
             '{ada_here}', 'Ada', 'principal', 1, 'manager', 'active', '2026-12-15')"
        ))
        .expect("Ada in the own space");
        for (space, member, principal, who) in [
            (ACME, "mem_ada_acme", &ada_here, "Ada"),
            (BETA, "mem_ada_beta", &ada_here, "Ada"),
            (GRAY, "mem_bob_gray", &bob_here, "Bob"),
        ] {
            ordo_host::provision::provision_space(
                &pool,
                f.keys.as_ref(),
                space,
                &ordo_host::provision::FoundingOwner {
                    member_id: member,
                    principal,
                    display_name: who,
                },
            )
            .await
            .expect("the tenant provisions");
        }

        let now: Arc<dyn Fn() -> u64 + Send + Sync> = {
            let clock = ids.clock.clone();
            Arc::new(move || clock.now())
        };
        let keys = Arc::new(IdentityKeys::new(
            IdentitySettings {
                url: ServiceUrl::parse(&ids.url, false).unwrap(),
                issuer: ids.issuer.clone(),
                audience: ordo_identity::deployment_token::audience("notes"),
            },
            IdentityKeyStore::memory(),
            now.clone(),
        ));
        keys.boot().await.expect("the service's keys");
        let mut vars = granter_vars(ids);
        vars.insert("ORDO_GRANTEE_NOTE_VIEWER_CLIENT".into(), GRANTEE.into());
        let peer = Arc::new(PeerDoor::new(
            keys.clone(),
            Some(auth),
            Some(pool.clone()),
            Arc::new(move |k: &str| vars.get(k).cloned()),
            now.clone(),
        ));
        assert!(peer.settings().is_ok(), "{:?}", peer.settings());
        // The door's engine at `level`, over the members as they are now.
        let rows = pg.query(ordo_host::MEMBERS_SQL).expect("members");
        let engine = ordo_host::engine_from_members_under(
            &f,
            &rows,
            &PresencePolicy::standard().with_level(level),
        )
        .expect("an engine");
        let door = Arc::new(
            IdentityAccess::new(
                engine,
                TokenKey::from_secret(SECRET),
                Box::new(now0),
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
        let stream = Arc::new(ordo_secevent::Recorder::default());
        let grantees =
            ordo_host::space_grantees::SpaceGrantees::new(pool.clone()).with_stream(stream.clone());
        grantees.ensure_table().await.expect("$spacegrantees");
        let deployment = ordo_host::platform_ops::pinned_with_platform_ops(
            "peer-grantees",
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
        .expect("platform specs");
        let spaces = ordo_host::spaces::Spaces::new(deployment.clone());
        let ops = Arc::new(
            PlatformOps::new(
                Arc::new(ordo_host::engine_from_members(&f, &[]).expect("engine")),
                registry,
                now.clone(),
            )
            .with_peer(peer_ops)
            .with_space_grantees(Arc::new(grantees))
            .with_pause(Arc::new(ordo_host::pause::PauseOps {
                control: pool.clone(),
                spaces: spaces.clone(),
                home: DEFAULT_SPACE.into(),
                stream: None,
                now: now.clone(),
            })),
        );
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
            executor,
            access: door,
            quota: Arc::new(ordo_api::NoQuota),
            bus: Arc::new(MemoryBus::new()),
            replay: Arc::new(MemoryReplayCache::new()),
            attest: Arc::new(ordo_api::attest::NoAttestation),
            page_key: PageKey::from_secret(b"peer-grantees"),
            sync: Default::default(),
            live_streams: Default::default(),
            refine_limits: Default::default(),
            public: Default::default(),
        };
        let app = router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let served = app.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, served).await;
        });
        ListGranter {
            address: format!("http://{addr}"),
            app,
            stream,
            spaces,
            pool,
            ada: ada_here,
            bob: bob_here,
        }
    }

    /// A call at this deployment's own door, signed in as `principal`,
    /// with a reauth just made when `reauth`.
    async fn direct(
        &self,
        principal: &str,
        reauth: bool,
        space: &str,
        op: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let token = ordo_identity::mint(
            &TokenKey::from_secret(SECRET),
            &TokenSpec {
                principal: PrincipalId(principal.into()),
                expires: Timestamp(now0() + 3_600),
                client: None,
                user_presence_at: reauth.then_some(Timestamp(now0())),
                capability: None,
                delegation: None,
                session: None,
            },
        );
        let req = Request::builder()
            .method(if body.is_some() { "POST" } else { "GET" })
            .uri(format!("/op/{op}"))
            .header("x-ordo-space", space)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json");
        let req = match body {
            Some(v) => req.body(Body::from(v.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        let res = self.app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// Ada lets `from` of [`GRANTEE`] in to `space`, or turns it off,
    /// directly, with a reauth.
    async fn ada_sets(&self, space: &str, from: &str, on: bool) -> (StatusCode, Value) {
        self.direct(&self.ada, true, space, SET_GRANTEE, Some(set(from, on)))
            .await
    }

    /// `space`'s list, read directly by Ada: (from, on) per row.
    async fn listed(&self, space: &str) -> Vec<(String, bool)> {
        let (s, v) = self.direct(&self.ada, false, space, GRANTEES, None).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        v["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                assert_eq!(r["grantee"], GRANTEE, "{r}");
                (r["from"].as_str().unwrap().to_string(), r["on"] == true)
            })
            .collect()
    }

    /// The grantee list's audit acts recorded so far: (act, scope, detail).
    fn acts(&self) -> Vec<(String, String, String)> {
        self.stream
            .drain_all(ordo_commandlog::Timestamp(now0() + 10))
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::Enrolment { act, detail } if act == LET_IN || act == TURNED_OFF => {
                    let scope = match &e.scope {
                        ordo_secevent::Scope::Space(s) => s.0.clone(),
                        ordo_secevent::Scope::Deployment => "<deployment>".into(),
                    };
                    Some((act, scope, detail))
                }
                _ => None,
            })
            .collect()
    }
}

fn set(from: &str, on: bool) -> Value {
    json!({ "grantee": GRANTEE, "from": from, "on": on })
}

/// The service, Ada signed up there and signed in to [`GRANTEE`]: her ID
/// token at the grantee.
async fn ada_at_the_grantee(ids: &Ids, seed: u8) -> (String, String) {
    let (cookie, ada) = ids.sign_up("viewer", "Ada", seed).await;
    ids.join(&cookie, GRANTEE).await;
    let id_token = ids.id_token(GRANTEE, &cookie).await;
    (ada, id_token)
}

/// The grantee's client, its calls made in `space` at `notes`.
fn grantee_client(ids: &Ids, granter: &ListGranter, space: &str) -> Arc<PeerClient> {
    let vars: HashMap<String, String> = HashMap::from([
        ("ORDO_IDENTITY_URL".into(), ids.url.clone()),
        ("ORDO_IDENTITY_ORIGIN".into(), ids.issuer.clone()),
        ("ORDO_IDENTITY_DEPLOYMENT".into(), GRANTEE.into()),
        ("ORDO_PEER_NOTES_URL".into(), granter.address.clone()),
        ("ORDO_PEER_NOTES_SPACE".into(), space.into()),
    ]);
    let clock = ids.clock.clone();
    Arc::new(PeerClient::new(
        key_of(GRANTEE),
        Arc::new(move |k: &str| vars.get(k).cloned()),
        Arc::new(move || clock.now()),
    ))
}

/// `setGrantee` through the grantee, for the person `id_token` names, from
/// calling space `from_claim`.
async fn through(
    client: &PeerClient,
    id_token: &str,
    from_claim: &str,
    body: Value,
) -> Result<Value, String> {
    let granter = client.granter("notes").map_err(|e| e.to_string())?;
    let token = client
        .token_from(
            &granter.handle,
            Acting::OnBehalf { id_token },
            &[],
            from_claim,
        )
        .await
        .map_err(|e| e.to_string())?;
    client
        .call_with(&granter, &token, SET_GRANTEE, Method::Write, &body)
        .await
        .map_err(|e| e.to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_owner_lets_a_calling_space_in_turns_it_off_and_on_and_each_act_is_recorded() {
    let ids = Ids::start("g_owner").await;
    let (ada, _) = ada_at_the_grantee(&ids, 61).await;
    let g = ListGranter::start("owner", &ids, &ada, LISTED, SecurityLevel::Standard).await;

    // Let in, and read back.
    let (s, v) = g.ada_sets(ACME, X, true).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["rows"][0]["outcome"], "let in", "{v}");
    assert_eq!(v["rows"][0]["by"], "mem_ada_acme", "{v}");
    assert_eq!(g.listed(ACME).await, [(X.to_string(), true)]);

    // Off, then on again. The same twice is unchanged and recorded once.
    let (s, v) = g.ada_sets(ACME, X, false).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["rows"][0]["outcome"], "turned off", "{v}");
    assert_eq!(g.listed(ACME).await, [(X.to_string(), false)]);
    let (_, v) = g.ada_sets(ACME, X, false).await;
    assert_eq!(v["rows"][0]["outcome"], "unchanged", "{v}");
    let (_, v) = g.ada_sets(ACME, X, true).await;
    assert_eq!(v["rows"][0]["outcome"], "let in", "{v}");
    assert_eq!(g.listed(ACME).await, [(X.to_string(), true)]);

    // Turning off a calling space never let in writes nothing.
    let (_, v) = g.ada_sets(ACME, Y, false).await;
    assert_eq!(v["rows"][0]["outcome"], "unchanged", "{v}");
    assert_eq!(g.listed(ACME).await.len(), 1);

    // 3 acts, each on the deployment's stream and the tenant's.
    let acts = g.acts();
    let mut kinds: Vec<(&str, &str)> = acts
        .iter()
        .map(|(a, s, _)| (a.as_str(), s.as_str()))
        .collect();
    kinds.sort();
    assert_eq!(
        kinds,
        [
            (LET_IN, "<deployment>"),
            (LET_IN, "<deployment>"),
            (LET_IN, ACME),
            (LET_IN, ACME),
            (TURNED_OFF, "<deployment>"),
            (TURNED_OFF, ACME),
        ],
        "{acts:?}"
    );
    assert!(
        acts.iter()
            .all(|(_, _, d)| d.contains("grantee=stranger from=spc_x")
                && d.contains("through=this-deployment")),
        "{acts:?}"
    );

    // A name of the wrong shape is refused by name.
    let (s, v) = g
        .direct(
            &g.ada,
            true,
            ACME,
            SET_GRANTEE,
            Some(json!({ "grantee": GRANTEE, "from": "spc x;", "on": true })),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v.to_string().contains("`$from`"), "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_owner_writes_the_list_and_another_tenants_list_is_never_seen() {
    let ids = Ids::start("g_who").await;
    let (ada, _) = ada_at_the_grantee(&ids, 62).await;
    let g = ListGranter::start("who", &ids, &ada, LISTED, SecurityLevel::Standard).await;
    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);

    // Ada is a manager of the own space, not its owner: she reads its list
    // and does not write it.
    let (s, v) = g
        .direct(&g.ada, true, DEFAULT_SPACE, SET_GRANTEE, Some(set(X, true)))
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert!(g.listed(DEFAULT_SPACE).await.is_empty());

    // Bob owns gray, and nothing of acme's.
    let (s, v) = g
        .direct(&g.bob, true, ACME, SET_GRANTEE, Some(set(Y, true)))
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, v) = g.direct(&g.bob, false, ACME, GRANTEES, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, v) = g.direct(&g.bob, false, GRAY, GRANTEES, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["rows"], json!([]), "gray's list is its own: {v}");

    // Ada's other tenant has its own list.
    assert!(g.listed(BETA).await.is_empty());
    assert_eq!(g.listed(ACME).await, [(X.to_string(), true)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_reauth_is_asked_at_the_default_level_and_one_is_at_high() {
    let ids = Ids::start("g_levels").await;
    let (ada, id_token) = ada_at_the_grantee(&ids, 63).await;

    // Standard: no reauth, directly or through the grantee.
    let g = ListGranter::start("standard", &ids, &ada, LISTED, SecurityLevel::Standard).await;
    let (s, v) = g
        .direct(&g.ada, false, ACME, SET_GRANTEE, Some(set(X, true)))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let client = grantee_client(&ids, &g, BETA);
    through(&client, &id_token, X, set(X, true))
        .await
        .expect("let in through the grantee at the default level");
    assert_eq!(g.listed(BETA).await, [(X.to_string(), true)]);

    // High: directly, refused without a reauth and done with one. (The
    // door names `presence_required` for a session it can ask a touch of;
    // this bare test token has none, so it gets the door's one denial.)
    let g = ListGranter::start("high", &ids, &ada, LISTED, SecurityLevel::High).await;
    let (s, v) = g
        .direct(&g.ada, false, ACME, SET_GRANTEE, Some(set(X, true)))
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);
    // The list is a read, and asks none.
    assert_eq!(g.listed(ACME).await.len(), 1);
    // Through the grantee it cannot be asked: refused, by name.
    let client = grantee_client(&ids, &g, BETA);
    let why = through(&client, &id_token, X, set(X, true))
        .await
        .expect_err("refused at High");
    assert!(why.contains("reauth"), "{why}");
    assert!(why.contains("ORDO_SECURITY_LEVEL"), "{why}");
    assert!(g.listed(BETA).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn through_the_grantee_a_person_lets_in_only_the_space_they_call_from() {
    let ids = Ids::start("g_through").await;
    let (ada, id_token) = ada_at_the_grantee(&ids, 64).await;

    // Without the line: refused, naming the line and the grant to add it to.
    let g = ListGranter::start("unlisted", &ids, &ada, GRANTER, SecurityLevel::Standard).await;
    let client = grantee_client(&ids, &g, ACME);
    let why = through(&client, &id_token, X, set(X, true))
        .await
        .expect_err("no line");
    assert!(
        why.contains("add the line `std.space.setGrantee` to `grant note_viewer as itself`"),
        "{why}"
    );
    assert!(g.listed(ACME).await.is_empty());

    // With it: the row is the token's grantee and calling space, written
    // as Ada's member in acme.
    let g = ListGranter::start("listed", &ids, &ada, LISTED, SecurityLevel::Standard).await;
    let client = grantee_client(&ids, &g, ACME);
    let out = through(&client, &id_token, X, set(X, true))
        .await
        .expect("let in");
    assert_eq!(out["rows"][0]["from"], X, "{out}");
    assert_eq!(out["rows"][0]["by"], "mem_ada_acme", "{out}");
    let acts = g.acts();
    assert!(
        acts.iter()
            .any(|(a, _, d)| a == LET_IN && d.contains("through=stranger")),
        "{acts:?}"
    );

    // Another calling space than the one she calls from: refused.
    let why = through(&client, &id_token, X, set(Y, true))
        .await
        .expect_err("another `from`");
    assert!(why.contains("set `$from` to `spc_x`"), "{why}");
    // Another grantee's: refused.
    let why = through(
        &client,
        &id_token,
        X,
        json!({ "grantee": "viewer", "from": X, "on": true }),
    )
    .await
    .expect_err("another grantee");
    assert!(why.contains("set `$grantee` to `stranger`"), "{why}");
    assert_eq!(g.listed(ACME).await, [(X.to_string(), true)]);

    // In the own space, where she is a manager and not the owner: refused.
    let own = grantee_client(&ids, &g, DEFAULT_SPACE);
    through(&own, &id_token, X, set(X, true))
        .await
        .expect_err("not the owner");
    assert!(g.listed(DEFAULT_SPACE).await.is_empty());

    // The grantee as itself lets nothing in.
    let granter = client.granter("notes").unwrap();
    let token = client
        .token(&granter.handle, Acting::AsItself, &[])
        .await
        .unwrap();
    let why = client
        .call_with(&granter, &token, SET_GRANTEE, Method::Write, &set(Y, true))
        .await
        .expect_err("as itself")
        .to_string();
    assert!(why.contains("made for nobody"), "{why}");

    // **The rule before I2 holds.** A row is on for X in acme, and a call
    // as itself is still refused outside the granter's own space: no call
    // is admitted by the list until I3.
    let read = client
        .call_with(
            &granter,
            &token,
            "std.journal.list",
            Method::Read,
            &json!({}),
        )
        .await
        .expect_err("as itself in a tenant")
        .to_string();
    assert!(
        read.contains("reaches only this deployment's own space"),
        "{read}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn on_a_paused_space_a_row_is_turned_off_and_none_is_let_in() {
    let ids = Ids::start("g_paused").await;
    let (ada, _) = ada_at_the_grantee(&ids, 65).await;
    let g = ListGranter::start("paused", &ids, &ada, LISTED, SecurityLevel::Standard).await;
    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);

    g.spaces.hold_paused(ordo_host::pause::PauseRecord {
        space: ACME.into(),
        at: now0(),
        by: "deployment".into(),
        note: "billing".into(),
    });
    let (s, v) = g.ada_sets(ACME, Y, true).await;
    assert_eq!(v["error"]["code"], "space_paused", "{s} {v}");
    let (s, v) = g.ada_sets(ACME, X, false).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(g.listed(ACME).await, [(X.to_string(), false)]);
}
