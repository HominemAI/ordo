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
//! - a row naming beta, which never let X in, is refused with the
//!   granter's one answer (`GranteeNotLetIn`), and so is a tenant that does
//!   not exist; nothing is written;
//! - 2 rows naming 2 tenants that both let X in each read their own;
//! - a row whose field is null is skipped, and nothing is asked for it;
//! - a row turned off stops it;
//! - a routine that names no tenant reads the default space, even after a
//!   tenant let X in; the granter never picks a tenant;
//! - a call as itself that is not a routine's still may not name a space.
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
        let source = format!("{FIXTURE}\n{READER}");
        let mut f = Fixture::from_source(&source, SEED).expect("the grantee compiles");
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
        let lookup = vars.clone();
        ordo_exec::peer::resolve_with(&mut f.schema, |k| lookup.get(k).cloned())
            .expect("the peer resolves");
        let f = Arc::new(f);
        let pg = Pg::scoped(&format!("ordo_peerg_routine_{name}"));
        f.reset(&pg).expect("seeded");
        let pool = Pool::connect(PoolConfig {
            db: pg.db.clone(),
            size: 4,
            ..PoolConfig::from_env()
        })
        .await
        .expect("a pool");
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
        deployment.set_peer_reads(Arc::new(
            ordo_host::peer_reads::DoorReads::new(client, settings).with_directory(pool.clone()),
        ));
        Reader {
            runner: RoutineRunner {
                spaces: ordo_host::spaces::Spaces::new(deployment),
                each_max: 500,
                mail: false,
            },
            fixture: f,
            pool,
            pg,
            now,
        }
    }

    /// One run of `routine` in `space`, as the supervisor's worker makes
    /// it, for the rows `ids` a change wrote.
    async fn run(&self, routine: &str, space: &str, ids: &[&str]) -> Result<(), String> {
        let active = self.runner.spaces.deployment().current().version.clone();
        let schema = &self.fixture.schema;
        let r = schema
            .routines
            .iter()
            .find(|r| r.name.name == routine)
            .expect("the routine is declared");
        let domain = schema.domain.clone().unwrap_or_default();
        let run = Run {
            space: ordo_commandlog::SpaceId(space.into()),
            run_key: format!("run_{routine}_{space}"),
            listener: run_keys(r, &domain, &active),
            attempts: 0,
            batch: "cg_test".into(),
            ids: ids.iter().map(|s| s.to_string()).collect(),
            events: Vec::new(),
        };
        self.runner.run(&run, &self.pool, &active, &*self.now).await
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

    // Acme has not let X in yet: the granter's one answer, nothing written.
    records(&g.door());
    let why = reader
        .run("nameAccounts", X, &[])
        .await
        .expect_err("acme has not let X in");
    assert!(why.contains("access_denied"), "{why}");
    assert!(
        why.contains("tenant `spc_acme` at peer `notes`, named by its row"),
        "{why}"
    );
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
    // that does not exist: the same answer each, nothing written.
    for (id, tenant) in [("acc_b", BETA), ("acc_n", NOWHERE)] {
        reader.account(X, id, Some(tenant), "beta1");
        let why = reader
            .run("nameAccounts", X, &[])
            .await
            .expect_err("not let in");
        assert!(why.contains("access_denied"), "{why}");
        assert!(
            why.contains(&format!("tenant `{tenant}` at peer `notes`")),
            "{why}"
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

    // Y never let in: its row naming acme is refused.
    reader.account(Y, "acc_y", Some(ACME), "acme1");
    let why = reader
        .run("nameAccounts", Y, &[])
        .await
        .expect_err("acme let in X, not Y");
    assert!(why.contains("calling space `spc_y`"), "{why}");
    assert_eq!(reader.accounts(Y), ["acc_y=-"]);

    // Acme's row turned off: refused again.
    assert_eq!(g.ada_sets(ACME, X, false).await.0, StatusCode::OK);
    reader
        .pg
        .exec("UPDATE account SET title = '' WHERE id = 'acc_a'")
        .expect("reset");
    let why = reader
        .run("nameAccounts", X, &[])
        .await
        .expect_err("the row is off");
    assert!(why.contains("tenant `spc_acme`"), "{why}");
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
