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
//! - on the deployment's own database (board task
//!   `evolution-3-refusals-still-in-place`, ask 2): two tenants move by
//!   function at different times, each walk reads its own tenant's rows,
//!   one resumes from its cursor, the other's rows are never touched, and
//!   the soaks close together. The close is refused by name while the
//!   deployment's own space serves the version before, or while a row of a
//!   space with no move is empty;
//! - the deployment's own space at a rollout's step (ask 4): its rows
//!   filled by the same walk, a row it wrote on the version before among
//!   them, its pin moved with no soak; then the soaks close. Put back by a
//!   rollback, its reverse function runs over the rows it wrote;
//! - a rollback across a reverse function (ask 3): opened in `$rollouts`,
//!   its turns revert the tenants `backfill.concurrency` at once; stopped
//!   and opened again, it reverts only the tenant left; one tenant reverts
//!   on its own;
//! - refused by name: a revert with no functions, and a rollback that
//!   moves the own space back with none.
//!
//! A regression looks like a row written mid-move left empty or stale on
//! the new version, a switch with a listed row, a revert that rewrites rows
//! the new version never touched, or one that leaves the old field holding
//! a placeholder; the own space served the new version over empty rows; a
//! rollback that calls a tenant's function twice, or runs more tenants at
//! once than `backfill.concurrency`.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use ordo_exec::PoolOverlay;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ordo_conformance::Pg;
use ordo_evolution::backfill::{
    BackfillFunctions, BackfillSettings, FunctionChunk, FunctionFailure,
};
use ordo_evolution::dual_writes::{self, MoveContext};
use ordo_evolution::evolve::{self, StepContext};
use ordo_evolution::schema_apply::{self as sa, Choices, Program};
use ordo_evolution::versions::{MovePhase, Versions};
use ordo_exec::{Pool, PoolConfig};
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
    ordo_evolution::tenants::ensure_table(&registry)
        .await
        .expect("$spaces");
    assert!(
        ordo_evolution::tenants::reserve(&registry, "acme", "acme", "dev:ada", 10, None)
            .await
            .expect("reserved")
    );
    ordo_evolution::tenants::activate(&registry, "acme", 11)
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
/// verified, and the close lands `NOT NULL`.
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

// ── the hold at the switch (ask 5) ───────────────────────────────────────

/// What the held catch-up's script does when it meets the row raced twice.
#[derive(Clone, Copy, PartialEq)]
enum AtHold {
    /// Fill it, with writes sent from both versions while it is held.
    Fill,
    /// Take longer than `backfill.switch_hold_max`, once.
    Stall,
    /// Throw on it: it is listed.
    Throw,
}

/// What the race saw.
#[derive(Default)]
struct Race {
    /// The pin when each call with rows was made.
    pins: Vec<String>,
    /// Writes that had landed 500 ms into the hold.
    landed_in_hold: Option<String>,
    /// The writes sent during the hold: one under 1.0.0's pin, one by 1.1.0.
    x_write: Option<tokio::task::JoinHandle<Result<(), String>>>,
    y_write: Option<tokio::task::JoinHandle<Result<(), String>>>,
    stalled: bool,
}

/// A tenant in `backfilling` through `headline`, with a note `trigger` the
/// copy has not reached, and the script that races the switch.
///
/// The version before writes the row each time the function is called over
/// it, after the call read it, as a write landing just after each walk
/// passed: `trigger` becomes `raced` during the walk, and `raced` becomes
/// `raced again` during the catch-up before the switch. So when the switch
/// comes the row is empty, and only the catch-up under the hold reaches it.
/// The raw `UPDATE`s run outside any hold, as that version's writes would.
async fn switch_race(
    stem: &str,
    at_hold: AtHold,
) -> (
    Pg,
    Pool,
    Pg,
    Pool,
    evolve::StoredPlan,
    Arc<Script>,
    Arc<Mutex<Race>>,
    Arc<Node>,
    Arc<Node>,
) {
    let (rpg, registry, tpg, tenant) = deployment(stem, &notes_x(), &notes_y()).await;
    tpg.exec(
        "INSERT INTO note (\"$space\", id, rev, title) \
         SELECT 'acme', 'n' || lpad(i::text, 3, '0'), 1, 'note ' || i FROM generate_series(0, 39) i; \
         INSERT INTO note (\"$space\", id, rev, title) VALUES ('acme', 't000', 1, 'trigger')",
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
    let race = Arc::new(Mutex::new(Race::default()));
    // The nodes, made once the move is open: the copy stops at its budget.
    let own = ordo_exec::route::SinglePool::new(tenant.clone());
    let cx = MoveContext {
        control: &registry,
        pools: &own,
        spaces: None,
    };
    let opened = dual_writes::run(
        &cx,
        "acme",
        &plan,
        &with(Some(headline()), 20, Some(1)),
        WEEK,
        OWNER,
    )
    .await
    .expect("the copy starts");
    assert_eq!(opened.phase, MovePhase::Backfilling);
    let epoch: i64 = one(
        &rpg,
        "SELECT pin_epoch FROM \"$spaces\" WHERE \"$space\" = 'acme'",
    )
    .parse()
    .expect("an epoch");
    let mut x = moving_node(&registry, &tpg.db, &notes_x(), "acme", false).await;
    // 1.0.0's node writes under the pin it read, as the door does.
    x.exec.pool = x
        .exec
        .pool
        .for_space(&ordo_crypto::SpaceId("acme".into()))
        .with_pin_epoch(epoch)
        .with_overlay(
            dual_writes::overlays_of(
                &Versions::on(&registry)
                    .dual_move("acme")
                    .await
                    .expect("read")
                    .expect("a move"),
            )
            .map(|o| o.forward),
        );
    let x = Arc::new(x);
    let y = Arc::new(moving_node(&registry, &tpg.db, &notes_y(), "acme", true).await);

    let (r, t, rc, xn, yn) = (rpg.clone(), tpg.clone(), race.clone(), x.clone(), y.clone());
    let script = Script::new(move |c| {
        let titles = field_of(c, "title");
        rc.lock().unwrap().pins.push(one(
            &r,
            "SELECT version FROM \"$spaces\" WHERE \"$space\" = 'acme'",
        ));
        for (from, to) in [("trigger", "raced"), ("raced", "raced again")] {
            if titles.iter().any(|t| t == from) {
                t.exec(&format!(
                    "UPDATE note SET title = '{to}', heading = NULL, rev = rev + 1 \
                     WHERE title = '{from}'"
                ))
                .expect("1.0.0 writes the row");
            }
        }
        if titles.iter().any(|t| t == "raced again") {
            match at_hold {
                AtHold::Fill => {
                    // Both versions write while the tenant's writes are held.
                    let h = tokio::runtime::Handle::current();
                    let (xn, yn) = (xn.clone(), yn.clone());
                    let xw = h.spawn(async move {
                        xn.write(r#"addNote($title: "at the switch, 1.0.0")"#).await
                    });
                    let yw = h.spawn(async move {
                        yn.write(r#"addNote($title: "at the switch", $heading: "AT THE SWITCH")"#)
                            .await
                    });
                    std::thread::sleep(Duration::from_millis(500));
                    let mut g = rc.lock().unwrap();
                    g.landed_in_hold = Some(one(
                        &t,
                        "SELECT count(*) FROM note WHERE title LIKE 'at the switch%'",
                    ));
                    g.x_write = Some(xw);
                    g.y_write = Some(yw);
                }
                AtHold::Stall => {
                    let mut g = rc.lock().unwrap();
                    if !g.stalled {
                        g.stalled = true;
                        drop(g);
                        std::thread::sleep(Duration::from_millis(2_500));
                    }
                }
                AtHold::Throw => {
                    return Err(FunctionFailure::Failed {
                        class: "threw".into(),
                        message: "Error: no headline".into(),
                    })
                }
            }
        }
        Ok(json!({ "values": titles.iter().map(|t| t.to_uppercase()).collect::<Vec<_>>() }))
    });
    (rpg, registry, tpg, tenant, plan, script, race, x, y)
}

/// Run the move, again while another worker still holds the backfill lock
/// a cancelled chunk left behind.
async fn run_move(
    cx: &MoveContext<'_>,
    plan: &evolve::StoredPlan,
    ctx: &StepContext,
) -> Result<dual_writes::Moved, evolve::EvolveRefusal> {
    for _ in 0..20 {
        match dual_writes::run(cx, "acme", plan, ctx, WEEK, OWNER).await {
            Err(e) if e.class() == "backfill_busy" => {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            other => return other,
        }
    }
    dual_writes::run(cx, "acme", plan, ctx, WEEK, OWNER).await
}

/// A write lands at once: no hold is left behind.
async fn lands_at_once(node: &Node, call: &str) {
    tokio::time::timeout(Duration::from_secs(5), node.write(call))
        .await
        .expect("the write is not held")
        .expect("the write lands");
}

/// **A write racing the switch is never served empty on the new version**
/// (owner ruling 2026-12-02, ask 5). A row 1.0.0 writes after the catch-up
/// before the switch is empty at the switch. The tenant's writes are held,
/// the last catch-up fills it, the pin moves, and the writes are released.
/// No call is made after the pin moved: nothing was left for 1.1.0 to
/// serve empty. Writes sent during the hold wait and do not land in it;
/// 1.1.0's lands after it, and 1.0.0's is refused by the pin fence, so its
/// node writes it again under 1.1.0 and it never lands empty.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_racing_the_switch_waits_at_the_hold_and_is_never_served_empty() {
    let (_rpg, registry, tpg, tenant, plan, script, race, x, y) =
        switch_race("ordo_bfm_hold", AtHold::Fill).await;
    let own = ordo_exec::route::SinglePool::new(tenant.clone());
    let cx = MoveContext {
        control: &registry,
        pools: &own,
        spaces: None,
    };
    let moved = run_move(&cx, &plan, &with(Some(script.clone()), 20, None))
        .await
        .expect("acme moves");
    assert_eq!(moved.phase, MovePhase::Soaking, "{moved:?}");
    assert_eq!(pinned(&registry, "acme").await, "1.1.0");
    let held: Vec<&Value> = moved
        .backfills
        .iter()
        .filter(|b| b["catchUp"] == "at the switch, writes held")
        .collect();
    assert_eq!(held.len(), 1, "{:?}", moved.backfills);
    assert!(held[0]["heldMs"].as_u64().is_some(), "{:?}", held[0]);

    let (pins, landed, xw, yw) = {
        let mut g = race.lock().unwrap();
        (
            g.pins.clone(),
            g.landed_in_hold.clone(),
            g.x_write.take(),
            g.y_write.take(),
        )
    };
    assert_eq!(landed.as_deref(), Some("0"), "no write landed in the hold");
    assert!(
        pins.iter().all(|p| p == "1.0.0"),
        "every row was filled before the pin moved: {pins:?}"
    );
    assert_eq!(
        one(&tpg, "SELECT heading FROM note WHERE title = 'raced again'"),
        "RACED AGAIN"
    );
    yw.expect("sent")
        .await
        .expect("joined")
        .expect("1.1.0's held write lands after the hold");
    assert_eq!(
        one(
            &tpg,
            "SELECT heading FROM note WHERE title = 'at the switch'"
        ),
        "AT THE SWITCH"
    );
    let refused = xw
        .expect("sent")
        .await
        .expect("joined")
        .expect_err("fenced");
    assert!(refused.contains("pin_moved"), "{refused}");
    assert_eq!(
        one(
            &tpg,
            "SELECT count(*) FROM note WHERE title = 'at the switch, 1.0.0'"
        ),
        "0",
        "1.0.0's held write never lands under 1.1.0's pin"
    );
    assert_eq!(
        one(&tpg, "SELECT count(*) FROM note WHERE heading IS NULL"),
        "0"
    );
    // Released: a write lands at once.
    lands_at_once(&y, r#"addNote($title: "after", $heading: "AFTER")"#).await;
    drop(x);
}

/// **A hold past `backfill.switch_hold_max` is abandoned** (ask 5). The
/// held catch-up stalls past the 1 s bound: the switch is refused by name,
/// naming the setting and the run again, the writes are released at once,
/// and the tenant stays on 1.0.0. The run again switches.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_past_its_bound_releases_the_writes_and_keeps_the_tenant() {
    let (_rpg, registry, tpg, tenant, plan, script, _race, x, _y) =
        switch_race("ordo_bfm_hold_max", AtHold::Stall).await;
    let own = ordo_exec::route::SinglePool::new(tenant.clone());
    let cx = MoveContext {
        control: &registry,
        pools: &own,
        spaces: None,
    };
    let mut ctx = with(Some(script.clone()), 20, None);
    ctx.settings.switch_hold_max = Duration::from_secs(1);
    let started = std::time::Instant::now();
    let err = run_move(&cx, &plan, &ctx)
        .await
        .expect_err("the hold ran out");
    assert_eq!(err.class(), "switch_hold_exceeded", "{err}");
    let said = err.to_string();
    assert!(said.contains("backfill.switch_hold_max"), "{said}");
    assert!(
        said.contains("ordo evolve --tenant acme --to 1.1.0"),
        "{said}"
    );
    assert!(said.contains("serves `1.0.0`"), "{said}");
    assert!(started.elapsed() < Duration::from_secs(30), "bounded");
    assert_eq!(pinned(&registry, "acme").await, "1.0.0", "no switch");
    let phase = Versions::on(&registry)
        .dual_move("acme")
        .await
        .expect("read")
        .expect("open")
        .phase;
    assert_eq!(phase, MovePhase::Gated);
    // Released: 1.0.0 writes at once, under its pin.
    lands_at_once(&x, r#"addNote($title: "after the hold")"#).await;

    let moved = run_move(&cx, &plan, &ctx)
        .await
        .expect("the run again moves");
    assert_eq!(moved.phase, MovePhase::Soaking, "{moved:?}");
    assert_eq!(
        one(
            &tpg,
            "SELECT count(*) FROM note WHERE heading IS DISTINCT FROM upper(title)"
        ),
        "0"
    );

    // The setting: 10 s by default, a length from 1 second to 10 minutes,
    // anything else refused by name.
    assert_eq!(
        BackfillSettings::default().switch_hold_max,
        Duration::from_secs(10)
    );
    assert_eq!(
        ordo_evolution::backfill::check_setting("backfill.switch_hold_max", Some("30s"))
            .expect("takes it"),
        Some("30".into())
    );
    // At or above the database statement timeout: refused, naming both.
    use ordo_evolution::backfill::check_hold_under_timeout;
    check_hold_under_timeout(Duration::from_secs(10), Some(Duration::from_secs(30)))
        .expect("under it");
    check_hold_under_timeout(Duration::from_secs(600), None).expect("no timeout");
    for hold in [30, 31] {
        let said =
            check_hold_under_timeout(Duration::from_secs(hold), Some(Duration::from_secs(30)))
                .expect_err("at or above it")
                .to_string();
        assert!(said.contains("backfill.switch_hold_max"), "{said}");
        assert!(said.contains("ORDO_PG_STATEMENT_TIMEOUT_MS"), "{said}");
    }
    // The pool's own timeout reaches the setting op.
    let tight = Pool::connect_with(
        cfg(&_rpg.db),
        ordo_exec::PoolLimits {
            statement_timeout: Some(Duration::from_secs(5)),
            ..ordo_exec::PoolLimits::default()
        },
    )
    .await
    .expect("a pool");
    let said = ordo_evolution::backfill::set_setting(
        &tight,
        "backfill.switch_hold_max",
        Some("5s"),
        OWNER,
        "a hold at the timeout",
        1,
    )
    .await
    .expect_err("at the timeout")
    .to_string();
    assert!(said.contains("ORDO_PG_STATEMENT_TIMEOUT_MS"), "{said}");
    ordo_evolution::backfill::set_setting(
        &tight,
        "backfill.switch_hold_max",
        Some("4s"),
        OWNER,
        "a hold under the timeout",
        1,
    )
    .await
    .expect("under the timeout");
    for bad in ["0", "11m", "soon"] {
        let refused =
            ordo_evolution::backfill::check_setting("backfill.switch_hold_max", Some(bad))
                .expect_err(bad);
        let said = refused.to_string();
        assert!(said.contains("backfill.switch_hold_max"), "{said}");
        assert!(said.contains("ordo versions set"), "{said}");
    }
}

/// **A row listed at the hold releases it** (asks 2 and 5). The function
/// throws on the row the held catch-up reaches: the switch refuses as build
/// 1's list does, the writes are released at once, and the tenant stays on
/// 1.0.0.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_listed_at_the_hold_releases_the_writes() {
    let (_rpg, registry, tpg, tenant, plan, script, _race, x, _y) =
        switch_race("ordo_bfm_hold_listed", AtHold::Throw).await;
    let own = ordo_exec::route::SinglePool::new(tenant.clone());
    let cx = MoveContext {
        control: &registry,
        pools: &own,
        spaces: None,
    };
    let err = run_move(&cx, &plan, &with(Some(script.clone()), 20, None))
        .await
        .expect_err("a row is listed");
    assert_eq!(err.class(), "backfill_rows_listed", "{err}");
    assert!(err.to_string().contains("ordo evolve --failures"), "{err}");
    assert_eq!(pinned(&registry, "acme").await, "1.0.0", "no switch");
    assert_eq!(
        one(
            &tpg,
            "SELECT count(*) FROM \"$backfill_failures\" WHERE outcome = 'listed'"
        ),
        "1"
    );
    lands_at_once(&x, r#"addNote($title: "after the listed row")"#).await;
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
    // A rollback does not run them in its activation: it opens a rollback
    // in `$rollouts` for acme, whose turns run them, and acme stays.
    let back =
        ordo_evolution::rollouts::roll_back_soaks(&registry, Some(&own), None, "1.0.0", OWNER)
            .await
            .expect("a rollback across a reverse function opens");
    assert!(back.back.is_empty(), "{back:?}");
    let (id, queued) = back.rollback.expect("a rollback opened");
    assert_eq!(queued, ["acme"]);
    let r = ordo_evolution::rollouts::Rollouts::on(&registry)
        .get(id)
        .await
        .expect("read")
        .expect("the rollback");
    assert_eq!(r.kind, ordo_evolution::rollouts::RolloutKind::Rollback);
    assert_eq!(r.target, "1.0.0");
    assert_eq!(pinned(&registry, "acme").await, "1.1.0");

    // The revert of one tenant on its own: `joinName` over the 2 rows
    // 1.1.0 wrote, and no other.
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

// ── a function move on the deployment's own database ────────────────────

/// A real write node over `db` serving `source` as `space`, with no move of
/// its own: it writes as the database's `$fills` and `$renames` say.
async fn plain_node(db: &str, source: &str, space: &str) -> Node {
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
    Node {
        exec: ordo_exec::Executor {
            pool,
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

/// The deployment's own database on 1.0.0, with `x` and `y` stored and
/// tenants `acme` (60 notes) and `beta` (40) there, each pinned to 1.0.0,
/// and 3 notes of `gamma`, a space this deployment does not pin.
async fn shared_deployment(stem: &str) -> (Pg, Pool) {
    let (pg, registry) = empty(&format!("{stem}_reg")).await;
    ordo_evolution::tenants::ensure_table(&registry)
        .await
        .expect("$spaces");
    let first = store(&registry, &notes_x()).await;
    store(&registry, &notes_y()).await;
    let (_, created) = sa::apply(&registry, &first, "test", "test").await;
    assert!(created.is_ok(), "{created:?}");
    for (i, t) in ["acme", "beta"].iter().enumerate() {
        assert!(
            ordo_evolution::tenants::reserve(&registry, t, t, "dev:ada", 10 + i as u64, None)
                .await
                .expect("reserved")
        );
        ordo_evolution::tenants::activate(&registry, t, 11)
            .await
            .expect("active");
        Versions::on(&registry)
            .pin(t, "1.0.0", OWNER, 12)
            .await
            .expect("on 1.0.0");
    }
    pg.exec(
        "INSERT INTO note (\"$space\", id, rev, title) \
         SELECT 'acme', 'a' || lpad(i::text, 3, '0'), 1, 'acme ' || i FROM generate_series(0, 59) i; \
         INSERT INTO note (\"$space\", id, rev, title) \
         SELECT 'beta', 'b' || lpad(i::text, 3, '0'), 1, 'beta ' || i FROM generate_series(0, 39) i; \
         INSERT INTO note (\"$space\", id, rev, title) \
         SELECT 'gamma', 'g' || i, 1, 'gamma ' || i FROM generate_series(0, 2) i",
    )
    .expect("rows");
    (pg, registry)
}

/// How many times `row` (`space/id`) was called.
fn calls_of(script: &Script, row: &str) -> usize {
    script
        .rows_of("headline")
        .iter()
        .filter(|r| r.as_str() == row)
        .count()
}

/// **Two tenants on the deployment's own database move by function at
/// different times** (board task `evolution-3-refusals-still-in-place`,
/// ask 2). Acme's walk stops at its budget and resumes from its cursor,
/// calling no row twice but the one it emptied. Acme serves 1.1.0 while
/// beta serves 1.0.0 and keeps writing there, its column emptied and never
/// refused. No row of beta's or gamma's is called or filled by acme's move.
/// Beta moves later on its own walk. The close is refused by name while
/// the deployment's own space serves 1.0.0, then while gamma's rows are
/// empty; then the soaks close together and `NOT NULL` lands.
#[tokio::test(flavor = "multi_thread")]
async fn two_tenants_on_the_deployments_own_database_move_by_function_at_different_times() {
    let (pg, registry) = shared_deployment("ordo_bfm_shared").await;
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
    let shared = ordo_exec::route::SinglePool::new(registry.clone());
    let cx = MoveContext {
        control: &registry,
        pools: &shared,
        spaces: None,
    };
    let filled = |space: &str| {
        one(
            &pg,
            &format!(
                "SELECT count(*) FROM note WHERE \"$space\" = '{space}' AND heading IS NOT NULL"
            ),
        )
    };

    // Acme's walk stops at its budget: 25 of acme's rows, none of beta's.
    let moved = dual_writes::run(
        &cx,
        "acme",
        &plan,
        &with(Some(script.clone()), 25, Some(1)),
        WEEK,
        OWNER,
    )
    .await
    .expect("acme's walk starts");
    assert_eq!(moved.phase, MovePhase::Backfilling, "{moved:?}");
    assert_eq!(filled("acme"), "25");
    assert_eq!(filled("beta"), "0");
    assert_eq!(
        one(
            &pg,
            "SELECT space || ' ' || rows_done || ' of ' || rows_total FROM \"$backfills\" \
             WHERE field = 'heading'"
        ),
        "acme 25 of 60",
        "the walk's cursor is acme's"
    );

    // Both write on 1.0.0: acme's edit empties a row its walk filled; beta's
    // writes land, their column empty, never refused.
    let ax = moving_node(&registry, &pg.db, &notes_x(), "acme", false).await;
    ax.write(r#"editNote($id: "a010", $rev: 1, $title: "edited")"#)
        .await
        .expect("acme's edit lands");
    let bx = plain_node(&pg.db, &notes_x(), "beta").await;
    bx.write(r#"addNote($title: "beta late")"#)
        .await
        .expect("beta's write lands");

    // Acme again: it resumes, catches up, switches.
    let moved = dual_writes::run(
        &cx,
        "acme",
        &plan,
        &with(Some(script.clone()), 25, None),
        WEEK,
        OWNER,
    )
    .await
    .expect("acme moves");
    assert_eq!(moved.phase, MovePhase::Soaking, "{moved:?}");
    assert_eq!(pinned(&registry, "acme").await, "1.1.0");
    assert_eq!(pinned(&registry, "beta").await, "1.0.0");
    assert_eq!(
        one(
            &pg,
            "SELECT count(*) FROM note WHERE \"$space\" = 'acme' \
             AND heading IS DISTINCT FROM upper(title)"
        ),
        "0"
    );
    assert_eq!(calls_of(&script, "acme/a000"), 1, "resumed, not restarted");
    assert_eq!(calls_of(&script, "acme/a010"), 2, "the emptied row again");
    assert!(
        script
            .rows_of("headline")
            .iter()
            .all(|r| r.starts_with("acme/")),
        "acme's move reads acme's rows alone"
    );
    assert_eq!(filled("beta"), "0", "beta's rows untouched");
    assert_eq!(filled("gamma"), "0", "gamma's rows untouched");

    // Beta still writes on 1.0.0 while acme soaks on 1.1.0.
    bx.write(r#"addNote($title: "beta later")"#)
        .await
        .expect("beta writes on 1.0.0 beside acme on 1.1.0");
    let err = dual_writes::close(&cx, "acme", OWNER)
        .await
        .expect_err("beta serves 1.0.0");
    assert_eq!(err.class(), "soak_shared", "{err}");

    // Beta moves later, on its own walk.
    let moved = dual_writes::run(
        &cx,
        "beta",
        &plan,
        &with(Some(script.clone()), 25, None),
        WEEK,
        OWNER,
    )
    .await
    .expect("beta moves");
    assert_eq!(moved.phase, MovePhase::Soaking, "{moved:?}");
    assert_eq!(
        one(
            &pg,
            "SELECT count(*) FROM note WHERE \"$space\" = 'beta' \
             AND heading IS DISTINCT FROM upper(title)"
        ),
        "0"
    );
    assert_eq!(filled("beta"), "42");
    assert_eq!(
        one(
            &pg,
            "SELECT string_agg(space || ':' || state, ',' ORDER BY space) FROM \"$backfills\" \
             WHERE field = 'heading'"
        ),
        "acme:done,beta:done"
    );

    // The deployment's own space on 1.0.0: named like any space there, with
    // the rollout that moves it.
    Versions::on(&registry)
        .pin_own("home", "1.0.0", 1, OWNER, 20)
        .await
        .expect("own on 1.0.0");
    let err = dual_writes::close(&cx, "acme", OWNER)
        .await
        .expect_err("the own space serves 1.0.0");
    assert_eq!(err.class(), "soak_shared", "{err}");
    assert!(err.to_string().contains("home"), "{err}");
    assert!(err.to_string().contains("a rollout to `1.1.0`"), "{err}");
    Versions::on(&registry)
        .pin_own("home", "1.1.0", 1, OWNER, 21)
        .await
        .expect("own on 1.1.0");

    // Gamma's rows: no move fills them.
    let err = dual_writes::close(&cx, "acme", OWNER)
        .await
        .expect_err("gamma's rows are empty");
    assert_eq!(err.class(), "function_fill_rows_left", "{err}");
    assert!(err.to_string().contains("`gamma` (3 rows)"), "{err}");
    pg.exec("DELETE FROM note WHERE \"$space\" = 'gamma'")
        .expect("gamma leaves");

    let closed = dual_writes::close(&cx, "acme", OWNER)
        .await
        .expect("the soaks close together");
    assert!(closed.closed);
    assert_eq!(closed.together, vec!["beta".to_string()]);
    assert_eq!(
        one(
            &pg,
            "SELECT is_nullable FROM information_schema.columns WHERE table_name = 'note' \
             AND column_name = 'heading'"
        ),
        "NO"
    );
}

// ── the deployment's own space, and a rollback, through the rollout ─────

use ordo_evolution::deployment_ops::DeploymentOps;
use ordo_evolution::rollouts::{self, RolloutKind, Rollouts, StartOptions, Strategy};

/// The deployment over `registry`, the deployment's own database, its own
/// space `home`, running `script` as its backend functions.
fn ops_with(registry: &Pool, script: Arc<Script>) -> Arc<DeploymentOps> {
    let ops = DeploymentOps::new(
        registry.clone(),
        Arc::new(ordo_exec::route::SinglePool::new(registry.clone())),
        "home",
    );
    let _ = ops
        .backfill_functions
        .set(script as Arc<dyn BackfillFunctions>);
    ops
}

/// Store one backfill setting, as `ordo versions set` does.
async fn set(registry: &Pool, setting: &str, value: &str) {
    ordo_evolution::backfill::set_setting(registry, setting, Some(value), OWNER, "test", 1)
        .await
        .expect("set");
}

/// **The deployment's own space fills its rows and moves at the
/// rollout's step** (board task `evolution-3-refusals-still-in-place`,
/// ask 4, ruled "ok"). A rollout to 1.1.0, whose step fills `heading` by
/// `headline`, starts with the deployment's own database on 1.0.0. Each
/// turn walks 25 rows. The own space waits for a tenant's copy; it writes
/// a note on 1.0.0 meanwhile, its `heading` emptied. Then its step walks
/// its rows alone, the late note among them, holds the writes for its last
/// catch-up, and moves its pin, with no soak; "active" follows at the end. No row of another space is
/// called by its walk. The soaks then close together and `NOT NULL` lands.
#[tokio::test(flavor = "multi_thread")]
async fn the_deployments_own_space_fills_its_rows_and_moves_at_the_rollouts_step() {
    let (pg, registry) = shared_deployment("ordo_bfm_own_step").await;
    pg.exec(
        "DELETE FROM note WHERE \"$space\" = 'gamma'; \
         INSERT INTO note (\"$space\", id, rev, title) \
         SELECT 'home', 'h' || i, 1, 'home ' || i FROM generate_series(0, 4) i",
    )
    .expect("the own space's rows");
    Versions::on(&registry)
        .activate("1.0.0", OWNER, ordo_commandlog::Timestamp(13))
        .await
        .expect("1.0.0 active");
    evolve::evolve(
        &registry,
        "1.0.0",
        "1.1.0",
        &options("note.heading=fn headline", "", false),
        None,
        OWNER,
        1,
    )
    .await
    .expect("stores");
    set(&registry, "backfill.chunk_rows", "25").await;
    set(&registry, "backfill.budget", "1").await;
    let script = headline();
    let ops = ops_with(&registry, script.clone());
    let all = StartOptions {
        strategy: Some(Strategy::All),
        ..Default::default()
    };
    let r = Rollouts::on(&registry)
        .start("1.1.0", &all, OWNER, 100)
        .await
        .expect("a rollout starts on a function step there");

    // The first turn: both tenants' walks under their budget; the own
    // space waits for a copy.
    let t = rollouts::tick(&ops, "n", 101).await.expect("tick");
    assert!(!t.deployment_moved, "{t:?}");
    let step = |r: i64| {
        let registry = registry.clone();
        async move {
            Rollouts::on(&registry)
                .status(Some(r))
                .await
                .expect("status")
                .expect("the rollout")
                .deployment
                .expect("its own step")
        }
    };
    assert_eq!(step(r.id).await.state, rollouts::TenantState::Waiting);

    // The own space writes on 1.0.0: its `heading` is emptied.
    let home = plain_node(&pg.db, &notes_x(), "home").await;
    home.write(r#"addNote($title: "home late")"#)
        .await
        .expect("the own space writes on 1.0.0");
    assert_eq!(
        one(
            &pg,
            "SELECT count(*) FROM note WHERE \"$space\" = 'home' AND heading IS NOT NULL"
        ),
        "0"
    );

    let mut finished = false;
    for at in 102..120 {
        let t = rollouts::tick(&ops, "n", at).await.expect("tick");
        if t.finished {
            finished = true;
            break;
        }
    }
    assert!(finished, "the rollout finishes");
    let s = step(r.id).await;
    assert_eq!(s.state, rollouts::TenantState::Moved, "{s:?}");
    let own = Versions::on(&registry).own_pin().await.expect("read");
    assert_eq!(
        own.map(|(s, v, _)| (s, v)),
        Some(("home".to_string(), "1.1.0".to_string()))
    );
    assert_eq!(
        Versions::on(&registry)
            .active_version()
            .await
            .expect("active")
            .as_deref(),
        Some("1.1.0")
    );
    // Every row of the own space holds its value, the late one too.
    assert_eq!(
        one(
            &pg,
            "SELECT count(*) FROM note WHERE \"$space\" = 'home' \
             AND heading IS DISTINCT FROM upper(title)"
        ),
        "0"
    );
    assert_eq!(
        one(&pg, "SELECT count(*) FROM note WHERE \"$space\" = 'home'"),
        "6"
    );
    assert_eq!(
        one(
            &pg,
            "SELECT state FROM \"$backfills\" WHERE field = 'heading' AND space = 'home'"
        ),
        "done",
        "its walk is its own"
    );
    assert_eq!(calls_of(&script, "home/h0"), 1, "a home row is called once");
    // No soak of its own: the own space has no move.
    assert!(Versions::on(&registry)
        .dual_move("home")
        .await
        .expect("read")
        .is_none());

    // The soaks close together: no space there serves 1.0.0.
    registry
        .rows("UPDATE \"$moves\" SET soak_until = 1")
        .await
        .expect("due");
    let shared = ordo_exec::route::SinglePool::new(registry.clone());
    let cx = MoveContext {
        control: &registry,
        pools: &shared,
        spaces: None,
    };
    let ctx = with(Some(script.clone()), 25, None);
    let mut closed = dual_writes::close_due_with(&cx, Some(&ctx)).await;
    closed.sort();
    assert_eq!(closed, ["acme", "beta"]);
    assert_eq!(
        one(
            &pg,
            "SELECT is_nullable FROM information_schema.columns WHERE table_name = 'note' \
             AND column_name = 'heading'"
        ),
        "NO"
    );
}

/// The deployment's own database on `whole("")`, `split()` stored, the
/// split's step rendered with `firstName` and its reverse `joinName`, and
/// each of `tenants` with 2 people there, pinned to 1.0.0 and moved to
/// 1.1.0 in a week's soak. The step.
async fn people_moved(
    stem: &str,
    tenants: &[&str],
    script: &Arc<Script>,
) -> (Pg, Pool, evolve::StoredPlan) {
    let (pg, registry) = empty(&format!("{stem}_reg")).await;
    ordo_evolution::tenants::ensure_table(&registry)
        .await
        .expect("$spaces");
    let first = store(&registry, &whole("")).await;
    store(&registry, &split()).await;
    let (_, created) = sa::apply(&registry, &first, "test", "test").await;
    assert!(created.is_ok(), "{created:?}");
    for (i, t) in tenants.iter().enumerate() {
        assert!(
            ordo_evolution::tenants::reserve(&registry, t, t, "dev:ada", 10 + i as u64, None)
                .await
                .expect("reserved")
        );
        ordo_evolution::tenants::activate(&registry, t, 11)
            .await
            .expect("active");
        Versions::on(&registry)
            .pin(t, "1.0.0", OWNER, 12)
            .await
            .expect("on 1.0.0");
        pg.exec(&format!(
            "INSERT INTO person (\"$space\", id, rev, \"fullName\") VALUES \
             ('{t}', '{t}1', 1, 'Ada Lovelace'), ('{t}', '{t}2', 1, 'Grace Hopper')"
        ))
        .expect("rows");
    }
    // The deployment's own space's people, there before any move.
    pg.exec(
        "INSERT INTO person (\"$space\", id, rev, \"fullName\") VALUES \
         ('home', 'h1', 1, 'Edsger Dijkstra'), ('home', 'h2', 1, 'Alan Turing')",
    )
    .expect("the own space's rows");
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
    let shared = ordo_exec::route::SinglePool::new(registry.clone());
    let cx = MoveContext {
        control: &registry,
        pools: &shared,
        spaces: None,
    };
    let ctx = with(Some(script.clone()), 10, None);
    for t in tenants {
        let moved = dual_writes::run(&cx, t, &plan, &ctx, WEEK, OWNER)
            .await
            .expect("moves");
        assert_eq!(moved.phase, MovePhase::Soaking, "{t}: {moved:?}");
    }
    (pg, registry, plan)
}

/// How many rows of `space` `joinName` was called over.
fn joins_of(script: &Script, space: &str) -> usize {
    script
        .rows_of("joinName")
        .iter()
        .filter(|r| r.starts_with(&format!("{space}/")))
        .count()
}

/// **A rollback across a reverse function, over every tenant** (board
/// task `evolution-3-refusals-still-in-place`, ask 3, ruled "yes, but also
/// this can exist per individual tenant"). Five tenants on the deployment's
/// own database soak on a split whose reverse is `joinName`; two write on
/// 1.1.0. `e` reverts on its own first. `ordo rollback` opens a rollback
/// in `$rollouts` for the 4 still soaking, and reverts none itself. With
/// `backfill.concurrency` 2, its turn reverts 3 tenants, never more than 2
/// at once; `d`, held, waits; `ordo rollout status` counts 3 done and 1
/// left. Stopped (aborted) and rolled back again, the new rollback holds
/// `d` alone, reverts it, and calls `joinName` over no row of the others
/// again. Every row 1.1.0 wrote reads whole on 1.0.0.
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_reverts_every_tenant_by_its_reverse_function_and_resumes() {
    let script = people_script();
    let tenants = ["a", "b", "c", "d", "e"];
    let (pg, registry, _plan) = people_moved("ordo_bfm_rollback", &tenants, &script).await;
    for t in ["b", "c"] {
        let y = moving_node(&registry, &pg.db, &split(), t, true).await;
        y.write(&format!(
            r#"editPerson($id: "{t}1", $rev: 1, $first: "Augusta", $last: "Lovelace")"#
        ))
        .await
        .expect("an edit on 1.1.0 lands");
    }
    let shared = ordo_exec::route::SinglePool::new(registry.clone());
    let cx = MoveContext {
        control: &registry,
        pools: &shared,
        spaces: None,
    };

    // One tenant on its own.
    script.calls.lock().unwrap().clear();
    dual_writes::revert_with(&cx, "e", OWNER, Some(&with(Some(script.clone()), 10, None)))
        .await
        .expect("e reverts on its own");
    assert_eq!(pinned(&registry, "e").await, "1.0.0");

    // `ordo rollback`: a rollback opens for the 4 still soaking.
    let back =
        ordo_evolution::rollouts::roll_back_soaks(&registry, Some(&shared), None, "1.0.0", OWNER)
            .await
            .expect("opens");
    assert!(back.back.is_empty(), "{back:?}");
    let (id, queued) = back.rollback.expect("a rollback");
    assert_eq!(queued, ["a", "b", "c", "d"]);
    for t in ["a", "b", "c", "d"] {
        assert_eq!(pinned(&registry, t).await, "1.1.0", "{t} waits for a turn");
    }

    set(&registry, "backfill.concurrency", "2").await;
    set(&registry, "backfill.per_database", "4").await;
    let r = Rollouts::on(&registry);
    r.hold("d", Some("checked last"), OWNER, 100)
        .await
        .expect("held");
    let ops = ops_with(&registry, script.clone());
    script.calls.lock().unwrap().clear();
    let t = rollouts::tick(&ops, "n", 101).await.expect("tick");
    let mut moved = t.moved.clone();
    moved.sort();
    assert_eq!(moved, ["a", "b", "c"], "{t:?}");
    assert_eq!(t.at_once, 2, "backfill.concurrency holds: {t:?}");
    // `joinName` runs over the one row 1.1.0 wrote in `b` and in `c`, once.
    for (t, rows) in [("a", 0), ("b", 1), ("c", 1)] {
        assert_eq!(pinned(&registry, t).await, "1.0.0", "{t}");
        assert_eq!(joins_of(&script, t), rows, "{t}");
    }
    assert_eq!(pinned(&registry, "d").await, "1.1.0");
    let s = r.status(Some(id)).await.expect("status").expect("it");
    assert_eq!(s.rollout.kind, RolloutKind::Rollback);
    assert_eq!(
        s.counts.get("moved").copied().unwrap_or(0),
        3,
        "{:?}",
        s.counts
    );
    assert_eq!(s.pending(), 1, "{:?}", s.counts);

    // Stopped, and rolled back again: only `d` is left, and only `d` runs.
    r.abort("stopped to look", 102).await.expect("aborted");
    let back =
        ordo_evolution::rollouts::roll_back_soaks(&registry, Some(&shared), None, "1.0.0", OWNER)
            .await
            .expect("opens again");
    let (again, queued) = back.rollback.expect("a rollback");
    assert_ne!(again, id);
    assert_eq!(queued, ["d"]);
    r.hold("d", None, OWNER, 103).await.expect("lifted");
    script.calls.lock().unwrap().clear();
    let t = rollouts::tick(&ops, "n", 104).await.expect("tick");
    assert_eq!(t.moved, ["d"], "{t:?}");
    assert!(t.finished, "{t:?}");
    assert_eq!(pinned(&registry, "d").await, "1.0.0");
    for t in ["a", "b", "c", "e"] {
        assert_eq!(joins_of(&script, t), 0, "{t} is never reverted again");
    }

    // Every row 1.1.0 wrote reads whole on 1.0.0.
    assert_eq!(
        one(
            &pg,
            "SELECT string_agg(\"$space\" || ':' || \"fullName\", ',' ORDER BY \"$space\") \
             FROM person WHERE id IN ('b1', 'c1')"
        ),
        "b:Augusta Lovelace,c:Augusta Lovelace"
    );
    assert_eq!(
        one(
            &pg,
            "SELECT count(*) FROM person WHERE \"fullName\" IS NULL"
        ),
        "0"
    );
}

/// **The deployment's own space put back by a rollback, by its reverse
/// function** (board task `evolution-3-refusals-still-in-place`, asks 3
/// and 4). Tenant `a` soaks on the split; the own space takes the step at
/// its rollout step, its rows filled by `firstName`, and edits a person on
/// 1.1.0. A rollback with no functions on the node is refused by name
/// before anything moves. With them, `joinName` runs over the one row the
/// own space wrote on 1.1.0, the activation moves it back to 1.0.0, and
/// the row reads whole there.
#[tokio::test(flavor = "multi_thread")]
async fn the_deployments_own_space_is_put_back_by_its_reverse_function() {
    let script = people_script();
    let (pg, registry, plan) = people_moved("ordo_bfm_own_back", &["a"], &script).await;
    let shared = ordo_exec::route::SinglePool::new(registry.clone());
    let cx = MoveContext {
        control: &registry,
        pools: &shared,
        spaces: None,
    };
    let ctx = with(Some(script.clone()), 10, None);
    let moved = dual_writes::move_own_space(&cx, "home", &plan, &ctx, 1, OWNER)
        .await
        .expect("the own space takes the step");
    assert!(matches!(moved, dual_writes::OwnStep::Moved(_)), "{moved:?}");
    assert_eq!(
        one(
            &pg,
            "SELECT string_agg(first || '|' || last, ',' ORDER BY id) FROM person \
             WHERE \"$space\" = 'home'"
        ),
        "Edsger|Dijkstra,Alan|Turing"
    );
    let home = plain_node(&pg.db, &split(), "home").await;
    home.write(r#"editPerson($id: "h1", $rev: 1, $first: "Ada", $last: "Lovelace")"#)
        .await
        .expect("the own space writes on 1.1.0");

    // No functions: refused, and the own space stays.
    let err = dual_writes::OwnBack::before(&registry, "1.0.0", None)
        .await
        .expect_err("no functions");
    assert_eq!(err.class(), "reverse_function_revert", "{err}");
    assert!(err.to_string().contains("--direct"), "{err}");

    script.calls.lock().unwrap().clear();
    let own = dual_writes::OwnBack::before(&registry, "1.0.0", Some(&ctx))
        .await
        .expect("the first walk")
        .expect("the own space goes back by its function");
    Versions::on(&registry)
        .activate("1.0.0", OWNER, ordo_commandlog::Timestamp(30))
        .await
        .expect("the rollback's activation");
    assert_eq!(
        Versions::on(&registry)
            .own_pin()
            .await
            .expect("read")
            .map(|(_, v, _)| v)
            .as_deref(),
        Some("1.0.0")
    );
    own.after(&registry, &ctx).await.expect("the last walk");
    assert_eq!(script.rows_of("joinName"), ["home/h1"]);
    assert_eq!(
        one(&pg, "SELECT \"fullName\" FROM person WHERE id = 'h1'"),
        "Ada Lovelace"
    );
}
