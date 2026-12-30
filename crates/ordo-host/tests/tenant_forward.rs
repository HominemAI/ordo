//! 25i — **a program update reaches every tenant's own database.**
//!
//! Seen 2026-09-29: the notes program changed, `serve.sh` applied it, the
//! deployment's database moved and the owner's tenant did not. The tenant was
//! held closed as schema-behind, and the person was told its database could
//! not be reached. With one tenant per person every update would have locked
//! out every person.
//!
//! What these pin, over real Postgres databases and a real `AttachedPools`:
//!
//! - an apply through the door brings every attached tenant database to the
//!   new version, and both serve at once;
//! - an apply made straight against the deployment's database (`ordo apply`)
//!   reaches no tenant, and the catch-up does;
//! - a database that was unreachable during the apply is brought forward
//!   when it returns;
//! - a change refused for one tenant keeps that tenant closed, with the
//!   refusal as its reason, and serves the others, and is not asked again;
//! - a dropped field is handled as the deployment's own database handles it:
//!   the column stays and the version moves.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use std::sync::Arc;

use ordo_conformance::{Fixture, Pg};
use ordo_crypto::SpaceId;
use ordo_exec::route::{AttachedPools, Installed, PoolResolver, SinglePool};
use ordo_exec::spacedb::{DbAttachment, DbCustody, TargetVersion};
use ordo_exec::witness::Witness;
use ordo_exec::{Pool, PoolConfig};
use ordo_host::deploy::Deployment;
use ordo_host::schema_apply::Program;
use ordo_host::spaces::{SpaceRefusal, Spaces};
use ordo_host::tenant_forward::{CatchUp, Caught};

/// Every test builds several databases and pools.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const V1: &str = "entity task {\n  title: text\n  done:  bool\n}\n\n\
                  op openTasks unbounded =\n  task[title, done]\n";
/// V1 and an optional field: the additive change.
const V2: &str = "entity task {\n  title: text\n  done:  bool\n  note:  text?\n}\n\n\
                  op openTasks unbounded =\n  task[title, done]\n";
/// V1 and a unique title: refused over a database that holds duplicates.
const V2_UNIQUE: &str = "entity task {\n  title: text unique\n  done:  bool\n}\n\n\
                         op openTasks unbounded =\n  task[title, done]\n";
/// A program that still declares `extra`, and the same program without it.
const WITH_EXTRA: &str = "entity task {\n  title: text\n  done:  bool\n  extra: text?\n}\n\n\
                          op openTasks unbounded =\n  task[title, done]\n";

fn cfg(db: &str) -> PoolConfig {
    PoolConfig {
        db: db.to_string(),
        size: 4,
        ..PoolConfig::from_env()
    }
}

fn drop_database(name: &str) {
    let admin = Pg {
        db: "postgres".into(),
        ..Pg::default()
    };
    let _ = admin.exec(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"));
}

/// An empty database and a pool over it.
async fn empty_db(db: &str) -> Pool {
    let pg = Pg::named(db);
    pg.exec("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .expect("an empty database");
    Pool::connect(cfg(db)).await.expect("a pool")
}

/// A tenant's database as provisioning leaves it: the program's schema and
/// a `$migrations` row naming its version.
async fn tenant_db_at(db: &str, program: &Program) -> Pool {
    let pool = empty_db(db).await;
    ordo_exec::spacedb::apply_schema_at_version(
        &pool,
        &program.ddl,
        &program.version,
        "test",
        "A1 — new entity `task`",
        1_000,
    )
    .await
    .expect("the schema and its version row");
    pool
}

struct World {
    control: Pool,
    pools: Arc<AttachedPools>,
    spaces: Arc<Spaces>,
    catchup: Arc<CatchUp>,
    keys: Arc<dyn ordo_crypto::KeyProvider>,
}

fn attach_row(db: &str) -> DbAttachment {
    let env = PoolConfig::from_env();
    DbAttachment {
        host: env.host,
        port: env.port,
        user: env.user,
        db: db.to_string(),
        credential: "tf".into(),
        custody: DbCustody::PlatformManaged,
        attached_at: 1,
        attached_by: "test".into(),
    }
}

impl World {
    /// The deployment's own database at `v1`, applied and active, and a
    /// resolver that serves `serving` (which may be a later version than
    /// anything applied yet, as a node is between a swap and the catch-up).
    async fn new(stem: &str, v1: &Program, serving: &Program, serving_src: &str) -> World {
        World::capped(stem, v1, serving, serving_src, None).await
    }

    /// As `new`, with the tenant dial cap set to `cap` when given.
    async fn capped(
        stem: &str,
        v1: &Program,
        serving: &Program,
        serving_src: &str,
        cap: Option<usize>,
    ) -> World {
        let control = empty_db(&format!("ordo_tf_{stem}_control")).await;
        run_all_at_once(
            &control,
            &SinglePool::new(control.clone()),
            v1,
            vec![],
            "test",
            "test.apply",
            true,
        )
        .await
        .expect("the first version applies to the deployment's own database");
        ordo_exec::spacedb::ensure_table(&control)
            .await
            .expect("attachments");
        let pools = AttachedPools::new(
            control.clone(),
            control.clone(),
            cfg("unused"),
            Arc::new(Installed::new().as_configured("tf")),
        );
        let pools = Arc::new(match cap {
            Some(n) => pools.with_dial_concurrency(n),
            None => pools,
        });
        let f = Arc::new(Fixture::from_source(serving_src, "").expect("compiles"));
        let deployment = Deployment::pinned(
            &serving.version,
            f.clone(),
            ordo_exec::Executor {
                pool: control.clone(),
                schema: f.schema.clone(),
                registry: f.registry.clone(),
                keys: f.keys.clone(),
                space: ordo_conformance::fixture_space(),
            },
        );
        let spaces = Spaces::routed(
            deployment,
            pools.clone() as Arc<dyn PoolResolver>,
            Witness::new(control.clone()),
        );
        let catchup = CatchUp::new(spaces.clone(), control.clone());
        World {
            control,
            pools,
            spaces,
            catchup,
            keys: f.keys.clone(),
        }
    }

    /// A tenant whose database is `db`, at whatever `pool` was made at.
    async fn attach(&self, space: &str, db: &str) {
        self.keys
            .create_space(&SpaceId(space.to_string()))
            .expect("custody");
        ordo_exec::spacedb::attach(&self.control, &SpaceId(space.to_string()), &attach_row(db))
            .await
            .expect("attached");
    }

    async fn serves(&self, space: &str) -> bool {
        self.spaces.resolve(space).await.is_ok()
    }
}

/// The version a database says it is at.
async fn version_of(pool: &Pool) -> String {
    match ordo_exec::spacedb::recorded_version(pool)
        .await
        .expect("a version")
    {
        TargetVersion::At(v) => v,
        other => panic!("no version recorded: {other:?}"),
    }
}

/// The deployment's own database takes a change the way `ordo evolve
/// --run` does before an `ordo apply`.
async fn migrate(control: &Pool, program: &Program) {
    let (_, applied) = ordo_host::schema_apply::apply(control, program, "test", "migrate").await;
    applied.expect("the deployment's own database takes the change");
}

async fn column_exists(pool: &Pool, table: &str, column: &str) -> bool {
    let rows = pool
        .rows(&format!(
            "SELECT count(*) FROM information_schema.columns \
             WHERE table_name = '{table}' AND column_name = '{column}'"
        ))
        .await
        .expect("columns");
    rows[0][0].as_deref() == Some("1")
}

// ── an apply through the door reaches every tenant ──────────────────────

/// **Two tenants, an additive change, both serve at the new version.**
///
/// Before the change was applied the deployment served a version neither
/// database had, so both were closed as behind. The apply, through the same
/// `run_program` the door and the CLI's `--host` call, brings both forward,
/// and both resolve with no request in between having lifted anything.
#[tokio::test(flavor = "multi_thread")]
async fn an_apply_brings_every_attached_tenant_to_the_new_version() {
    let _serial = SERIAL.lock().await;
    let v1 = Program::compile(V1).expect("v1");
    let v2 = Program::compile(V2).expect("v2");
    let w = World::new("two", &v1, &v2, V2).await;
    let a = tenant_db_at("ordo_tf_two_a", &v1).await;
    let b = tenant_db_at("ordo_tf_two_b", &v1).await;
    w.attach("spc_a", "ordo_tf_two_a").await;
    w.attach("spc_b", "ordo_tf_two_b").await;

    // The deployment serves v2 and neither tenant has it.
    for s in ["spc_a", "spc_b"] {
        let Err(e) = w.spaces.resolve(s).await else {
            panic!("{s} resolved while its database was behind")
        };
        assert!(matches!(e, SpaceRefusal::SchemaBehind { .. }), "{e}");
    }
    assert_eq!(w.spaces.awaiting_schema(), ["spc_a", "spc_b"]);

    migrate(&w.control, &v2).await;
    let report = run_all_at_once(
        &w.control,
        w.pools.as_ref(),
        &v2,
        vec![],
        "test",
        "test.apply",
        true,
    )
    .await
    .expect("the apply");
    assert_eq!(report.tenants.advanced, 2, "{report:?}");
    assert!(report.tenants.held.is_empty(), "{report:?}");
    assert_eq!(version_of(&a).await, v2.version);
    assert_eq!(version_of(&b).await, v2.version);
    assert!(column_exists(&a, "task", "note").await);
    assert!(column_exists(&b, "task", "note").await);

    // Served at once: the resolver asks the database, and the register lifts.
    assert!(w.serves("spc_a").await);
    assert!(w.serves("spc_b").await);
    assert!(w.spaces.quarantined().is_empty());
    assert!(w.spaces.awaiting_schema().is_empty());

    // The same apply again writes nothing to a database already there.
    let before = version_of(&a).await;
    let again = run_all_at_once(
        &w.control,
        w.pools.as_ref(),
        &v2,
        vec![],
        "test",
        "test.apply",
        true,
    )
    .await
    .expect("the apply again");
    assert_eq!((again.tenants.advanced, again.tenants.current), (0, 2));
    assert_eq!(version_of(&a).await, before);
}

// ── a program applied straight to the deployment's database ─────────────

/// **`ordo apply` reaches no tenant, and the catch-up does.**
///
/// The owner's case. The apply is made against one database, as `ordo apply
/// --db` is; the node swaps to the version and holds each tenant closed. The
/// tick brings each forward, and the tenants serve.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_applied_to_the_deployments_own_database_reaches_tenants_by_the_catch_up() {
    let _serial = SERIAL.lock().await;
    let v1 = Program::compile(V1).expect("v1");
    let v2 = Program::compile(V2).expect("v2");
    let w = World::new("direct", &v1, &v2, V2).await;
    let a = tenant_db_at("ordo_tf_direct_a", &v1).await;
    let b = tenant_db_at("ordo_tf_direct_b", &v1).await;
    w.attach("spc_a", "ordo_tf_direct_a").await;
    w.attach("spc_b", "ordo_tf_direct_b").await;

    migrate(&w.control, &v2).await;
    let report = run_all_at_once(
        &w.control,
        &SinglePool::new(w.control.clone()),
        &v2,
        vec![],
        "test",
        "ordo apply",
        true,
    )
    .await
    .expect("the direct apply");
    assert_eq!(
        report.tenants.advanced, 0,
        "one database is what --db means"
    );
    assert_eq!(version_of(&a).await, v1.version);

    // Each tenant is asked for, found behind, and held.
    assert!(!w.serves("spc_a").await);
    assert!(!w.serves("spc_b").await);
    assert_eq!(w.spaces.awaiting_schema().len(), 2);

    // One tick: a sweep at start, then each space held as behind.
    let moved = w.catchup.tick().await;
    assert_eq!(moved, 2, "both databases moved");
    assert_eq!(version_of(&a).await, v2.version);
    assert_eq!(version_of(&b).await, v2.version);
    assert!(w.serves("spc_a").await);
    assert!(w.serves("spc_b").await);
    assert!(w.spaces.quarantined().is_empty());
}

/// **A sweep needs no request.** A tenant nobody has asked for is brought
/// forward too, so the first person to come back after an update finds it
/// done.
#[tokio::test(flavor = "multi_thread")]
async fn a_sweep_brings_a_tenant_nobody_has_asked_for() {
    let _serial = SERIAL.lock().await;
    let v1 = Program::compile(V1).expect("v1");
    let v2 = Program::compile(V2).expect("v2");
    let w = World::new("sweep", &v1, &v2, V2).await;
    let a = tenant_db_at("ordo_tf_sweep_a", &v1).await;
    w.attach("spc_a", "ordo_tf_sweep_a").await;
    migrate(&w.control, &v2).await;
    run_all_at_once(
        &w.control,
        &SinglePool::new(w.control.clone()),
        &v2,
        vec![],
        "test",
        "ordo apply",
        true,
    )
    .await
    .expect("the direct apply");

    let swept = w.catchup.sweep().await;
    assert_eq!((swept.advanced, swept.held.len()), (1, 0), "{swept:?}");
    assert_eq!(version_of(&a).await, v2.version);
    assert!(w.serves("spc_a").await);
}

/// **A deleted tenant's database is left where it is** (`std.space.delete`
/// keeps it, erased). The sweep brings the live tenant forward and never
/// writes to the deleted one's database.
///
/// A regression looks like the sweep advancing 2 databases here, or holding
/// one on every tick for a tenant whose keys are gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_sweep_leaves_a_deleted_tenants_database_alone() {
    let _serial = SERIAL.lock().await;
    let v1 = Program::compile(V1).expect("v1");
    let v2 = Program::compile(V2).expect("v2");
    let w = World::new("deleted", &v1, &v2, V2).await;
    let a = tenant_db_at("ordo_tf_deleted_a", &v1).await;
    let gone = tenant_db_at("ordo_tf_deleted_gone", &v1).await;
    w.attach("spc_a", "ordo_tf_deleted_a").await;
    w.attach("spc_gone", "ordo_tf_deleted_gone").await;
    ordo_host::tenants::ensure_table(&w.control)
        .await
        .expect("$spaces");
    for id in ["spc_a", "spc_gone"] {
        ordo_host::tenants::reserve(&w.control, id, id, "test", 1, None)
            .await
            .expect("reserved");
        ordo_host::tenants::activate(&w.control, id, 2)
            .await
            .expect("active");
    }
    let before = ordo_host::tenants::lookup(&w.control, "spc_gone")
        .await
        .expect("read")
        .expect("row");
    assert!(ordo_host::tenants::mark_deleted(&w.control, &before, 3)
        .await
        .expect("deleted"));
    migrate(&w.control, &v2).await;
    run_all_at_once(
        &w.control,
        &SinglePool::new(w.control.clone()),
        &v2,
        vec![],
        "test",
        "ordo apply",
        true,
    )
    .await
    .expect("the direct apply");

    let swept = w.catchup.sweep().await;
    assert_eq!((swept.advanced, swept.held.len()), (1, 0), "{swept:?}");
    assert_eq!(version_of(&a).await, v2.version);
    assert_eq!(
        version_of(&gone).await,
        v1.version,
        "the deleted tenant's database was brought forward"
    );
}

/// V2 with a backend function and its secret.
const V2_FN: &str = "domain tf @ 0.1.0\n\n\
                     entity task {\n  title: text\n  done:  bool\n  note:  text?\n}\n\n\
                     op openTasks unbounded =\n  task[title, done]\n\n\
                     secret k for api.example.com\n\n\
                     function hello in tf {\n  call($text: text(100)) -> json by member\n  \
                     code \"fn/hello.js\"\n  egress api.example.com\n  secrets k\n}\n";

/// **A program with a function reaches tenants by the catch-up.**
///
/// Seen 2026-10-31 in the notes upgrade test: the catch-up compiled the
/// serving artifact from its source alone, which has no code hash, so the
/// version it got was not the one served and no tenant was ever brought
/// forward. `ordo apply` waited 240 s on "the tenant catch-up is running".
#[tokio::test(flavor = "multi_thread")]
async fn a_program_with_a_function_reaches_tenants_by_the_catch_up() {
    let _serial = SERIAL.lock().await;
    let v1 = Program::compile(V1).expect("v1");
    let mut v2 = Program::compile(V2_FN).expect("v2");
    let source_only = v2.build_id.clone();
    let code = b"export default { async call() { return {}; } };\n";
    let hashes = [(
        "fn/hello.js".to_string(),
        ordo_plan::artifact::code_hash(code),
    )]
    .into_iter()
    .collect();
    v2.bind_code(&hashes).expect("the code binds");
    // The code hash is in the compiled program, which the catch-up compares
    // with the stored build (`Program::builds_as`).
    assert_ne!(v2.build_id, source_only, "the code hash is in the build");

    let w = World::new("withfn", &v1, &v2, V2_FN).await;
    let a = tenant_db_at("ordo_tf_withfn_a", &v1).await;
    w.attach("spc_a", "ordo_tf_withfn_a").await;
    migrate(&w.control, &v2).await;
    run_all_at_once(
        &w.control,
        &SinglePool::new(w.control.clone()),
        &v2,
        vec![],
        "test",
        "ordo apply",
        true,
    )
    .await
    .expect("the direct apply");

    let swept = w.catchup.sweep().await;
    assert_eq!((swept.advanced, swept.held.len()), (1, 0), "{swept:?}");
    assert_eq!(version_of(&a).await, v2.version);
    assert!(w.serves("spc_a").await);
}

// ── several at once, under the dial cap ─────────────────────────────────

/// **A sweep moves several databases at once and never more than the cap.**
/// Each is brought forward once, the one that is refused is held, and the
/// others still move.
#[tokio::test(flavor = "multi_thread")]
async fn a_sweep_moves_several_at_once_and_the_cap_holds() {
    let _serial = SERIAL.lock().await;
    let v1 = Program::compile(V1).expect("v1");
    let v2 = Program::compile(V2_UNIQUE).expect("v2");
    let w = World::capped("cap3", &v1, &v2, V2_UNIQUE, Some(3)).await;
    let mut dbs = Vec::new();
    for i in 0..7 {
        let db = format!("ordo_tf_cap3_{i}");
        dbs.push(tenant_db_at(&db, &v1).await);
        w.attach(&format!("spc_cap3_{i}"), &db).await;
    }
    dbs[2]
        .rows(
            r#"INSERT INTO "task" ("$space", "id", "rev", "title", "done") VALUES
               ('s', 't_1', 1, 'same', false), ('s', 't_2', 1, 'same', false)"#,
        )
        .await
        .expect("duplicate titles");
    migrate(&w.control, &v2).await;
    run_all_at_once(
        &w.control,
        &SinglePool::new(w.control.clone()),
        &v2,
        vec![],
        "test",
        "ordo apply",
        true,
    )
    .await
    .expect("the direct apply");

    let swept = w.catchup.sweep().await;
    assert_eq!((swept.advanced, swept.held.len()), (6, 1), "{swept:?}");
    for (i, db) in dbs.iter().enumerate() {
        let want = if i == 2 { &v1.version } else { &v2.version };
        assert_eq!(&version_of(db).await, want, "database {i}");
    }
    let peak = w.catchup.peak_concurrent();
    assert!(peak >= 2, "several moved together, peak {peak}");
    assert!(peak <= 3, "the cap of 3 held, peak {peak}");
}

/// A cap of 1 walks them one by one, as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_cap_of_one_moves_them_one_at_a_time() {
    let _serial = SERIAL.lock().await;
    let v1 = Program::compile(V1).expect("v1");
    let v2 = Program::compile(V2).expect("v2");
    let w = World::capped("cap1", &v1, &v2, V2, Some(1)).await;
    for i in 0..3 {
        let db = format!("ordo_tf_cap1_{i}");
        tenant_db_at(&db, &v1).await;
        w.attach(&format!("spc_cap1_{i}"), &db).await;
    }
    migrate(&w.control, &v2).await;
    run_all_at_once(
        &w.control,
        &SinglePool::new(w.control.clone()),
        &v2,
        vec![],
        "test",
        "ordo apply",
        true,
    )
    .await
    .expect("the direct apply");
    let swept = w.catchup.sweep().await;
    assert_eq!((swept.advanced, swept.held.len()), (3, 0), "{swept:?}");
    assert_eq!(w.catchup.peak_concurrent(), 1);
}

// ── a database that was down during the apply ───────────────────────────

/// **A tenant database that is unreachable during the apply is brought
/// forward when it returns.** The apply answers without it and names it, the
/// others are not held up, and the next sweep finds it.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_that_was_down_during_the_apply_is_brought_forward_when_it_returns() {
    let _serial = SERIAL.lock().await;
    let v1 = Program::compile(V1).expect("v1");
    let v2 = Program::compile(V2).expect("v2");
    let w = World::new("down", &v1, &v2, V2).await;
    let up = tenant_db_at("ordo_tf_down_up", &v1).await;
    drop_database("ordo_tf_down_gone");
    w.attach("spc_up", "ordo_tf_down_up").await;
    w.attach("spc_gone", "ordo_tf_down_gone").await;

    migrate(&w.control, &v2).await;
    let report = run_all_at_once(
        &w.control,
        w.pools.as_ref(),
        &v2,
        vec![],
        "test",
        "test.apply",
        true,
    )
    .await
    .expect("one database being down does not fail the apply");
    assert_eq!(report.tenants.advanced, 1, "{report:?}");
    assert_eq!(report.tenants.held.len(), 1, "{report:?}");
    assert!(
        report.tenants.held[0].0.ends_with("ordo_tf_down_gone"),
        "{report:?}"
    );
    assert_eq!(version_of(&up).await, v2.version);
    assert!(w.serves("spc_up").await, "the others serve");
    assert!(!w.serves("spc_gone").await);

    // The database comes back, at the old version.
    let gone = tenant_db_at("ordo_tf_down_gone", &v1).await;
    // A target that failed to dial is not dialled again until its backoff
    // has run out.
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;

    let swept = w.catchup.sweep().await;
    assert_eq!(swept.advanced, 1, "{swept:?}");
    assert_eq!(version_of(&gone).await, v2.version);
    assert!(w.serves("spc_gone").await);
    assert!(w.spaces.quarantined().is_empty());
}

// ── a change that is refused ────────────────────────────────────────────

/// **A refused change keeps that tenant closed, with the reason, and serves
/// the others.** One database holds duplicate titles a unique constraint
/// cannot be added over.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_change_keeps_that_tenant_closed_with_the_reason_and_serves_the_others() {
    let _serial = SERIAL.lock().await;
    let v1 = Program::compile(V1).expect("v1");
    let v2 = Program::compile(V2_UNIQUE).expect("v2");
    let w = World::new("refused", &v1, &v2, V2_UNIQUE).await;
    let dup = tenant_db_at("ordo_tf_refused_dup", &v1).await;
    let fine = tenant_db_at("ordo_tf_refused_fine", &v1).await;
    dup.rows(
        r#"INSERT INTO "task" ("$space", "id", "rev", "title", "done") VALUES
           ('s', 't_1', 1, 'same', false), ('s', 't_2', 1, 'same', false)"#,
    )
    .await
    .expect("duplicate titles");
    w.attach("spc_dup", "ordo_tf_refused_dup").await;
    w.attach("spc_fine", "ordo_tf_refused_fine").await;

    migrate(&w.control, &v2).await;
    let report = run_all_at_once(
        &w.control,
        w.pools.as_ref(),
        &v2,
        vec![],
        "test",
        "test.apply",
        true,
    )
    .await
    .expect("the apply answers");
    assert_eq!(report.tenants.advanced, 1, "{report:?}");
    assert_eq!(report.tenants.held.len(), 1, "{report:?}");

    // The others serve.
    assert!(w.serves("spc_fine").await);
    assert_eq!(version_of(&fine).await, v2.version);

    // The refused one is closed as schema-behind, and the tick learns why.
    let Err(refusal) = w.spaces.resolve("spc_dup").await else {
        panic!("a tenant whose change was refused must not serve")
    };
    assert!(
        matches!(refusal, SpaceRefusal::SchemaBehind { .. }),
        "{refusal}"
    );
    let caught = w.catchup.forward_space("spc_dup").await;
    let Caught::Refused(why) = caught else {
        panic!("expected a refusal, got {caught:?}")
    };
    assert!(
        why.contains("probe_not_empty") || why.contains("plan_refused"),
        "{why}"
    );
    let held = w.spaces.quarantined();
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(held[0].0, "spc_dup");
    assert!(
        held[0].1.contains("schema behind") && held[0].1.contains("refused"),
        "the reason names both the comparison and the refusal: {}",
        held[0].1
    );
    assert_eq!(version_of(&dup).await, v1.version, "nothing was sent");

    // Not asked again for this version: the database is not written to.
    let rows_before = dup
        .rows(r#"SELECT count(*) FROM "$migrations""#)
        .await
        .expect("migrations");
    assert!(matches!(
        w.catchup.forward_space("spc_dup").await,
        Caught::Refused(_)
    ));
    w.catchup.tick().await;
    let rows_after = dup
        .rows(r#"SELECT count(*) FROM "$migrations""#)
        .await
        .expect("migrations");
    assert_eq!(rows_before, rows_after);
}

// ── a dropped field ─────────────────────────────────────────────────────

/// **A dropped field is handled as the deployment's own database handles
/// it: the column stays and the version moves.** This is what the notes
/// program's `gone` field did. No DDL runs, so no data is lost, and the
/// tenant serves at the new version.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_field_leaves_the_column_and_moves_the_version() {
    let _serial = SERIAL.lock().await;
    let before = Program::compile(WITH_EXTRA).expect("with extra");
    let after = Program::compile(V1).expect("without extra");
    let w = World::new("drop", &before, &after, V1).await;
    let t = tenant_db_at("ordo_tf_drop_t", &before).await;
    t.rows(
        r#"INSERT INTO "task" ("$space", "id", "rev", "title", "done", "extra")
           VALUES ('s', 't_1', 1, 'kept', false, 'still here')"#,
    )
    .await
    .expect("a row that uses the field");
    w.attach("spc_t", "ordo_tf_drop_t").await;
    assert!(
        !w.serves("spc_t").await,
        "behind until the apply reaches it"
    );

    let report = run_all_at_once(
        &w.control,
        w.pools.as_ref(),
        &after,
        vec![],
        "test",
        "test.apply",
        true,
    )
    .await
    .expect("the apply");
    assert_eq!(report.tenants.advanced, 1, "{report:?}");
    assert!(report.tenants.held.is_empty(), "{report:?}");

    // The deployment's own database and the tenant's are treated alike.
    assert_eq!(version_of(&w.control).await, after.version);
    assert_eq!(version_of(&t).await, after.version);
    assert!(
        column_exists(&t, "task", "extra").await,
        "no column is dropped"
    );
    let kept = t.rows(r#"SELECT "extra" FROM "task""#).await.expect("rows");
    assert_eq!(kept[0][0].as_deref(), Some("still here"));
    let kind = t
        .rows(r#"SELECT "kind" FROM "$migrations" ORDER BY "seq" DESC LIMIT 1"#)
        .await
        .expect("kind");
    assert_eq!(kind[0][0].as_deref(), Some("version"));
    assert!(w.serves("spc_t").await);
}

/// A program that reads `extra`, and the next one that drops it and adds
/// `note`: notes v3's shape (an addition beside a drop the serving version
/// still reads).
const READS_EXTRA: &str = "entity task {\n  title: text\n  done:  bool\n  extra: text?\n}\n\n\
                           op openTasks unbounded =\n  task[title, done, extra]\n";
const ADDS_NOTE_DROPS_EXTRA: &str = "entity task {\n  title: text\n  done:  bool\n  \
                                     note:  text?\n}\n\n\
                                     op openTasks unbounded =\n  task[title, done]\n";

/// **An addition beside a drop applies** (increment 7a, found by notes v3).
/// Until 2026-11-23 the drop's `drop_read_by_active_op` refused the whole
/// apply, addition included, as `not activated`. Now the addition lands on
/// the deployment's own database and the tenant's, and the dropped column
/// stays with its data, as a drop alone does.
///
/// A regression looks like the apply refused naming the new field, or the
/// `extra` column gone.
#[tokio::test(flavor = "multi_thread")]
async fn an_addition_beside_a_drop_the_serving_version_reads_applies() {
    let _serial = SERIAL.lock().await;
    let before = Program::compile(READS_EXTRA).expect("reads extra");
    let after = Program::compile(ADDS_NOTE_DROPS_EXTRA).expect("adds note");
    let w = World::new("adddrop", &before, &after, ADDS_NOTE_DROPS_EXTRA).await;
    let t = tenant_db_at("ordo_tf_adddrop_t", &before).await;
    w.attach("spc_t", "ordo_tf_adddrop_t").await;

    let report = run_all_at_once(
        &w.control,
        w.pools.as_ref(),
        &after,
        vec![],
        "test",
        "test.apply",
        true,
    )
    .await
    .expect("the addition applies beside the drop");
    assert!(
        matches!(
            report.schema,
            ordo_host::apply_op::SchemaOutcome::Migrated { .. }
        ),
        "{report:?}"
    );
    assert_eq!(report.tenants.advanced, 1, "{report:?}");
    for db in [&w.control, &t] {
        assert!(
            column_exists(db, "task", "note").await,
            "the addition landed"
        );
        assert!(
            column_exists(db, "task", "extra").await,
            "the drop is pending"
        );
        assert_eq!(version_of(db).await, after.version);
    }
}

// ── a database on its own tenant's pin ──────────────────────────────────

/// `v2` applied straight to the deployment's own database, as `ordo
/// apply` does, so the catch-up has `v2` to bring tenants to.
async fn serving_v2(w: &World, v2: &Program) {
    migrate(&w.control, v2).await;
    run_all_at_once(
        &w.control,
        &SinglePool::new(w.control.clone()),
        v2,
        vec![],
        "test",
        "ordo apply",
        true,
    )
    .await
    .expect("the direct apply");
}

/// **The sweep skips a database by its own tenant's pin, not by version.**
///
/// `spc_a` is pinned to `v1` and stays there. `spc_b`'s database is at
/// `v1` too, but `spc_b` is pinned to `v2` (just moved off), so it is
/// behind and brought forward. Until 2026-11-05 any database at any pinned
/// version was skipped, so `spc_b` waited.
#[tokio::test(flavor = "multi_thread")]
async fn a_sweep_skips_a_database_only_when_its_own_tenant_is_pinned_there() {
    let _serial = SERIAL.lock().await;
    let v1 = Program::compile(V1).expect("v1");
    let v2 = Program::compile(V2).expect("v2");
    let w = World::new("pinskip", &v1, &v2, V2).await;
    let a = tenant_db_at("ordo_tf_pinskip_a", &v1).await;
    let b = tenant_db_at("ordo_tf_pinskip_b", &v1).await;
    w.attach("spc_a", "ordo_tf_pinskip_a").await;
    w.attach("spc_b", "ordo_tf_pinskip_b").await;
    serving_v2(&w, &v2).await;
    let d = w.spaces.deployment();
    d.note_pin("spc_a", &v1.version, 1, 1);
    d.note_pin("spc_b", &v2.version, 1, 2);

    let swept = w.catchup.sweep().await;
    assert_eq!((swept.advanced, swept.held.len()), (1, 0), "{swept:?}");
    assert_eq!(version_of(&a).await, v1.version, "spc_a stays on its pin");
    assert_eq!(version_of(&b).await, v2.version, "spc_b is brought forward");
}

/// **One space's catch-up reads the tenant's pin from the control
/// database**, so a node that has not yet heard a fresh tenant's pin does
/// not bring its database off it.
#[tokio::test(flavor = "multi_thread")]
async fn bringing_one_space_forward_leaves_a_tenant_pinned_elsewhere() {
    let _serial = SERIAL.lock().await;
    let v1 = Program::compile(V1).expect("v1");
    let v2 = Program::compile(V2).expect("v2");
    let w = World::new("pinone", &v1, &v2, V2).await;
    let a = tenant_db_at("ordo_tf_pinone_a", &v1).await;
    w.attach("spc_a", "ordo_tf_pinone_a").await;
    serving_v2(&w, &v2).await;
    ordo_host::tenants::ensure_table(&w.control)
        .await
        .expect("$spaces");
    ordo_host::versions::Versions::on(&w.control)
        .ensure()
        .await
        .expect("pins");
    assert!(
        ordo_host::tenants::reserve(&w.control, "spc_a", "a", "dev", 10, None)
            .await
            .expect("reserved")
    );
    ordo_host::tenants::activate(&w.control, "spc_a", 11)
        .await
        .expect("active");
    w.control
        .rows(&format!(
            "UPDATE \"$spaces\" SET \"version\" = '{}' WHERE \"$space\" = 'spc_a'",
            v1.version
        ))
        .await
        .expect("pinned to v1");
    assert!(w.spaces.deployment().pin_of("spc_a").is_none());

    let caught = w.catchup.forward_space("spc_a").await;
    assert_eq!(caught, Caught::Pinned(v1.version.clone()));
    assert_eq!(version_of(&a).await, v1.version);
}

const MONEY_2: &str = "domain tf @ 1.0.0\n\nentity bill {\n  label: text\n  \
                       total: money(2)\n}\n\nop bills unbounded =\n  bill[label, total]\n\n\
                       op add($label: text) =\n  set bill { label: $label, total: 29.99 }\n";
const MONEY_4: &str = "domain tf @ 1.1.0\n\nentity bill {\n  label: text\n  \
                       total: money(4)\n}\n\nop bills unbounded =\n  bill[label, total]\n\n\
                       op add($label: text) =\n  set bill { label: $label, total: 29.99 }\n";

/// A node that serves `source` to `spc_a` under the pin at `epoch`.
fn node(db: &Pool, source: &str, epoch: i64) -> (Arc<Fixture>, ordo_exec::Executor) {
    let id = SpaceId("spc_a".into());
    let f = Fixture::from_source(source, "")
        .expect("compiles")
        .in_space("spc_a");
    let exec = ordo_exec::Executor {
        pool: db.for_space(&id).with_pin_epoch(epoch),
        schema: f.schema.clone(),
        registry: f.registry.clone(),
        keys: f.keys.clone(),
        space: id,
    };
    (Arc::new(f), exec)
}

/// One request's write to `spc_a`.
async fn add_bill(db: &Pool, source: &str, epoch: i64) -> Result<(), String> {
    let (f, exec) = node(db, source, epoch);
    let log = ordo_conformance::WriteLog::serving(format!("spc_a{epoch}_"), Arc::new(|| 1));
    exec.write_as(
        f,
        Arc::new(std::sync::Mutex::new(log)),
        r#"add($label: "a")"#.to_string(),
        "p_ada".into(),
    )
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// **One space's catch-up walks a stored rescale and fences what came
/// before it**: a node that still holds the pin before may write no more,
/// and the tenant is served on the version its amounts are at.
#[tokio::test(flavor = "multi_thread")]
async fn bringing_one_space_forward_over_a_rescale_fences_the_pin_before() {
    let _serial = SERIAL.lock().await;
    let v1 = Program::compile(MONEY_2).expect("v1");
    let v2 = Program::compile(MONEY_4).expect("v2");
    let w = World::new("rescale", &v1, &v2, MONEY_4).await;
    let a = tenant_db_at("ordo_tf_rescale_a", &v1).await;
    w.attach("spc_a", "ordo_tf_rescale_a").await;

    // The step runs on the deployment's own database, which stores it, and
    // the version is activated there.
    ordo_exec::registry::store(
        &w.control,
        &ordo_exec::registry::Artifact {
            version: v2.version.clone(),
            artifact: ordo_plan::artifact::to_bytes(&v2.doc),
            source: v2.source.clone(),
            ddl: v2.ddl.clone(),
            applied_at: ordo_commandlog::Timestamp(0),
            actor: "test".into(),
        },
    )
    .await
    .expect("stored");
    let ops = ordo_host::apply_op::DeploymentOps::recording(
        w.control.clone(),
        Arc::new(SinglePool::new(w.control.clone())),
        "tf_home",
        None,
    );
    let step = serde_json::json!({
        "from": v1.version, "to": v2.version, "run": true, "places": "bill.total=rescale",
    });
    ordo_host::deploy_ops::execute(
        &ops,
        None,
        ordo_host::deploy_ops::EVOLVE,
        "tf_home",
        &ordo_api::BoundParams(step.as_object().unwrap().clone()),
        "test",
    )
    .await
    .expect("the step runs");
    run_all_at_once(
        &w.control,
        &SinglePool::new(w.control.clone()),
        &v2,
        vec![],
        "test",
        "ordo apply",
        true,
    )
    .await
    .expect("activated");

    ordo_host::tenants::ensure_table(&w.control)
        .await
        .expect("$spaces");
    let pins = ordo_host::versions::Versions::on(&w.control);
    pins.ensure().await.expect("pins");
    assert!(
        ordo_host::tenants::reserve(&w.control, "spc_a", "a", "dev", 10, None)
            .await
            .expect("reserved")
    );
    ordo_host::tenants::activate(&w.control, "spc_a", 11)
        .await
        .expect("active");
    pins.pin("spc_a", &v2.version, "test", 12)
        .await
        .expect("pinned to v2");
    let epoch = pins
        .pin_of("spc_a")
        .await
        .expect("read")
        .expect("a pin")
        .epoch;

    let caught = w.catchup.forward_space("spc_a").await;
    assert_eq!(caught, Caught::Advanced);
    assert_eq!(version_of(&a).await, v2.version);
    assert_eq!(a.pin_fence("spc_a").await.expect("a fence"), Some(epoch));
    assert!(w.serves("spc_a").await);
    // A node still on 1.0.0, under the pin before.
    let e = add_bill(&a, MONEY_2, epoch - 1).await.expect_err("fenced");
    assert!(e.contains("pin"), "{e}");
    add_bill(&a, MONEY_4, epoch)
        .await
        .expect("the new pin writes");
    let rows = a.rows("SELECT total FROM bill").await.expect("read");
    assert_eq!(rows, vec![vec![Some("299900".to_string())]]);
}

/// `apply_op::run_program` with `rollout.strategy` set to `all` first. With
/// it unset, a deployment that is not dev rolls an apply out a batch at a
/// time (ruled 2026-11-25); these tests apply and expect every tenant on
/// the new version at once.
async fn run_all_at_once(
    pool: &ordo_exec::Pool,
    pools: &dyn ordo_exec::route::PoolResolver,
    program: &ordo_host::schema_apply::Program,
    notes: Vec<String>,
    actor: &str,
    op: &str,
    activate: bool,
) -> Result<ordo_host::apply_op::Report, ordo_host::apply_op::ApplyRefused> {
    ordo_host::rollouts::Rollouts::on(pool)
        .set_setting(
            "rollout.strategy",
            Some("all"),
            "test",
            "every tenant at once",
            0,
        )
        .await
        .expect("rollout.strategy all");
    ordo_host::apply_op::run_program(pool, pools, program, notes, actor, op, activate).await
}
