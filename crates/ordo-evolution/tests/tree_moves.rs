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
         set category {{ name: $name, parent: $parent }}\n\n\
         {}",
        if tree.is_empty() {
            ""
        } else {
            "op prune($id: id) =\n  del category { id: $id } subtree\n"
        }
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

    // The deployment's own space takes its rows at its own step. 1.0.0
    // moves b behind the cursor of its walk, and c's place goes with it.
    let home_x = node(&pg.db, &flat, "home").await;
    let own = dual_writes::move_own_space(&cx, "home", &plan, &chunks(Some(3)), 1, OWNER)
        .await
        .expect("the own space starts");
    assert!(matches!(own, dual_writes::OwnStep::Filling(_)), "{own:?}");
    home_x
        .write(r#"put($id: "b", $parent: "d")"#)
        .await
        .expect("1.0.0 writes the own space");
    let own = dual_writes::move_own_space(&cx, "home", &plan, &chunks(None), 1, OWNER)
        .await
        .expect("the own space moves");
    assert!(matches!(own, dual_writes::OwnStep::Moved(_)), "{own:?}");
    assert_eq!(paths(&pg, "home"), "a/0 d/b/1 d/b/c/2 d/0");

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

// ── a direct run, and what the version before writes until it ends ───────

/// A node of `space` as a serving node writes: under the epoch of its pin.
async fn pinned_node(pg: &Pg, source: &str, space: &str, epoch: i64) -> Node {
    let mut n = node(&pg.db, source, space).await;
    n.exec.pool = n
        .exec
        .pool
        .for_space(&ordo_crypto::SpaceId(space.to_string()))
        .with_pin_epoch(epoch);
    n
}

async fn epoch_of(pool: &Pool, space: &str) -> i64 {
    let (pins, _) = Versions::on(pool).all_pins().await.expect("the pins");
    pins.into_iter()
        .find(|(s, _, _)| s == space)
        .map(|(_, _, e)| e)
        .unwrap_or_else(|| panic!("{space} has a pin"))
}

const ROWS: [(&str, &str); 4] = [("a", "-"), ("b", "a"), ("c", "b"), ("d", "-")];

/// `acme`, `beta` and the deployment's own space `home` on 1.0.0, which is
/// active, and the tree step run directly on their database, as `ordo
/// evolve --run` runs it. 1.0.0 still serves all 3.
async fn ran(stem: &str) -> (Pg, Pool) {
    let (flat, tree) = (shop("1.0.0", ""), shop("1.1.0", " tree"));
    let (pg, pool) = deployment(stem, &flat, &tree).await;
    let v = Versions::on(&pool);
    v.activate("1.0.0", OWNER, ordo_commandlog::Timestamp(13))
        .await
        .expect("1.0.0 is active");
    v.own_pin_made("home", OWNER, 14).await.expect("a pin");
    for s in ["acme", "beta", "home"] {
        grow(&pg, s, &ROWS);
    }
    let plan = plan_of(&pool, &Choices::default()).await;
    evolve::run_step_with(&pool, &pool, "default", &plan, OWNER, &chunks(None))
        .await
        .expect("the step runs");
    for s in ["acme", "beta", "home"] {
        assert_eq!(paths(&pg, s), "a/0 a/b/1 a/b/c/2 d/0", "{s}");
    }
    (pg, pool)
}

/// **What the version before moves after a direct run is placed at the
/// activation**, for a tenant and for the deployment's own space. A
/// regression deletes rows: `b` and `c` keep the path under `a` they left,
/// so deleting `a` with its subtree takes them.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_moved_between_a_direct_run_and_the_activation_is_placed() {
    let (pg, pool) = ran("ordo_tree_window").await;
    for s in ["acme", "home"] {
        let x = pinned_node(&pg, &shop("1.0.0", ""), s, epoch_of(&pool, s).await).await;
        x.write(r#"put($id: "b", $parent: "d")"#)
            .await
            .expect("1.0.0 still writes");
        // It cannot add one: the place is required, and it gives none.
        x.write(r#"add($name: "new", $parent: "d")"#)
            .await
            .expect_err("a row with no place");
    }
    Versions::on(&pool)
        .activate("1.1.0", OWNER, ordo_commandlog::Timestamp(20))
        .await
        .expect("1.1.0 is active");
    for s in ["acme", "home"] {
        let placed = paths(&pg, s);
        let y = pinned_node(&pg, &shop("1.1.0", " tree"), s, epoch_of(&pool, s).await).await;
        y.write(r#"prune($id: "a")"#)
            .await
            .expect("1.1.0 deletes a and its subtree");
        assert_eq!(
            (placed.as_str(), paths(&pg, s).as_str()),
            ("a/0 d/b/1 d/b/c/2 d/0", "d/b/1 d/b/c/2 d/0"),
            "{s}: each place at the activation, and what deleting a left"
        );
    }
    assert_eq!(paths(&pg, "beta"), "a/0 a/b/1 a/b/c/2 d/0");
}

/// **The same for a rollout's pins**, which move one space at a time.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_moved_between_a_direct_run_and_a_rollouts_pin_is_placed() {
    let (pg, pool) = ran("ordo_tree_window_rollout").await;
    let v = Versions::on(&pool);
    for (s, at) in [("home", 20), ("acme", 21)] {
        let x = pinned_node(&pg, &shop("1.0.0", ""), s, epoch_of(&pool, s).await).await;
        x.write(r#"put($id: "b", $parent: "d")"#)
            .await
            .expect("1.0.0 still writes");
        if s == "home" {
            v.pin_own("home", "1.1.0", 1, OWNER, at).await.expect("own");
        } else {
            v.pin_in_rollout(s, "1.1.0", 1, OWNER, at)
                .await
                .expect("a tenant");
        }
        assert_eq!(paths(&pg, s), "a/0 d/b/1 d/b/c/2 d/0", "{s}");
        // The version before is told the pin moved: it writes no more.
        let err = x
            .write(r#"put($id: "b", $parent: "a")"#)
            .await
            .expect_err("fenced");
        assert!(err.contains("pin"), "{s}: {err}");
    }
}

/// **A write that waits at the hold lands after the pin, under the new
/// version or not at all**, and rows written until then are placed. A
/// writer of 1.0.0 moves `b` back and forth while 1.1.0 is activated.
#[tokio::test(flavor = "multi_thread")]
async fn a_writer_of_the_version_before_meets_the_activation() {
    let (pg, pool) = ran("ordo_tree_window_writer").await;
    let mut writers = Vec::new();
    for s in ["acme", "home"] {
        let x = pinned_node(&pg, &shop("1.0.0", ""), s, epoch_of(&pool, s).await).await;
        writers.push(tokio::spawn(async move {
            let mut landed = 0;
            for to in ["d", "a"].iter().cycle() {
                match x.write(&format!(r#"put($id: "b", $parent: "{to}")"#)).await {
                    Ok(()) => landed += 1,
                    Err(e) => return (landed, e),
                }
            }
            unreachable!("the cycle does not end")
        }));
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    Versions::on(&pool)
        .activate("1.1.0", OWNER, ordo_commandlog::Timestamp(20))
        .await
        .expect("1.1.0 is active");
    for w in writers {
        let (landed, why) = tokio::time::timeout(std::time::Duration::from_secs(30), w)
            .await
            .expect("the writer is told")
            .expect("joins");
        assert!(landed > 0, "it wrote before the activation");
        assert!(why.contains("pin"), "{why}");
    }
    for s in ["acme", "home"] {
        let parent = one(
            &pg,
            &format!("SELECT parent FROM category WHERE \"$space\" = '{s}' AND id = 'b'"),
        );
        assert_eq!(
            paths(&pg, s),
            format!("a/0 {parent}/b/1 {parent}/b/c/2 d/0"),
            "{s}"
        );
    }
}

/// **An activation that cannot place the rows is refused by name**, moves
/// no pin and releases the writes: a cycle 1.0.0 wrote, and a hold past
/// its bound.
#[tokio::test(flavor = "multi_thread")]
async fn an_activation_that_cannot_place_the_rows_is_refused() {
    let (pg, pool) = ran("ordo_tree_window_refused").await;
    let v = Versions::on(&pool);
    let epoch = epoch_of(&pool, "acme").await;
    let x = pinned_node(&pg, &shop("1.0.0", ""), "acme", epoch).await;
    x.write(r#"put($id: "a", $parent: "c")"#)
        .await
        .expect("1.0.0 allows a cycle");
    let at = ordo_commandlog::Timestamp(20);
    let err = v
        .activate("1.1.0", OWNER, at)
        .await
        .expect_err("not a tree")
        .to_string();
    for part in [
        "tree_rows_broken",
        "acme/a: it is in a cycle",
        "set `parent` on the listed `category` rows",
        "`1.0.0` still serves",
    ] {
        assert!(err.contains(part), "{part}: {err}");
    }
    assert_eq!(v.active_version().await.unwrap().as_deref(), Some("1.0.0"));
    assert_eq!(epoch_of(&pool, "acme").await, epoch);
    x.write(r#"free($id: "a")"#)
        .await
        .expect("the writes were released");

    // A write in flight past the bound.
    pg.exec(
        "INSERT INTO \"$version_settings\" (\"setting\", \"value\", \"actor\", \"reason\", \"at\") \
         VALUES ('backfill.switch_hold_max', '1', 'dev:ada', 'a short hold', 20)",
    )
    .expect("a setting");
    let open = pool.begin().await.expect("a transaction");
    open.rows("LOCK TABLE \"$renames\" IN ROW SHARE MODE")
        .await
        .expect("a write in flight");
    let err = v
        .activate("1.1.0", OWNER, at)
        .await
        .expect_err("the hold is bounded")
        .to_string();
    assert!(err.contains("switch_hold_exceeded"), "{err}");
    assert!(err.contains("backfill.switch_hold_max"), "{err}");
    assert_eq!(v.active_version().await.unwrap().as_deref(), Some("1.0.0"));
    open.rollback().await.expect("ends");
    v.activate("1.1.0", OWNER, at)
        .await
        .expect("1.1.0 is active");
    assert_eq!(paths(&pg, "acme"), "a/0 a/b/1 a/b/c/2 d/0");
}

/// **Back to 1.0.0 and on to 1.1.0 again** places what 1.0.0 wrote in
/// between, and a revoke, which holds no write, does not make the move.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_activation_places_the_rows_again() {
    let (pg, pool) = ran("ordo_tree_window_again").await;
    let v = Versions::on(&pool);
    let at = ordo_commandlog::Timestamp(20);
    v.activate("1.1.0", OWNER, at).await.expect("on 1.1.0");
    v.activate("1.0.0", OWNER, at).await.expect("back");
    let x = pinned_node(
        &pg,
        &shop("1.0.0", ""),
        "acme",
        epoch_of(&pool, "acme").await,
    )
    .await;
    x.write(r#"put($id: "b", $parent: "d")"#)
        .await
        .expect("1.0.0 writes");
    let err = v
        .revoke("1.0.0", "it is old", Some("1.1.0"), OWNER, 21)
        .await
        .expect_err("a revoke holds no write")
        .to_string();
    assert!(err.contains("ordo rollback --version 1.1.0"), "{err}");
    v.activate("1.1.0", OWNER, at).await.expect("on again");
    assert_eq!(paths(&pg, "acme"), "a/0 d/b/1 d/b/c/2 d/0");
    // From one tree to another version nothing is placed, and the own
    // space follows a revoke as it follows every activation.
    v.revoke("1.1.0", "it is bad", Some("1.0.0"), OWNER, 22)
        .await
        .expect("revoked");
    let (_, own, _) = v.own_pin().await.unwrap().expect("a pin");
    assert_eq!(own, "1.0.0");
}

/// **A tenant with a database of its own**: its pin holds the writes
/// there. A client that does not reach that database is refused by name.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenants_own_database_is_placed_by_its_pin() {
    let (flat, tree) = (shop("1.0.0", ""), shop("1.1.0", " tree"));
    let (_reg, registry) = deployment("ordo_tree_window_reg", &flat, &tree).await;
    let (tpg, tpool) = empty("ordo_tree_window_own").await;
    let first = Program::compile(&flat).expect("compiles");
    let (_, made) = ordo_evolution::schema_apply::apply(&tpool, &first, OWNER, "test").await;
    made.expect("the tenant's tables");
    grow(&tpg, "acme", &ROWS);
    ordo_exec::spacedb::ensure_table(&registry).await.unwrap();
    let c = tpool.config();
    registry
        .rows(&format!(
            "INSERT INTO \"$spacedb\" (\"$space\", \"host\", \"port\", \"db\", \"user\", \
             \"credential\", \"custody\", \"attached_at\", \"attached_by\") \
             VALUES ('acme', '{}', {}, '{}', 'u', 'none', 'own-perimeter', 1, 'dev:ada')",
            c.host, c.port, c.db
        ))
        .await
        .expect("attached");
    let plan = plan_of(&registry, &Choices::default()).await;
    evolve::run_step_with(&registry, &tpool, "acme", &plan, OWNER, &chunks(None))
        .await
        .expect("the catch-up runs the step directly");
    let epoch = epoch_of(&registry, "acme").await;
    let x = pinned_node(&tpg, &flat, "acme", epoch).await;
    x.write(r#"put($id: "b", $parent: "d")"#)
        .await
        .expect("1.0.0 still writes");

    let v = Versions::on(&registry);
    let err = v
        .pin("acme", "1.1.0", OWNER, 20)
        .await
        .expect_err("its writes cannot be held")
        .to_string();
    assert!(err.contains("tree_places_unheld"), "{err}");
    assert!(err.contains("ordo evolve --tenant acme"), "{err}");
    assert_eq!(epoch_of(&registry, "acme").await, epoch);

    // An activation does not pin it, though its database holds 1.1.0: the
    // catch-up's end does, where the writes are held.
    let mut plan = ordo_evolution::versions::MovePlan::default();
    plan.ready.insert("acme".into());
    v.activate_with("1.1.0", OWNER, ordo_commandlog::Timestamp(21), &plan)
        .await
        .expect("1.1.0 is active");
    assert_eq!(epoch_of(&registry, "acme").await, epoch);
    let one_pool = ordo_exec::route::SinglePool::new(tpool.clone());
    let moved = v
        .reaching(&one_pool)
        .finish_moves(&["acme".to_string()], "1.1.0", OWNER, 22)
        .await
        .expect("its move ends");
    assert_eq!(moved, ["acme"]);
    assert_eq!(paths(&tpg, "acme"), "a/0 d/b/1 d/b/c/2 d/0");
    let err = x
        .write(r#"put($id: "b", $parent: "a")"#)
        .await
        .expect_err("fenced");
    assert!(err.contains("pin"), "{err}");
}
