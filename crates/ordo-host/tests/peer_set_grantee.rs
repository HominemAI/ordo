//! The grantee's `std.peer.setGrantee`
//! (`plan-federation-service-spaces.md` increment I5): an owner of a space
//! in the grantee lets that space in to a space at the granter without
//! leaving the grantee's app. 2 deployments over a real identity service.
//!
//! `notes` is the granter (the harness of `peer_grantees.rs`): Ada owns its
//! tenants `spc_acme` and `spc_beta`, Bob owns `spc_gray`. `stranger` is
//! the grantee, a deployment of its own here: Ada owns its space `spc_x`,
//! Mia is an editor there, Sam has no seat there.
//!
//! What it proves:
//!
//! - the owner's call writes the row at the granter, in the space she
//!   named, with the grantee and calling space the token carries; the same
//!   call with `on` false turns it off;
//! - a member of the space who is not its owner is refused at the grantee,
//!   a stranger is refused, and the granter is never reached by either;
//! - when the granter refuses (a space she is not in; no grant line), its
//!   refusal reaches the caller, and nothing is written there;
//! - the grantee stores nothing: it has no table of them.
//!
//! A regression looks like a row written when the granter refused, a row
//! written for a person who is not an owner of the calling space, or a
//! refusal that is not the granter's own words.
//!
//! Needs the conformance cluster. Its own databases, prefixed `ordo_peerc_`
//! and `ordo_peerg_`.

#![allow(dead_code, unused_imports)]

include!("peer_support/harness.rs");
include!("peer_support/list_granter.rs");

const OP: &str = "std.peer.setGrantee";
const GRANTEE_SECRET: &[u8] = b"peer-set-grantee-grantee";

/// The grantee deployment: a served door over its own database, its
/// platform ops wired to a client for `notes`, as the runtime wires them.
struct GranteeApp {
    app: axum::Router,
    pool: Pool,
    ada: String,
    mia: String,
    sam: String,
    _pg: Pg,
}

impl GranteeApp {
    async fn start(name: &str, ids: &Ids, granter: &ListGranter, ada_sub: &str) -> Self {
        let f = Arc::new(Fixture::from_source(FIXTURE, SEED).expect("the grantee compiles"));
        let pg = Pg::scoped(&format!("ordo_peerg_set_{name}"));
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
            TokenKey::from_secret(GRANTEE_SECRET),
        ));
        let ada = person_in(&auth, "Ada", ada_sub);
        let mia = person_in(&auth, "Mia", "mia-at-the-service");
        let sam = person_in(&auth, "Sam", "sam-at-the-service");
        ordo_host::provision::provision_space(
            &pool,
            f.keys.as_ref(),
            X,
            &ordo_host::provision::FoundingOwner {
                member_id: "mem_ada_x",
                principal: &ada,
                display_name: "Ada",
            },
        )
        .await
        .expect("the space provisions");
        pg.exec(&format!(
            "INSERT INTO members (\"$space\", id, principal, \"displayName\", kind, \
             \"memberCount\", role, status, joined) VALUES ('{X}', 'mem_mia_x', \
             '{mia}', 'Mia', 'principal', 1, 'editor', 'active', '2026-12-15')"
        ))
        .expect("Mia in X");

        let now: Arc<dyn Fn() -> u64 + Send + Sync> = {
            let clock = ids.clock.clone();
            Arc::new(move || clock.now())
        };
        let vars: HashMap<String, String> = HashMap::from([
            ("ORDO_IDENTITY_URL".into(), ids.url.clone()),
            ("ORDO_IDENTITY_ORIGIN".into(), ids.issuer.clone()),
            ("ORDO_IDENTITY_DEPLOYMENT".into(), GRANTEE.into()),
            ("ORDO_AUTH_METHODS".into(), "passkey,ids".into()),
            ("ORDO_AUTH_IDS_KIND".into(), "oidc".into()),
            ("ORDO_AUTH_IDS_ISSUER".into(), ids.issuer.clone()),
            ("ORDO_PEER_NOTES_URL".into(), granter.address.clone()),
            ("ORDO_PEER_NOTES_SPACE".into(), DEFAULT_SPACE.into()),
        ]);
        let settings: ordo_host::peer_client::Settings =
            Arc::new(move |k: &str| vars.get(k).cloned());
        let client = Arc::new(PeerClient::new(
            key_of(GRANTEE),
            settings.clone(),
            now.clone(),
        ));
        let peer_ops = PeerOps::new(pool.clone(), DEFAULT_SPACE, now.clone());
        let _ = peer_ops.client.set(client.clone());
        let _ = peer_ops.reads.set(Arc::new(
            ordo_host::peer_reads::DoorReads::new(client, settings).with_directory(pool.clone()),
        ));

        let policy = PresencePolicy::standard();
        let rows = pg.query(ordo_host::MEMBERS_SQL).expect("members");
        let engine = ordo_host::engine_from_members_under(&f, &rows, &policy).expect("an engine");
        let access = Arc::new(SwappableAccess::new(
            IdentityAccess::new(
                engine,
                TokenKey::from_secret(GRANTEE_SECRET),
                Box::new(now0),
                Arc::new(Metrics::new()),
            )
            .with_console_home(DEFAULT_SPACE),
        ));
        let registry = Arc::new(PgGrantRegistry::new(pool.clone()));
        registry.ensure_table().await.expect("platform table");
        let deployment = ordo_host::platform_ops::pinned_with_platform_ops(
            "peer-set-grantee",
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
        let ops = Arc::new(
            PlatformOps::new(
                Arc::new(
                    ordo_host::engine_from_members_under(&f, &rows, &policy).expect("an engine"),
                ),
                registry,
                now,
            )
            .with_peer(peer_ops),
        );
        let executor: Arc<dyn OpExecutor> = Arc::new(PlatformExecutor::new(
            Arc::new(FixtureExecutor {
                spaces: ordo_host::spaces::Spaces::new(deployment.clone()),
                pg: pg.clone(),
                page_size: 50,
            }),
            ops,
        ));
        let app = router(ApiState {
            registry: deployment.handle(),
            executor,
            access,
            quota: Arc::new(ordo_api::NoQuota),
            bus: Arc::new(MemoryBus::new()),
            replay: Arc::new(MemoryReplayCache::new()),
            attest: Arc::new(ordo_api::attest::NoAttestation),
            page_key: PageKey::from_secret(b"peer-set-grantee"),
            sync: Default::default(),
            live_streams: Default::default(),
            refine_limits: Default::default(),
            public: Default::default(),
        });
        GranteeApp {
            app,
            pool,
            ada,
            mia,
            sam,
            _pg: pg,
        }
    }

    /// `principal` calls `std.peer.setGrantee` in X: lets `space` at
    /// `notes` in, or turns it off.
    async fn set(&self, principal: &str, space: &str, on: bool) -> (StatusCode, Value) {
        let token = ordo_identity::mint(
            &TokenKey::from_secret(GRANTEE_SECRET),
            &TokenSpec {
                principal: PrincipalId(principal.into()),
                expires: Timestamp(now0() + 3_600),
                client: None,
                user_presence_at: None,
                capability: None,
                delegation: None,
                session: None,
            },
        );
        let req = Request::builder()
            .method("POST")
            .uri(format!("/op/{OP}"))
            .header("x-ordo-space", X)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "peer": "notes", "space": space, "on": on }).to_string(),
            ))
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

    /// Has this deployment any table of calling spaces let in? It must not.
    async fn keeps_a_list(&self) -> bool {
        let rows = self
            .pool
            .rows("SELECT to_regclass('\"$spacegrantees\"')::text")
            .await
            .expect("a query");
        rows.into_iter()
            .next()
            .and_then(|r| r.into_iter().next().flatten())
            .is_some()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_owners_call_writes_the_row_at_the_granter_and_turns_it_off() {
    let ids = Ids::start("s_owner").await;
    let (ada_sub, _) = ada_at_the_grantee(&ids, 71).await;
    let g = ListGranter::start("s_owner", &ids, &ada_sub, LISTED, SecurityLevel::Standard).await;
    let app = GranteeApp::start("owner", &ids, &g, &ada_sub).await;

    let (s, v) = app.set(&app.ada, ACME, true).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    // The row is the granter's: the token's grantee and calling space, by
    // Ada's member in acme.
    assert_eq!(v["rows"][0]["grantee"], GRANTEE, "{v}");
    assert_eq!(v["rows"][0]["from"], X, "{v}");
    assert_eq!(v["rows"][0]["by"], "mem_ada_acme", "{v}");
    assert_eq!(g.listed(ACME).await, [(X.to_string(), true)]);
    // A different space of hers is untouched.
    assert!(g.listed(BETA).await.is_empty());

    let (s, v) = app.set(&app.ada, ACME, false).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(g.listed(ACME).await, [(X.to_string(), false)]);
    assert!(!app.keeps_a_list().await, "the grantee stores nothing");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_member_who_is_not_owner_and_a_stranger_are_refused_and_write_nothing() {
    let ids = Ids::start("s_refused").await;
    let (ada_sub, _) = ada_at_the_grantee(&ids, 72).await;
    let g = ListGranter::start("s_refused", &ids, &ada_sub, LISTED, SecurityLevel::Standard).await;
    let app = GranteeApp::start("refused", &ids, &g, &ada_sub).await;
    let before = g.seen.lock().unwrap().len();

    let (s, v) = app.set(&app.mia, ACME, true).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "an editor: {v}");
    let (s, v) = app.set(&app.sam, ACME, true).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a stranger: {v}");

    // Checked before the list is read, which is itself a call.
    assert_eq!(
        g.seen.lock().unwrap().len(),
        before,
        "the granter was not reached"
    );
    assert!(g.listed(ACME).await.is_empty());
    assert!(!app.keeps_a_list().await);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_granters_refusal_comes_back_and_nothing_is_stored() {
    let ids = Ids::start("s_granter").await;
    let (ada_sub, _) = ada_at_the_grantee(&ids, 73).await;

    // A space Ada is not in at the granter: the granter's answer for a
    // stranger, and no row there.
    let g = ListGranter::start("s_granter", &ids, &ada_sub, LISTED, SecurityLevel::Standard).await;
    let app = GranteeApp::start("granter", &ids, &g, &ada_sub).await;
    let (s, v) = app.set(&app.ada, GRAY, true).await;
    assert_ne!(s, StatusCode::OK, "{v}");
    let why = v.to_string();
    assert!(
        why.contains("peer `notes` refused `std.space.setGrantee`"),
        "{why}"
    );
    let (s, rows) = g
        .direct(
            &g.bob,
            false,
            GRAY,
            ordo_host::space_grantees::GRANTEES,
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{rows}");
    assert!(rows["rows"].as_array().unwrap().is_empty(), "{rows}");

    // A granter whose grant is not marked `as itself`: refused naming the
    // mark, though the grant names the op (owner, 2026-12-24, ask 13).
    let person_only = LISTED.replace("grant note_viewer as itself {", "grant note_viewer {");
    assert_ne!(person_only, LISTED, "the header was found");
    let g = ListGranter::start(
        "s_noline",
        &ids,
        &ada_sub,
        &person_only,
        SecurityLevel::Standard,
    )
    .await;
    let app = GranteeApp::start("noline", &ids, &g, &ada_sub).await;
    let (s, v) = app.set(&app.ada, ACME, true).await;
    assert_ne!(s, StatusCode::OK, "{v}");
    let why = v.to_string();
    assert!(why.contains("mark the grant `as itself`"), "{why}");
    assert!(g.listed(ACME).await.is_empty());
    assert!(!app.keeps_a_list().await);
}
