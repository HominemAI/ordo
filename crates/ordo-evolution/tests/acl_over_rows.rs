//! **`acl` on an entity that has rows** (`plan-schema-evolution.md` A6;
//! owner rulings `forward-gaps` ask 4 and
//! `evolution-the-4-schema-changes-still` ask 1), against real Postgres:
//!
//! - each row's creator, read from the tenant's own command log, holds the
//!   access a create grants; a row whose creating entry names no person, or
//!   a person who is no longer a member, stays with the tenant's owners and
//!   is listed, with nobody named;
//! - `ordo apply` refuses such a change over rows, naming the stored plan;
//! - rows the version before writes during the move get their grant before
//!   the tenant serves the new version;
//! - a log that does not verify stops its own tenant and no other;
//! - a revert takes back what the step granted and nothing a person did,
//!   and a grant a person took away does not come back.
//!
//! A regression looks like a row nobody can open after the step, a person
//! who left holding access, a name in a receipt, or a revoked grant that
//! returns.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use ordo_commandlog::{
    Actor, Command, CommandGroup, CommandId, CommandKind, CorrelationId, SpaceId, Timestamp, Value,
};
use ordo_conformance::Pg;
use ordo_evolution::dual_writes::{self, MoveContext};
use ordo_evolution::evolve;
use ordo_evolution::schema_apply::{self as sa, Choices, Program};
use ordo_evolution::versions::{MovePhase, Versions};
use ordo_exec::{CommandLogTx, Pool, PoolConfig};

const OWNER: &str = "deployment-owner:ada";
const WEEK: u64 = 7 * 86_400;

fn notes(version: &str, header: &str, acl: &str) -> String {
    let root = header.split(' ').next().unwrap_or(header);
    format!(
        "domain notes @ {version}\n\nentity {header} {{\n  title: text\n{acl}}}\n\n\
         op all unbounded =\n  {root}[id]\n\n\
         op add($title: text) =\n  set {root} {{ title: $title }}\n\n\
         op remove($id: id) =\n  del {root}(id == $id)\n"
    )
}

const ACL: &str = "  acl (read, write, admin)\n";

async fn empty(stem: &str) -> (Pg, Pool) {
    let pg = Pg::scoped(stem);
    pg.exec("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .expect("reset");
    let pool = Pool::connect(PoolConfig {
        db: pg.db.clone(),
        size: 4,
        ..PoolConfig::from_env()
    })
    .await
    .expect("a pool");
    (pg, pool)
}

async fn store(pool: &Pool, source: &str) -> Program {
    let p = Program::compile(source).expect("compiles");
    Versions::on(pool).ensure().await.expect("registry");
    ordo_exec::registry::store(
        pool,
        &ordo_exec::registry::Artifact {
            version: p.version.clone(),
            artifact: ordo_plan::artifact::to_bytes(&p.doc),
            source: p.source.clone(),
            ddl: p.ddl.clone(),
            applied_at: Timestamp(0),
            actor: "dev:ada".into(),
        },
    )
    .await
    .expect("stored");
    p
}

fn one(pg: &Pg, sql: &str) -> String {
    pg.query(sql)
        .expect("query")
        .first()
        .and_then(|r| r.first().cloned().flatten())
        .unwrap_or_default()
}

/// The deployment's own database with `acme` and `beta` on `x`, and `y`
/// stored. In each: Ada (owner), Bob (editor), Guest (no role).
async fn deployment(stem: &str, x: &str, y: &str) -> (Pg, Pool) {
    let (pg, pool) = empty(stem).await;
    ordo_evolution::tenants::ensure_table(&pool)
        .await
        .expect("$spaces");
    for t in ["acme", "beta"] {
        assert!(
            ordo_evolution::tenants::reserve(&pool, t, t, "dev:ada", 10, None)
                .await
                .expect("reserved")
        );
        ordo_evolution::tenants::activate(&pool, t, 11)
            .await
            .expect("active");
    }
    let first = store(&pool, x).await;
    store(&pool, y).await;
    let (_, created) = sa::apply(&pool, &first, OWNER, "test").await;
    assert!(
        matches!(created, Ok(sa::Applied::Created(_))),
        "{created:?}"
    );
    pool.rows(ordo_exec::commandlog::COMMANDLOG_DDL)
        .await
        .expect("$commandlog");
    for t in ["acme", "beta"] {
        Versions::on(&pool)
            .pin(t, "1.0.0", OWNER, 12)
            .await
            .expect("on 1.0.0");
        for (id, role) in [
            ("mem_ada", "'owner'"),
            ("mem_bob", "'editor'"),
            ("mem_guest", "NULL"),
        ] {
            pg.exec(&format!(
                "INSERT INTO members (\"$space\", id, rev, principal, \"displayName\", kind, \
                 \"memberCount\", role, status, joined) VALUES ('{t}', '{id}', 1, 'p_{id}', \
                 '{id}', 'principal', 1, {role}, 'active', '2024-03-01')"
            ))
            .expect("a member");
        }
    }
    (pg, pool)
}

/// A real write node serving `source` for `space`.
struct Node {
    exec: ordo_exec::Executor,
    fixture: std::sync::Arc<ordo_conformance::Fixture>,
    log: std::sync::Arc<std::sync::Mutex<ordo_conformance::WriteLog>>,
}

async fn node(db: &str, source: &str, space: &str) -> Node {
    let f = ordo_conformance::Fixture::from_source(source, "")
        .expect("compiles")
        .in_space(space);
    let pool = Pool::connect(PoolConfig {
        db: db.to_string(),
        size: 3,
        ..PoolConfig::from_env()
    })
    .await
    .expect("a pool");
    static NODES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NODES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Node {
        exec: ordo_exec::Executor {
            pool,
            schema: f.schema.clone(),
            registry: f.registry.clone(),
            keys: f.keys.clone(),
            space: ordo_crypto::SpaceId(space.to_string()),
        },
        fixture: std::sync::Arc::new(f),
        log: std::sync::Arc::new(std::sync::Mutex::new(ordo_conformance::WriteLog::serving(
            format!("{space}{n}_"),
            std::sync::Arc::new(|| 1),
        ))),
    }
}

impl Node {
    async fn write(&self, caller: &str, call: &str) {
        self.exec
            .write_chained(
                self.fixture.clone(),
                self.log.clone(),
                call.to_string(),
                caller.into(),
                None,
            )
            .await
            .map(|_| ())
            .unwrap_or_else(|e| panic!("{caller} {call}: {e}"));
    }

    async fn add(&self, caller: &str, title: &str) {
        self.write(caller, &format!(r#"add($title: "{title}")"#))
            .await
    }
}

/// A row and the entry that made it, as `actor` under `correlation`.
async fn made(pool: &Pool, table: &str, space: &str, id: &str, actor: Actor, correlation: &str) {
    let tx = pool.begin().await.expect("begin");
    tx.rows(&format!(
        "INSERT INTO \"{table}\" (\"$space\", id, rev, title) VALUES ('{space}', '{id}', 1, '{id}')"
    ))
    .await
    .expect("a row");
    logged(
        &tx,
        table,
        space,
        id,
        actor,
        correlation,
        CommandKind::Create,
    )
    .await;
    tx.commit().await.expect("commit");
}

async fn logged(
    tx: &ordo_exec::TxConn,
    table: &str,
    space: &str,
    id: &str,
    actor: Actor,
    correlation: &str,
    kind: CommandKind,
) {
    let img: ordo_commandlog::Image = [
        ("id".to_string(), Value::Id(id.into())),
        ("rev".to_string(), Value::Int(1)),
        ("title".to_string(), Value::Text(id.into())),
    ]
    .into_iter()
    .collect();
    let deleted = kind == CommandKind::Delete;
    tx.append_group(&CommandGroup {
        correlation: CorrelationId(correlation.into()),
        actor,
        owner_administration: false,
        restored_unverified: false,
        restore: None,
        backfill: None,
        commands: vec![Command {
            id: CommandId(format!("{correlation}-0")),
            space: SpaceId(space.into()),
            entity: table.into(),
            row_id: id.into(),
            kind,
            before: deleted.then(|| img.clone()),
            after: (!deleted).then_some(img),
            at: Timestamp(1),
        }],
    })
    .await
    .expect("logged");
}

fn chunks(budget: Option<u32>) -> evolve::StepContext {
    evolve::StepContext {
        settings: ordo_evolution::backfill::BackfillSettings {
            chunk_rows: 2,
            budget,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// `title:member:level` of every access row in `space`, by title.
fn grants(pg: &Pg, space: &str) -> String {
    one(
        pg,
        &format!(
            "SELECT string_agg(n.title || ':' || a.member || ':' || a.level, ' ' \
             ORDER BY n.title, a.member) FROM \"noteAccess\" a JOIN note n \
             ON n.\"$space\" = a.\"$space\" AND n.id = a.note WHERE a.\"$space\" = '{space}'"
        ),
    )
}

/// `title:class` of every row the step left to the owners.
fn owners_only(pg: &Pg, space: &str) -> String {
    one(
        pg,
        &format!(
            "SELECT string_agg(n.title || ':' || f.class, ' ' ORDER BY n.title) \
             FROM \"$backfill_failures\" f JOIN note n \
             ON n.\"$space\" = f.space AND n.id = f.row_id WHERE f.space = '{space}'"
        ),
    )
}

async fn plan_of(pool: &Pool, from: &str, to: &str) -> evolve::StoredPlan {
    evolve::evolve(pool, from, to, &Choices::default(), None, OWNER, 1)
        .await
        .expect("stores")
        .plan
}

/// **`ordo apply` does not make this change over rows.** Before, it made
/// the access table and gave nobody anything, saying nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_apply_refuses_acl_over_rows() {
    let (x, y) = (notes("1.0.0", "note", ""), notes("1.1.0", "note", ACL));
    let (pg, pool) = deployment("ordo_acl_apply", &x, &y).await;
    let next = Program::compile(&y).expect("compiles");
    node(&pg.db, &x, "acme").await.add("mem_bob", "one").await;
    let (_, done) = sa::apply(&pool, &next, OWNER, "test").await;
    let Err(sa::ApplyRefusal::NotApplied(t)) = done else {
        panic!("the change landed with no grants: {done:?}")
    };
    assert_eq!(t.refused.len(), 1, "{t:?}");
    assert_eq!(t.refused[0].class, "acl_needs_stored_plan");
    assert_eq!(
        t.refused[0].why,
        "`note` gains `acl`, and it holds 1 row(s) that would have no access row, so only the \
         tenant's owners could reach them. A stored plan gives each row to the person who made \
         it, read from the tenant's command log, which `ordo apply` does not do. Store the \
         version with `ordo apply --no-activate`, then run the step with `ordo evolve --from \
         <version> --to <version> --run`"
    );
    // With no rows there is nobody to give anything to.
    pg.exec("DELETE FROM note").expect("no rows");
    let (_, done) = sa::apply(&pool, &next, OWNER, "test").await;
    assert!(matches!(done, Ok(sa::Applied::Additive { .. })), "{done:?}");
}

/// The whole life of a move, on the database two tenants share.
#[tokio::test(flavor = "multi_thread")]
async fn each_row_goes_to_who_made_it_while_both_versions_write() {
    let (x, y) = (notes("1.0.0", "note", ""), notes("1.1.0", "note", ACL));
    let (pg, pool) = deployment("ordo_acl_move", &x, &y).await;
    let acme_x = node(&pg.db, &x, "acme").await;
    acme_x.add("mem_ada", "ada").await;
    acme_x.add("mem_bob", "bob").await;
    acme_x.add("mem_guest", "guest").await;
    let person = |m: &str| Actor::User(m.into());
    let agent = Actor::AgentOnBehalfOf {
        agent: "helper".into(),
        user: "mem_bob".into(),
    };
    for (id, actor, correlation) in [
        ("agent", agent, "cg_a1"),
        ("gone", person("mem_gone"), "cg_a2"),
        ("import", person("mem_bob"), "cg_import_1"),
        ("routine", Actor::Routine("nightly".into()), "cg_a3"),
        ("system", Actor::System("restore".into()), "cg_a4"),
    ] {
        made(&pool, "note", "acme", id, actor, correlation).await;
    }
    made(&pool, "note", "acme", "a0", person("mem_bob"), "cg_a0").await;
    // Deleted by Ada, put back by her undo: still Bob's.
    made(&pool, "note", "acme", "undone", person("mem_bob"), "cg_a5").await;
    let tx = pool.begin().await.expect("begin");
    let ada = || person("mem_ada");
    logged(
        &tx,
        "note",
        "acme",
        "undone",
        ada(),
        "cg_a6",
        CommandKind::Delete,
    )
    .await;
    logged(
        &tx,
        "note",
        "acme",
        "undone",
        ada(),
        "rev-cg_a6",
        CommandKind::Create,
    )
    .await;
    tx.commit().await.expect("commit");
    // No entry names it: the log is pruned below its creation.
    pg.exec("INSERT INTO note (\"$space\", id, rev, title) VALUES ('acme', 'pruned', 1, 'pruned')")
        .expect("a row");
    node(&pg.db, &x, "beta").await.add("mem_bob", "beta").await;

    let plan = plan_of(&pool, "1.0.0", "1.1.0").await;
    let shared = ordo_exec::route::SinglePool::new(pool.clone());
    let cx = MoveContext {
        control: &pool,
        pools: &shared,
        spaces: None,
    };
    let m = dual_writes::run(&cx, "acme", &plan, &chunks(Some(1)), WEEK, OWNER)
        .await
        .expect("the copy starts");
    assert_eq!(m.phase, MovePhase::Backfilling, "{m:?}");
    // Half given out, the database is not at 1.1.0 for a plain apply.
    let next = Program::compile(&y).expect("compiles");
    let (_, done) = sa::apply(&pool, &next, OWNER, "test").await;
    let Err(sa::ApplyRefusal::NotApplied(t)) = done else {
        panic!("half the rows given out read as all: {done:?}")
    };
    assert_eq!(t.refused[0].class, "acl_needs_stored_plan");
    // The version before writes meanwhile, and deletes a row that holds its
    // access row already.
    assert!(grants(&pg, "acme").starts_with("a0:mem_bob:admin"));
    acme_x.write("mem_ada", r#"remove($id: "a0")"#).await;
    acme_x.add("mem_bob", "late").await;
    let m = dual_writes::run(&cx, "acme", &plan, &chunks(None), WEEK, OWNER)
        .await
        .expect("acme moves");
    assert_eq!(m.phase, MovePhase::Soaking, "{m:?}");
    let first = "ada:mem_ada:admin agent:mem_bob:admin bob:mem_bob:admin late:mem_bob:admin \
                 undone:mem_bob:admin";
    assert_eq!(grants(&pg, "acme"), first);
    assert_eq!(
        owners_only(&pg, "acme"),
        "gone:not_a_member guest:not_a_member import:no_person pruned:not_in_log \
         routine:no_person system:no_person"
    );
    assert_eq!(grants(&pg, "beta"), "", "beta has not moved");
    // The receipt counts and lists the rows, and names nobody.
    let receipt = serde_json::to_string(&m.backfills).expect("json");
    let last = m.backfills.last().expect("a report");
    assert_eq!(last["progress"]["access"]["granted"], 5, "{last}");
    assert_eq!(last["progress"]["access"]["ownersOnly"], 6, "{last}");
    assert_eq!(last["progress"]["access"]["byReason"]["no_person"], 3);
    assert_eq!(
        last["progress"]["access"]["rows"].as_array().map(Vec::len),
        Some(6)
    );
    let reasons = one(
        &pg,
        "SELECT string_agg(reason, ' ') FROM \"$backfill_failures\"",
    );
    for named in ["mem_", "nightly", "helper"] {
        assert!(!receipt.contains(named), "{named} in {receipt}");
        assert!(!reasons.contains(named), "{named} in {reasons}");
    }
    // Each grant is on the tenant's log, by the system and the plan.
    let group = last_grants(&pool, "acme").await;
    assert_eq!(
        group.actor.to_string(),
        format!("system:backfill:{}", plan.digest)
    );
    assert!(group
        .commands
        .iter()
        .all(|c| c.entity == "noteAccess" && c.kind == CommandKind::Create));

    // The soak. Bob's own create grants him; an owner takes Bob off "bob"
    // and lowers him on "late".
    let acme_y = node(&pg.db, &y, "acme").await;
    acme_y.add("mem_bob", "new").await;
    let access = |title: &str| {
        one(
            &pg,
            &format!(
                "SELECT a.id FROM \"noteAccess\" a JOIN note n ON n.id = a.note \
                 WHERE n.title = '{title}'"
            ),
        )
    };
    let taken = access("bob");
    let row = one(&pg, "SELECT id FROM note WHERE title = 'bob'");
    let tx = pool.begin().await.expect("begin");
    tx.rows(&format!("DELETE FROM \"noteAccess\" WHERE id = '{taken}'"))
        .await
        .expect("taken away");
    tx.append_group(&revoked("acme", &taken, &row))
        .await
        .expect("logged");
    tx.commit().await.expect("commit");
    pg.exec(&format!(
        "UPDATE \"noteAccess\" SET level = 'read', rev = 2 WHERE id = '{}'",
        access("late")
    ))
    .expect("lowered");

    // The revert takes back what the step granted and nobody touched.
    dual_writes::revert(&cx, "acme", OWNER)
        .await
        .expect("reverts");
    assert_eq!(grants(&pg, "acme"), "late:mem_bob:read new:mem_bob:admin");
    let group = last_grants(&pool, "acme").await;
    assert!(group.commands.iter().all(|c| c.kind == CommandKind::Delete));

    // Forward again: Ada has left, and "bob" was taken from him before.
    acme_x.add("mem_ada", "later").await;
    pg.exec("UPDATE members SET role = NULL, status = 'left' WHERE id = 'mem_ada'")
        .expect("ada leaves");
    let m = dual_writes::run(&cx, "acme", &plan, &chunks(None), WEEK, OWNER)
        .await
        .expect("acme moves again");
    assert_eq!(m.phase, MovePhase::Soaking, "{m:?}");
    assert_eq!(
        grants(&pg, "acme"),
        "agent:mem_bob:admin late:mem_bob:read new:mem_bob:admin undone:mem_bob:admin"
    );
    assert_eq!(
        owners_only(&pg, "acme"),
        "ada:not_a_member bob:taken_away gone:not_a_member guest:not_a_member import:no_person \
         later:not_a_member pruned:not_in_log routine:no_person system:no_person"
    );

    // 1.1.0 is not active for beta until its own rows are given out.
    let program = Program::compile(&y).expect("compiles");
    let state = sa::state_of(
        &pool,
        &pool,
        "1.1.0",
        Some(&["beta".to_string()]),
        &program.schema,
    )
    .await
    .expect("read");
    assert!(
        !matches!(state, sa::SchemaState::Matches { .. }),
        "{state:?}"
    );
    let own = dual_writes::run(&cx, "beta", &plan, &chunks(None), WEEK, OWNER)
        .await
        .expect("beta moves");
    assert_eq!(own.phase, MovePhase::Soaking);
    assert!(
        grants(&pg, "beta").contains("beta:mem_"),
        "{}",
        grants(&pg, "beta")
    );
    // A space no move of this step walks keeps the soaks open, by name.
    pg.exec("INSERT INTO note (\"$space\", id, rev, title) VALUES ('ghost', 'g', 1, 'g')")
        .expect("a row");
    let err = dual_writes::close(&cx, "acme", OWNER)
        .await
        .expect_err("ghost's row was given to nobody");
    assert_eq!(err.class(), "function_fill_rows_left", "{err}");
    pg.exec("DELETE FROM note WHERE \"$space\" = 'ghost'")
        .expect("gone");
    dual_writes::close(&cx, "acme", OWNER)
        .await
        .expect("closes");
    // A row still takes its access row with it: the version before may
    // serve again after a rollback, and knows of none.
    assert_eq!(
        one(
            &pg,
            "SELECT confdeltype::text FROM pg_constraint WHERE conname = 'noteAccess$note$fk'"
        ),
        "c"
    );
    assert_eq!(
        one(
            &pg,
            "SELECT is_nullable FROM information_schema.columns WHERE table_name = 'noteAccess' \
             AND column_name = 'level'"
        ),
        "NO"
    );
}

/// The newest group of `space`'s log that touches the access rows.
async fn last_grants(pool: &Pool, space: &str) -> CommandGroup {
    let log = ordo_exec::commandlog::PgStore::new(pool.clone(), tokio::runtime::Handle::current());
    log.try_entries(&SpaceId(space.into()), 0, 1000)
        .await
        .expect("the log")
        .into_iter()
        .map(|e| e.group)
        .rfind(|g| g.commands.iter().any(|c| c.entity == "noteAccess"))
        .expect("a grant on the log")
}

/// An owner's removal of access row `id`, Bob's on note `row`.
fn revoked(space: &str, id: &str, row: &str) -> CommandGroup {
    let before: ordo_commandlog::Image = [
        ("id".to_string(), Value::Id(id.into())),
        ("rev".to_string(), Value::Int(1)),
        ("note".to_string(), Value::Id(row.into())),
        ("member".to_string(), Value::Id("mem_bob".into())),
        ("level".to_string(), Value::Text("admin".into())),
    ]
    .into_iter()
    .collect();
    CommandGroup {
        correlation: CorrelationId("cg_revoke".into()),
        actor: Actor::User("mem_ada".into()),
        owner_administration: true,
        restored_unverified: false,
        restore: None,
        backfill: None,
        commands: vec![Command {
            id: CommandId("cg_revoke-0".into()),
            space: SpaceId(space.into()),
            entity: "noteAccess".into(),
            row_id: id.into(),
            kind: CommandKind::Delete,
            before: Some(before),
            after: None,
            at: Timestamp(2),
        }],
    }
}

/// **Two tenants, one of which does not pass**: the pre-check says what
/// each tenant's rows get, in counts, and a log that does not verify stops
/// that tenant alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_log_that_does_not_verify_stops_its_own_tenant() {
    let (x, y) = (notes("1.0.0", "note", ""), notes("1.1.0", "note", ACL));
    let (pg, pool) = deployment("ordo_acl_log", &x, &y).await;
    for t in ["acme", "beta"] {
        let n = node(&pg.db, &x, t).await;
        n.add("mem_bob", "one").await;
        n.add("mem_guest", "two").await;
    }
    let plan = plan_of(&pool, "1.0.0", "1.1.0").await;
    let shared = ordo_exec::route::SinglePool::new(pool.clone());
    let asked = ordo_evolution::precheck::precheck(&pool, &shared, &plan)
        .await
        .expect("asked");
    assert!(asked.issues.is_empty(), "{:?}", asked.issues);
    assert_eq!(
        asked.preview[0].rows,
        [
            "space `acme`: 2 `note` row(s), 1 to the person who made them, 1 to the tenant's \
             owners only (1 made by someone who is not a member)",
            "space `beta`: 2 `note` row(s), 1 to the person who made them, 1 to the tenant's \
             owners only (1 made by someone who is not a member)",
            ordo_evolution::creator_grants::MAKERS_REGAIN,
        ]
    );
    let said = serde_json::to_string(&asked.to_json()).expect("json");
    assert!(!said.contains("mem_"), "{said}");

    pg.exec(
        "UPDATE \"$commandlog\" SET hash = decode(repeat('00', 32), 'hex') \
         WHERE space = 'beta' AND idx = 0",
    )
    .expect("an altered entry");
    let asked = ordo_evolution::precheck::precheck(&pool, &shared, &plan)
        .await
        .expect("asked");
    assert_eq!(asked.issues.len(), 1, "{:?}", asked.issues);
    assert_eq!(asked.issues[0].code, "A6");
    assert_eq!(asked.issues[0].lines.len(), 1);
    assert!(
        asked.issues[0].lines[0].starts_with("space `beta`: content hash mismatch at index 0"),
        "{:?}",
        asked.issues
    );

    let cx = MoveContext {
        control: &pool,
        pools: &shared,
        spaces: None,
    };
    let err = dual_writes::run(&cx, "beta", &plan, &chunks(None), WEEK, OWNER)
        .await
        .expect_err("beta's log does not verify");
    assert_eq!(err.class(), "creator_log_unread", "{err}");
    let pin = Versions::on(&pool).pin_of("beta").await.expect("read");
    assert_eq!(pin.and_then(|p| p.version).as_deref(), Some("1.0.0"));
    let m = dual_writes::run(&cx, "acme", &plan, &chunks(None), WEEK, OWNER)
        .await
        .expect("acme moves");
    assert_eq!(m.phase, MovePhase::Soaking);
    assert_eq!(grants(&pg, "acme"), "one:mem_bob:admin");
    // A rollback with no way to the tenants' databases leaves the take-back
    // to its turns, which have one.
    let back = ordo_evolution::every_tenant::revert_soaks_from(&pool, None, None, "1.0.0", OWNER)
        .await
        .expect("named");
    assert_eq!(back.back, Vec::<String>::new());
    assert_eq!(back.by_function, ["acme"]);
}

/// **A row keeps its creator through a rename**: made as a `memo`, renamed
/// `note` with its rows, given `acl` in the version after.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_renamed_since_goes_to_who_made_it() {
    let (x, y) = (
        notes("1.0.0", "memo", ""),
        notes("1.1.0", "note (prev: memo)", ""),
    );
    let (pg, pool) = deployment("ordo_acl_rename", &x, &y).await;
    store(&pool, &notes("1.2.0", "note", ACL)).await;
    node(&pg.db, &x, "acme").await.add("mem_bob", "old").await;
    let shared = ordo_exec::route::SinglePool::new(pool.clone());
    let cx = MoveContext {
        control: &pool,
        pools: &shared,
        spaces: None,
    };
    let rename = plan_of(&pool, "1.0.0", "1.1.0").await;
    for t in ["acme", "beta"] {
        dual_writes::run(&cx, t, &rename, &chunks(None), WEEK, OWNER)
            .await
            .expect("renamed");
    }
    dual_writes::close(&cx, "acme", OWNER)
        .await
        .expect("closes");
    let acl = plan_of(&pool, "1.1.0", "1.2.0").await;
    let m = dual_writes::run(&cx, "acme", &acl, &chunks(None), WEEK, OWNER)
        .await
        .expect("acl lands");
    assert_eq!(m.phase, MovePhase::Soaking, "{m:?}");
    assert_eq!(grants(&pg, "acme"), "old:mem_bob:admin");
}

/// **A row split off another keeps its creator**: the log holds only the
/// whole's creation, and the part takes `acl` in the version after.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_split_off_goes_to_who_made_the_whole() {
    let whole = "domain people @ 1.0.0\n\n\
         entity person {\n  title: text\n  street: text?\n}\n\n\
         op all unbounded =\n  person[id]\n\n\
         op add($title: text) =\n  set person { title: $title }\n";
    let parts = |version: &str, prev: &str, acl: &str| {
        format!(
            "domain people @ {version}\n\nentity person {{\n  title: text\n}}\n\n\
             entity address ({prev}) {{\n  person -> person owned unique\n  street: text?\n\
             {acl}}}\n\nop all unbounded =\n  person[id]\n\n\
             op homes unbounded =\n  address[id]\n"
        )
    };
    let (pg, pool) = deployment(
        "ordo_acl_split",
        whole,
        &parts("1.1.0", "key: adr, prev: person", ""),
    )
    .await;
    store(&pool, &parts("1.2.0", "key: adr", ACL)).await;
    node(&pg.db, whole, "acme")
        .await
        .add("mem_bob", "one")
        .await;
    let shared = ordo_exec::route::SinglePool::new(pool.clone());
    let cx = MoveContext {
        control: &pool,
        pools: &shared,
        spaces: None,
    };
    let mut choices = Choices::default();
    choices.parse_correspond("address.person").expect("a rule");
    let split = evolve::evolve(&pool, "1.0.0", "1.1.0", &choices, None, OWNER, 1)
        .await
        .expect("stores")
        .plan;
    for t in ["acme", "beta"] {
        dual_writes::run(&cx, t, &split, &chunks(None), WEEK, OWNER)
            .await
            .expect("split");
    }
    dual_writes::close(&cx, "acme", OWNER)
        .await
        .expect("closes");
    let acl = plan_of(&pool, "1.1.0", "1.2.0").await;
    dual_writes::run(&cx, "acme", &acl, &chunks(None), WEEK, OWNER)
        .await
        .expect("acl lands");
    assert_eq!(
        one(
            &pg,
            "SELECT string_agg(member || ':' || level, ' ') FROM \"addressAccess\""
        ),
        "mem_bob:admin"
    );
}

/// **On a tenant's own database** the step runs whole, and a run stopped
/// at its budget goes on from where it stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_of_its_own_is_given_out_in_one_step() {
    let (x, y) = (notes("1.0.0", "note", ""), notes("1.1.0", "note", ACL));
    let (pg, pool) = deployment("ordo_acl_own", &x, &y).await;
    for t in ["acme", "beta"] {
        let n = node(&pg.db, &x, t).await;
        for title in ["one", "three", "two"] {
            n.add("mem_bob", title).await;
        }
    }
    let (_reg_pg, registry) = empty("ordo_acl_own_reg").await;
    for source in [&x, &y] {
        store(&registry, source).await;
    }
    let plan = plan_of(&registry, "1.0.0", "1.1.0").await;
    for run in 0..2 {
        let out = evolve::run_step_with(
            &registry,
            &pool,
            "db",
            &plan,
            OWNER,
            &chunks((run == 0).then_some(1)),
        )
        .await;
        assert!(out.is_ok(), "run {run}: {out:?}");
    }
    for t in ["acme", "beta"] {
        assert_eq!(
            grants(&pg, t),
            "one:mem_bob:admin three:mem_bob:admin two:mem_bob:admin"
        );
    }
    let program = Program::compile(&y).expect("compiles");
    let state = sa::state_of(&pool, &pool, "1.1.0", None, &program.schema)
        .await
        .expect("read");
    assert!(
        matches!(state, sa::SchemaState::Matches { .. }),
        "{state:?}"
    );
}

/// **Between a direct run and the activation the version before serves**:
/// what it writes then is given out as the pin moves, and it still deletes
/// a row that was. So is what it writes after a rollback, when the
/// deployment goes forward again.
#[tokio::test(flavor = "multi_thread")]
async fn rows_written_before_an_activation_are_given_out_at_it() {
    let (x, y) = (notes("1.0.0", "note", ""), notes("1.1.0", "note", ACL));
    let (pg, pool) = deployment("ordo_acl_active", &x, &y).await;
    let v = Versions::on(&pool);
    v.activate("1.0.0", OWNER, Timestamp(13))
        .await
        .expect("active");
    let acme_x = node(&pg.db, &x, "acme").await;
    acme_x.add("mem_bob", "one").await;
    acme_x.add("mem_bob", "two").await;
    let plan = plan_of(&pool, "1.0.0", "1.1.0").await;
    evolve::run_step_with(&pool, &pool, "default", &plan, OWNER, &chunks(None))
        .await
        .expect("the step runs");
    let id = |title: &str| one(&pg, &format!("SELECT id FROM note WHERE title = '{title}'"));
    acme_x.add("mem_ada", "between").await;
    acme_x.add("mem_guest", "guest").await;
    acme_x
        .write("mem_ada", &format!(r#"remove($id: "{}")"#, id("two")))
        .await;
    v.activate("1.1.0", OWNER, Timestamp(14))
        .await
        .expect("active");
    assert_eq!(
        grants(&pg, "acme"),
        "between:mem_ada:admin one:mem_bob:admin"
    );
    assert_eq!(owners_only(&pg, "acme"), "guest:not_a_member");

    v.activate("1.0.0", OWNER, Timestamp(15))
        .await
        .expect("rolled back");
    let acme_x = node(&pg.db, &x, "acme").await;
    acme_x.add("mem_bob", "after").await;
    acme_x
        .write("mem_ada", &format!(r#"remove($id: "{}")"#, id("one")))
        .await;
    v.activate("1.1.0", OWNER, Timestamp(16))
        .await
        .expect("forward again");
    assert_eq!(
        grants(&pg, "acme"),
        "after:mem_bob:admin between:mem_ada:admin"
    );
}

// ── the security review of the step (2026-12-29) ────────────────────────

/// `tenant`'s own database, attached in `registry`, holding `x`'s tables
/// and 3 people, as a tenant's database is made in production.
async fn own_database(registry: &Pool, stem: &str, tenant: &str, x: &str) -> (Pg, Pool) {
    let (pg, pool) = empty(stem).await;
    let first = Program::compile(x).expect("compiles");
    let (_, made) = sa::apply(&pool, &first, OWNER, "test").await;
    made.expect("the tenant's tables");
    pool.rows(ordo_exec::commandlog::COMMANDLOG_DDL)
        .await
        .expect("$commandlog");
    for (id, role) in [
        ("mem_ada", "'owner'"),
        ("mem_bob", "'editor'"),
        ("mem_guest", "NULL"),
    ] {
        pg.exec(&format!(
            "INSERT INTO members (\"$space\", id, rev, principal, \"displayName\", kind, \
             \"memberCount\", role, status, joined) VALUES ('{tenant}', '{id}', 1, 'p_{id}', \
             '{id}', 'principal', 1, {role}, 'active', '2024-03-01')"
        ))
        .expect("a member");
    }
    ordo_exec::spacedb::ensure_table(registry).await.unwrap();
    let c = pool.config();
    registry
        .rows(&format!(
            "INSERT INTO \"$spacedb\" (\"$space\", \"host\", \"port\", \"db\", \"user\", \
             \"credential\", \"custody\", \"attached_at\", \"attached_by\") \
             VALUES ('{tenant}', '{}', {}, '{}', 'u', 'none', 'own-perimeter', 1, 'dev:ada')",
            c.host, c.port, c.db
        ))
        .await
        .expect("attached");
    (pg, pool)
}

fn id_of(pg: &Pg, title: &str) -> String {
    one(pg, &format!("SELECT id FROM note WHERE title = '{title}'"))
}

/// Delete Bob's access to row `title`, logged as `actor`'s act.
async fn taken_by(pg: &Pg, pool: &Pool, title: &str, actor: Actor) {
    let row = id_of(pg, title);
    let id = one(
        pg,
        &format!("SELECT id FROM \"noteAccess\" WHERE note = '{row}'"),
    );
    assert!(!id.is_empty(), "{title} has an access row");
    let mut group = revoked("acme", &id, &row);
    group.correlation = CorrelationId(format!("cg_taken_{title}"));
    group.actor = actor;
    let tx = pool.begin().await.expect("begin");
    tx.rows(&format!("DELETE FROM \"noteAccess\" WHERE id = '{id}'"))
        .await
        .expect("taken away");
    tx.append_group(&group).await.expect("logged");
    tx.commit().await.expect("commit");
}

/// **Access anyone took away does not come back**, whoever or whatever took
/// it: a person, a routine, a function a trigger woke, or an op that gave
/// the access row to somebody else. A rollback and a second activation walk
/// the rows again. A regression gives Bob the top level back.
#[tokio::test(flavor = "multi_thread")]
async fn access_taken_away_by_anything_stays_away() {
    let (x, y) = (notes("1.0.0", "note", ""), notes("1.1.0", "note", ACL));
    let y =
        format!("{y}\nop hand($id: id, $to: id) =\n  set noteAccess {{ id: $id, member: $to }}\n");
    let (_reg, registry) = deployment("ordo_acl_taken_reg", &x, &y).await;
    let (pg, pool) = own_database(&registry, "ordo_acl_taken", "acme", &x).await;
    let titles = ["function", "handed", "kept", "person", "routine"];
    let acme_x = node(&pg.db, &x, "acme").await;
    for t in titles {
        acme_x.add("mem_bob", t).await;
    }
    let plan = plan_of(&registry, "1.0.0", "1.1.0").await;
    evolve::run_step_with(&registry, &pool, "acme", &plan, OWNER, &chunks(None))
        .await
        .expect("the step runs");
    let one_pool = ordo_exec::route::SinglePool::new(pool.clone());
    let v = Versions::on(&registry).reaching(&one_pool);
    v.pin("acme", "1.1.0", OWNER, 20).await.expect("on 1.1.0");
    for (title, actor) in [
        ("person", Actor::User("mem_ada".into())),
        ("routine", Actor::Routine("tidy".into())),
        ("function", Actor::Function("tidy@1.1.0".into())),
    ] {
        taken_by(&pg, &pool, title, actor).await;
    }
    let handed = one(
        &pg,
        &format!(
            "SELECT id FROM \"noteAccess\" WHERE note = '{}'",
            id_of(&pg, "handed")
        ),
    );
    node(&pg.db, &y, "acme")
        .await
        .write(
            "mem_ada",
            &format!(r#"hand($id: "{handed}", $to: "mem_ada")"#),
        )
        .await;
    assert_eq!(
        grants(&pg, "acme"),
        "handed:mem_ada:admin kept:mem_bob:admin"
    );
    v.pin("acme", "1.0.0", OWNER, 21).await.expect("back");
    v.pin("acme", "1.1.0", OWNER, 22).await.expect("forward");
    assert_eq!(
        grants(&pg, "acme"),
        "handed:mem_ada:admin kept:mem_bob:admin"
    );
    assert_eq!(
        owners_only(&pg, "acme"),
        "function:taken_away handed:taken_away person:taken_away routine:taken_away"
    );
}

/// **A log that does not verify stops its own tenant and no other**, as a
/// deployment has them: each tenant in a database of its own. The version
/// is activated, one tenant arrives, and the other's move says why it stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_broken_log_stops_neither_the_activation_nor_another_tenant() {
    let (x, y) = (notes("1.0.0", "note", ""), notes("1.1.0", "note", ACL));
    let (_reg, registry) = deployment("ordo_acl_alone_reg", &x, &y).await;
    let plan = plan_of(&registry, "1.0.0", "1.1.0").await;
    Versions::on(&registry)
        .activate("1.0.0", OWNER, Timestamp(13))
        .await
        .expect("1.0.0 is active");
    let mut own = Vec::new();
    for t in ["acme", "beta"] {
        let (pg, pool) = own_database(&registry, &format!("ordo_acl_alone_{t}"), t, &x).await;
        evolve::run_step_with(&registry, &pool, t, &plan, OWNER, &chunks(None))
            .await
            .expect("the step runs");
        node(&pg.db, &x, t).await.add("mem_bob", "one").await;
        own.push((t, pg, pool));
    }
    own[1]
        .1
        .exec("UPDATE \"$commandlog\" SET hash = decode(repeat('00', 32), 'hex') WHERE idx = 0")
        .expect("an altered entry");
    let mut ready = ordo_evolution::versions::MovePlan::default();
    ready.ready.extend(["acme".to_string(), "beta".to_string()]);
    let v = Versions::on(&registry);
    v.activate_with("1.1.0", OWNER, Timestamp(20), &ready)
        .await
        .expect("a tenant's log does not stop the activation");
    for (t, _, pool) in &own {
        let reach = ordo_exec::route::SinglePool::new(pool.clone());
        v.reaching(&reach)
            .finish_moves(&[t.to_string()], "1.1.0", OWNER, 21)
            .await
            .expect("its move is tried");
    }
    let on = |t: &'static str| {
        let v = Versions::on(&registry);
        async move { v.pin_of(t).await.expect("read").and_then(|p| p.version) }
    };
    assert_eq!(on("acme").await.as_deref(), Some("1.1.0"));
    assert_eq!(grants(&own[0].1, "acme"), "one:mem_bob:admin");
    assert_eq!(on("beta").await.as_deref(), Some("1.0.0"));
    let moves = v.moves().await.expect("read");
    let left = moves.iter().find(|m| m.space == "beta").expect("open");
    assert!(left.reason.contains("creator_log_unread"), "{left:?}");
}

/// **A member who is suspended keeps the role**, so the row they made is
/// theirs, as their other access is. Their status is what stops them.
#[tokio::test(flavor = "multi_thread")]
async fn a_suspended_member_is_given_their_row() {
    let (x, y) = (notes("1.0.0", "note", ""), notes("1.1.0", "note", ACL));
    let (_reg, registry) = deployment("ordo_acl_susp_reg", &x, &y).await;
    let (pg, pool) = own_database(&registry, "ordo_acl_susp", "acme", &x).await;
    node(&pg.db, &x, "acme").await.add("mem_bob", "one").await;
    pg.exec("UPDATE members SET status = 'suspended' WHERE id = 'mem_bob'")
        .expect("suspended");
    let plan = plan_of(&registry, "1.0.0", "1.1.0").await;
    evolve::run_step_with(&registry, &pool, "acme", &plan, OWNER, &chunks(None))
        .await
        .expect("the step runs");
    assert_eq!(grants(&pg, "acme"), "one:mem_bob:admin");
}

/// **2 runs at once give each row once.** One holds the backfill's lock and
/// the other is told the step is busy, or finds it done.
#[tokio::test(flavor = "multi_thread")]
async fn two_runs_at_once_give_each_row_once() {
    let (x, y) = (notes("1.0.0", "note", ""), notes("1.1.0", "note", ACL));
    let (_reg, registry) = deployment("ordo_acl_twice_reg", &x, &y).await;
    let (pg, pool) = own_database(&registry, "ordo_acl_twice", "acme", &x).await;
    let acme = node(&pg.db, &x, "acme").await;
    for i in 0..9 {
        acme.add("mem_bob", &format!("n{i}")).await;
    }
    let plan = plan_of(&registry, "1.0.0", "1.1.0").await;
    let ctx = chunks(None);
    let run = || evolve::run_step_with(&registry, &pool, "acme", &plan, OWNER, &ctx);
    let (a, b) = tokio::join!(run(), run());
    assert!(a.is_ok() || b.is_ok(), "{a:?} {b:?}");
    run().await.expect("run again, it is whole");
    assert_eq!(one(&pg, "SELECT count(*) FROM \"noteAccess\""), "9");
    let log = ordo_exec::commandlog::PgStore::new(pool.clone(), tokio::runtime::Handle::current());
    let logged: usize = log
        .try_entries(&SpaceId("acme".into()), 0, 1000)
        .await
        .expect("the log")
        .iter()
        .flat_map(|e| &e.group.commands)
        .filter(|c| c.entity == "noteAccess")
        .count();
    assert_eq!(logged, 9, "each grant is logged once");
}

/// **A log whose newest entries were cut off still verifies**: nothing left
/// in the database says they were there. A row whose creation went with
/// them has no creator, so only the owners reach it.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_made_in_a_cut_tail_has_no_creator() {
    let (x, y) = (notes("1.0.0", "note", ""), notes("1.1.0", "note", ACL));
    let (_reg, registry) = deployment("ordo_acl_tail_reg", &x, &y).await;
    let (pg, pool) = own_database(&registry, "ordo_acl_tail", "acme", &x).await;
    let acme = node(&pg.db, &x, "acme").await;
    acme.add("mem_bob", "first").await;
    acme.add("mem_bob", "last").await;
    pg.exec("DELETE FROM \"$commandlog\" WHERE idx = (SELECT max(idx) FROM \"$commandlog\")")
        .expect("cut");
    let plan = plan_of(&registry, "1.0.0", "1.1.0").await;
    evolve::run_step_with(&registry, &pool, "acme", &plan, OWNER, &chunks(None))
        .await
        .expect("the step runs");
    assert_eq!(grants(&pg, "acme"), "first:mem_bob:admin");
    assert_eq!(owners_only(&pg, "acme"), "last:not_in_log");
}

/// **A pool of 1 connection is enough**: a chunk reads the log on the
/// connection its transaction holds. A regression waits for a second one
/// until the pool gives up.
#[tokio::test(flavor = "multi_thread")]
async fn a_pool_of_one_connection_runs_the_step() {
    let (x, y) = (notes("1.0.0", "note", ""), notes("1.1.0", "note", ACL));
    let (_reg, registry) = deployment("ordo_acl_pool_reg", &x, &y).await;
    let (pg, _pool) = own_database(&registry, "ordo_acl_pool", "acme", &x).await;
    node(&pg.db, &x, "acme").await.add("mem_bob", "one").await;
    let single = Pool::connect(PoolConfig {
        db: pg.db.clone(),
        size: 1,
        ..PoolConfig::from_env()
    })
    .await
    .expect("a pool");
    let plan = plan_of(&registry, "1.0.0", "1.1.0").await;
    evolve::run_step_with(&registry, &single, "acme", &plan, OWNER, &chunks(None))
        .await
        .expect("the step runs");
    assert_eq!(grants(&pg, "acme"), "one:mem_bob:admin");
}

/// **`acl` added while the entity was empty, then rolled back**: the version
/// before deletes a row that was given an access row since. A regression is
/// a foreign key error on its delete.
#[tokio::test(flavor = "multi_thread")]
async fn the_version_before_deletes_a_row_of_an_entity_that_was_empty() {
    let (x, y) = (notes("1.0.0", "note", ""), notes("1.1.0", "note", ACL));
    let (pg, pool) = deployment("ordo_acl_empty", &x, &y).await;
    let next = Program::compile(&y).expect("compiles");
    let (_, done) = sa::apply(&pool, &next, OWNER, "test").await;
    assert!(matches!(done, Ok(sa::Applied::Additive { .. })), "{done:?}");
    node(&pg.db, &y, "acme").await.add("mem_bob", "one").await;
    assert_eq!(grants(&pg, "acme"), "one:mem_bob:admin");
    node(&pg.db, &x, "acme")
        .await
        .write(
            "mem_bob",
            &format!(r#"remove($id: "{}")"#, id_of(&pg, "one")),
        )
        .await;
    assert_eq!(one(&pg, "SELECT count(*) FROM \"noteAccess\""), "0");
}
