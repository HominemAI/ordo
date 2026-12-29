//! **An entity becomes a tree while tenants write** (`forward-gaps` ask 5;
//! `plan-schema-evolution.md` B9), and a field takes the migration day in a
//! move (ask 3), against real Postgres:
//!
//! - a parent the version before moves during the copy moves its whole
//!   subtree: every row below it takes its new place before the tenant
//!   serves the tree;
//! - in the soak the new version keeps the places, a revert keeps every
//!   write, and a second move sees what the version before wrote since;
//! - another tenant's rows are left alone until its own move;
//! - a cycle written during the move keeps the tenant on the version
//!   before, naming the rows;
//! - a value the migration gave is never given again by a later write.
//!
//! A regression looks like a child under a path its parent left, a tenant
//! serving a row with no path, or a due date that moves when the title does.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use ordo_conformance::Pg;
use ordo_evolution::dual_writes::{self, MoveContext};
use ordo_evolution::evolve;
use ordo_evolution::schema_apply::{Choices, Program};
use ordo_evolution::versions::{MovePhase, Versions};
use ordo_exec::{Pool, PoolConfig};

const OWNER: &str = "deployment-owner:ada";
const WEEK: u64 = 7 * 86_400;

fn shop(version: &str, tree: &str) -> String {
    format!(
        "domain shop @ {version}\n\nentity category {{\n  name: text\n  \
         parent -> category?{tree}\n}}\n\n\
         op all unbounded =\n  category[id]\n\n\
         op put($id: id, $parent: id) =\n  set category(id == $id) {{ parent: $parent }}\n\n\
         op free($id: id) =\n  set category(id == $id) {{ parent: null }}\n\n\
         op add($name: text, $parent: id) =\n  \
         set category {{ name: $name, parent: $parent }}\n"
    )
}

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

/// The deployment's own database, `acme` and `beta` reserved, `x` applied
/// and active, `y` stored.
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
    let (_, created) = ordo_evolution::schema_apply::apply(&pool, &first, OWNER, "test").await;
    assert!(
        matches!(
            created,
            Ok(ordo_evolution::schema_apply::Applied::Created(_))
        ),
        "{created:?}"
    );
    for t in ["acme", "beta"] {
        Versions::on(&pool)
            .pin(t, "1.0.0", OWNER, 12)
            .await
            .expect("on 1.0.0");
    }
    (pg, pool)
}

/// A real write node over `db` serving `source`, writing as `space`, with
/// no overlay of its own: the database's `$fills` says what to keep.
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
            format!("{space}_"),
            std::sync::Arc::new(|| 1),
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

/// Chunks of 1 row, at most `budget` of them.
fn chunks(budget: Option<u32>) -> evolve::StepContext {
    evolve::StepContext {
        settings: ordo_evolution::backfill::BackfillSettings {
            chunk_rows: 1,
            budget,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn grow(pg: &Pg, space: &str, rows: &[(&str, &str)]) {
    for (id, parent) in rows {
        let parent = if *parent == "-" {
            "NULL".to_string()
        } else {
            format!("'{parent}'")
        };
        pg.exec(&format!(
            "INSERT INTO category (\"$space\", id, rev, name, parent) \
             VALUES ('{space}', '{id}', 1, '{id}', {parent})"
        ))
        .expect("a row");
    }
}

fn paths(pg: &Pg, space: &str) -> String {
    one(
        pg,
        &format!(
            "SELECT string_agg(coalesce(\"$path\" || depth, '-'), ' ' ORDER BY id) \
             FROM category WHERE \"$space\" = '{space}' AND id = name"
        ),
    )
}

async fn plan_of(pool: &Pool, choices: &Choices) -> evolve::StoredPlan {
    evolve::evolve(pool, "1.0.0", "1.1.0", choices, None, OWNER, 1)
        .await
        .expect("stores")
        .plan
}

/// The whole life of a move, on the database two tenants share.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_becomes_a_tree_while_both_versions_write() {
    let (flat, tree) = (shop("1.0.0", ""), shop("1.1.0", " tree"));
    let (pg, pool) = deployment("ordo_tree_move", &flat, &tree).await;
    let rows = [("a", "-"), ("b", "a"), ("c", "b"), ("d", "-")];
    grow(&pg, "acme", &rows);
    grow(&pg, "beta", &rows);
    grow(&pg, "home", &rows);
    let plan = plan_of(&pool, &Choices::default()).await;
    let shared = ordo_exec::route::SinglePool::new(pool.clone());
    let cx = MoveContext {
        control: &pool,
        pools: &shared,
        spaces: None,
    };
    let acme_x = node(&pg.db, &flat, "acme").await;
    let acme_y = node(&pg.db, &tree, "acme").await;
    let beta_x = node(&pg.db, &flat, "beta").await;

    // The copy stops after 3 rows: a, b and c have their places.
    let m = dual_writes::run(&cx, "acme", &plan, &chunks(Some(3)), WEEK, OWNER)
        .await
        .expect("the copy starts");
    assert_eq!(m.phase, MovePhase::Backfilling, "{m:?}");
    assert_eq!(paths(&pg, "acme"), "a/0 a/b/1 a/b/c/2 -");
    // 1.0.0 moves b, behind the cursor. c is not written, and its place
    // changes with b's.
    acme_x
        .write(r#"put($id: "b", $parent: "d")"#)
        .await
        .expect("1.0.0 writes");
    assert_eq!(paths(&pg, "acme"), "a/0 - a/b/c/2 -");
    let m = dual_writes::run(&cx, "acme", &plan, &chunks(None), WEEK, OWNER)
        .await
        .expect("acme moves");
    assert_eq!(m.phase, MovePhase::Soaking, "{m:?}");
    assert_eq!(paths(&pg, "acme"), "a/0 d/b/1 d/b/c/2 d/0");
    assert_eq!(paths(&pg, "beta"), "- - - -", "beta has not moved");

    // The soak: 1.1.0 keeps the places, beta still writes 1.0.0.
    acme_y
        .write(r#"put($id: "b", $parent: "a")"#)
        .await
        .expect("1.1.0 writes");
    assert_eq!(paths(&pg, "acme"), "a/0 a/b/1 a/b/c/2 d/0");
    acme_y
        .write(r#"add($name: "new", $parent: "c")"#)
        .await
        .expect("1.1.0 adds");
    assert_eq!(
        one(&pg, "SELECT depth FROM category WHERE name = 'new'"),
        "3"
    );
    beta_x
        .write(r#"put($id: "c", $parent: "d")"#)
        .await
        .expect("beta writes");

    // A revert keeps the writes, and the next move reads them again.
    let back = dual_writes::revert(&cx, "acme", OWNER)
        .await
        .expect("reverts");
    assert_eq!(back.phase, MovePhase::Gated);
    assert_eq!(
        one(
            &pg,
            "SELECT parent FROM category WHERE \"$space\" = 'acme' AND id = 'b'"
        ),
        "a"
    );
    acme_x
        .write(r#"put($id: "a", $parent: "d")"#)
        .await
        .expect("1.0.0 writes again");
    // A cycle 1.0.0 allows: the tenant stays, and the rows are named.
    acme_x
        .write(r#"put($id: "d", $parent: "c")"#)
        .await
        .expect("1.0.0 allows a cycle");
    let err = dual_writes::run(&cx, "acme", &plan, &chunks(None), WEEK, OWNER)
        .await
        .expect_err("not a tree");
    assert_eq!(err.class(), "tree_rows_broken", "{err}");
    assert!(
        err.to_string().contains("acme/d: it is in a cycle"),
        "{err}"
    );
    acme_x
        .write(r#"free($id: "d")"#)
        .await
        .expect("1.0.0 frees it");
    let m = dual_writes::run(&cx, "acme", &plan, &chunks(None), WEEK, OWNER)
        .await
        .expect("acme moves again");
    assert_eq!(m.phase, MovePhase::Soaking, "{m:?}");
    assert_eq!(paths(&pg, "acme"), "d/a/1 d/a/b/2 d/a/b/c/3 d/0");
    assert_eq!(
        one(
            &pg,
            "SELECT \"$path\" LIKE 'd/a/b/c/%' FROM category WHERE name = 'new'"
        ),
        "t"
    );

    let m = dual_writes::run(&cx, "beta", &plan, &chunks(None), WEEK, OWNER)
        .await
        .expect("beta moves");
    assert_eq!(m.phase, MovePhase::Soaking, "{m:?}");
    assert_eq!(paths(&pg, "beta"), "a/0 a/b/1 d/c/1 d/0");

    // The deployment's own space takes its rows at its own step.
    let own = dual_writes::move_own_space(&cx, "home", &plan, &chunks(None), 1, OWNER)
        .await
        .expect("the own space moves");
    assert!(matches!(own, dual_writes::OwnStep::Moved(_)), "{own:?}");
    assert_eq!(paths(&pg, "home"), "a/0 a/b/1 a/b/c/2 d/0");

    // The soaks close together, and the place is required.
    dual_writes::close(&cx, "acme", OWNER)
        .await
        .expect("closes");
    assert_eq!(
        one(
            &pg,
            "SELECT count(*) FROM information_schema.columns WHERE table_name = 'category' \
             AND column_name IN ('$path', 'depth') AND is_nullable = 'NO'"
        ),
        "2"
    );
}

/// **A cycle there before the move opens**: nothing is expanded, and the
/// tenant stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_does_not_open_over_rows_that_are_not_a_tree() {
    let (flat, tree) = (shop("1.0.0", ""), shop("1.1.0", " tree"));
    let (pg, pool) = deployment("ordo_tree_move_bad", &flat, &tree).await;
    grow(&pg, "acme", &[("a", "-"), ("b", "a")]);
    pg.exec("UPDATE category SET parent = 'b' WHERE id = 'a'")
        .expect("a cycle");
    let plan = plan_of(&pool, &Choices::default()).await;
    let shared = ordo_exec::route::SinglePool::new(pool.clone());
    let cx = MoveContext {
        control: &pool,
        pools: &shared,
        spaces: None,
    };
    let err = dual_writes::run(&cx, "acme", &plan, &chunks(None), WEEK, OWNER)
        .await
        .expect_err("not a tree");
    assert_eq!(err.class(), "tree_rows_broken", "{err}");
    assert!(err.to_string().contains("acme/a"), "{err}");
    assert!(Versions::on(&pool)
        .dual_move("acme")
        .await
        .expect("read")
        .is_none());
}

fn notes(version: &str, field: &str, given: &str) -> String {
    format!(
        "domain notes @ {version}\n\nentity note {{\n  title: text\n{field}}}\n\n\
         op all unbounded =\n  note[id]\n\n\
         op add($title: text) =\n  set note {{ title: $title{given} }}\n\n\
         op retitle($id: id, $title: text) =\n  set note(id == $id) {{ title: $title }}\n"
    )
}

/// **The migration day is given once** (ask 3): a row the version before
/// adds during the move gets it, and a row that has a value keeps it when
/// the version before writes the row again.
#[tokio::test(flavor = "multi_thread")]
async fn the_migration_day_is_given_once_while_tenants_write() {
    let flat = notes("1.0.0", "", "");
    let due = notes(
        "1.1.0",
        "  due: date\n  code: id\n",
        ", due: 2030-01-01, code: \"x\"",
    );
    let (pg, pool) = deployment("ordo_stamp_move", &flat, &due).await;
    pg.exec(
        "INSERT INTO note (\"$space\", id, rev, title) VALUES ('acme', 'n1', 1, 'one'), \
         ('beta', 'n1', 1, 'one'), ('beta', 'n2', 1, 'two')",
    )
    .expect("rows");
    let choices =
        evolve::typed_options("", "note.due=today;note.code=newid", "", "").expect("options");
    let plan = plan_of(&pool, &choices).await;
    let shared = ordo_exec::route::SinglePool::new(pool.clone());
    let cx = MoveContext {
        control: &pool,
        pools: &shared,
        spaces: None,
    };
    let m = dual_writes::run(&cx, "acme", &plan, &chunks(None), WEEK, OWNER)
        .await
        .expect("acme moves");
    assert_eq!(m.phase, MovePhase::Soaking, "{m:?}");
    assert_eq!(one(&pg, "SELECT count(DISTINCT code) FROM note"), "3");
    pg.exec("UPDATE note SET due = DATE '2020-02-02' WHERE \"$space\" = 'beta' AND id = 'n1'")
        .expect("given on another day");
    let code = one(
        &pg,
        "SELECT code FROM note WHERE \"$space\" = 'beta' AND id = 'n1'",
    );
    let beta = node(&pg.db, &flat, "beta").await;
    beta.write(r#"retitle($id: "n1", $title: "again")"#)
        .await
        .expect("1.0.0 writes");
    beta.write(r#"add($title: "late")"#)
        .await
        .expect("1.0.0 adds");
    assert_eq!(
        one(
            &pg,
            "SELECT due || ' ' || code FROM note WHERE title = 'again'"
        ),
        format!("2020-02-02 {code}")
    );
    assert_eq!(
        one(
            &pg,
            "SELECT count(*) FROM note WHERE title = 'late' AND code IS NOT NULL \
             AND due = (now() AT TIME ZONE 'UTC')::date"
        ),
        "1"
    );
}
