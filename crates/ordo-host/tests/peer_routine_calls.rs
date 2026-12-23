//! A routine in the grantee reads the granter through its door
//! (owner, 2026-12-22, `federation-service-calls-past-own-space` ask 8):
//! with nobody signed in, as the grantee itself, from the space the
//! routine runs in. Its call names no tenant; the granter's door finds the
//! tenant whose list lets that calling space in. 2 deployments over a real
//! identity service and Postgres.
//!
//! `notes` is the granter (`peer_support/list_granter.rs`): Ada owns its
//! tenants `spc_acme` and `spc_beta`. `stranger` is the grantee, with the
//! spaces `spc_x` and `spc_y`, and 2 routines that read `notes`: one on a
//! clock, one woken by a change, both `each` bodies.
//!
//! What it proves:
//!
//! - after acme let X in, a routine in X reads acme's rows, with nobody
//!   signed in, and the call is recorded at the granter in acme with
//!   calling space X;
//! - with no row, the routine does not reach acme: the granter answers
//!   `missing_space`, as it answers any call that names no space, and the
//!   grantee says why;
//! - a routine in Y does not reach acme;
//! - 2 tenants letting X in is refused by name and recorded
//!   `GranteeLetInBySeveral`;
//! - a row turned off stops it;
//! - a call for a person that names no space is unchanged: `missing_space`.
//!
//! A regression looks like a routine refused "this write path serves no
//! door reads", a routine reaching a tenant that let nobody in, or a
//! routine reading the granter's own space when it named none.
//!
//! Needs the conformance cluster. Its own databases, prefixed `ordo_peerc_`
//! and `ordo_peerg_`.

#![allow(dead_code, unused_imports)]

include!("peer_support/harness.rs");
include!("peer_support/list_granter.rs");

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
/// table as an external, and 2 routines that read it.
const READER: &str = r#"
peer notes {
  std.journal.list
}

external journals from notes.journal shared {
  id: text <- id
  title: text <- title
}

entity copied {
  title: text
}

entity pin {
  note -> journals
  title: text = ""
}

op addPin($note: id) =
  set pin { note: $note }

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

#[tokio::test(flavor = "multi_thread")]
async fn a_clock_routine_reads_the_tenant_that_let_its_space_in_and_no_other() {
    let ids = Ids::start("r_clock").await;
    let (ada, _) = ada_at_the_grantee(&ids, 81).await;
    let g = granter("r_clock", &ids, &ada).await;
    let reader = Reader::start("clock", &ids, &g).await;

    // No row: the routine does not reach acme, nor the granter's own space.
    let why = reader
        .run("copyDaily", X, &[])
        .await
        .expect_err("no tenant let X in");
    assert!(why.contains("missing_space"), "{why}");
    assert!(why.contains("calling space `spc_x`, and none has"), "{why}");
    assert!(reader.copied(X).is_empty());

    // Acme lets X in: the routine in X reads acme's rows, nobody signed in.
    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);
    records(&g.door());
    g.seen.lock().unwrap().clear();
    reader
        .run("copyDaily", X, &[])
        .await
        .expect("the run reads acme");
    assert_eq!(reader.copied(X), ["acme entry"]);
    // At the granter: the call ran in acme, as the grantee, from X.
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

    // A routine in Y does not reach acme.
    let why = reader
        .run("copyDaily", Y, &[])
        .await
        .expect_err("acme let in X, not Y");
    assert!(why.contains("calling space `spc_y`, and none has"), "{why}");
    assert!(reader.copied(Y).is_empty());

    // Beta lets X in too: refused by name, recorded.
    assert_eq!(g.ada_sets(BETA, X, true).await.0, StatusCode::OK);
    records(&g.door());
    let why = reader
        .run("copyDaily", X, &[])
        .await
        .expect_err("2 tenants let X in");
    assert!(
        why.contains("2 tenants here let in calling space `spc_x`"),
        "{why}"
    );
    assert!(
        records(&g.door()).contains(&(Some(RecordedDecision::GranteeLetInBySeveral), None)),
        "recorded"
    );
    assert_eq!(reader.copied(X), ["acme entry"], "nothing more was copied");

    // Beta's row turned off: acme again. Acme's turned off: nothing.
    assert_eq!(g.ada_sets(BETA, X, false).await.0, StatusCode::OK);
    reader.run("copyDaily", X, &[]).await.expect("acme again");
    assert_eq!(reader.copied(X), ["acme entry", "acme entry"]);
    assert_eq!(g.ada_sets(ACME, X, false).await.0, StatusCode::OK);
    let why = reader
        .run("copyDaily", X, &[])
        .await
        .expect_err("the row is off");
    assert!(why.contains("missing_space"), "{why}");
    assert_eq!(reader.copied(X), ["acme entry", "acme entry"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_routine_reads_the_let_in_tenant_through_a_ref() {
    let ids = Ids::start("r_change").await;
    let (ada, _) = ada_at_the_grantee(&ids, 82).await;
    let g = granter("r_change", &ids, &ada).await;
    let reader = Reader::start("change", &ids, &g).await;
    reader
        .pg
        .exec(&format!(
            "INSERT INTO pin (\"$space\", id, note, title) VALUES ('{X}', 'pin_1', 'jour_acme1', '')"
        ))
        .expect("a pin");
    let pins = format!("SELECT coalesce(nullif(title, ''), '-') FROM pin WHERE \"$space\" = '{X}'");

    // No row: the ref reaches nothing at the granter, and nothing is
    // written.
    let why = reader
        .run("namePin", X, &["pin_1"])
        .await
        .expect_err("no tenant let X in");
    assert!(why.contains("missing_space"), "{why}");
    assert_eq!(reader.titles(&pins), ["-"]);

    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);
    reader
        .run("namePin", X, &["pin_1"])
        .await
        .expect("the run reads acme through the ref");
    assert_eq!(reader.titles(&pins), ["acme entry"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_names_no_space_is_unchanged_for_a_person_and_with_no_row() {
    let ids = Ids::start("r_person").await;
    let (ada, ada_token) = ada_at_the_grantee(&ids, 83).await;
    let g = granter("r_person", &ids, &ada).await;
    let client = grantee_client(&ids, &g, DEFAULT_SPACE);
    let mut granter = client.granter("notes").unwrap();
    granter.space = String::new();

    // As itself from Y, which no tenant let in: `missing_space`, as before.
    let token = client
        .token_from(&granter.handle, Acting::AsItself, &[], Y)
        .await
        .unwrap();
    let e = client
        .call_with(&granter, &token, LIST, Method::Read, &json!({}))
        .await
        .expect_err("names no space");
    assert!(e.to_string().contains("missing_space"), "{e}");

    // For a person, from X, which acme let in: unchanged, `missing_space`.
    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);
    let token = client
        .token_from(
            &granter.handle,
            Acting::OnBehalf {
                id_token: &ada_token,
            },
            &[],
            X,
        )
        .await
        .unwrap();
    let e = client
        .call_with(&granter, &token, LIST, Method::Read, &json!({}))
        .await
        .expect_err("a person's call names its space");
    assert!(e.to_string().contains("missing_space"), "{e}");

    // As itself from X: acme's rows.
    let token = client
        .token_from(&granter.handle, Acting::AsItself, &[], X)
        .await
        .unwrap();
    let v = client
        .call_with(&granter, &token, LIST, Method::Read, &json!({}))
        .await
        .expect("acme answers");
    assert_eq!(v["rows"][0]["title"], "acme entry", "{v}");
    assert_eq!(v["rows"].as_array().unwrap().len(), 1, "{v}");
}
