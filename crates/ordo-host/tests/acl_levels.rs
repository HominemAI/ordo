//! **A new version that changes only an `acl`'s levels**, on a deployed
//! app holding access rows, against real Postgres.
//!
//! - Adding a level (`acl (read, write)` to `acl (read, write, admin)`)
//!   shows in the plan and moves the level constraint, so a row may hold
//!   the new level and every existing row keeps its level.
//! - Removing a level that rows still hold is refused by name, saying
//!   what to do.
//!
//! A regression looks like a plan that shows no change while the gate
//! finds drift, a constraint left on the old ladder, or a removed level
//! applied over rows that still hold it.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use ordo_conformance::Pg;
use ordo_exec::{Pool, PoolConfig};
use ordo_host::schema_apply::{self as sa, Program};

const OWNER: &str = "deployment-owner:ada";

fn boards(version: &str, levels: &str) -> String {
    format!(
        "domain work @ {version}\n\nentity boards {{\n  name: text\n  acl ({levels})\n}}\n\n\
         op allBoards unbounded =\n  boards[id, name]\n"
    )
}

async fn empty(stem: &str) -> (Pg, Pool) {
    let pg = Pg::scoped(stem);
    pg.exec("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .expect("reset");
    let pool = Pool::connect(PoolConfig {
        db: pg.db.clone(),
        size: 3,
        ..PoolConfig::from_env()
    })
    .await
    .expect("a pool");
    (pg, pool)
}

async fn apply(pool: &Pool, source: &str) -> Result<ordo_host::apply_op::Report, String> {
    let program = Program::compile(source).expect("compiles");
    ordo_host::apply_op::run_program(
        pool,
        &ordo_exec::route::SinglePool::new(pool.clone()),
        &program,
        vec![],
        OWNER,
        "t",
        true,
    )
    .await
    .map_err(|e| format!("{}: {e}", e.class()))
}

fn one(pg: &Pg, sql: &str) -> String {
    pg.query(sql)
        .expect("query")
        .first()
        .and_then(|r| r.first().cloned().flatten())
        .unwrap_or_default()
}

/// A member and a board in space `acme`, and one access row at `level`.
fn seed(pg: &Pg, levels: &[&str]) {
    pg.exec(
        "INSERT INTO \"members\" (\"$space\", \"id\", \"principal\", \"displayName\", \"kind\", \
         \"memberCount\", \"status\", \"joined\") VALUES \
         ('acme', 'mbr_1', 'p1', 'Ada', 'person', 0, 'active', '2026-01-01'), \
         ('acme', 'mbr_2', 'p2', 'Bo', 'person', 0, 'active', '2026-01-01') ON CONFLICT DO NOTHING; \
         INSERT INTO \"boards\" (\"$space\", \"id\", \"rev\", \"name\") \
         VALUES ('acme', 'brd_1', 1, 'roadmap') ON CONFLICT DO NOTHING;",
    )
    .expect("a member and a board");
    for (i, level) in levels.iter().enumerate() {
        pg.exec(&format!(
            "INSERT INTO \"boardsAccess\" (\"$space\", \"id\", \"rev\", \"board\", \"member\", \
             \"level\") VALUES ('acme', 'acc_{i}', 1, 'brd_1', 'mbr_{}', '{level}')",
            i + 1
        ))
        .expect("an access row");
    }
}

fn constraint(pg: &Pg) -> String {
    one(
        pg,
        "SELECT pg_get_constraintdef(oid) FROM pg_constraint \
         WHERE conname = 'boardsAccess$level$enum'",
    )
}

/// **Adding a level** shows in the plan as the level set moving, and the
/// apply moves the constraint: a row may hold `admin`, and the rows that
/// held `read` and `write` keep them.
#[tokio::test(flavor = "multi_thread")]
async fn adding_an_acl_level_shows_in_the_plan_and_moves_the_constraint() {
    let (pg, pool) = empty("ordo_acl_level_added").await;
    apply(&pool, &boards("1.0.0", "read, write"))
        .await
        .expect("1.0.0 applies");
    seed(&pg, &["read", "write"]);

    let v2 = Program::compile(&boards("1.1.0", "read, write, admin")).expect("compiles");
    let plan = sa::plan(&pool, &v2).await.expect("plans");
    let changes: Vec<String> = plan
        .changes()
        .map(|c| format!("{} {c}", c.code()))
        .collect();
    assert_eq!(
        changes,
        ["C3 `boardsAccess.level`'s value set moves from (read, write) to (read, write, admin)"],
        "the plan shows the level set moving"
    );
    assert!(plan.refusals.is_empty(), "{:?}", plan.refusals);
    assert!(
        sa::all_safe(&plan),
        "a set that only grows is a safe change"
    );

    let applied = apply(&pool, &boards("1.1.0", "read, write, admin"))
        .await
        .expect("adding a level applies");
    assert_eq!(applied.to_json()["schema"]["state"], "migrated");
    // Read again, the database holds the new set: nothing left to do.
    let again = sa::plan(&pool, &v2).await.expect("plans");
    assert_eq!(again.changes().count(), 0, "the moved set reads as moved");
    let def = constraint(&pg);
    assert!(def.contains("admin"), "the constraint moved: {def}");
    pg.exec(
        "UPDATE \"boardsAccess\" SET \"level\" = 'admin' WHERE \"id\" = 'acc_1'; \
         SELECT 1",
    )
    .expect("a row may hold the new level");
    assert_eq!(
        one(
            &pg,
            "SELECT string_agg(\"level\", ',' ORDER BY \"id\") FROM \"boardsAccess\""
        ),
        "read,admin",
        "the existing rows keep their levels"
    );
}

/// **Removing a level that rows still hold** is refused by name, saying
/// what to do; the rows and the constraint are left as they were.
#[tokio::test(flavor = "multi_thread")]
async fn removing_an_acl_level_rows_still_hold_is_refused_by_name() {
    let (pg, pool) = empty("ordo_acl_level_removed").await;
    apply(&pool, &boards("1.0.0", "read, write, admin"))
        .await
        .expect("1.0.0 applies");
    seed(&pg, &["read", "admin"]);

    let v2 = Program::compile(&boards("1.1.0", "read, write")).expect("compiles");
    let plan = sa::plan(&pool, &v2).await.expect("plans");
    let changes: Vec<String> = plan
        .changes()
        .map(|c| format!("{} {c}", c.code()))
        .collect();
    assert_eq!(
        changes,
        ["C3 `boardsAccess.level`'s value set moves from (read, write, admin) to (read, write)"]
    );
    // The probe names the value rows still hold, and the plan is refused.
    let probe = format!("{:?}", plan.assessed[0].probe);
    assert!(probe.contains("value admin  1 row(s)"), "{probe}");
    assert_eq!(plan.refusals, ["probe_not_empty on `boardsAccess`"]);

    let refusal = apply(&pool, &boards("1.1.0", "read, write"))
        .await
        .expect_err("removing a level rows hold is refused");
    assert!(refusal.starts_with("not_activated"), "{refusal}");
    assert!(
        refusal.contains("`boardsAccess.level`'s value set moves"),
        "{refusal}"
    );
    assert!(refusal.contains("Fix: `ordo plan`"), "{refusal}");
    assert!(constraint(&pg).contains("admin"), "the constraint is kept");
    assert_eq!(
        one(
            &pg,
            "SELECT count(*) FROM \"boardsAccess\" WHERE \"level\" = 'admin'"
        ),
        "1"
    );
}
