//! A routine in the grantee reads the granter through its door (owner,
//! 2026-12-22, `federation-service-calls-past-own-space` asks 8 to 10):
//! with nobody signed in, as the grantee itself, from the space the
//! routine runs in. Which tenant it reads is an address the app provides:
//! an `each` row names it with `peer <name> at <field>`. A routine that
//! names none reads the peer's default space. Whether the tenant let the
//! calling space in is the granter's to decide (I3). 2 deployments over a
//! real identity service and Postgres.
//!
//! `notes` is the granter (`peer_support/list_granter.rs`): Ada owns its
//! tenants `spc_acme` and `spc_beta`. `stranger` is the grantee, with the
//! spaces `spc_x` and `spc_y`.
//!
//! What it proves:
//!
//! - an `each` routine in X whose rows name acme reads acme's rows after
//!   acme let X in, recorded at the granter in acme with calling space X;
//! - a row naming beta, which never let X in, is skipped on the granter's
//!   one answer (`GranteeNotLetIn`, `tenant_not_let_in`), and so is a
//!   tenant that does not exist; the run succeeds and nothing is written
//!   for them (owner, 2026-12-24);
//! - 2 rows naming 2 tenants that both let X in each read their own;
//! - a row whose field is null is skipped, and nothing is asked for it;
//! - a row turned off stops it, and its row is skipped;
//! - a routine that names no tenant reads the default space, even after a
//!   tenant let X in; the granter never picks a tenant;
//! - a call as itself that is not a routine's still may not name a space.
//!
//! - of 3 rows naming 3 tenants, the 1 whose tenant refuses is skipped and
//!   the 2 others served; the log names the count, the peer and the fix;
//!   with every tenant refusing, every row is skipped and the run succeeds;
//! - a granter that is down still fails the run, so it is tried again;
//! - a refusal of the call as written (the grant does not cover it as
//!   itself) still fails the run: every row would fail alike.
//!
//! A regression looks like a routine reaching a tenant that did not let it
//! in, a routine with no tenant named reading a tenant, a null row read in
//! the default space, or any call as itself naming a space.
//!
//! Needs the conformance cluster. Its own databases, prefixed `ordo_peerc_`
//! and `ordo_peerg_`.

#![allow(dead_code, unused_imports)]

include!("peer_support/harness.rs");
include!("peer_support/list_granter.rs");

use ordo_exec::peer_reads::{Fetch, PeerFetch};
use ordo_exec::triggers::Run;
use ordo_host::routines::{run_keys, RoutineRunner};
use ordo_secevent::RecordedDecision;

/// The granter's program: a table, read as itself, and the opt-in line.
const JOURNALS: &str = r#"
entity journal {
  title: text
}

grant note_viewer as itself {
  std.journal.list
  std.space.setGrantee
}
"#;

/// The grantee's program, after the conformance fixture: the granter's
/// table as an external, a routine whose rows name their tenant at the
/// granter, and 2 that name none.
const READER: &str = r#"
peer notes {
  std.journal.list
}

external journals from notes.journal shared {
  id: text <- id
  title: text <- title
}

entity account {
  tenant: text?
  entry -> journals
  title: text? = ""
}

entity copied {
  title: text
}

entity pin {
  note -> journals
  title: text = ""
}

routine nameAccounts {
  trigger every day 09:00Z
  run:
    account(title == "")[id, tenant, t: entry.title]
    each -> peer notes at tenant
      set account { id: id, title: t }
}

routine copyDaily {
  trigger every day 08:00Z
  run:
    journals[id, title]
    each ->
      set copied { title: title }
}

routine namePin {
  trigger when market.pin.created
  run:
    pin(title == "")[id, t: note.title]
    each ->
      set pin { id: id, title: t }
}
"#;

const LIST: &str = "std.journal.list";

/// A tenant that exists nowhere at the granter.
const NOWHERE: &str = "spc_nowhere";

/// The grantee: its routines' runner over its own database, its peer
/// `notes` at the granter's door.
struct Reader {
    runner: RoutineRunner,
    fixture: Arc<Fixture>,
    pool: Pool,
    pg: Pg,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl Reader {
    async fn start(name: &str, ids: &Ids, granter: &ListGranter) -> Reader {
        Reader::start_at(name, ids, &granter.address).await
    }

    /// [`Reader::start`] with the peer `notes` at `address`.
    async fn start_at(name: &str, ids: &Ids, address: &str) -> Reader {
        Reader::start_with(name, ids, address, ordo_exec::PoolLimits::from_env(), None).await
    }

    /// [`Reader::start_at`], with the client `fetch` in place of the real one.
    async fn start_with(
        name: &str,
        ids: &Ids,
        address: &str,
        limits: ordo_exec::PoolLimits,
        fetch: Option<Arc<dyn PeerFetch>>,
    ) -> Reader {
        let source = format!("{FIXTURE}\n{READER}");
        let mut f = Fixture::from_source(&source, SEED).expect("the grantee compiles");
        let vars: HashMap<String, String> = HashMap::from([
            ("ORDO_IDENTITY_URL".into(), ids.url.clone()),
            ("ORDO_IDENTITY_ORIGIN".into(), ids.issuer.clone()),
            ("ORDO_IDENTITY_DEPLOYMENT".into(), GRANTEE.into()),
            ("ORDO_AUTH_METHODS".into(), "passkey,ids".into()),
            ("ORDO_AUTH_IDS_KIND".into(), "oidc".into()),
            ("ORDO_AUTH_IDS_ISSUER".into(), ids.issuer.clone()),
            ("ORDO_PEER_NOTES_URL".into(), address.to_string()),
            ("ORDO_PEER_NOTES_SPACE".into(), DEFAULT_SPACE.into()),
        ]);
        let lookup = vars.clone();
        ordo_exec::peer::resolve_with(&mut f.schema, |k| lookup.get(k).cloned())
            .expect("the peer resolves");
        let f = Arc::new(f);
        let pg = Pg::scoped(&format!("ordo_peerg_routine_{name}"));
        f.reset(&pg).expect("seeded");
        let cfg = PoolConfig {
            db: pg.db.clone(),
            size: 4,
            ..PoolConfig::from_env()
        };
        let pool = Pool::connect_with(cfg, limits).await.expect("a pool");
        ordo_host::routines::ensure_tables(&pool)
            .await
            .expect("the skip table");
        for (space, member) in [(X, "mem_ada_x"), (Y, "mem_ada_y")] {
            ordo_host::provision::provision_space(
                &pool,
                f.keys.as_ref(),
                space,
                &ordo_host::provision::FoundingOwner {
                    member_id: member,
                    principal: "prn_ada",
                    display_name: "Ada",
                },
            )
            .await
            .expect("the space provisions");
        }
        let now: Arc<dyn Fn() -> u64 + Send + Sync> = {
            let clock = ids.clock.clone();
            Arc::new(move || clock.now())
        };
        let settings: ordo_host::peer_client::Settings =
            Arc::new(move |k: &str| vars.get(k).cloned());
        let client = Arc::new(PeerClient::new(
            key_of(GRANTEE),
            settings.clone(),
            now.clone(),
        ));
        let deployment = ordo_host::deploy::Deployment::pinned(
            "peer-routine-calls",
            f.clone(),
            ordo_exec::Executor {
                pool: pool.clone(),
                schema: f.schema.clone(),
                registry: f.registry.clone(),
                keys: f.keys.clone(),
                space: ordo_conformance::fixture_space(),
            },
        );
        let door =
            ordo_host::peer_reads::DoorReads::new(client, settings).with_directory(pool.clone());
        deployment.set_peer_reads(fetch.unwrap_or_else(|| Arc::new(door)));
        Reader {
            runner: RoutineRunner {
                spaces: ordo_host::spaces::Spaces::new(deployment),
                each_max: 500,
                mail: false,
                functions: Default::default(),
            },
            fixture: f,
            pool,
            pg,
            now,
        }
    }

    /// One run of `routine` in `space`, as the supervisor's worker makes
    /// it, for the rows `ids` a change wrote.
    async fn run(&self, routine: &str, space: &str, ids: &[&str]) -> Result<(), ordo_fault::Fail> {
        let active = self.runner.spaces.deployment().current().version.clone();
        let schema = &self.fixture.schema;
        let r = schema
            .routines
            .iter()
            .find(|r| r.name.name == routine)
            .expect("the routine is declared");
        let domain = schema.domain.clone().unwrap_or_default();
        // Each call is a run of its own: one key commits once.
        static RUNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let run = Run {
            space: ordo_commandlog::SpaceId(space.into()),
            run_key: format!("run_{routine}_{space}_{n}"),
            listener: run_keys(r, &domain, &active),
            attempts: 0,
            batch: "cg_test".into(),
            ids: ids.iter().map(|s| s.to_string()).collect(),
            events: Vec::new(),
        };
        let ran = self
            .runner
            .run(&run, &self.pool, &active, &*self.now, None)
            .await?;
        assert_eq!(ran, ordo_host::routines::Ran::Ended);
        Ok(())
    }

    /// An account in `space` whose entry is the granter's journal `entry`,
    /// at the tenant `tenant` (null for `None`).
    fn account(&self, space: &str, id: &str, tenant: Option<&str>, entry: &str) {
        let tenant = tenant.map_or("NULL".to_string(), |t| format!("'{t}'"));
        self.pg
            .exec(&format!(
                "INSERT INTO account (\"$space\", id, tenant, entry, title) \
                 VALUES ('{space}', '{id}', {tenant}, 'jour_{entry}', '')"
            ))
            .expect("an account");
    }

    /// Each account's title in `space`, `-` for none yet, by id.
    fn accounts(&self, space: &str) -> Vec<String> {
        self.titles(&format!(
            "SELECT id || '=' || coalesce(nullif(title, ''), '-') FROM account \
             WHERE \"$space\" = '{space}' ORDER BY id"
        ))
    }

    /// The titles copied in `space`.
    fn copied(&self, space: &str) -> Vec<String> {
        self.titles(&format!(
            "SELECT title FROM copied WHERE \"$space\" = '{space}' ORDER BY title"
        ))
    }

    fn titles(&self, sql: &str) -> Vec<String> {
        self.pg
            .query(sql)
            .expect("a query")
            .into_iter()
            .filter_map(|r| r.into_iter().next().flatten())
            .collect()
    }
}

/// The granter with a journal entry in its own space and each tenant.
async fn granter(name: &str, ids: &Ids, ada: &str) -> ListGranter {
    let g = ListGranter::start(name, ids, ada, JOURNALS, SecurityLevel::Standard).await;
    for (space, id, title) in [
        (DEFAULT_SPACE, "home1", "home entry"),
        (ACME, "acme1", "acme entry"),
        (BETA, "beta1", "beta entry"),
    ] {
        g.pg.exec(&format!(
            "INSERT INTO journal (\"$space\", id, title) VALUES ('{space}', '{id}', '{title}')"
        ))
        .expect("an entry");
    }
    g
}

/// The security record at the granter since the last read: (decision or
/// `None` for an admitted call, the calling space on the subject).
fn records(door: &IdentityAccess) -> Vec<(Option<RecordedDecision>, Option<String>)> {
    door.take_events()
        .into_iter()
        .flat_map(|e| {
            let from = e.subject.token().and_then(|t| t.from.clone());
            match e.kind {
                EventKind::Denied(ds) => ds.into_iter().map(|d| (Some(d), from.clone())).collect(),
                EventKind::Authenticated => vec![(None, from)],
                _ => Vec::new(),
            }
        })
        .collect()
}

/// The spaces the granter answered a call in since the last read.
fn answered_in(g: &ListGranter) -> Vec<String> {
    let mut seen = g.seen.lock().unwrap();
    let out = seen.iter().map(|(_, space, _)| space.clone()).collect();
    seen.clear();
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn each_row_names_its_tenant_and_the_granter_decides_from_its_list() {
    let ids = Ids::start("r_rows").await;
    let (ada, _) = ada_at_the_grantee(&ids, 81).await;
    let g = granter("r_rows", &ids, &ada).await;
    let reader = Reader::start("rows", &ids, &g).await;
    reader.account(X, "acc_a", Some(ACME), "acme1");

    // Acme has not let X in yet: the granter's one answer, so the row is
    // skipped and nothing is written; the run succeeds (owner, 2026-12-24).
    records(&g.door());
    reader
        .run("nameAccounts", X, &[])
        .await
        .expect("a row whose tenant refuses is skipped");
    assert!(
        records(&g.door())
            .contains(&(Some(RecordedDecision::GranteeNotLetIn), Some(X.to_string()))),
        "recorded at the granter"
    );
    assert_eq!(reader.accounts(X), ["acc_a=-"]);

    // Acme lets X in: the row reads acme's entry, nobody signed in.
    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);
    records(&g.door());
    answered_in(&g);
    reader
        .run("nameAccounts", X, &[])
        .await
        .expect("the run reads acme");
    assert_eq!(reader.accounts(X), ["acc_a=acme entry"]);
    let seen = g.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!((seen[0].0.as_str(), seen[0].1.as_str()), (LIST, ACME));
    assert_eq!(
        seen[0].2 .0.get("$caller"),
        Some(&json!("grantee:stranger")),
        "{seen:?}"
    );
    assert_eq!(
        seen[0].2 .0.get(ordo_api::PEER_FROM_PARAM),
        Some(&json!(X)),
        "{seen:?}"
    );
    assert_eq!(records(&g.door()), [(None, Some(X.to_string()))]);
    answered_in(&g);

    // A row naming beta, which never let X in, and one naming a tenant
    // that does not exist: the same answer each, skipped, nothing written.
    for (id, tenant) in [("acc_b", BETA), ("acc_n", NOWHERE)] {
        reader.account(X, id, Some(tenant), "beta1");
        reader
            .run("nameAccounts", X, &[])
            .await
            .expect("skipped, not failed");
        assert_eq!(
            reader.accounts(X),
            ["acc_a=acme entry".to_string(), format!("{id}=-")]
        );
        reader
            .pg
            .exec(&format!("DELETE FROM account WHERE id = '{id}'"))
            .expect("removed");
    }
    assert!(
        records(&g.door())
            .iter()
            .filter(|(d, _)| d.is_some())
            .all(|r| *r == (Some(RecordedDecision::GranteeNotLetIn), Some(X.to_string()))),
        "beta and a tenant that does not exist are recorded alike"
    );

    // Beta lets X in too: 2 rows naming 2 tenants each read their own.
    assert_eq!(g.ada_sets(BETA, X, true).await.0, StatusCode::OK);
    reader
        .pg
        .exec("UPDATE account SET title = ''")
        .expect("reset");
    reader.account(X, "acc_b", Some(BETA), "beta1");
    answered_in(&g);
    reader
        .run("nameAccounts", X, &[])
        .await
        .expect("both tenants answer");
    assert_eq!(reader.accounts(X), ["acc_a=acme entry", "acc_b=beta entry"]);
    let mut spaces = answered_in(&g);
    spaces.sort();
    assert_eq!(spaces, [ACME, BETA]);

    // A row whose field is null is skipped: never read in the default
    // space, and nothing is asked for it.
    reader.account(X, "acc_z", None, "home1");
    reader
        .run("nameAccounts", X, &[])
        .await
        .expect("nothing to write is not a failure");
    assert_eq!(
        reader.accounts(X),
        ["acc_a=acme entry", "acc_b=beta entry", "acc_z=-"]
    );
    assert!(
        answered_in(&g).is_empty(),
        "nothing was asked for the null row"
    );

    // Y never let in: its row naming acme is skipped.
    reader.account(Y, "acc_y", Some(ACME), "acme1");
    records(&g.door());
    reader
        .run("nameAccounts", Y, &[])
        .await
        .expect("acme let in X, not Y: skipped");
    assert_eq!(reader.accounts(Y), ["acc_y=-"]);
    assert_eq!(
        records(&g.door()),
        [(Some(RecordedDecision::GranteeNotLetIn), Some(Y.to_string()))]
    );

    // Acme's row turned off: refused again, and its row skipped.
    assert_eq!(g.ada_sets(ACME, X, false).await.0, StatusCode::OK);
    reader
        .pg
        .exec("UPDATE account SET title = '' WHERE id = 'acc_a'")
        .expect("reset");
    reader
        .run("nameAccounts", X, &[])
        .await
        .expect("the row is off: skipped");
    assert_eq!(
        reader.accounts(X),
        ["acc_a=-", "acc_b=beta entry", "acc_z=-"]
    );
}

/// Each row sees only rows read in the tenant it named: 2 tenants hold
/// the same key with different values, and a key only one of them holds
/// is never joined onto a row naming the other.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_joins_only_the_rows_of_the_tenant_it_named() {
    let ids = Ids::start("r_join").await;
    let (ada, _) = ada_at_the_grantee(&ids, 84).await;
    let g = granter("r_join", &ids, &ada).await;
    for (space, id, title) in [
        (ACME, "same1", "acme same"),
        (BETA, "same1", "beta same"),
        (ACME, "only1", "acme only"),
    ] {
        g.pg.exec(&format!(
            "INSERT INTO journal (\"$space\", id, title) VALUES ('{space}', '{id}', '{title}')"
        ))
        .expect("an entry");
    }
    let reader = Reader::start("join", &ids, &g).await;
    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);
    assert_eq!(g.ada_sets(BETA, X, true).await.0, StatusCode::OK);
    reader.account(X, "acc_a", Some(ACME), "same1");
    reader.account(X, "acc_b", Some(BETA), "same1");
    reader.account(X, "acc_c", Some(BETA), "only1");
    reader
        .run("nameAccounts", X, &[])
        .await
        .expect("both tenants answer");
    assert_eq!(
        reader.accounts(X),
        ["acc_a=acme same", "acc_b=beta same", "acc_c=-"],
        "each row has its own tenant's value, and none from another tenant"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_routine_that_names_no_tenant_reads_the_default_space() {
    let ids = Ids::start("r_default").await;
    let (ada, _) = ada_at_the_grantee(&ids, 82).await;
    let g = granter("r_default", &ids, &ada).await;
    let reader = Reader::start("default", &ids, &g).await;
    // A tenant let X in: the granter still never picks it for a call that
    // names none.
    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);
    answered_in(&g);

    reader
        .run("copyDaily", X, &[])
        .await
        .expect("the default space answers");
    assert_eq!(reader.copied(X), ["home entry"]);
    assert_eq!(answered_in(&g), [DEFAULT_SPACE]);

    // Through a ref, woken by a change: the default space too.
    reader
        .pg
        .exec(&format!(
            "INSERT INTO pin (\"$space\", id, note, title) VALUES ('{X}', 'pin_1', 'jour_home1', '')"
        ))
        .expect("a pin");
    reader
        .run("namePin", X, &["pin_1"])
        .await
        .expect("the run reads the default space through the ref");
    assert_eq!(
        reader.titles(&format!("SELECT title FROM pin WHERE \"$space\" = '{X}'")),
        ["home entry"]
    );
    assert_eq!(answered_in(&g), [DEFAULT_SPACE]);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_routines_row_names_a_space_for_a_call_as_itself() {
    let ids = Ids::start("r_only").await;
    let (ada, _) = ada_at_the_grantee(&ids, 83).await;
    let g = granter("r_only", &ids, &ada).await;
    let reader = Reader::start("only", &ids, &g).await;
    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);
    let reads = reader
        .runner
        .spaces
        .deployment()
        .peer_reads()
        .expect("the grantee reads peers")
        .clone();
    let fetch = |routine: bool| Fetch {
        peer: "notes".into(),
        op: LIST.into(),
        conds: Vec::new(),
        pick: vec!["id".into(), "title".into()],
        sort: Vec::new(),
        limit: None,
        whole: true,
        space: Some(ACME.into()),
        from_space: X.into(),
        routine,
    };

    // Not a routine's: a call as itself naming acme is refused here, and
    // the granter is not asked.
    answered_in(&g);
    let e = reads
        .fetch(&reader.pool, None, &[], &fetch(false))
        .await
        .expect_err("a call as itself names no space");
    assert!(e.message.contains("nobody is signed in"), "{}", e.message);
    assert!(answered_in(&g).is_empty());

    // A routine's: the granter decides, and acme let X in.
    let rows = reads
        .fetch(&reader.pool, None, &[], &fetch(true))
        .await
        .expect("acme let X in");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["title"], "acme entry");
    assert_eq!(answered_in(&g), [ACME]);
}

/// Set in the child run of [`one_tenant_of_3_refusing_skips_its_row_and_serves_the_rest`],
/// which reads the run's log from the child's stderr.
const SKIPS_CHILD: &str = "ORDO_TEST_ROUTINE_SKIPS_CHILD";

/// The owner's ruling of 2026-12-24: a row whose tenant refuses the call is
/// skipped and logged, and the other rows are served. Gray, Bob's, never
/// let X in. The log is the runner's stderr, read from a child run of this
/// test.
#[tokio::test(flavor = "multi_thread")]
async fn one_tenant_of_3_refusing_skips_its_row_and_serves_the_rest() {
    if std::env::var_os(SKIPS_CHILD).is_none() {
        let out = std::process::Command::new(std::env::current_exe().expect("this test binary"))
            .args([
                "--exact",
                "one_tenant_of_3_refusing_skips_its_row_and_serves_the_rest",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(SKIPS_CHILD, "1")
            .output()
            .expect("the child run");
        let said = String::from_utf8_lossy(&out.stderr);
        let told = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{told}\n{said}");
        assert!(told.contains("1 passed"), "{told}");
        assert!(
            said.contains(
                "routine nameAccounts: skipped 1 rows in tenant spc_x: the 1 tenants they name at \
                 peer `notes` refused the call. A row whose tenant refuses is skipped; the other \
                 rows are served."
            ),
            "{said}"
        );
        assert!(said.contains("tenant `spc_gray` at peer `notes`"), "{said}");
        assert!(
            said.contains("Fix: an owner of that tenant lets `spc_x` in"),
            "{said}"
        );
        assert!(
            said.contains(
                "routine nameAccounts: skipped 3 rows in tenant spc_x: the 3 tenants they name at \
                 peer `notes` refused the call"
            ),
            "{said}"
        );
        return;
    }
    let ids = Ids::start("r_skip").await;
    let (ada, _) = ada_at_the_grantee(&ids, 85).await;
    let g = granter("r_skip", &ids, &ada).await;
    g.pg.exec(&format!(
        "INSERT INTO journal (\"$space\", id, title) VALUES ('{GRAY}', 'gray1', 'gray entry')"
    ))
    .expect("an entry");
    let reader = Reader::start("skip", &ids, &g).await;
    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);
    assert_eq!(g.ada_sets(BETA, X, true).await.0, StatusCode::OK);
    reader.account(X, "acc_a", Some(ACME), "acme1");
    reader.account(X, "acc_b", Some(BETA), "beta1");
    reader.account(X, "acc_g", Some(GRAY), "gray1");
    records(&g.door());
    reader
        .run("nameAccounts", X, &[])
        .await
        .expect("1 tenant refusing does not fail the run");
    assert_eq!(
        reader.accounts(X),
        ["acc_a=acme entry", "acc_b=beta entry", "acc_g=-"]
    );
    // Recorded durably: the peer, the count and the reason.
    let first = ordo_host::routines::skips(&reader.pool, X).await.unwrap();
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0].peer, "notes");
    assert_eq!(first[0].routine, "nameAccounts");
    assert_eq!(first[0].count, 1);
    assert!(first[0].reason.contains("spc_gray"), "{:?}", first[0]);
    assert!(
        records(&g.door())
            .contains(&(Some(RecordedDecision::GranteeNotLetIn), Some(X.to_string()))),
        "gray's refusal is recorded at the granter"
    );

    // Every tenant refusing: every row is skipped, nothing is written, and
    // the run still succeeds.
    assert_eq!(g.ada_sets(ACME, X, false).await.0, StatusCode::OK);
    assert_eq!(g.ada_sets(BETA, X, false).await.0, StatusCode::OK);
    reader
        .pg
        .exec("UPDATE account SET title = ''")
        .expect("reset");
    reader
        .run("nameAccounts", X, &[])
        .await
        .expect("all refusing still succeeds");
    assert_eq!(reader.accounts(X), ["acc_a=-", "acc_b=-", "acc_g=-"]);
    // The repeat folds into the same entry: still 1, the count up by 3,
    // so the table is bounded by routines times peers, not by runs.
    let folded = ordo_host::routines::skips(&reader.pool, X).await.unwrap();
    assert_eq!(folded.len(), 1, "{folded:?}");
    assert_eq!(folded[0].count, 4);
    assert!(folded[0].at >= first[0].at);
}

/// A granter that does not answer is not a tenant refusing: the run fails
/// as `peer_unavailable`, so the worker tries it again, and nothing is
/// written.
#[tokio::test(flavor = "multi_thread")]
async fn a_granter_that_is_down_still_fails_the_run() {
    let ids = Ids::start("r_down").await;
    // The grantee is set up at the identity service as in every test here.
    ada_at_the_grantee(&ids, 87).await;
    // An address nobody listens on.
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        format!("http://{}", l.local_addr().expect("its address"))
    };
    let reader = Reader::start_at("down", &ids, &closed).await;
    reader.account(X, "acc_a", Some(ACME), "acme1");
    let why = reader
        .run("nameAccounts", X, &[])
        .await
        .expect_err("a granter that is down fails the run")
        .to_string();
    assert!(why.contains("peer_unavailable"), "{why}");
    assert_eq!(reader.accounts(X), ["acc_a=-"]);
}

/// **A full pool under a run is busy** (AGENTS.md rule 9): a run whose
/// routine the tenant's version does not declare is recorded as skipped,
/// and when that record finds the pool full the run fails with its store's
/// class kept, busy, so the worker tries it again and logs it as busy.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_pool_under_a_run_is_busy() {
    let ids = Ids::start("r_busy").await;
    ada_at_the_grantee(&ids, 88).await;
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        format!("http://{}", l.local_addr().expect("its address"))
    };
    let reader = Reader::start_at("busy", &ids, &closed).await;
    let full = Pool::connect(PoolConfig {
        db: reader.pg.db.clone(),
        size: 1,
        acquire_timeout: std::time::Duration::from_millis(200),
        ..PoolConfig::from_env()
    })
    .await
    .expect("a pool");
    let held = full.begin().await.expect("the one connection");
    let active = reader.runner.spaces.deployment().current().version.clone();
    let run = Run {
        space: ordo_commandlog::SpaceId(X.into()),
        run_key: "run_undeclared".into(),
        listener: format!("undeclared@{active}"),
        attempts: 0,
        batch: "cg_test".into(),
        ids: Vec::new(),
        events: Vec::new(),
    };
    let e = reader
        .runner
        .run(&run, &full, &active, &*reader.now, None)
        .await
        .expect_err("no connection to record the skip on");
    assert_eq!(e.store_class(), Some(ordo_fault::FaultClass::Busy), "{e}");
    drop(held);
}

/// The granter's program with the list granted for people only: a call as
/// itself is refused whichever tenant it names.
const LIST_NOT_AS_ITSELF: &str = r#"
entity journal {
  title: text
}

grant note_viewer as itself {
  std.space.setGrantee
}

grant note_people {
  std.journal.list
}
"#;

/// A refusal of the call as written is not a tenant refusing: every row
/// would be refused alike, so the run fails, naming the fix, even when the
/// tenant let the calling space in.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_of_the_whole_call_still_fails_the_run() {
    let ids = Ids::start("r_whole").await;
    let (ada, _) = ada_at_the_grantee(&ids, 86).await;
    let g = ListGranter::start(
        "r_whole",
        &ids,
        &ada,
        LIST_NOT_AS_ITSELF,
        SecurityLevel::Standard,
    )
    .await;
    let reader = Reader::start("whole", &ids, &g).await;
    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);
    reader.account(X, "acc_a", Some(ACME), "acme1");
    reader.account(X, "acc_b", Some(BETA), "acme1");
    let why = reader
        .run("nameAccounts", X, &[])
        .await
        .expect_err("the grant does not cover the call as itself")
        .to_string();
    assert!(why.contains("peer_refused"), "{why}");
    assert!(why.contains("access_denied"), "{why}");
    assert!(!why.contains("tenant_not_let_in"), "{why}");
    assert_eq!(reader.accounts(X), ["acc_a=-", "acc_b=-"]);
}

/// A granter that answers each call after 3 s.
struct Slow(Arc<std::sync::atomic::AtomicUsize>);

#[async_trait::async_trait]
impl PeerFetch for Slow {
    async fn fetch(
        &self,
        _: &Pool,
        _: Option<&str>,
        _: &[String],
        _: &Fetch,
    ) -> Result<Vec<serde_json::Map<String, Value>>, ordo_exec::peer_reads::PeerReadFail> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        Ok(Vec::new())
    }
    fn batch_keys(&self) -> usize {
        100
    }
}

/// A routine on its last try holds up its tenant while it asks a slow peer in
/// 4 tenants, 3 s each. At its limit of 1 s the call it is in is left and no
/// other is made. It held the tenant until the last had answered.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_at_its_limit_leaves_the_peer_it_is_asking() {
    let ids = Ids::start("r_limit").await;
    let limits = ordo_exec::PoolLimits {
        write_retries: 0,
        write_alone_max: std::time::Duration::from_secs(1),
        ..Default::default()
    };
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let slow = Some(Arc::new(Slow(calls.clone())) as Arc<dyn PeerFetch>);
    let reader = Reader::start_with("limit", &ids, "http://127.0.0.1:9", limits, slow).await;
    for n in 0..4 {
        reader.account(X, &format!("a{n}"), Some(&format!("spc_{n}")), "e");
    }
    let began = std::time::Instant::now();
    let why = reader.run("nameAccounts", X, &[]).await;
    let took = began.elapsed();
    let why = why.expect_err("it gave way").to_string();
    assert!(why.contains("ORDO_WRITE_ALONE_MAX_SECS"), "{why}");
    assert!(took < std::time::Duration::from_millis(2500), "{took:?}");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}
