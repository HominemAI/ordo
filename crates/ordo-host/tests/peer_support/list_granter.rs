// The granter `notes` with a tenant's list of calling spaces let in, behind
// the served door (`SwappableAccess`), shared by `peer_grantees.rs` (I2) and
// `peer_door_check.rs` (I3). Included after `harness.rs`.
//
// Ada owns the tenants `spc_acme` and `spc_beta` and is a manager of the own
// space; Bob owns `spc_gray`. The grantee is `stranger` (the harness gives it
// a key), tied to `grant note_viewer`.

use ordo_host::presence::PresencePolicy;
use ordo_host::runtime::SwappableAccess;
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

/// What every op call reached the executor with: (op, space, params).
type Seen = Arc<std::sync::Mutex<Vec<(String, String, BoundParams)>>>;

/// The executor, recording what each call brought: the door's `$chain`
/// and `$peerFrom` among it.
struct Recording {
    inner: Arc<dyn OpExecutor>,
    seen: Seen,
}

impl OpExecutor for Recording {
    fn execute<'a>(
        &'a self,
        op: &'a ordo_api::OpSpec,
        space: &'a str,
        bound: BoundParams,
        refine: Option<ordo_api::Refinement>,
        page: Option<ordo_api::PageCursor>,
        lease: Option<ordo_api::ReplayLease>,
    ) -> futures::future::BoxFuture<'a, Result<ordo_api::ExecOutcome, ordo_api::ExecError>> {
        self.execute_sized(op, space, bound, refine, page, lease, None)
    }

    fn execute_sized<'a>(
        &'a self,
        op: &'a ordo_api::OpSpec,
        space: &'a str,
        bound: BoundParams,
        refine: Option<ordo_api::Refinement>,
        page: Option<ordo_api::PageCursor>,
        lease: Option<ordo_api::ReplayLease>,
        page_rows: Option<usize>,
    ) -> futures::future::BoxFuture<'a, Result<ordo_api::ExecOutcome, ordo_api::ExecError>> {
        self.seen
            .lock()
            .unwrap()
            .push((op.name.clone(), space.to_string(), bound.clone()));
        self.inner
            .execute_sized(op, space, bound, refine, page, lease, page_rows)
    }

    fn held(&self, op: &ordo_api::OpSpec, space: &str) -> Option<ordo_api::ExecError> {
        self.inner.held(op, space)
    }
}

struct ListGranter {
    address: String,
    app: axum::Router,
    stream: Arc<ordo_secevent::Recorder>,
    /// The pause register the platform ops' gate reads.
    spaces: Arc<ordo_host::spaces::Spaces>,
    pool: Pool,
    ada: String,
    bob: String,
    /// The served door.
    access: Arc<SwappableAccess>,
    /// The door for other deployments on this replica.
    peer: Arc<PeerDoor>,
    seen: Seen,
    /// What a second replica is built from.
    fixture: Arc<Fixture>,
    pg: Pg,
    policy: PresencePolicy,
    reauth: Vec<String>,
    vars: HashMap<String, String>,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
    ids_url: String,
    ids_issuer: String,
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
        Self::start_under(
            name,
            ids,
            ada,
            program,
            PresencePolicy::standard().with_level(level),
            Vec::new(),
        )
        .await
    }

    /// The same, its door's engine asking a reauth for each of `reauth`
    /// as it asks one for a platform op `ORDO_STEP_UP_REQUIRED_OPS` names.
    /// That setting names platform ops only, and none is reachable as the
    /// grantee itself in a tenant today; this stands in for one that is.
    async fn start_asking(
        name: &str,
        ids: &Ids,
        ada: &str,
        program: &str,
        reauth: &[&str],
    ) -> Self {
        let reauth: Vec<String> = reauth.iter().map(|s| s.to_string()).collect();
        Self::start_under(name, ids, ada, program, PresencePolicy::standard(), reauth).await
    }

    /// The same, under `policy`.
    async fn start_under(
        name: &str,
        ids: &Ids,
        ada: &str,
        program: &str,
        policy: PresencePolicy,
        reauth: Vec<String>,
    ) -> Self {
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
        let mut vars = granter_vars(ids);
        vars.insert("ORDO_GRANTEE_NOTE_VIEWER_CLIENT".into(), GRANTEE.into());
        let stream = Arc::new(ordo_secevent::Recorder::default());
        let parts = Replica {
            fixture: &f,
            pg: &pg,
            pool: &pool,
            policy: &policy,
            reauth: &reauth,
            vars: &vars,
            now: &now,
            ids_url: &ids.url,
            ids_issuer: &ids.issuer,
        }
        .serve(Some(auth), stream.clone())
        .await;
        ListGranter {
            address: parts.address,
            app: parts.app,
            stream,
            spaces: parts.spaces,
            pool,
            ada: ada_here,
            bob: bob_here,
            access: parts.access,
            peer: parts.peer,
            seen: parts.seen,
            fixture: f,
            pg,
            policy,
            reauth,
            vars,
            now,
            ids_url: ids.url.clone(),
            ids_issuer: ids.issuer.clone(),
        }
    }

    /// A second replica of the same deployment: its own door and its own
    /// set of calling spaces let in, over the same database. Nobody signs in
    /// at it; it serves calls as the grantee itself.
    async fn replica(&self) -> Served {
        Replica {
            fixture: &self.fixture,
            pg: &self.pg,
            pool: &self.pool,
            policy: &self.policy,
            reauth: &self.reauth,
            vars: &self.vars,
            now: &self.now,
            ids_url: &self.ids_url,
            ids_issuer: &self.ids_issuer,
        }
        .serve(None, Arc::new(ordo_secevent::Recorder::default()))
        .await
    }

    /// The door serving now.
    fn door(&self) -> Arc<IdentityAccess> {
        self.access.current()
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

/// One replica's door, served on a loopback socket.
struct Served {
    address: String,
    app: axum::Router,
    spaces: Arc<ordo_host::spaces::Spaces>,
    access: Arc<SwappableAccess>,
    peer: Arc<PeerDoor>,
    seen: Seen,
}

/// What one replica of the granter is built over.
struct Replica<'a> {
    fixture: &'a Arc<Fixture>,
    pg: &'a Pg,
    pool: &'a Pool,
    policy: &'a PresencePolicy,
    reauth: &'a [String],
    vars: &'a HashMap<String, String>,
    now: &'a Arc<dyn Fn() -> u64 + Send + Sync>,
    ids_url: &'a str,
    ids_issuer: &'a str,
}

impl Replica<'_> {
    /// The door, the platform ops and the router of one replica. Its set
    /// of calling spaces let in is read from the database before it serves.
    async fn serve(
        self,
        auth: Option<Arc<AuthState>>,
        stream: Arc<ordo_secevent::Recorder>,
    ) -> Served {
        let f = self.fixture.clone();
        let pool = self.pool.clone();
        let now = self.now.clone();
        let keys = Arc::new(IdentityKeys::new(
            IdentitySettings {
                url: ordo_host::identity_keys::service_url(self.ids_url, false).unwrap(),
                issuer: self.ids_issuer.to_string(),
                audience: ordo_identity::deployment_token::audience("notes"),
            },
            IdentityKeyStore::memory(),
            now.clone(),
        ));
        keys.boot().await.expect("the service's keys");
        let vars = self.vars.clone();
        let peer = Arc::new(PeerDoor::new(
            keys.clone(),
            auth,
            Some(pool.clone()),
            Arc::new(move |k: &str| vars.get(k).cloned()),
            now.clone(),
        ));
        assert!(peer.settings().is_ok(), "{:?}", peer.settings());
        // The door's engine under the policy, over the members as they are.
        let rows = self.pg.query(ordo_host::MEMBERS_SQL).expect("members");
        let mut engine =
            ordo_host::engine_from_members_under(&f, &rows, self.policy).expect("an engine");
        for op in self.reauth {
            engine.require_step_up(op);
        }
        let access = Arc::new(SwappableAccess::new(
            IdentityAccess::new(
                engine,
                TokenKey::from_secret(SECRET),
                Box::new(now0),
                Arc::new(Metrics::new()),
            )
            .with_console_home(DEFAULT_SPACE)
            .with_identity_keys(keys)
            .with_peer(peer.clone()),
        ));

        let peer_ops = PeerOps::new(pool.clone(), DEFAULT_SPACE, now.clone());
        let _ = peer_ops.door.set(peer.clone());
        let registry = Arc::new(PgGrantRegistry::new(pool.clone()));
        registry.ensure_table().await.expect("platform table");
        let grantees = ordo_host::space_grantees::SpaceGrantees::new(pool.clone())
            .with_stream(stream)
            .with_let_in(peer.let_in());
        grantees.ensure_table().await.expect("$spacegrantees");
        // As a replica reads it at boot and with every access rebuild.
        peer.reload_let_in().await;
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
                // The same members the door holds: `callersOf` reads them.
                Arc::new(
                    ordo_host::engine_from_members_under(&f, &rows, self.policy)
                        .expect("an engine"),
                ),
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
        let seen: Seen = Default::default();
        let executor: Arc<dyn OpExecutor> = Arc::new(Recording {
            inner: Arc::new(PlatformExecutor::new(
                Arc::new(FixtureExecutor {
                    spaces: ordo_host::spaces::Spaces::new(deployment.clone()),
                    pg: self.pg.clone(),
                    page_size: 50,
                }),
                ops,
            )),
            seen: seen.clone(),
        });
        let state = ApiState {
            registry: deployment.handle(),
            executor,
            access: access.clone(),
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
        Served {
            address: format!("http://{addr}"),
            app,
            spaces,
            access,
            peer,
            seen,
        }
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

/// The grantee's client, its calls made in `space` at the granter at
/// `address`.
fn grantee_client_at(ids: &Ids, address: &str, space: &str) -> Arc<PeerClient> {
    let vars: HashMap<String, String> = HashMap::from([
        ("ORDO_IDENTITY_URL".into(), ids.url.clone()),
        ("ORDO_IDENTITY_ORIGIN".into(), ids.issuer.clone()),
        ("ORDO_IDENTITY_DEPLOYMENT".into(), GRANTEE.into()),
        ("ORDO_PEER_NOTES_URL".into(), address.to_string()),
        ("ORDO_PEER_NOTES_SPACE".into(), space.into()),
    ]);
    let clock = ids.clock.clone();
    Arc::new(PeerClient::new(
        key_of(GRANTEE),
        Arc::new(move |k: &str| vars.get(k).cloned()),
        Arc::new(move || clock.now()),
    ))
}

/// The grantee's client, its calls made in `space` at `notes`.
fn grantee_client(ids: &Ids, granter: &ListGranter, space: &str) -> Arc<PeerClient> {
    grantee_client_at(ids, &granter.address, space)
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
