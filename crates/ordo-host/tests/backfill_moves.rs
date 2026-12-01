//! **Backfill functions in a tenant move** (build 2; owner rulings
//! 2026-11-30, board task `backfill-functions-the-10-choices-left` ask 1,
//! and `versions` ask 1; D16), against real Postgres:
//!
//! - a tenant moves through a field a backend function fills. The fill runs
//!   over the copy; a row the version before writes after the copy is
//!   emptied by its write and gets its value at the move's catch-up. No
//!   write is held;
//! - a row the function fails on is listed, and the move does not switch
//!   while the list holds it;
//! - a split's part filled by a function, with build 1's list and handles;
//! - a reverse function: a revert in the soak fills the old field of each
//!   row the new version wrote, and only those. With none, the step is one
//!   way and the revert is refused, naming the confirmation;
//! - refused by name: a function move on the deployment's own database, an
//!   `ordo rollback` across a reverse function, a revert with no functions.
//!
//! A regression looks like a row written mid-move left empty or stale on
//! the new version, a switch with a listed row, a revert that rewrites rows
//! the new version never touched, or one that leaves the old field holding
//! a placeholder.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ordo_conformance::Pg;
use ordo_exec::{Pool, PoolConfig};
use ordo_host::backfill::{BackfillFunctions, BackfillSettings, FunctionChunk, FunctionFailure};
use ordo_host::dual_writes::{self, MoveContext};
use ordo_host::evolve::{self, StepContext};
use ordo_host::schema_apply::{self as sa, Choices, Program};
use ordo_host::versions::{MovePhase, Versions};
use serde_json::{json, Value};

const OWNER: &str = "deployment-owner:ada";
const WEEK: u64 = 7 * 86_400;

// ── sources ──────────────────────────────────────────────────────────────

/// 1.0.0: notes with a title, written by `addNote` and `editNote`.
fn notes_x() -> String {
    "domain notes @ 1.0.0\n\nentity note {\n  title: text\n}\n\n\
     op allNotes unbounded =\n  note[title]\n\n\
     op addNote($title: text) =\n  set note { title: $title }\n\n\
     op editNote($id: id, $rev: int, $title: text) =\n  \
     set note { id: $id, rev: $rev, title: $title }\n"
        .into()
}

/// 1.1.0: a required `heading` the function `headline` fills.
fn notes_y() -> String {
    "domain notes @ 1.1.0\n\nentity note {\n  title: text\n  heading: text\n}\n\n\
     op allNotes unbounded =\n  note[title, heading]\n\n\
     op addNote($title: text, $heading: text) =\n  \
     set note { title: $title, heading: $heading }\n\n\
     function headline in notes {\n  call() -> json\n  code \"fn/headline.js\"\n}\n"
        .into()
}

fn people(version: &str, fields: &str, ops: &str, functions: &str) -> String {
    format!(
        "domain people @ {version}\n\nentity person {{\n{fields}}}\n\n\
         op everyone unbounded =\n  person[id]\n{ops}{functions}"
    )
}

/// 1.0.0: one `fullName`, `default` its default clause.
fn whole(default: &str) -> String {
    people(
        "1.0.0",
        &format!("  fullName: text{default}\n"),
        "\nop addPerson($name: text) =\n  set person { fullName: $name }\n",
        "",
    )
}

/// 1.1.0: `fullName` split into `first` and `last`, with the functions
/// `firstName` (a part) and `joinName` (the reverse).
fn split() -> String {
    people(
        "1.1.0",
        "  first: text prev(fullName)\n  last: text prev(fullName)\n",
        "\nop addPerson($first: text, $last: text) =\n  \
         set person { first: $first, last: $last }\n\n\
         op editPerson($id: id, $rev: int, $first: text, $last: text) =\n  \
         set person { id: $id, rev: $rev, first: $first, last: $last }\n",
        "\nfunction firstName in people {\n  call() -> json\n  code \"fn/first.js\"\n}\n\n\
         function joinName in people {\n  call() -> json\n  code \"fn/join.js\"\n}\n",
    )
}

// ── the harness ──────────────────────────────────────────────────────────

fn cfg(db: &str) -> PoolConfig {
    PoolConfig {
        db: db.into(),
        size: 4,
        ..PoolConfig::from_env()
    }
}

async fn empty(stem: &str) -> (Pg, Pool) {
    let pg = Pg::scoped(stem);
    pg.exec("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .expect("reset");
    let pool = Pool::connect(cfg(&pg.db)).await.expect("a pool");
    (pg, pool)
}

/// Store a version, each function with a code hash, as the apply gives it.
async fn store(pool: &Pool, source: &str) -> Program {
    let mut p = Program::compile(source).expect("compiles");
    if let Some(fs) = p.doc["functions"].as_array_mut() {
        for f in fs {
            let name = f["name"].as_str().unwrap_or_default().to_string();
            f["code_hash"] = json!(format!("sha256:{name}"));
        }
    }
    Versions::on(pool).ensure().await.expect("registry");
    ordo_exec::registry::store(
        pool,
        &ordo_exec::registry::Artifact {
            version: p.version.clone(),
            artifact: ordo_plan::artifact::to_bytes(&p.doc),
            source: p.source.clone(),
            ddl: p.ddl.clone(),
            applied_at: ordo_commandlog::Timestamp(0),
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

fn options(fill: &str, reverse: &str, one_way: bool) -> Choices {
    evolve::typed_options_with("", fill, "", "", reverse, one_way).expect("options")
}

/// A control database with tenant `acme` reserved, `x` and `y` stored, and
/// acme's own database on `x`, pinned to 1.0.0.
async fn deployment(stem: &str, x: &str, y: &str) -> (Pg, Pool, Pg, Pool) {
    let (reg_pg, registry) = empty(&format!("{stem}_reg")).await;
    ordo_host::tenants::ensure_table(&registry)
        .await
        .expect("$spaces");
    assert!(
        ordo_host::tenants::reserve(&registry, "acme", "acme", "dev:ada", 10, None)
            .await
            .expect("reserved")
    );
    ordo_host::tenants::activate(&registry, "acme", 11)
        .await
        .expect("active");
    let (tpg, tenant) = empty(&format!("{stem}_tenant")).await;
    let first = store(&registry, x).await;
    store(&registry, y).await;
    let (_, created) = sa::apply(&tenant, &first, "test", "test").await;
    assert!(
        matches!(created, Ok(sa::Applied::Created(_))),
        "{created:?}"
    );
    Versions::on(&registry)
        .pin("acme", "1.0.0", OWNER, 12)
        .await
        .expect("acme on 1.0.0");
    (reg_pg, registry, tpg, tenant)
}

type Answerer = dyn Fn(&FunctionChunk) -> Result<Value, FunctionFailure> + Send + Sync;

/// A runner a test scripts. Every call is kept.
struct Script {
    calls: Mutex<Vec<FunctionChunk>>,
    answer: Box<Answerer>,
}

impl Script {
    fn new(
        answer: impl Fn(&FunctionChunk) -> Result<Value, FunctionFailure> + Send + Sync + 'static,
    ) -> Arc<Script> {
        Arc::new(Script {
            calls: Mutex::new(Vec::new()),
            answer: Box::new(answer),
        })
    }

    /// The rows `name` was called over, as `space/id`, sorted.
    fn rows_of(&self, name: &str) -> Vec<String> {
        let mut out: Vec<String> = self
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.name == name)
            .flat_map(|c| {
                c.input["rows"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| format!("{}/{}", c.space, r["id"].as_str().unwrap()))
                    .collect::<Vec<_>>()
            })
            .collect();
        out.sort();
        out
    }
}

#[async_trait::async_trait]
impl BackfillFunctions for Script {
    async fn call(&self, chunk: FunctionChunk) -> Result<Value, FunctionFailure> {
        self.calls.lock().unwrap().push(chunk.clone());
        (self.answer)(&chunk)
    }
}

/// Each input row's `field`, as text.
fn field_of(c: &FunctionChunk, field: &str) -> Vec<String> {
    c.input["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r[field].as_str().unwrap_or_default().to_string())
        .collect()
}

fn with(functions: Option<Arc<Script>>, chunk_rows: u32, budget: Option<u32>) -> StepContext {
    StepContext {
        settings: BackfillSettings {
            chunk_rows,
            budget,
            function_backoff: Duration::ZERO,
            ..BackfillSettings::default()
        },
        functions: functions.map(|f| f as Arc<dyn BackfillFunctions>),
        ..Default::default()
    }
}

/// A real write node over `db` serving `source` as `space`, with the
/// move's forward overlay (`reverse` false) or reverse one.
struct Node {
    exec: ordo_exec::Executor,
    fixture: Arc<ordo_conformance::Fixture>,
    log: Arc<Mutex<ordo_conformance::WriteLog>>,
}

async fn moving_node(control: &Pool, db: &str, source: &str, space: &str, reverse: bool) -> Node {
    let m = Versions::on(control)
        .dual_move(space)
        .await
        .expect("read")
        .expect("a move");
    let o = dual_writes::overlays_of(&m).expect("overlays");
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
    let side = if reverse { o.reverse } else { o.forward };
    Node {
        exec: ordo_exec::Executor {
            pool: pool.with_overlay(Some(side)),
            schema: f.schema.clone(),
            registry: f.registry.clone(),
            keys: f.keys.clone(),
            space: ordo_crypto::SpaceId(space.to_string()),
        },
        fixture: Arc::new(f),
        log: Arc::new(Mutex::new(ordo_conformance::WriteLog::serving(
            format!("{space}_"),
            Arc::new(|| 1),
        ))),
    }
}

impl Node {
    async fn write(&self, call: &str) -> Result<(), String> {
        self.exec
            .write_as(
                self.fixture.clone(),
                self.log.clone(),
                call.to_string(),
                "p_ada".into(),
            )
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

fn pin(version: Option<String>) -> String {
    version.unwrap_or_default()
}

async fn pinned(control: &Pool, space: &str) -> String {
    pin(Versions::on(control)
        .pin_of(space)
        .await
        .expect("read")
        .and_then(|p| p.version))
}

/// `headline`: the title in capitals, and a throw on a title `bad`.
fn headline() -> Arc<Script> {
    Script::new(|c| {
        let titles = field_of(c, "title");
        if titles.iter().any(|t| t == "bad") {
            return Err(FunctionFailure::Failed {
                class: "threw".into(),
                message: "Error: bad".into(),
            });
        }
        Ok(json!({ "values": titles.iter().map(|t| t.to_uppercase()).collect::<Vec<_>>() }))
    })
}

// ── a move with a function fill ──────────────────────────────────────────

/// **A tenant moves through a field a function fills, and a row written
/// mid-move gets its value at the catch-up** (ask 1). The copy stops at its
/// budget; the tenant keeps writing on 1.0.0: a new note, and an edit of a
/// row the copy already filled, which the write empties. The run again
/// walks to the end, catches up, switches and catches up once more: every
/// row holds the function's value of what it holds now, the fill is
/// verified, and the close lands `NOT NULL`. On the deployment's own
/// database the move is refused by name.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_with_a_function_fills_rows_written_mid_move_at_its_catch_up() {
    let (_rpg, registry, tpg, tenant) = deployment("ordo_bfm_move", &notes_x(), &notes_y()).await;
    tpg.exec(
        "INSERT INTO note (\"$space\", id, rev, title) \
         SELECT 'acme', 'n' || lpad(i::text, 3, '0'), 1, 'note ' || i FROM generate_series(0, 119) i",
    )
    .expect("rows");
    let plan = evolve::evolve(
        &registry,
        "1.0.0",
        "1.1.0",
        &options("note.heading=fn headline", "", false),
        None,
        OWNER,
        1,
    )
    .await
    .expect("stores")
    .plan;
    let script = headline();

    // The deployment's own database: refused, naming the run and the fix.
    let shared = ordo_exec::route::SinglePool::new(registry.clone());
    let cx = MoveContext {
        control: &registry,
        pools: &shared,
        spaces: None,
    };
    let err = dual_writes::run(
        &cx,
        "acme",
        &plan,
        &with(Some(script.clone()), 50, None),
        WEEK,
        OWNER,
    )
    .await
    .expect_err("shared");
    assert_eq!(err.class(), "function_move_shared", "{err}");
    assert!(err.to_string().contains("`note.heading`"), "{err}");
    assert!(err.to_string().contains("--run"), "{err}");

    // A database of its own: the copy stops at its budget.
    let own = ordo_exec::route::SinglePool::new(tenant.clone());
    let cx = MoveContext {
        control: &registry,
        pools: &own,
        spaces: None,
    };
    let moved = dual_writes::run(
        &cx,
        "acme",
        &plan,
        &with(Some(script.clone()), 50, Some(1)),
        WEEK,
        OWNER,
    )
    .await
    .expect("the copy starts");
    assert_eq!(moved.phase, MovePhase::Backfilling, "{moved:?}");
    assert_eq!(
        one(&tpg, "SELECT count(*) FROM note WHERE heading IS NOT NULL"),
        "50"
    );
    assert_eq!(
        one(&tpg, "SELECT heading FROM note WHERE id = 'n010'"),
        "NOTE 10"
    );

    // The tenant writes on 1.0.0, never held: a new note, and an edit of a
    // row the copy filled, which its write empties.
    let x = moving_node(&registry, &tpg.db, &notes_x(), "acme", false).await;
    x.write(r#"addNote($title: "late note")"#)
        .await
        .expect("a write mid-move lands");
    x.write(r#"editNote($id: "n010", $rev: 1, $title: "edited")"#)
        .await
        .expect("an edit mid-move lands");
    assert_eq!(
        one(
            &tpg,
            "SELECT coalesce(heading, 'empty') FROM note WHERE id = 'n010'"
        ),
        "empty",
        "the write emptied what the copy filled from the old title"
    );

    // The run again: to the end, the catch-up, the switch.
    let moved = dual_writes::run(
        &cx,
        "acme",
        &plan,
        &with(Some(script.clone()), 50, None),
        WEEK,
        OWNER,
    )
    .await
    .expect("acme moves");
    assert_eq!(moved.phase, MovePhase::Soaking, "{moved:?}");
    assert_eq!(pinned(&registry, "acme").await, "1.1.0");
    assert_eq!(
        one(
            &tpg,
            "SELECT count(*) FROM note WHERE heading IS DISTINCT FROM upper(title)"
        ),
        "0",
        "every row holds the function's value of what it holds now"
    );
    assert_eq!(
        one(&tpg, "SELECT heading FROM note WHERE id = 'n010'"),
        "EDITED"
    );
    assert_eq!(
        one(&tpg, "SELECT heading FROM note WHERE title = 'late note'"),
        "LATE NOTE"
    );
    assert_eq!(one(&tpg, "SELECT state FROM \"$backfills\""), "done");
    assert!(
        script
            .rows_of("headline")
            .contains(&"acme/n010".to_string()),
        "the edited row is called again"
    );
    assert_eq!(
        one(
            &tpg,
            "SELECT is_nullable FROM information_schema.columns WHERE table_name = 'note' \
             AND column_name = 'heading'"
        ),
        "YES",
        "the NOT NULL waits for the close"
    );

    let closed = dual_writes::close(&cx, "acme", OWNER)
        .await
        .expect("closes: the fill is verified");
    assert!(closed.closed);
    assert_eq!(
        one(
            &tpg,
            "SELECT is_nullable FROM information_schema.columns WHERE table_name = 'note' \
             AND column_name = 'heading'"
        ),
        "NO"
    );
}

/// **A row the function fails on keeps the move from switching** (asks 1
/// and 2). A note titled `bad`, written mid-move, is listed at the catch-up
/// before the switch: the tenant stays on 1.0.0 and the refusal names the
/// list. Fixed through the app's own op, the move switches.
#[tokio::test(flavor = "multi_thread")]
async fn a_listed_row_keeps_the_move_from_switching() {
    let (_rpg, registry, tpg, tenant) = deployment("ordo_bfm_listed", &notes_x(), &notes_y()).await;
    tpg.exec(
        "INSERT INTO note (\"$space\", id, rev, title) \
         SELECT 'acme', 'n' || lpad(i::text, 3, '0'), 1, 'note ' || i FROM generate_series(0, 59) i",
    )
    .expect("rows");
    let plan = evolve::evolve(
        &registry,
        "1.0.0",
        "1.1.0",
        &options("note.heading=fn headline", "", false),
        None,
        OWNER,
        1,
    )
    .await
    .expect("stores")
    .plan;
    let script = headline();
    let own = ordo_exec::route::SinglePool::new(tenant.clone());
    let cx = MoveContext {
        control: &registry,
        pools: &own,
        spaces: None,
    };
    let moved = dual_writes::run(
        &cx,
        "acme",
        &plan,
        &with(Some(script.clone()), 20, Some(1)),
        WEEK,
        OWNER,
    )
    .await
    .expect("the copy starts");
    assert_eq!(moved.phase, MovePhase::Backfilling);
    let x = moving_node(&registry, &tpg.db, &notes_x(), "acme", false).await;
    x.write(r#"addNote($title: "bad")"#)
        .await
        .expect("a write mid-move lands");

    let err = dual_writes::run(
        &cx,
        "acme",
        &plan,
        &with(Some(script.clone()), 20, None),
        WEEK,
        OWNER,
    )
    .await
    .expect_err("a row is listed");
    assert_eq!(err.class(), "backfill_rows_listed", "{err}");
    assert!(err.to_string().contains("ordo evolve --failures"), "{err}");
    assert_eq!(pinned(&registry, "acme").await, "1.0.0", "no switch");
    let phase = Versions::on(&registry)
        .dual_move("acme")
        .await
        .expect("read")
        .expect("open")
        .phase;
    assert!(
        matches!(phase, MovePhase::Backfilling | MovePhase::Gated),
        "{phase:?}"
    );
    assert_eq!(
        one(
            &tpg,
            "SELECT count(*) FROM \"$backfill_failures\" WHERE outcome = 'listed'"
        ),
        "1"
    );

    // Fixed through the app's own op on 1.0.0, the move switches.
    let id = one(&tpg, "SELECT id FROM note WHERE title = 'bad'");
    x.write(&format!(
        r#"editNote($id: "{id}", $rev: 1, $title: "good")"#
    ))
    .await
    .expect("fixed");
    let moved = dual_writes::run(
        &cx,
        "acme",
        &plan,
        &with(Some(script.clone()), 20, None),
        WEEK,
        OWNER,
    )
    .await
    .expect("acme moves");
    assert_eq!(moved.phase, MovePhase::Soaking, "{moved:?}");
    assert_eq!(
        one(&tpg, "SELECT heading FROM note WHERE title = 'good'"),
        "GOOD"
    );
    assert_eq!(
        one(
            &tpg,
            "SELECT count(*) FROM \"$backfill_failures\" WHERE outcome = 'listed'"
        ),
        "0",
        "the filled row is off the list"
    );
}

// ── splits and reverses by function ──────────────────────────────────────

/// `firstName` gives the first word of `fullName`; `joinName` gives
/// `first last`.
fn people_script() -> Arc<Script> {
    Script::new(|c| {
        let values: Vec<Value> = match c.name.as_str() {
            "firstName" => field_of(c, "fullName")
                .iter()
                .map(|n| json!(n.split(' ').next().unwrap_or_default()))
                .collect(),
            "joinName" => field_of(c, "first")
                .iter()
                .zip(field_of(c, "last"))
                .map(|(f, l)| json!(format!("{f} {l}")))
                .collect(),
            other => panic!("no function {other}"),
        };
        Ok(json!({ "values": values }))
    })
}

/// **A split's part filled by a function, and a reverse by a function**
/// (`versions` ask 1; D16). `first` is filled by `firstName` over
/// `fullName`; `fullName` is given back by `joinName`. The receipt records
/// both code hashes. The tenant moves and writes on 1.1.0: a new person,
/// and an edit. A revert with no functions on the node is refused and the
/// tenant stays; a rollback across it is refused, naming the revert. The
/// revert with them calls `joinName` over the 2 rows 1.1.0 wrote, and no
/// other, and 1.0.0 reads both whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_split_part_and_its_reverse_by_function_move_and_revert() {
    let (_rpg, registry, tpg, tenant) = deployment("ordo_bfm_split", &whole(""), &split()).await;
    for (i, n) in ["Ada Lovelace", "Edsger Dijkstra", "Grace Hopper"]
        .iter()
        .enumerate()
    {
        tpg.exec(&format!(
            "INSERT INTO person (\"$space\", id, rev, \"fullName\") VALUES ('acme', 'p{i}', 1, '{n}')"
        ))
        .expect("rows");
    }
    let plan = evolve::evolve(
        &registry,
        "1.0.0",
        "1.1.0",
        &options(
            "person.first=fn firstName;person.last=after(fullName, \" \")",
            "person.fullName=fn joinName",
            false,
        ),
        None,
        OWNER,
        1,
    )
    .await
    .expect("stores")
    .plan;
    let receipt: Value = serde_json::from_str(&plan.receipt).expect("json");
    let fill = receipt["backfills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["field"] == "first")
        .expect("first's fill");
    assert_eq!(fill["function"]["codeHash"], "sha256:firstName");
    assert_eq!(
        receipt["maps"][0]["reverse"][0]["function"]["codeHash"],
        "sha256:joinName"
    );

    let script = people_script();
    let own = ordo_exec::route::SinglePool::new(tenant.clone());
    let cx = MoveContext {
        control: &registry,
        pools: &own,
        spaces: None,
    };
    let ctx = with(Some(script.clone()), 2, None);
    let moved = dual_writes::run(&cx, "acme", &plan, &ctx, WEEK, OWNER)
        .await
        .expect("acme moves");
    assert_eq!(moved.phase, MovePhase::Soaking, "{moved:?}");
    assert_eq!(
        one(
            &tpg,
            "SELECT string_agg(first || '|' || last, ',' ORDER BY id) FROM person"
        ),
        "Ada|Lovelace,Edsger|Dijkstra,Grace|Hopper"
    );
    // The function read the old field it splits.
    assert_eq!(
        field_of(&script.calls.lock().unwrap()[0], "fullName")[0],
        "Ada Lovelace"
    );

    // 1.1.0 writes: a new person, and Ada's first name.
    let y = moving_node(&registry, &tpg.db, &split(), "acme", true).await;
    y.write(r#"addPerson($first: "Alan", $last: "Turing")"#)
        .await
        .expect("a write on 1.1.0 lands");
    y.write(r#"editPerson($id: "p0", $rev: 1, $first: "Augusta", $last: "Lovelace")"#)
        .await
        .expect("an edit on 1.1.0 lands");
    assert_eq!(
        one(&tpg, "SELECT \"fullName\" FROM person WHERE first = 'Alan'"),
        "",
        "a placeholder until the revert"
    );

    // No functions on the node: refused, and the tenant stays.
    let err = dual_writes::revert(&cx, "acme", OWNER)
        .await
        .expect_err("no functions");
    assert!(
        err.to_string().contains("runs no backend functions"),
        "{err}"
    );
    assert_eq!(pinned(&registry, "acme").await, "1.1.0");
    // A rollback does not run them: refused, naming the revert.
    let err =
        ordo_host::every_tenant::revert_soaks_from(&registry, Some(&own), None, "1.0.0", OWNER)
            .await
            .expect_err("a rollback across a reverse function");
    assert_eq!(err.class(), "reverse_function_revert", "{err}");
    assert!(err.to_string().contains("--revert"), "{err}");

    // The revert: `joinName` over the 2 rows 1.1.0 wrote, and no other.
    script.calls.lock().unwrap().clear();
    let back = dual_writes::revert_with(&cx, "acme", OWNER, Some(&ctx))
        .await
        .expect("reverts");
    assert_eq!(back.phase, MovePhase::Gated);
    assert_eq!(pinned(&registry, "acme").await, "1.0.0");
    let alan = one(&tpg, "SELECT id FROM person WHERE first = 'Alan'");
    let mut want = vec!["acme/p0".to_string(), format!("acme/{alan}")];
    want.sort();
    assert_eq!(script.rows_of("joinName"), want);
    assert_eq!(
        one(
            &tpg,
            "SELECT string_agg(\"fullName\", ',' ORDER BY \"fullName\") FROM person"
        ),
        "Alan Turing,Augusta Lovelace,Edsger Dijkstra,Grace Hopper"
    );
}

/// **With no reverse, a function split is one way** (D16): the render
/// refuses it unconfirmed, naming the confirmation; accepted with
/// `--one-way`, the tenant moves and the revert is refused, naming the
/// close and the confirmation's words.
#[tokio::test(flavor = "multi_thread")]
async fn a_function_split_with_no_reverse_is_one_way() {
    let (_rpg, registry, _tpg, tenant) =
        deployment("ordo_bfm_oneway", &whole(" = \"\""), &split()).await;
    let fill = "person.first=fn firstName;person.last=after(fullName, \" \")";
    let err = evolve::evolve(
        &registry,
        "1.0.0",
        "1.1.0",
        &options(fill, "", false),
        None,
        OWNER,
        1,
    )
    .await
    .expect_err("unconfirmed");
    assert!(
        err.to_string().contains("one_way_unconfirmed")
            || matches!(&err, evolve::EvolveRefusal::Errors { errors, .. }
                if errors.iter().any(|e| e.class == "one_way_unconfirmed")),
        "{err}"
    );
    let plan = evolve::evolve(
        &registry,
        "1.0.0",
        "1.1.0",
        &options(fill, "", true),
        None,
        OWNER,
        1,
    )
    .await
    .expect("accepted one way")
    .plan;
    let own = ordo_exec::route::SinglePool::new(tenant.clone());
    let cx = MoveContext {
        control: &registry,
        pools: &own,
        spaces: None,
    };
    let ctx = with(Some(people_script()), 10, None);
    let moved = dual_writes::run(&cx, "acme", &plan, &ctx, WEEK, OWNER)
        .await
        .expect("acme moves");
    assert_eq!(moved.phase, MovePhase::Soaking);
    let err = dual_writes::revert_with(&cx, "acme", OWNER, Some(&ctx))
        .await
        .expect_err("one way");
    assert_eq!(err.class(), "one_way_step", "{err}");
    assert!(
        err.to_string()
            .contains("revert requires this or manual intervention"),
        "{err}"
    );
    assert!(err.to_string().contains("--close-soak"), "{err}");
}
