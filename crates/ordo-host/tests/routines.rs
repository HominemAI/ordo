//! Routines, end to end (checklist 12a; board task `triggers`).
//!
//! Each case deploys a program that declares routines, assembles the
//! runtime the binary assembles, and starts its workers. Nothing is wired
//! by hand: the listeners, the clock routines and the run handler all come
//! from the program, which is the thing this increment switched on.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use ordo_crypto::KeyProvider as _;
use std::sync::Arc;
use std::time::Duration;

use ordo_commandlog::Actor;
use ordo_conformance::{Fixture, Pg};
use ordo_exec::{Pool, PoolConfig};
use ordo_host::runtime::{self, CustodyChoice, RuntimeConfig};

const SPACE: &str = "acme";

fn pg_cfg(db: &str) -> PoolConfig {
    PoolConfig {
        db: db.to_string(),
        size: 6,
        ..PoolConfig::from_env()
    }
}

fn config(db: &str) -> RuntimeConfig {
    RuntimeConfig {
        blob_routing: ordo_host::runtime::BlobRouting::Single,
        pg: pg_cfg(db),
        addr: "127.0.0.1:0".parse().expect("addr"),
        shutdown_grace: Duration::from_secs(5),
        space: ordo_crypto::SpaceId(SPACE.into()),
        tightened: Vec::new(),
        custody: CustodyChoice::SealedMaster {
            path: key_file(),
            passphrase: pass_file(),
        },
        token_secret: [7u8; 32],
        page_key: ordo_api::PageKey::from_secret(b"ordo-routines-test"),
        checkpoint: None,
        security_checkpoint: false,
        apex_domain: None,
        cors: None,
        blob: None,
        exit_bundles: None,
        import_bundles: None,
        replica: "routines-test".into(),
        usage_flush: Duration::from_secs(1),
        usage_rollup: Duration::from_secs(3600),
        sync: Default::default(),
        auth: None,
        credentials: None,
        presence: Default::default(),
        pausing: Default::default(),
        version_moves: Default::default(),
        delegable: Default::default(),
        access_template: Default::default(),
        provisioning: Default::default(),
        recovery: Default::default(),
        second_factor: Default::default(),
        mail: None,
    }
}

const PASSPHRASE: &str = "the routines suite's passphrase";

/// Set in a test process that is a second replica: where the first one has
/// its files. Both replicas need the same master key.
const FIRST_S_DIR: &str = "ORDO_TEST_FIRST_S_DIR";

fn dir() -> std::path::PathBuf {
    if let Some(of_the_first) = std::env::var_os(FIRST_S_DIR) {
        return of_the_first.into();
    }
    let d = std::env::temp_dir().join(format!("ordo-routines-{}", std::process::id()));
    std::fs::create_dir_all(&d).expect("tmp");
    d
}

fn key_file() -> std::path::PathBuf {
    dir().join("master.key")
}

/// Written once per test binary. Tests run in parallel, and a rewrite
/// truncates the file before it fills it, so a second test could read it
/// empty while the first was writing.
fn pass_file() -> std::path::PathBuf {
    static ONCE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    ONCE.get_or_init(|| {
        let p = dir().join("pass");
        if std::env::var_os(FIRST_S_DIR).is_none() {
            std::fs::write(&p, PASSPHRASE).expect("write");
        }
        p
    })
    .clone()
}

fn master() -> [u8; 32] {
    use std::sync::OnceLock;
    static ONCE: OnceLock<[u8; 32]> = OnceLock::new();
    *ONCE.get_or_init(|| {
        let path = key_file();
        let _ = std::fs::remove_file(&path);
        ordo_crypto::master::seal_master(&path, "routines-suite", PASSPHRASE.as_bytes())
            .expect("sealed");
        ordo_crypto::master::open_sealed_master(&path, PASSPHRASE.as_bytes()).expect("opens")
    })
}

/// The shapes every case shares. Each case adds its own routines.
const SHAPES: &str = "domain shop @ 1.0.0

entity orders {
  placed:   datetime
  status:   text = \"new\"
  reviewed: bool = false
  archived: bool = false
  extra:    bool = false
}

entity lines {
  order -> orders owned
  qty:    int
  stale:  bool = true
}

entity counters {
  n: int
  d: int
}

op placeOrder($placed: datetime) =
  set orders { placed: $placed }

op addLine($order: id, $qty: int) =
  set lines { order: $order, qty: $qty }

op addCounter($n: int, $d: int) =
  set counters { n: $n, d: $d }
";

/// A deployment of `SHAPES` plus `routines`, applied and activated the way
/// `ordo apply` does it, under a master key this suite holds.
async fn deploy(db: &str, routines: &str) -> Pool {
    deploy_with_code(db, routines, &[]).await
}

/// [`deploy`], with the code files of the program's functions (`path`,
/// source), stored by hash as `ordo apply` stores them.
async fn deploy_with_code(db: &str, routines: &str, code: &[(&str, &str)]) -> Pool {
    let source = format!("{SHAPES}\n{routines}");
    let admin = Pg {
        db: "postgres".into(),
        ..Pg::default()
    };
    let _ = admin.exec(&format!("CREATE DATABASE {db}"));
    let pg = Pg {
        db: db.to_string(),
        ..Pg::default()
    };
    pg.exec("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .expect("clean");
    let f = Fixture::from_source(&source, "").expect("the program compiles");
    pg.exec(&f.ddl).expect("ddl");
    pg.exec(ordo_crypto::SEALED_PAYLOAD_DDL).expect("payloads");

    let pool = Pool::connect(pg_cfg(db)).await.expect("pool");
    ordo_exec::keystore::ensure_tables(&pool)
        .await
        .expect("custody table");
    let provider = ordo_crypto::LocalKeyProvider::from_master(
        master(),
        Box::new(ordo_exec::keystore::PgKeyStore::open(pg_cfg(db)).expect("store")),
    );
    provider
        .create_space(&ordo_crypto::SpaceId(SPACE.into()))
        .expect("custody");

    ordo_exec::registry::ensure_tables(&pool)
        .await
        .expect("registry");
    let mut doc = ordo_plan::artifact::program_artifact(&f.schema, &f.registry).expect("artifact");
    if !code.is_empty() {
        let mut hashes = std::collections::BTreeMap::new();
        for (path, text) in code {
            let h = ordo_host::functions::store_code(&pool, text.as_bytes())
                .await
                .expect("the code is stored");
            hashes.insert(path.to_string(), h);
        }
        ordo_plan::artifact::bind_function_code(&mut doc, &hashes).expect("the code is bound");
    }
    let ddl = f.ddl.clone();
    let art = ordo_exec::registry::Artifact {
        version: ordo_plan::artifact::program_version(&doc, &ddl),
        artifact: ordo_plan::artifact::to_bytes(&doc),
        source,
        ddl,
        applied_at: ordo_commandlog::Timestamp(1),
        actor: "operator:routines".into(),
    };
    ordo_exec::registry::store(&pool, &art)
        .await
        .expect("store");
    ordo_exec::registry::activate(
        &pool,
        &art.version,
        "operator:routines",
        ordo_commandlog::Timestamp(2),
    )
    .await
    .expect("activate");
    pool
}

/// Run one op in the tenant, as a person would through the door: a try
/// that loses a race with a routine's write is made again.
async fn call(rt: &runtime::Runtime, op: &str) -> serde_json::Value {
    let bound = rt.spaces.resolve(SPACE).await.expect("the tenant resolves");
    bound
        .view
        .exec
        .write_chained(
            bound.view.fixture.clone(),
            bound.log.clone(),
            op.to_string(),
            "mem_1".into(),
            None,
        )
        .await
        .expect("the op writes")
        .unwrap_or_default()
}

/// Every command group in the tenant's chain whose actor is the routine.
async fn routine_groups(pool: &Pool, routine: &str) -> Vec<ordo_commandlog::CommandGroup> {
    let store =
        ordo_exec::commandlog::PgStore::new(pool.clone(), tokio::runtime::Handle::current());
    store
        .try_entries(&ordo_commandlog::SpaceId(SPACE.into()), 0, 10_000)
        .await
        .expect("the chain reads")
        .into_iter()
        .map(|e| e.group)
        .filter(|g| matches!(&g.actor, Actor::Routine(r) if r.starts_with(&format!("{routine}@"))))
        .collect()
}

async fn column(pool: &Pool, sql: &str) -> Vec<String> {
    pool.rows(sql)
        .await
        .expect("query")
        .into_iter()
        .map(|r| r.first().cloned().flatten().unwrap_or_default())
        .collect()
}

async fn wait_until<F, Fut>(limit: Duration, mut done: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = std::time::Instant::now() + limit;
    while std::time::Instant::now() < deadline {
        if done().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    done().await
}

async fn stop(sup: Arc<ordo_host::supervisor::Supervisor>) {
    Arc::into_inner(sup)
        .expect("sole owner")
        .shutdown(Duration::from_secs(5))
        .await;
}

// ── the cases ────────────────────────────────────────────────────────────

/// A routine on `every 2s` fires on its schedule, writes through the write
/// protocol, and the chain names it as the actor.
#[tokio::test(flavor = "multi_thread")]
async fn a_scheduled_routine_runs_on_time_and_records_its_act() {
    const DB: &str = "ordo_rt_routine_clock";
    let pool = deploy(
        DB,
        "routine sweep {
  trigger every 2s
  run($now: datetime):
    set orders(status == \"new\" and placed < $now) { status: \"seen\" }
}",
    )
    .await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    assert_eq!(
        rt.triggers.clock.len(),
        1,
        "the program's schedule is wired"
    );
    assert!(
        rt.triggers.handler.is_some(),
        "the program's runner is wired"
    );
    call(&rt, "placeOrder($placed: \"2026-01-01T00:00:00Z\")").await;

    let started = std::time::Instant::now();
    let sup = rt.start_workers().await.expect("starts");
    let ran = wait_until(Duration::from_secs(20), || async {
        column(&pool, "SELECT \"status\" FROM \"orders\"").await == ["seen"]
    })
    .await;
    assert!(ran, "the routine never ran; census: {}", sup.health());
    // `every 2s` registers its first firing two seconds out. On time means
    // within a few ticks of that, not whenever.
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the routine ran late: {:?}",
        started.elapsed()
    );

    let groups = routine_groups(&pool, "sweep").await;
    assert!(!groups.is_empty(), "the chain does not name the routine");
    let g = &groups[0];
    assert!(
        g.commands.iter().all(|c| c.entity == "orders"),
        "the routine's group holds its own writes only: {g:?}"
    );
    assert_eq!(
        g.actor.to_string(),
        format!("routine:sweep@{}", rt.deployment.current().version),
        "attributed routine:<name>@<version>"
    );
    let health = sup.health();
    assert_eq!(health["triggers.clock"]["enabled"], serde_json::json!(true));
    assert_eq!(
        health["triggers.runner"]["enabled"],
        serde_json::json!(true)
    );
    stop(sup).await;
}

/// A routine woken by a change runs once for each change, and touches only
/// the changed rows: an order that existed before the routine did is left
/// as it was, though the body's condition matches it too.
#[tokio::test(flavor = "multi_thread")]
async fn an_on_change_routine_runs_once_per_change() {
    const DB: &str = "ordo_rt_routine_change";
    let pool = deploy(
        DB,
        "routine reviewNew {
  trigger when shop.orders.created
  run:
    set orders(reviewed == false) { reviewed: true }
}",
    )
    .await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    assert_eq!(rt.triggers.listeners.len(), 1);
    // Before the workers start: the cursor registers at the head, so this
    // order is history the routine does not react to.
    call(&rt, "placeOrder($placed: \"2026-01-01T00:00:00Z\")").await;
    let sup = rt.start_workers().await.expect("starts");

    call(&rt, "placeOrder($placed: \"2026-01-02T00:00:00Z\")").await;
    let reviewed = "SELECT \"placed\" FROM \"orders\" WHERE \"reviewed\" ORDER BY \"placed\"";
    let ran = wait_until(Duration::from_secs(20), || async {
        column(&pool, reviewed).await.len() == 1
    })
    .await;
    assert!(ran, "the routine never ran; census: {}", sup.health());
    // Settle: a second run for the same change would land here.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(routine_groups(&pool, "reviewNew").await.len(), 1);
    let rows = column(&pool, reviewed).await;
    assert_eq!(rows.len(), 1, "only the new order was reviewed: {rows:?}");
    assert!(rows[0].starts_with("2026-01-02"), "{rows:?}");

    call(&rt, "placeOrder($placed: \"2026-01-03T00:00:00Z\")").await;
    let again = wait_until(Duration::from_secs(20), || async {
        routine_groups(&pool, "reviewNew").await.len() == 2
    })
    .await;
    assert!(again, "the second change did not run the routine once more");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(routine_groups(&pool, "reviewNew").await.len(), 2);
    assert_eq!(column(&pool, reviewed).await.len(), 2);
    stop(sup).await;
}

/// A call that writes a list makes one change per row, so a routine woken
/// by the change reaches every row of it and no other.
#[tokio::test(flavor = "multi_thread")]
async fn an_on_change_routine_reaches_each_row_a_list_wrote() {
    const DB: &str = "ordo_rt_routine_list";
    let pool = deploy(
        DB,
        "op addCounters($rows: list of { n: int }) =
  $rows each ->
    set counters { n: $rows.n, d: 0 }

routine touch {
  trigger when shop.counters.created
  run:
    counters(d == 0)[id] each ->
      set counters { id: id, d: 1 }
}",
    )
    .await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    call(&rt, "addCounter($n: 9, $d: 0)").await;
    let sup = rt.start_workers().await.expect("starts");

    let rows = r#"[{\"n\":1},{\"n\":2},{\"n\":3}]"#;
    call(&rt, &format!("addCounters($rows: \"{rows}\")")).await;
    let touched = "SELECT \"n\" FROM \"counters\" WHERE \"d\" = 1 ORDER BY \"n\"";
    let ran = wait_until(Duration::from_secs(20), || async {
        column(&pool, touched).await == ["1", "2", "3"]
    })
    .await;
    assert!(
        ran,
        "{:?}; census: {}",
        column(&pool, touched).await,
        sup.health()
    );
    stop(sup).await;
}

/// A paused tenant's runs are skipped, finished rather than retried, and
/// each skip is a row. A routine marked `nopause` runs anyway.
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_tenants_routine_is_skipped_and_the_skip_recorded() {
    const DB: &str = "ordo_rt_routine_paused";
    let pool = deploy(
        DB,
        "routine sweep {
  trigger every 1h
  run:
    set orders(status == \"new\") { status: \"seen\" }
}

routine sweepAnyway {
  trigger every 1h
  run nopause:
    set orders(extra == false) { extra: true }
}",
    )
    .await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    call(&rt, "placeOrder($placed: \"2026-01-01T00:00:00Z\")").await;
    pause_tenant(&pool, &rt, 3).await;
    let sup = rt.start_workers().await.expect("starts");
    tick(&pool, &[]).await;

    let skipped = wait_until(Duration::from_secs(20), || async {
        ordo_host::routines::skips(&pool, SPACE)
            .await
            .map(|s| {
                s.iter()
                    .any(|k| k.routine == "sweep" && k.reason == "paused")
            })
            .unwrap_or(false)
    })
    .await;
    assert!(skipped, "no skip was recorded; census: {}", sup.health());
    let anyway = wait_until(Duration::from_secs(20), || async {
        column(&pool, "SELECT \"extra\" FROM \"orders\"").await == ["t"]
    })
    .await;
    assert!(
        anyway,
        "the nopause routine did not run in the paused tenant"
    );

    assert_eq!(
        column(&pool, "SELECT \"status\" FROM \"orders\"").await,
        ["new"],
        "the paused tenant's routine wrote"
    );
    assert!(routine_groups(&pool, "sweep").await.is_empty());
    let skips = ordo_host::routines::skips(&pool, SPACE)
        .await
        .expect("skips");
    let said: Vec<_> = skips.iter().map(|k| (&*k.routine, &*k.reason)).collect();
    assert_eq!(
        said,
        [("sweep", "paused")],
        "only the routine without nopause is skipped, once: {skips:?}"
    );
    // Finished, not retried and not dead-lettered: a pause is not a fault.
    let dead = ordo_exec::triggers::dead_letters(&pool, &ordo_commandlog::SpaceId(SPACE.into()))
        .await
        .expect("dead letters");
    assert!(dead.is_empty(), "{dead:?}");
    stop(sup).await;
}

/// A routine whose body fails at run time is retried with backoff, the
/// runner keeps running, and the door keeps answering.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_routine_backs_off_and_does_not_take_down_the_server() {
    const DB: &str = "ordo_rt_routine_failing";
    let pool = deploy(
        DB,
        "routine divide {
  trigger every 1s
  run:
    set counters(true) { n: floor(n / d) }
}",
    )
    .await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    // `d` is zero, so every run fails in the database.
    call(&rt, "addCounter($n: 10, $d: 0)").await;
    let sup = rt.start_workers().await.expect("starts");

    let retried = wait_until(Duration::from_secs(25), || async {
        column(&pool, "SELECT max(\"attempts\") FROM \"$triggerruns\"")
            .await
            .first()
            .and_then(|a| a.parse::<i64>().ok())
            .unwrap_or(0)
            >= 2
    })
    .await;
    assert!(
        retried,
        "the failing run was not retried; census: {}",
        sup.health()
    );
    // Backoff: the next attempt is scheduled in the future, not now.
    let waiting = column(
        &pool,
        "SELECT count(*) FROM \"$triggerruns\" WHERE \"attempts\" >= 1 \
         AND NOT \"claimed\" AND \"next_attempt\" > extract(epoch from now())::bigint",
    )
    .await;
    assert_ne!(waiting, ["0"], "no run is waiting out a backoff");

    // The runner is still enabled and not quarantined: a failing body is
    // the run's failure, not the worker's.
    let health = sup.health();
    assert_eq!(
        health["triggers.runner"]["enabled"],
        serde_json::json!(true)
    );
    assert_eq!(
        health["triggers.runner"]["quarantined"],
        serde_json::json!(false),
        "{health}"
    );
    // And the server still serves: an op lands while the routine fails.
    call(&rt, "addCounter($n: 1, $d: 1)").await;
    assert_eq!(
        column(&pool, "SELECT \"n\" FROM \"counters\" ORDER BY \"n\"").await,
        ["1", "10"]
    );
    stop(sup).await;
}

/// A run whose replica stopped with it is run by this one, through the
/// program's own handler: once its lease ends, and once the adoption has
/// given an end to one an older version claimed. (`run_claims.rs` kills the
/// replica; this checks the binary's own worker set takes over.)
#[tokio::test(flavor = "multi_thread")]
async fn a_routine_run_left_by_a_stopped_replica_is_run_by_this_one() {
    const DB: &str = "ordo_rt_routine_left";
    let pool = deploy(
        DB,
        "routine sweep {
  trigger every 1h
  run($now: datetime):
    set orders(status == \"new\" and placed < $now) { status: \"seen\" }
}",
    )
    .await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    call(&rt, "placeOrder($placed: \"2026-01-01T00:00:00Z\")").await;
    pool.rows(&format!(
        "INSERT INTO \"$triggerruns\" (\"space\", \"run_key\", \"listener\", \"payload\", \
           \"attempts\", \"next_attempt\", \"claimed\", \"claimed_by\", \"claim_attempt\") \
         VALUES ('{SPACE}', 'left', 'routine:sweep', 'clock-1', 1, \
           extract(epoch from now())::bigint + 3, true, 'a stopped replica', 1), \
           ('{SPACE}', 'older', 'routine:sweep', 'clock-1', 1, 0, true, NULL, NULL)"
    ))
    .await
    .expect("left behind");
    let sup = rt.start_workers().await.expect("starts");
    let ran = wait_until(Duration::from_secs(20), || async {
        column(&pool, "SELECT \"status\" FROM \"orders\"").await == ["seen"]
    })
    .await;
    assert!(
        ran,
        "the run was never taken over; census: {}",
        sup.health()
    );
    let health = sup.health();
    for w in ["triggers.runner", "triggers.renew", "triggers.adopt"] {
        assert_eq!(health[w]["enabled"], serde_json::json!(true), "{health}");
    }
    let adopted = wait_until(Duration::from_secs(10), || async {
        column(&pool, "SELECT \"claimed_by\" FROM \"$triggerruns\"").await == ["adopted"]
    })
    .await;
    assert!(adopted, "only the older version's run is left, with an end");
    stop(sup).await;
}

/// A routine's real body loses its claim between two of its statements. It
/// commits nothing, and it stops at its next statement: the row it had
/// already written is free although the row it would write next is still
/// locked by someone else.
#[tokio::test(flavor = "multi_thread")]
async fn a_routine_body_that_loses_its_claim_commits_nothing_and_frees_its_locks() {
    use ordo_exec::lease::{BootId, Leases};
    use ordo_host::supervisor::{Plan, Supervisor};
    use ordo_host::trigger_runs::{ClaimSettings, TriggersRenew, TriggersRunner};
    const DB: &str = "ordo_rt_routine_lost_claim";
    let pool = deploy(
        DB,
        "routine sweep {
  trigger every 1h
  run($now: datetime):
    orders(status == \"new\" and placed < $now)[id]
    each ->
      set orders { id: id, status: \"seen\" }
}",
    )
    .await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    for day in ["01", "02"] {
        call(
            &rt,
            &format!("placeOrder($placed: \"2026-01-{day}T00:00:00Z\")"),
        )
        .await;
    }
    // Each row locked by a transaction of its own.
    let mut locks = Vec::new();
    for id in column(&pool, "SELECT \"id\"::text FROM \"orders\"").await {
        let tx = pool.begin().await.unwrap();
        let row = format!("FROM \"orders\" WHERE \"id\"::text = '{id}' FOR UPDATE");
        tx.rows(&format!("SELECT 1 {row}")).await.unwrap();
        let pid = tx.rows("SELECT pg_backend_pid()::text").await.unwrap()[0][0].clone();
        locks.push((pid.unwrap(), row, tx));
    }
    pool.rows(&format!(
        "INSERT INTO \"$triggerruns\" (\"space\", \"run_key\", \"listener\", \"payload\") \
         VALUES ('{SPACE}', 'due', 'routine:sweep', 'clock-1')"
    ))
    .await
    .unwrap();
    let leases = Leases::new(
        ordo_exec::triggers::RUNS,
        BootId::mint(),
        Duration::from_secs(6),
    );
    let sup = Supervisor::start(
        rt.pool.clone(),
        rt.keys.clone(),
        rt.deployment.clone(),
        rt.metrics.clone(),
        rt.space.clone(),
        rt.pg.clone(),
        Plan {
            workers: vec![
                Arc::new(TriggersRunner::new(
                    rt.routines.clone(),
                    leases.clone(),
                    pool.clone(),
                    ClaimSettings::default(),
                )),
                Arc::new(TriggersRenew::new(leases, pool.clone())),
            ],
            ..Plan::default()
        },
    )
    .await
    .expect("starts");
    let blockers = "SELECT unnest(pg_blocking_pids(pid))::text FROM pg_stat_activity \
                    WHERE datname = current_database() AND wait_event_type = 'Lock'";
    let waits = wait_until(Duration::from_secs(20), || async {
        !column(&pool, blockers).await.is_empty()
    })
    .await;
    assert!(waits, "the body never reached a locked row");
    let first = column(&pool, blockers).await[0].clone();

    // Another replica has it. The renewal says so.
    pool.rows(
        "UPDATE \"$triggerruns\" SET \"attempts\" = 2, \"claim_attempt\" = 2, \
         \"claimed_by\" = 'other' WHERE \"run_key\" = 'due'",
    )
    .await
    .unwrap();
    let lost = wait_until(Duration::from_secs(10), || async {
        rt.metrics
            .render_prometheus()
            .lines()
            .any(|l| l.starts_with("ordo_trigger_lost_claims_total{") && l.ends_with(" 1"))
    })
    .await;
    assert!(lost, "the claim was not lost");

    let at = locks.iter().position(|(pid, ..)| *pid == first).unwrap();
    let (_, row, tx) = locks.remove(at);
    tx.commit().await.unwrap();
    // The statement it was in gets its lock now, and the body ends there.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let free = wait_until(Duration::from_secs(5), || async {
        pool.rows(&format!("SELECT 1 {row} NOWAIT")).await.is_ok()
    })
    .await;
    assert!(free, "the dropped body still holds its first row");
    assert!(column(&pool, blockers).await.is_empty());
    drop(locks);
    assert_eq!(
        column(&pool, "SELECT \"status\" FROM \"orders\"").await,
        ["new", "new"]
    );
    assert_eq!(
        column(&pool, "SELECT \"claimed_by\" FROM \"$triggerruns\"").await,
        ["other"]
    );
    stop(Arc::new(sup)).await;
}

/// An `each` routine on a clock reads every matching row and writes each
/// one, in one command group the chain names the routine for. A row its
/// pipeline does not match is left alone.
#[tokio::test(flavor = "multi_thread")]
async fn an_each_routine_on_a_clock_writes_every_matching_row_as_one_group() {
    const DB: &str = "ordo_rt_routine_each_clock";
    let pool = deploy(
        DB,
        "routine seeAll {
  trigger every 2s
  run($now: datetime):
    orders(status == \"new\" and placed < $now)[id]
    each ->
      set orders { id: id, status: \"seen\" }
}",
    )
    .await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    for day in ["01", "02", "03"] {
        call(
            &rt,
            &format!("placeOrder($placed: \"2026-01-{day}T00:00:00Z\")"),
        )
        .await;
    }
    // In the future, so the pipeline does not match it.
    call(&rt, "placeOrder($placed: \"2099-01-01T00:00:00Z\")").await;
    let sup = rt.start_workers().await.expect("starts");
    let seen = "SELECT \"status\" FROM \"orders\" ORDER BY \"placed\"";
    let ran = wait_until(Duration::from_secs(20), || async {
        column(&pool, seen).await == ["seen", "seen", "seen", "new"]
    })
    .await;
    assert!(ran, "the routine never ran; census: {}", sup.health());
    let groups = routine_groups(&pool, "seeAll").await;
    assert_eq!(groups.len(), 1, "one group for the run: {groups:?}");
    assert_eq!(groups[0].commands.len(), 3, "{:?}", groups[0]);
    assert_eq!(
        groups[0].actor.to_string(),
        format!("routine:seeAll@{}", rt.deployment.current().version)
    );
    stop(sup).await;
}

/// An `each` routine woken by a change reads only the rows the change
/// reaches. The earlier line of the same order matches the pipeline's
/// condition too, and is two refs from the new line, so it is left alone.
#[tokio::test(flavor = "multi_thread")]
async fn an_each_routine_woken_by_a_change_reaches_only_the_changed_rows() {
    const DB: &str = "ordo_rt_routine_each_change";
    let pool = deploy(
        DB,
        "routine freshen {
  trigger when shop.lines.created
  run:
    lines(stale == true)[id, qty]
    each ->
      set lines { id: id, stale: false, qty: qty + 1 }
}",
    )
    .await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let order = call(&rt, "placeOrder($placed: \"2026-01-01T00:00:00Z\")").await;
    let order = order[0]["created"].as_str().expect("an order").to_string();
    // History: the cursor registers at the head, so this line is not a
    // change the routine reacts to.
    call(&rt, &format!("addLine($order: \"{order}\", $qty: 10)")).await;
    let sup = rt.start_workers().await.expect("starts");

    call(&rt, &format!("addLine($order: \"{order}\", $qty: 20)")).await;
    let lines = "SELECT \"qty\" || ':' || \"stale\" FROM \"lines\" ORDER BY \"qty\"";
    let ran = wait_until(Duration::from_secs(20), || async {
        column(&pool, lines).await == ["10:true", "21:false"]
    })
    .await;
    assert!(
        ran,
        "the routine did not freshen the new line alone: {:?}; census: {}",
        column(&pool, lines).await,
        sup.health()
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(column(&pool, lines).await, ["10:true", "21:false"]);
    assert_eq!(routine_groups(&pool, "freshen").await.len(), 1);
    stop(sup).await;
}

/// Store and activate `routines` over the same shapes, as `ordo apply`
/// does for a version that changes only its routines. Returns the version.
async fn activate_next(pool: &Pool, routines: &str) -> String {
    let source = format!("{SHAPES}\n{routines}");
    let f = Fixture::from_source(&source, "").expect("the program compiles");
    let doc = ordo_plan::artifact::program_artifact(&f.schema, &f.registry).expect("artifact");
    let art = ordo_exec::registry::Artifact {
        version: ordo_plan::artifact::program_version(&doc, &f.ddl),
        artifact: ordo_plan::artifact::to_bytes(&doc),
        source,
        ddl: f.ddl.clone(),
        applied_at: ordo_commandlog::Timestamp(3),
        actor: "operator:routines".into(),
    };
    ordo_exec::registry::store(pool, &art).await.expect("store");
    ordo_exec::registry::activate(
        pool,
        &art.version,
        "operator:routines",
        ordo_commandlog::Timestamp(4),
    )
    .await
    .expect("activate");
    art.version
}

/// The deploy listener's two acts for `version`: the swap, then the
/// routines switch.
async fn switch_to(rt: &runtime::Runtime, version: &str) -> String {
    let loaded = ordo_host::deploy::load_version(
        &rt.pool,
        &rt.pg,
        version,
        rt.keys.clone(),
        rt.space.clone(),
    )
    .await
    .expect("the version loads");
    let _ = rt.deployment.swap(loaded);
    rt.routines
        .switch(&rt.pool, &rt.deployment.current().fixture.schema, version)
        .await
        .expect("switched")
}

/// A program that declares no routine wires nothing, and the trigger
/// workers run idle. A version switch that adds a routine starts it, and
/// one that drops it stops it, with no restart (notes v2 gap 26,
/// 2026-10-22).
#[tokio::test(flavor = "multi_thread")]
async fn a_routine_added_by_a_version_switch_runs_with_no_restart() {
    const DB: &str = "ordo_rt_routine_none";
    let pool = deploy(DB, "").await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    assert!(rt.triggers.handler.is_none());
    assert!(rt.triggers.listeners.is_empty() && rt.triggers.clock.is_empty());
    assert!(rt.routines.follows_program());
    call(&rt, "placeOrder($placed: \"2026-01-01T00:00:00Z\")").await;
    let sup = rt.start_workers().await.expect("starts");
    let health = sup.health();
    for w in [
        "triggers.drain",
        "triggers.batch",
        "triggers.runner",
        "triggers.clock",
    ] {
        assert_eq!(
            health[w]["enabled"],
            serde_json::json!(true),
            "{w}: {health}"
        );
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        column(&pool, "SELECT \"status\" FROM \"orders\"").await,
        ["new"]
    );

    // v2 adds a clock routine.
    let v2 = activate_next(
        &pool,
        "routine sweep {
  trigger every 1s
  run($now: datetime):
    set orders(status == \"new\" and placed < $now) { status: \"seen\" }
}",
    )
    .await;
    let line = switch_to(&rt, &v2).await;
    assert!(line.contains("1 declared"), "{line}");
    let ran = wait_until(Duration::from_secs(20), || async {
        column(&pool, "SELECT \"status\" FROM \"orders\"").await == ["seen"]
    })
    .await;
    assert!(
        ran,
        "the routine v2 added never ran; census: {}",
        sup.health()
    );

    // v3 drops it: an order placed after the switch stays as it was.
    let v3 = activate_next(&pool, "").await;
    switch_to(&rt, &v3).await;
    assert!(rt.routines.current().clock.is_empty());
    tokio::time::sleep(Duration::from_secs(1)).await;
    call(&rt, "placeOrder($placed: \"2026-01-02T00:00:00Z\")").await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let mut statuses = column(&pool, "SELECT \"status\" FROM \"orders\"").await;
    statuses.sort();
    assert_eq!(statuses, ["new", "seen"], "the dropped routine still ran");
    stop(sup).await;
}

/// Audit 2026-10-08 finding 8. A tenant whose database could not be
/// reached at boot is first registered by the drain. It existed before the
/// version was activated, so its cursor starts at the head of its chain and
/// the routine does not run over its history. A tenant created after the
/// activation starts at 0, since its whole chain is new.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_unreachable_at_boot_does_not_replay_its_history_when_reached() {
    const DB: &str = "ordo_rt_routine_unreached";
    let pool = deploy(
        DB,
        "routine reviewNew {
  trigger when shop.orders.created
  run:
    set orders(reviewed == false) { reviewed: true }
}",
    )
    .await;
    // The tenant was created at 1 and the version activated at 2.
    use ordo_host::tenants;
    tenants::ensure_table(&pool).await.expect("registry");
    tenants::reserve(&pool, SPACE, "acme", "operator:routines", 1, None)
        .await
        .expect("reserve");
    tenants::activate(&pool, SPACE, 1).await.expect("activate");
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    // History the routine must not react to. No boot registration runs:
    // this is the tenant boot could not reach.
    call(&rt, "placeOrder($placed: \"2026-01-01T00:00:00Z\")").await;
    call(&rt, "placeOrder($placed: \"2026-01-02T00:00:00Z\")").await;

    let t = rt.triggers.tenants.clone().expect("the program's tenants");
    let reached = t
        .list_created(&rt.pool)
        .await
        .expect("the registry is read")
        .into_iter()
        .find(|x| x.id == SPACE)
        .expect("the tenant is listed");
    assert_eq!(reached.created_at, Some(1));
    let listeners = rt.triggers.listeners.clone();
    let sp = ordo_commandlog::SpaceId(SPACE.into());
    t.register_on_reach(&rt.pool, &pool, &reached, &listeners, 10)
        .await
        .expect("registers");
    let store =
        ordo_exec::commandlog::PgStore::new(pool.clone(), tokio::runtime::Handle::current());
    let head = store.try_len(&sp).await.expect("chain length") as u64;
    assert!(head >= 2, "the tenant has history: {head}");
    let at = ordo_exec::triggers::cursor(&pool, &sp, &listeners[0])
        .await
        .expect("cursor");
    assert_eq!(at, head, "the cursor starts at the head, not at 0");

    // The drain finds nothing to hand the routine.
    let sup = rt.start_workers().await.expect("starts");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        routine_groups(&pool, "reviewNew").await.is_empty(),
        "the routine ran over the tenant's history"
    );
    assert!(column(&pool, "SELECT 1 FROM \"orders\" WHERE \"reviewed\"")
        .await
        .is_empty());

    // A change after it was reached runs the routine once.
    call(&rt, "placeOrder($placed: \"2026-01-03T00:00:00Z\")").await;
    let ran = wait_until(Duration::from_secs(20), || async {
        routine_groups(&pool, "reviewNew").await.len() == 1
    })
    .await;
    assert!(
        ran,
        "the new change did not run the routine; {}",
        sup.health()
    );
    stop(sup).await;

    // The rule itself: only a tenant created after the activation starts
    // at 0.
    use ordo_host::routines::drain_starts_at_head;
    assert!(!drain_starts_at_head(Some(3), 2));
    assert!(drain_starts_at_head(Some(2), 2));
    assert!(drain_starts_at_head(Some(1), 2));
    assert!(drain_starts_at_head(None, 2));
}

const REVIEW_ON_CREATE: &str = "routine reviewNew {
  trigger when shop.orders.created
  run:
    set orders(reviewed == false) { reviewed: true }
}";

/// Audit 2026-10-08 finding 7(a). A tenant whose chain has not moved is
/// visited after 1, 2, 4 and then 8 seconds, the ceiling set here. A change
/// is drained at the next visit, and the tenant is visited every second
/// again.
#[tokio::test(flavor = "multi_thread")]
async fn an_idle_tenant_is_visited_less_often_and_a_change_restores_the_pace() {
    const DB: &str = "ordo_rt_routine_idle";
    deploy(DB, REVIEW_ON_CREATE).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let version = rt.deployment.current().version.clone();
    let listeners = rt.triggers.listeners.clone();
    let t = ordo_host::routines::Tenants::new(rt.spaces.clone(), SPACE.into(), version.clone())
        .with_idle_max(8);
    let tenant_pool = rt.spaces.pool_of(SPACE).await.expect("tenant pool");
    t.register(&tenant_pool, SPACE, &listeners, true, 0)
        .await
        .expect("registers");

    let mut visits = Vec::new();
    for now in 100..=123 {
        let pass = t
            .drain_pass(&rt.pool, &listeners, &version, 256, now)
            .await
            .expect("drains");
        if pass.visited.iter().any(|s| s == SPACE) {
            visits.push(now);
        }
    }
    assert_eq!(
        visits,
        [100, 101, 103, 107, 115, 123],
        "an idle tenant's visits spread out to the ceiling"
    );

    call(&rt, "placeOrder($placed: \"2026-01-01T00:00:00Z\")").await;
    let mut visits = Vec::new();
    let mut read = 0;
    for now in 124..=134 {
        let pass = t
            .drain_pass(&rt.pool, &listeners, &version, 256, now)
            .await
            .expect("drains");
        if pass.visited.iter().any(|s| s == SPACE) {
            visits.push(now);
            read += pass.units;
        }
    }
    assert!(read >= 1, "the change was drained");
    assert_eq!(
        visits,
        [131, 132, 134],
        "the change is seen at the next visit, and the pace returns to 1 s"
    );
}

/// Audit 2026-10-08 finding 7(b). A routine whose trigger changed has a
/// cursor under its earlier key. The new version's cursor starts where the
/// old one stopped, so nothing the old one had not read is lost, and the
/// old one is retired, with a record, once the new one has passed it. A
/// replica not on the new version retires nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_deploy_retires_the_previous_versions_cursor_once_caught_up() {
    const DB: &str = "ordo_rt_routine_retire";
    let pool = deploy(DB, REVIEW_ON_CREATE).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let sp = ordo_commandlog::SpaceId(SPACE.into());
    let v1 = rt.deployment.current().version.clone();
    let old_listeners = rt.triggers.listeners.clone();
    let old_key = old_listeners[0].key();

    // Version 1 registers at the head of a chain with history.
    call(&rt, "placeOrder($placed: \"2026-01-01T00:00:00Z\")").await;
    let v1_tenants = ordo_host::routines::Tenants::new(rt.spaces.clone(), SPACE.into(), v1.clone());
    v1_tenants
        .register(&pool, SPACE, &old_listeners, true, 0)
        .await
        .expect("registers");
    let old_at = ordo_exec::triggers::cursor(&pool, &sp, &old_listeners[0])
        .await
        .expect("cursor");
    // Three changes the old cursor has not read.
    for d in ["02", "03", "04"] {
        call(
            &rt,
            &format!("placeOrder($placed: \"2026-01-{d}T00:00:00Z\")"),
        )
        .await;
    }

    // Version 2 changes the routine's trigger.
    let new = ordo_exec::triggers::Listener {
        domain: "shop".into(),
        pattern: ordo_syntax::trigger::ListenerPattern::parse("shop.orders.written")
            .expect("pattern"),
        routine: "reviewNew".into(),
        version: "v2".into(),
        modifiers: Default::default(),
    };
    assert_ne!(new.key(), old_key);
    let v2 = vec![new.clone()];
    let v2_tenants =
        ordo_host::routines::Tenants::new(rt.spaces.clone(), SPACE.into(), "v2".into());

    // A replica whose live version is not v2 drains but retires nothing.
    let pass = v2_tenants
        .drain_pass(&rt.pool, &v2, &v1, 1, 10)
        .await
        .expect("drains");
    assert!(pass.retired.is_empty(), "{pass:?}");
    let new_at = ordo_exec::triggers::cursor(&pool, &sp, &new)
        .await
        .expect("cursor");
    assert_eq!(
        new_at,
        old_at + 1,
        "the new cursor started where the old one stopped, not at the head"
    );

    // The old cursor is moved ahead, as a replica still on version 1 would.
    ordo_exec::prune::advance_consumer(&pool, &sp, &old_key, old_at + 3, 11)
        .await
        .expect("advance");
    let pass = v2_tenants
        .drain_pass(&rt.pool, &v2, "v2", 1, 12)
        .await
        .expect("drains");
    assert!(
        pass.retired.is_empty(),
        "an old cursor ahead of the new one stays: {pass:?}"
    );
    let held = ordo_exec::prune::consumers(&pool, &sp)
        .await
        .expect("consumers");
    assert!(held.iter().any(|c| c.name == old_key));

    // Once the new cursor reaches it, the old one is retired.
    let pass = v2_tenants
        .drain_pass(&rt.pool, &v2, "v2", 1, 13)
        .await
        .expect("drains");
    assert_eq!(pass.retired, [(SPACE.to_string(), old_key.clone())]);
    let held = ordo_exec::prune::consumers(&pool, &sp)
        .await
        .expect("consumers");
    assert!(
        !held.iter().any(|c| c.name == old_key),
        "the old cursor no longer holds the floor"
    );
    assert!(held.iter().any(|c| c.name == new.key()));

    // The events the old cursor had not read reached the new listener.
    let ids = column(
        &pool,
        &format!(
            "SELECT \"ids\" FROM \"$triggerbatches\" WHERE \"listener\" = {}",
            ordo_exec::sql_lit(&new.key())
        ),
    )
    .await;
    assert_eq!(ids.len(), 1, "one open batch for the new listener");
    let orders = column(&pool, "SELECT \"id\" FROM \"orders\" ORDER BY \"placed\"").await;
    for o in &orders[1..] {
        assert!(
            ids[0].contains(o.as_str()),
            "{o} was not handed over: {ids:?}"
        );
    }
    assert!(!ids[0].contains(orders[0].as_str()), "history was replayed");

    // The act is recorded in the tenant's security stream.
    let store =
        ordo_exec::secevent::PgSecurityStore::new(pool.clone(), tokio::runtime::Handle::current());
    let actions: Vec<String> = store
        .try_entries(&ordo_secevent::Scope::Space(sp.clone()), 0, 1000)
        .await
        .expect("security stream")
        .into_iter()
        .filter_map(|c| match c.entry.kind {
            ordo_secevent::EventKind::CustodyAction { action } => Some(action),
            _ => None,
        })
        .collect();
    assert!(
        actions
            .iter()
            .any(|a| a.starts_with("listener_deregistered ") && a.ends_with(&old_key)),
        "{actions:?}"
    );
}

/// **Routines run per pin** (`plan-versions.md` §1.10, increment 3): a
/// tenant pinned to a version beside the active one runs that version's
/// body for a routine both declare. The run's command group names the
/// tenant's version.
#[tokio::test(flavor = "multi_thread")]
async fn a_routine_runs_under_the_tenants_pinned_version() {
    const DB: &str = "ordo_rt_routine_per_pin";
    let routine = |status: &str| {
        format!(
            "routine reviewNew {{
  trigger when shop.orders.created
  run:
    set orders(reviewed == false) {{ reviewed: true, status: \"{status}\" }}
}}"
        )
    };
    let pool = deploy(DB, &routine("active")).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let active = rt.deployment.current().version.clone();

    // A second version that differs in the routine's body alone, stored
    // and served beside the active one, and the tenant pinned to it.
    let source = format!("{SHAPES}\n{}", routine("pinned"));
    let f = Fixture::from_source(&source, "").expect("the program compiles");
    let doc = ordo_plan::artifact::program_artifact(&f.schema, &f.registry).expect("artifact");
    let art = ordo_exec::registry::Artifact {
        version: ordo_plan::artifact::program_version(&doc, &f.ddl),
        artifact: ordo_plan::artifact::to_bytes(&doc),
        source,
        ddl: f.ddl.clone(),
        applied_at: ordo_commandlog::Timestamp(3),
        actor: "operator:routines".into(),
    };
    ordo_exec::registry::store(&pool, &art)
        .await
        .expect("store");
    let pinned = ordo_host::deploy::load_pinned(
        &rt.pool,
        &rt.pg,
        &art.version,
        rt.keys.clone(),
        rt.space.clone(),
    )
    .await
    .expect("loads beside the active version");
    rt.deployment.install(pinned);
    rt.deployment.note_pin(SPACE, &art.version, 1, 0);
    assert_ne!(active, art.version);
    // What the pin stream does when the served versions change: the
    // routines become the union over them (§1.10).
    rt.routines
        .switch_served(&rt.pool, &rt.deployment)
        .await
        .expect("switched");

    let sup = rt.start_workers().await.expect("starts");
    call(&rt, "placeOrder($placed: \"2026-01-02T00:00:00Z\")").await;
    let ran = wait_until(Duration::from_secs(20), || async {
        column(
            &pool,
            "SELECT \"status\" FROM \"orders\" WHERE \"reviewed\"",
        )
        .await
        .len()
            == 1
    })
    .await;
    assert!(ran, "the routine never ran; census: {}", sup.health());
    assert_eq!(
        column(&pool, "SELECT \"status\" FROM \"orders\"").await,
        ["pinned"],
        "the pinned version's body ran, not the active one's"
    );
    let groups = routine_groups(&pool, "reviewNew").await;
    assert!(
        matches!(&groups[0].actor, Actor::Routine(r) if r.ends_with(&art.version)),
        "the group names the tenant's version: {:?}",
        groups[0].actor
    );
    stop(sup).await;
}

// ── a paused tenant (`plan-tenant-pause.md` §5) ──────────────────────────

/// Every clock routine falls due now, by the database's clock, whatever its
/// schedule says. With a long schedule a test then decides when the ticks
/// are, and none is missed however late this machine is. A tick is named by
/// its second, so the second of `after` has passed first.
async fn tick(pool: &Pool, after: &[ordo_host::routines::Skip]) {
    let last = after.iter().map(|s| s.at).max().unwrap_or(0);
    let later = || async { pool.now_secs().await.expect("its time") > last };
    assert!(wait_until(Duration::from_secs(20), later).await);
    pool.rows(&format!(
        "UPDATE \"$schedules\" SET \"next_due\" = {} WHERE \"name\" LIKE 'routine:%'",
        ordo_exec::clock::DB_NOW
    ))
    .await
    .expect("due");
}

/// The registry row and the hold on this replica, as a pause through the
/// door leaves them.
async fn pause_tenant(pool: &Pool, rt: &runtime::Runtime, at: u64) {
    register_tenant(pool).await;
    pause_registered(pool, rt, at).await;
}

/// The registry lists the tenant, as it does each one a deployment made.
async fn register_tenant(pool: &Pool) {
    use ordo_host::tenants;
    tenants::ensure_table(pool).await.expect("registry");
    tenants::reserve(pool, SPACE, "acme", "operator:routines", 1, None)
        .await
        .expect("reserve");
    tenants::activate(pool, SPACE, 2).await.expect("activate");
}

async fn pause_registered(pool: &Pool, rt: &runtime::Runtime, at: u64) {
    use ordo_host::tenants;
    tenants::pause(
        pool,
        SPACE,
        tenants::PAUSED_BY_DEPLOYMENT,
        "maintenance",
        at,
    )
    .await
    .expect("pause");
    rt.spaces.hold_paused(ordo_host::pause::PauseRecord {
        space: SPACE.into(),
        at,
        by: tenants::PAUSED_BY_DEPLOYMENT.into(),
        note: "maintenance".into(),
    });
}

async fn resume_tenant(pool: &Pool, rt: &runtime::Runtime, at: u64) {
    ordo_host::tenants::resume(pool, SPACE, true, at)
        .await
        .expect("resume");
    rt.spaces.lift_paused(SPACE);
}

/// §5: a change routine's listener holds its position through a pause. A
/// write that lands in the paused tenant wakes nothing while it is paused,
/// nothing is skipped or dead-lettered, and the first pass after the resume
/// runs the routine for it exactly once: nothing new happened inside, and
/// nothing was lost.
#[tokio::test(flavor = "multi_thread")]
async fn triggers_hold_position_through_a_pause() {
    const DB: &str = "ordo_rt_routine_pause_hold";
    let pool = deploy(
        DB,
        "routine reviewNew {
  trigger when shop.orders.created
  run:
    set orders(reviewed == false) { reviewed: true }
}",
    )
    .await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let sup = rt.start_workers().await.expect("starts");

    // The control: a change before the pause runs the routine once.
    call(&rt, "placeOrder($placed: \"2026-01-01T00:00:00Z\")").await;
    let ran = wait_until(Duration::from_secs(20), || async {
        routine_groups(&pool, "reviewNew").await.len() == 1
    })
    .await;
    assert!(ran, "the routine never ran; census: {}", sup.health());

    pause_tenant(&pool, &rt, 3).await;
    // A write lands in the paused tenant through the write protocol, as a
    // `nopause` op's would. The door refuses every other write.
    call(&rt, "placeOrder($placed: \"2026-01-02T00:00:00Z\")").await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        routine_groups(&pool, "reviewNew").await.len(),
        1,
        "the routine ran in the paused tenant"
    );
    let skips = ordo_host::routines::skips(&pool, SPACE)
        .await
        .expect("skips");
    assert!(
        skips.is_empty(),
        "the drain or the batch handed the runner a run to skip; the listener did not hold: \
         {skips:?}"
    );
    assert!(
        ordo_exec::triggers::dead_letters(&pool, &ordo_commandlog::SpaceId(SPACE.into()))
            .await
            .expect("dead letters")
            .is_empty()
    );

    resume_tenant(&pool, &rt, 4).await;
    let caught_up = wait_until(Duration::from_secs(30), || async {
        routine_groups(&pool, "reviewNew").await.len() == 2
    })
    .await;
    assert!(
        caught_up,
        "the write made during the pause woke nothing after the resume; census: {}",
        sup.health()
    );
    let reviewed = column(
        &pool,
        "SELECT \"placed\" FROM \"orders\" WHERE \"reviewed\" ORDER BY \"placed\"",
    )
    .await;
    assert_eq!(reviewed.len(), 2, "{reviewed:?}");
    assert!(reviewed[1].starts_with("2026-01-02"), "{reviewed:?}");
    // Settle: once, not again.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(routine_groups(&pool, "reviewNew").await.len(), 2);
    assert!(ordo_host::routines::skips(&pool, SPACE)
        .await
        .expect("skips")
        .is_empty());
    stop(sup).await;
}

/// A `$routineskips` made before the peer and count columns is upgraded in
/// place: its rows stay, with an empty peer and a count of 1.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_skip_table_gains_its_peer_and_count_columns() {
    const DB: &str = "ordo_rt_routine_skips_upgrade";
    let admin = Pg {
        db: "postgres".into(),
        ..Pg::default()
    };
    let _ = admin.exec(&format!("CREATE DATABASE {DB}"));
    let pg = Pg {
        db: DB.to_string(),
        ..Pg::default()
    };
    pg.exec("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .expect("clean");
    pg.exec(
        "CREATE TABLE \"$routineskips\" (\"space\" text NOT NULL, \"run_key\" text NOT NULL, \
         \"routine\" text NOT NULL, \"reason\" text NOT NULL, \"at\" bigint NOT NULL, \
         PRIMARY KEY (\"space\", \"run_key\")); \
         INSERT INTO \"$routineskips\" VALUES ('spc_old', 'k1', 'r', 'paused', 7)",
    )
    .expect("the old table");
    let pool = Pool::connect(pg_cfg(DB)).await.expect("pool");
    ordo_host::routines::ensure_tables(&pool)
        .await
        .expect("upgrades");
    ordo_host::routines::ensure_tables(&pool)
        .await
        .expect("twice");
    let rows = ordo_host::routines::skips(&pool, "spc_old").await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].peer.as_str(), rows[0].count), ("", 1));
    assert_eq!(rows[0].reason, "paused");
}

/// §5: a clock routine's tick during a pause is skipped and written down,
/// one `$routineskips` row per tick with the reason `paused`, and is not
/// caught up on the resume. The first tick after the resume runs.
#[tokio::test(flavor = "multi_thread")]
async fn clock_ticks_during_a_pause_are_skipped_and_recorded() {
    const DB: &str = "ordo_rt_routine_pause_clock";
    let pool = deploy(
        DB,
        "routine sweep {
  trigger every 1h
  run:
    set orders(status == \"new\") { status: \"seen\" }
}",
    )
    .await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    call(&rt, "placeOrder($placed: \"2026-01-01T00:00:00Z\")").await;
    pause_tenant(&pool, &rt, 3).await;
    let sup = rt.start_workers().await.expect("starts");
    let recorded = || async {
        ordo_host::routines::skips(&pool, SPACE)
            .await
            .expect("skips")
    };

    let mut skips = Vec::new();
    for ticks in 1..=2 {
        tick(&pool, &skips).await;
        let ended = wait_until(Duration::from_secs(20), || async {
            recorded().await.len() >= ticks && queued_in(&pool, SPACE).await == 0
        })
        .await;
        assert!(ended, "tick {ticks}; census: {}", sup.health());
        skips = recorded().await;
        assert_eq!(skips.len(), ticks, "1 row for each tick: {skips:?}");
    }
    let of_the_clock = |k: &ordo_host::routines::Skip| {
        k.routine == "sweep" && k.reason == "paused" && k.run_key.starts_with("clock-")
    };
    assert!(skips.iter().all(of_the_clock), "{skips:?}");
    assert_eq!(
        column(&pool, "SELECT \"status\" FROM \"orders\"").await,
        ["new"],
        "the paused tenant's routine wrote"
    );
    assert!(routine_groups(&pool, "sweep").await.is_empty());

    // Nothing is owed for the ticks that were skipped: no run is queued, and
    // the schedule is not due.
    resume_tenant(&pool, &rt, 4).await;
    assert_eq!(queued_in(&pool, SPACE).await, 0);
    let clock = &rt.routines.current().clock;
    let now = pool.now_secs().await.expect("its time");
    let due = ordo_exec::triggers::clock_due(&pool, clock, now).await;
    assert!(!due.expect("reads"), "a skipped tick is still due");

    tick(&pool, &skips).await;
    let ran = wait_until(Duration::from_secs(20), || async {
        column(&pool, "SELECT \"status\" FROM \"orders\"").await == ["seen"]
            && queued_in(&pool, SPACE).await == 0
    })
    .await;
    assert!(
        ran,
        "the routine did not run after the resume; census: {}",
        sup.health()
    );
    assert_eq!(routine_groups(&pool, "sweep").await.len(), 1);
    assert_eq!(recorded().await, skips, "a skip after the resume");
    stop(sup).await;
}

/// PR 59 finding. After a tenant was deleted on one replica, every replica
/// went on running its routines for minutes: the registry row outlives the
/// erasure, and each replica held the erased keys in its own cache.
///
/// This replica booted with the tenant's keys cached. Another replica then
/// erases them. Until this one hears the deletion, it still lists the
/// tenant; when it does (`keys.forget`, which the members announcement
/// runs), the tenant is listed no more, so no schedule fires and no
/// listener drains in it.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_tenant_is_dropped_from_the_routines_once_the_deletion_is_heard() {
    const DB: &str = "ordo_rt_routine_deleted";
    const GONE: &str = "beta";
    let pool = deploy(
        DB,
        "routine sweep {
  trigger every 2s
  run($now: datetime):
    set orders(status == \"new\" and placed < $now) { status: \"seen\" }
}",
    )
    .await;
    use ordo_host::tenants;
    tenants::ensure_table(&pool).await.expect("registry");
    tenants::reserve(&pool, GONE, GONE, "operator:routines", 1, None)
        .await
        .expect("reserve");
    tenants::activate(&pool, GONE, 1).await.expect("activate");
    // The other replica, with its own cache of the same custody table.
    let other = ordo_crypto::LocalKeyProvider::from_master(
        master(),
        Box::new(ordo_exec::keystore::PgKeyStore::open(pg_cfg(DB)).expect("store")),
    );
    other
        .create_space(&ordo_crypto::SpaceId(GONE.into()))
        .expect("custody");

    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let t = rt.triggers.tenants.clone().expect("the program's tenants");
    let listed =
        |all: Vec<ordo_host::routines::Tenant>| all.into_iter().map(|x| x.id).collect::<Vec<_>>();
    assert!(listed(t.list_created(&rt.pool).await.expect("listed")).contains(&GONE.to_string()));

    other
        .destroy_space(&ordo_crypto::SpaceId(GONE.into()))
        .expect("erased on the other replica");
    // The deletion is announced; this replica forgets the keys it held.
    rt.keys.forget(&ordo_crypto::SpaceId(GONE.into()));
    let after = listed(t.list_created(&rt.pool).await.expect("listed"));
    assert!(
        !after.contains(&GONE.to_string()),
        "a deleted tenant is still listed for routines: {after:?}"
    );
    assert!(after.contains(&SPACE.to_string()), "{after:?}");
}

// ── many runs at once ────────────────────────────────────────────────────

/// Each run adds 1 row, so runs meet only where writes in a tenant do.
const COUNTS: &str = "routine count {
  trigger every 1h
  run:
    set counters { n: 0, d: 1 }
}";

/// A deployment whose pool has `size` connections, with only the runner and
/// its renewals at work, claiming `claim_rows` at a time.
async fn runner_on(
    db: &str,
    size: usize,
    claim_rows: u64,
) -> (
    runtime::Runtime,
    Arc<ordo_exec::lease::Leases>,
    ordo_host::supervisor::Supervisor,
) {
    let settings = ordo_host::trigger_runs::ClaimSettings {
        claim_rows,
        ..Default::default()
    };
    runner_with(db, size, settings).await
}

async fn runner_with(
    db: &str,
    size: usize,
    settings: ordo_host::trigger_runs::ClaimSettings,
) -> (
    runtime::Runtime,
    Arc<ordo_exec::lease::Leases>,
    ordo_host::supervisor::Supervisor,
) {
    use ordo_host::supervisor::{Plan, Supervisor};
    use ordo_host::trigger_runs::{TriggersRenew, TriggersRunner};
    let mut cfg = config(db);
    cfg.pg.size = size;
    let rt = runtime::assemble(cfg).await.expect("assembles");
    let leases = ordo_exec::lease::Leases::new(
        ordo_exec::triggers::RUNS,
        ordo_exec::lease::BootId::mint(),
        Duration::from_secs(settings.lease_secs),
    );
    let queue = Pool::connect_without_ddl(settings.queue_pool(&rt.pg))
        .await
        .expect("the queue's pool");
    let sup = Supervisor::start(
        rt.pool.clone(),
        rt.keys.clone(),
        rt.deployment.clone(),
        rt.metrics.clone(),
        rt.space.clone(),
        rt.pg.clone(),
        Plan {
            workers: vec![
                Arc::new(TriggersRunner::new(
                    rt.routines.clone(),
                    leases.clone(),
                    queue.clone(),
                    settings,
                )),
                Arc::new(TriggersRenew::new(leases.clone(), queue)),
            ],
            ..Plan::default()
        },
    )
    .await
    .expect("starts");
    (rt, leases, sup)
}

async fn enqueue_counts(pool: &Pool, n: usize) {
    enqueue_counts_in(pool, SPACE, n).await
}

async fn enqueue_counts_in(pool: &Pool, space: &str, n: usize) {
    pool.rows(&format!(
        "INSERT INTO \"$triggerruns\" (\"space\", \"run_key\", \"listener\", \"payload\") \
         SELECT '{space}', 'clock-' || i || ':count@v', 'routine:count', 'clock-' || i \
         FROM generate_series(1, {n}) AS i"
    ))
    .await
    .expect("enqueued");
}

/// How many times runs were put back because the deployment was busy.
fn spared(rt: &runtime::Runtime) -> u64 {
    counted(rt, "ordo_trigger_spared_total")
}

/// A metric's value, over its listeners.
fn counted(rt: &runtime::Runtime, metric: &str) -> u64 {
    rt.metrics
        .render_prometheus()
        .lines()
        .filter(|l| l.starts_with(&format!("{metric}{{")))
        .filter_map(|l| l.rsplit(' ').next()?.parse::<u64>().ok())
        .sum()
}

// ── a run commits once ───────────────────────────────────────────────────
//
// The one command group a run commits has the run's own correlation, so a
// second execution of the run is refused by the chain (`plan-run-proof.md`,
// option A).

/// Queue one run of the scheduled routine `routine`.
async fn enqueue(pool: &Pool, routine: &str, key: &str) {
    pool.rows(&format!(
        "INSERT INTO \"$triggerruns\" (\"space\", \"run_key\", \"listener\", \"payload\") \
         VALUES ('{SPACE}', '{key}', 'routine:{routine}', 'clock-1')"
    ))
    .await
    .expect("queued");
}

/// The run `key` of a scheduled routine, as a claim hands it over.
fn run_of(routine: &str, key: &str) -> ordo_exec::triggers::Run {
    ordo_exec::triggers::Run {
        space: ordo_commandlog::SpaceId(SPACE.into()),
        run_key: key.into(),
        listener: format!("routine:{routine}"),
        attempts: 1,
        batch: "clock-1".into(),
        ids: Vec::new(),
        events: Vec::new(),
    }
}

/// One execution of a run, outside any worker. `mail` as the deployment has it.
async fn execute(
    rt: &runtime::Runtime,
    run: &ordo_exec::triggers::Run,
    mail: bool,
) -> Result<ordo_host::routines::Ran, ordo_fault::Fail> {
    let runner = ordo_host::routines::RoutineRunner {
        spaces: rt.spaces.clone(),
        each_max: 500,
        mail,
        functions: Default::default(),
    };
    runner.run(run, &rt.pool, &|| 1_800_000_000, None).await
}

fn repeats_refused(rt: &runtime::Runtime) -> u64 {
    rt.metrics
        .render_prometheus()
        .lines()
        .filter(|l| l.starts_with("ordo_trigger_repeats_refused_total{"))
        .filter_map(|l| l.rsplit(' ').next()?.parse::<u64>().ok())
        .sum()
}

/// 1000 runs of a real routine against a pool of 4 connections, of which
/// the tenant may use 3. Each writes once. Many are refused a connection on
/// the way, and none is given up on for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_thousand_runs_on_a_small_pool_all_finish_and_none_is_given_up_on() {
    const DB: &str = "ordo_rt_routine_thousand";
    let pool = deploy(DB, COUNTS).await;
    // Slow enough that 1 claim's worth cannot all have a connection in time.
    pool.rows(
        "CREATE FUNCTION slow() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN PERFORM pg_sleep(0.03); RETURN NEW; END $$; \
         CREATE TRIGGER slow BEFORE INSERT ON \"counters\" \
         FOR EACH ROW EXECUTE FUNCTION slow()",
    )
    .await
    .unwrap();
    enqueue_counts(&pool, 1000).await;
    let started = std::time::Instant::now();
    let (rt, leases, sup) = runner_on(DB, 4, 256).await;
    let mut most = 0;
    let done = wait_until(Duration::from_secs(120), || {
        most = most.max(leases.waiting(Duration::from_secs(60)));
        async { column(&pool, "SELECT count(*) FROM \"$triggerruns\"").await == ["0"] }
    })
    .await;
    println!(
        "1000 routine runs on 4 connections: {:?}, {} spared, at most {most} waiting",
        started.elapsed(),
        spared(&rt)
    );
    assert!(done, "census: {}", sup.health());
    assert!(most <= 256, "{most} waited");
    assert_eq!(
        column(&pool, "SELECT count(*) FROM \"counters\"").await,
        ["1000"],
        "each took effect once"
    );
    assert_eq!(
        column(&pool, "SELECT count(*) FROM \"$deadletters\"").await,
        ["0"]
    );
    stop(Arc::new(sup)).await;
}

/// A run's write holds its connection for 200 ms. A page's does not.
const SLOW_COUNTS: &str = "CREATE FUNCTION slow() RETURNS trigger LANGUAGE plpgsql AS $$ \
     BEGIN IF NEW.\"n\" = 0 THEN PERFORM pg_sleep(0.2); END IF; RETURN NEW; END $$; \
     CREATE TRIGGER slow BEFORE INSERT ON \"counters\" \
     FOR EACH ROW EXECUTE FUNCTION slow()";

/// What became of the writes 1 tenant sent.
struct Writes {
    took: Vec<Duration>,
    sent: usize,
    /// By the first words of the refusal.
    refused: std::collections::BTreeMap<String, usize>,
}

impl Writes {
    fn of(made: Vec<(Duration, Option<String>)>) -> Writes {
        let mut w = Writes {
            took: Vec::new(),
            sent: made.len(),
            refused: Default::default(),
        };
        for (elapsed, refusal) in made {
            match refusal {
                None => w.took.push(elapsed),
                Some(why) => {
                    let word = why.split(':').next().unwrap_or_default().to_string();
                    *w.refused.entry(word).or_default() += 1
                }
            }
        }
        w.took.sort();
        w
    }

    fn at(&self, percent: usize) -> Duration {
        let at = self.took.len() * percent / 100;
        self.took.get(at).copied().unwrap_or(Duration::MAX)
    }
}

impl std::fmt::Display for Writes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "p50 {:?} p99 {:?}, of {} refused {:?}",
            self.at(50),
            self.at(99),
            self.sent,
            self.refused
        )
    }
}

/// What a page's write takes with nothing beside it. A measurement.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a load measurement, run in the perf tier"]
async fn a_page_s_write_alone() {
    const DB: &str = "ordo_rt_routine_alone";
    let _pool = deploy(DB, COUNTS).await;
    let mut cfg = config(DB);
    cfg.pg.size = 4;
    let rt = runtime::assemble(cfg).await.expect("assembles");
    for round in 0..4 {
        let mut made = Vec::new();
        for _ in 0..1000 {
            let sent = std::time::Instant::now();
            let wrote = write_in(&rt, SPACE).await;
            made.push((sent.elapsed(), wrote.err()));
        }
        println!("MEASURED alone, round {round}: {}", Writes::of(made));
    }
}

/// What a backlog of slow runs costs the writes people make in the same
/// tenant, and how fast short runs go. A measurement: it asserts that
/// everything finishes, and prints the rest.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a load measurement, run in the perf tier"]
async fn requests_beside_a_backlog_of_slow_runs() {
    const DB: &str = "ordo_rt_routine_beside";
    const RUNS: usize = 300;
    for (size, claim_rows, runs) in [
        (2, 256, 0),
        (4, 256, 0),
        (8, 256, 0),
        (2, 256, RUNS),
        (4, 256, RUNS),
        (8, 256, RUNS),
    ] {
        let pool = deploy(DB, COUNTS).await;
        add_twin(DB);
        pool.rows(SLOW_COUNTS).await.unwrap();
        let (rt, _, sup) = runner_on(DB, size, claim_rows).await;
        let rt = Arc::new(rt);
        enqueue_counts(&pool, runs).await;
        let started = std::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let emptied = tokio::spawn({
            let pool = pool.clone();
            async move {
                while column(&pool, "SELECT count(*) FROM \"$triggerruns\"").await != ["0"] {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                started.elapsed()
            }
        });
        // 1 write every 50 ms for 10 s, each on its own as requests are.
        // Beside each, the same write in another tenant of the database.
        let mut writes = tokio::task::JoinSet::new();
        let mut others = tokio::task::JoinSet::new();
        for _ in 0..200 {
            for (space, into) in [(SPACE, &mut writes), (TWIN, &mut others)] {
                let rt = rt.clone();
                into.spawn(async move {
                    let sent = std::time::Instant::now();
                    let wrote = write_in(&rt, space).await;
                    (sent.elapsed(), wrote.err())
                });
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let own = Writes::of(writes.join_all().await);
        let other = Writes::of(others.join_all().await);
        let done = tokio::time::timeout(Duration::from_secs(150), emptied).await;
        println!(
            "MEASURED pool {size} runs {runs}: the tenant's writes {own}; another tenant's {other}; \
             runs done in {:?}, {} spared",
            done.as_ref().map(|d| *d.as_ref().unwrap()),
            spared(&rt),
        );
        assert!(done.is_ok(), "census: {}", sup.health());
        assert_eq!(
            column(&pool, "SELECT count(*) FROM \"$deadletters\"").await,
            ["0"]
        );
        stop(Arc::new(sup)).await;
    }
    for size in [2, 4, 8] {
        let pool = deploy(DB, COUNTS).await;
        enqueue_counts(&pool, 2000).await;
        let started = std::time::Instant::now();
        let (rt, _, sup) = runner_on(DB, size, 256).await;
        let done = wait_until(Duration::from_secs(120), || async {
            column(&pool, "SELECT count(*) FROM \"$triggerruns\"").await == ["0"]
        })
        .await;
        println!(
            "MEASURED pool {size}: 2000 short routine runs in {:?}, {} spared",
            started.elapsed(),
            spared(&rt)
        );
        assert!(done, "census: {}", sup.health());
        stop(Arc::new(sup)).await;
    }
}

// ── beside other writes ──────────────────────────────────────────────────

/// A second tenant in the same database.
const TWIN: &str = "globex";

/// Make [`TWIN`] in `db`.
fn add_twin(db: &str) {
    ordo_crypto::LocalKeyProvider::from_master(
        master(),
        Box::new(ordo_exec::keystore::PgKeyStore::open(pg_cfg(db)).expect("store")),
    )
    .create_space(&ordo_crypto::SpaceId(TWIN.into()))
    .expect("custody");
}

/// One write in `space`, as the door makes it.
async fn write_in(rt: &runtime::Runtime, space: &str) -> Result<(), String> {
    write_op_in(rt, space, "addCounter($n: 1, $d: 1)").await
}

async fn write_op_in(rt: &runtime::Runtime, space: &str, op: &str) -> Result<(), String> {
    let bound = rt.spaces.resolve(space).await.map_err(|e| e.to_string())?;
    bound
        .view
        .exec
        .write_chained(
            bound.view.fixture.clone(),
            bound.log.clone(),
            op.into(),
            "mem_1".into(),
            None,
        )
        .await
        .map(drop)
        .map_err(|e| e.to_string())
}

/// A run whose write loses 5 tries to other writes of its tenant. On no try
/// does it hold up a write of another tenant in the same database, and one of
/// its own only on the last.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_keeps_losing_never_stops_another_tenant_s_writes() {
    const DB: &str = "ordo_rt_routine_loses";
    let pool = deploy(DB, COUNTS).await;
    add_twin(DB);
    let rt = Arc::new(runtime::assemble(config(DB)).await.expect("assembles"));
    write_in(&rt, TWIN).await.expect("the other tenant writes");
    let bound = rt.spaces.resolve(SPACE).await.expect("resolves");
    let f = bound.view.fixture.clone();
    let tries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (made, beside) = (tries.clone(), rt.clone());
    let wrote = bound
        .view
        .exec
        .platform_write_served(bound.log.clone(), None, None, move |db, log| {
            let out = f.run_write_on(db, log, "addCounter($n: 0, $d: 1)", Some("mem_1"))?;
            let last = made.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 5;
            tokio::runtime::Handle::current().block_on(async {
                for space in if last { &[TWIN][..] } else { &[TWIN, SPACE] } {
                    tokio::time::timeout(Duration::from_secs(20), write_in(&beside, space))
                        .await
                        .unwrap_or_else(|_| panic!("a write of {space} was held up"))
                        .unwrap();
                }
            });
            Ok(out)
        })
        .await;
    assert!(wrote.is_ok(), "{wrote:?}");
    assert_eq!(tries.load(std::sync::atomic::Ordering::SeqCst), 6);
    assert_eq!(
        column(&pool, "SELECT count(*) FROM \"counters\" WHERE \"n\" = 0").await,
        ["1"]
    );
}

/// A run loses its claim while its COMMIT is on the way. The commit lands and
/// the run does not know, so it is run again. The second execution is refused
/// by the log and the run is finished: a body that only appends has its
/// effect once.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_cut_during_its_commit_runs_again_and_writes_once() {
    const DB: &str = "ordo_rt_routine_commit_cut";
    let pool = deploy(DB, COUNTS).await;
    pool.rows(
        "CREATE FUNCTION slow_commit() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN PERFORM pg_sleep(4); RETURN NULL; END $$; \
         CREATE CONSTRAINT TRIGGER slow_commit AFTER INSERT ON \"counters\" \
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION slow_commit()",
    )
    .await
    .unwrap();
    enqueue_counts(&pool, 1).await;
    let (rt, leases, sup) = runner_on(DB, 4, 16).await;
    let committing = "SELECT count(*) FROM pg_stat_activity \
                      WHERE datname = current_database() AND query ILIKE 'COMMIT%' \
                      AND state = 'active'";
    let seen = wait_until(Duration::from_secs(20), || async {
        column(&pool, committing).await != ["0"]
    })
    .await;
    assert!(seen, "no commit was seen on the way");
    pool.rows(
        "UPDATE \"$triggerruns\" SET \"attempts\" = \"attempts\" + 1, \
         \"claim_attempt\" = \"attempts\" + 1, \"claimed_by\" = 'other', \
         \"next_attempt\" = extract(epoch from now())::bigint + 25",
    )
    .await
    .unwrap();
    leases.renew(&pool).await.unwrap();
    let count = "SELECT count(*) FROM \"counters\"";
    let landed = wait_until(Duration::from_secs(15), || async {
        column(&pool, count).await == ["1"]
    })
    .await;
    assert!(landed, "the commit on the way lands");
    assert_eq!(
        column(&pool, "SELECT \"claimed_by\" FROM \"$triggerruns\"").await,
        ["other"],
        "the run is not finished by a replica that lost it"
    );
    let again = wait_until(Duration::from_secs(60), || async {
        column(&pool, "SELECT count(*) FROM \"$triggerruns\"").await == ["0"]
    })
    .await;
    assert!(again, "census: {}", sup.health());
    assert_eq!(column(&pool, count).await, ["1"], "written once");
    assert_eq!(repeats_refused(&rt), 1);
    drop(rt);
    stop(Arc::new(sup)).await;
}

/// How many runs of `space` are queued.
async fn queued_in(pool: &Pool, space: &str) -> usize {
    let count = format!("SELECT count(*) FROM \"$triggerruns\" WHERE \"space\" = '{space}'");
    column(pool, &count).await[0].parse().unwrap()
}

/// A run waits for its tenant's turn to write for as long as the setting
/// says. Then it is put back with no attempt counted. A person's write in
/// the tenant never waits for the turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_whose_turn_does_not_come_is_put_back_and_a_request_never_waits_for_it() {
    const DB: &str = "ordo_rt_routine_turn";
    let pool = deploy(DB, COUNTS).await;
    let turn = ordo_exec::turn::write_turn(&pool, SPACE, Duration::from_secs(1))
        .await
        .expect("nobody has it");
    enqueue_counts(&pool, 1).await;
    let settings = ordo_host::trigger_runs::ClaimSettings {
        turn_wait_secs: 1,
        ..Default::default()
    };
    let (rt, leases, sup) = runner_with(DB, 4, settings).await;
    let passed_over = wait_until(Duration::from_secs(40), || async { spared(&rt) >= 6 }).await;
    assert!(passed_over, "census: {}", sup.health());
    write_in(&rt, SPACE).await.expect("a request goes on");
    assert_eq!(leases.waiting(Duration::from_secs(60)), 0);
    assert_eq!(queued_in(&pool, SPACE).await, 1);
    drop(turn);
    let ran = wait_until(Duration::from_secs(25), || async {
        queued_in(&pool, SPACE).await == 0
    })
    .await;
    assert!(ran, "census: {}", sup.health());
    let made = "SELECT count(*) FROM \"counters\" WHERE \"n\" = 0";
    assert_eq!(column(&pool, made).await, ["1"]);
    let dead = "SELECT count(*) FROM \"$deadletters\"";
    assert_eq!(column(&pool, dead).await, ["0"]);
    stop(Arc::new(sup)).await;
}

/// 1 tenant's runs stand in line. Another tenant's in the same database go
/// on, and the line does not fill this replica with claims.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_s_line_holds_up_no_other_tenant_and_stays_short() {
    const DB: &str = "ordo_rt_routine_lines";
    let pool = deploy(DB, COUNTS).await;
    add_twin(DB);
    let turn = ordo_exec::turn::write_turn(&pool, SPACE, Duration::from_secs(1))
        .await
        .expect("nobody has it");
    enqueue_counts(&pool, 400).await;
    enqueue_counts_in(&pool, TWIN, 100).await;
    let (rt, leases, sup) = runner_on(DB, 4, 64).await;
    let mut longest = 0;
    let went_on = wait_until(Duration::from_secs(25), || {
        longest = longest.max(leases.lines().get(SPACE).copied().unwrap_or_default());
        async { queued_in(&pool, TWIN).await == 0 }
    })
    .await;
    assert!(went_on, "census: {}", sup.health());
    assert_eq!(queued_in(&pool, SPACE).await, 400);
    assert!((1..=64).contains(&longest), "{longest} in line of 400");
    drop((turn, rt));
    stop(Arc::new(sup)).await;
}

/// Slow runs of a tenant whose pages are written 20 times a second, without
/// a pause. Each run's write overlaps several of those, so it loses to them
/// on every try but its last, which holds the tenant's other writes until it
/// commits. So a run ends with that try, however steady the pages are.
/// Postgres may still cancel it for what it read beside others (1 in 70 when
/// measured), and then it has another round. Allowed here: 1 more for each.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_run_beside_steady_writes_is_not_put_back_without_end() {
    const DB: &str = "ordo_rt_routine_steady";
    const RUNS: usize = 5;
    let pool = deploy(DB, COUNTS).await;
    add_twin(DB);
    pool.rows(SLOW_COUNTS).await.unwrap();
    // Long enough that the last in line is not put back on a slow machine.
    let settings = ordo_host::trigger_runs::ClaimSettings {
        turn_wait_secs: 60,
        ..Default::default()
    };
    let (rt, _, sup) = runner_with(DB, 8, settings).await;
    let rt = Arc::new(rt);
    let over = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let steady = |space: &'static str| {
        let (rt, over) = (rt.clone(), over.clone());
        tokio::spawn(async move {
            let mut writes = tokio::task::JoinSet::new();
            while !over.load(std::sync::atomic::Ordering::SeqCst) {
                let rt = rt.clone();
                writes.spawn(async move {
                    let sent = std::time::Instant::now();
                    let wrote = write_in(&rt, space).await;
                    (sent.elapsed(), wrote.err())
                });
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Writes::of(writes.join_all().await)
        })
    };
    let (own, other) = (steady(SPACE), steady(TWIN));
    tokio::time::sleep(Duration::from_millis(500)).await;
    enqueue_counts(&pool, RUNS).await;
    let started = std::time::Instant::now();
    let ended = wait_until(Duration::from_secs(30), || async {
        queued_in(&pool, SPACE).await == 0
    })
    .await;
    let took = started.elapsed();
    let left = queued_in(&pool, SPACE).await;
    over.store(true, std::sync::atomic::Ordering::SeqCst);
    let (own, other) = (own.await.unwrap(), other.await.unwrap());
    println!(
        "MEASURED steady: {left} of {RUNS} runs left after {took:?}, {} spared; the tenant's \
         writes {own}; another tenant's {other}",
        spared(&rt)
    );
    assert!(ended, "{left} of {RUNS} left; census: {}", sup.health());
    let made = "SELECT count(*) FROM \"counters\" WHERE \"n\" = 0";
    assert_eq!(column(&pool, made).await, [RUNS.to_string()]);
    assert!(spared(&rt) <= RUNS as u64, "{} put back", spared(&rt));
    assert!(own.refused.is_empty() && other.refused.is_empty());
    assert!(own.at(99) < Duration::from_secs(5), "{own}");
    drop(rt);
    stop(Arc::new(sup)).await;
}

/// The whole chain recomputes, as `ordo verify` recomputes it.
async fn chain_verifies(pool: &Pool) {
    let store =
        ordo_exec::commandlog::PgStore::new(pool.clone(), tokio::runtime::Handle::current());
    tokio::task::spawn_blocking(move || {
        ordo_commandlog::Store::verify(&store, &ordo_commandlog::SpaceId(SPACE.into()))
    })
    .await
    .unwrap()
    .expect("the chain verifies");
}

async fn drained(pool: &Pool) -> bool {
    wait_until(Duration::from_secs(20), || async {
        column(pool, "SELECT count(*) FROM \"$triggerruns\"").await == ["0"]
    })
    .await
}

/// A routine that only adds rows, which a second execution would add again.
const APPENDS: &str = "routine tick {
  trigger every 1h
  run:
    set counters { n: 1, d: 1 }
}";

const EACH: &str = "routine seeAll {
  trigger every 1h
  run($now: datetime):
    orders(status == \"new\" and placed < $now)[id]
    each ->
      set orders { id: id, status: \"seen\" }
}";

/// The settle of a run was lost after its write committed, so the run is
/// executed again. It writes nothing, is finished at once, and is no failed
/// attempt and no dead letter. The chain began with entries of the version
/// before, a routine's own `cg_` one among them, and still verifies.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_executed_twice_commits_once_and_both_executions_finish() {
    const DB: &str = "ordo_rt_proof_twice";
    let pool = deploy(DB, APPENDS).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    call(&rt, "addCounter($n: 7, $d: 7)").await;
    // What a routine's entry was before: a minted correlation.
    let bound = rt.spaces.resolve(SPACE).await.expect("resolves");
    let f = bound.view.fixture.clone();
    let old = move |db: &dyn ordo_write::write::WriteDb, log: &mut ordo_conformance::WriteLog| {
        log.act_as_woken(Actor::Routine("tick@old".into()));
        f.run_write_on(
            db,
            log,
            "addCounter($n: 8, $d: 8)",
            Some("routine:tick@old"),
        )
    };
    bound
        .view
        .exec
        .platform_write(bound.log.clone(), old)
        .await
        .expect("the old entry");

    let sup = rt.start_workers().await.expect("starts");
    for execution in 1..=2u64 {
        enqueue(&pool, "tick", "clock-9:tick@v").await;
        assert!(drained(&pool).await, "execution {execution} finishes");
        assert_eq!(repeats_refused(&rt), execution - 1);
    }
    let ticks = "SELECT count(*) FROM \"counters\" WHERE \"n\" = 1";
    assert_eq!(column(&pool, ticks).await, ["1"], "written once");
    let groups = routine_groups(&pool, "tick").await;
    assert_eq!(groups.len(), 2, "{groups:?}");
    assert!(groups[0].correlation.0.starts_with("cg_"));
    assert_eq!(
        groups[1].correlation,
        run_of("tick", "clock-9:tick@v").correlation().unwrap()
    );
    let dead = "SELECT count(*) FROM \"$deadletters\"";
    assert_eq!(column(&pool, dead).await, ["0"]);
    // The next run is another run.
    enqueue(&pool, "tick", "clock-10:tick@v").await;
    assert!(drained(&pool).await);
    assert_eq!(column(&pool, ticks).await, ["2"]);
    chain_verifies(&pool).await;
    stop(sup).await;
}

/// 2 executions of 1 run at the same moment, each held inside its body
/// until both are there. One commits. The other ends as finished whichever
/// way it met the first: at the append for a body that adds rows, at a row
/// both change for an `each`, which is then tried again.
#[tokio::test(flavor = "multi_thread")]
async fn two_simultaneous_executions_of_a_run_commit_once() {
    use ordo_host::routines::Ran;
    const DB: &str = "ordo_rt_proof_together";
    let pool = deploy(DB, &format!("{APPENDS}\n{EACH}")).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    for day in ["01", "02", "03"] {
        call(
            &rt,
            &format!("placeOrder($placed: \"2026-01-{day}T00:00:00Z\")"),
        )
        .await;
    }
    pool.rows(
        "CREATE FUNCTION slow() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN PERFORM pg_sleep(0.4); RETURN NEW; END $$",
    )
    .await
    .unwrap();
    for t in ["counters", "orders"] {
        pool.rows(&format!(
            "CREATE TRIGGER slow BEFORE INSERT OR UPDATE ON \"{t}\" \
             FOR EACH ROW EXECUTE FUNCTION slow()"
        ))
        .await
        .unwrap();
    }
    for (routine, commands) in [("tick", 1), ("seeAll", 3)] {
        for round in 0..5 {
            if routine == "seeAll" {
                pool.rows("UPDATE \"orders\" SET \"status\" = 'new'")
                    .await
                    .unwrap();
            }
            let run = run_of(routine, &format!("clock-{round}:{routine}@v"));
            let (a, b) = tokio::join!(execute(&rt, &run, false), execute(&rt, &run, false));
            let mut ended = [a.expect("settles as done"), b.expect("settles as done")];
            ended.sort_by_key(|r| *r == Ran::AlreadyCommitted);
            assert_eq!(ended[0], Ran::Ended, "{routine} {round}");
            // The one that lost the race is tried again. An `each` can then
            // find no row left to change, and that is no refused repeat.
            if routine == "tick" {
                assert_eq!(ended[1], Ran::AlreadyCommitted, "{round}");
            }
            let groups = routine_groups(&pool, routine).await;
            assert_eq!(groups.len(), round + 1, "{routine}");
            assert_eq!(Some(&groups[round].correlation), run.correlation().as_ref());
            assert_eq!(groups[round].commands.len(), commands);
        }
    }
    chain_verifies(&pool).await;
}

/// A replica freezes inside a body. Its lease ends, another replica runs
/// the run and finishes it, and then the first one wakes and goes on to its
/// commit. It commits nothing, and its settle matches nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_replica_that_wakes_after_its_lease_ended_commits_nothing() {
    use ordo_exec::lease::{BootId, Leases, Settle, Settled};
    use ordo_exec::triggers::{claim_runs, RUNS};
    use ordo_host::routines::Ran;
    const DB: &str = "ordo_rt_proof_frozen";
    let pool = deploy(DB, APPENDS).await;
    let rt = Arc::new(runtime::assemble(config(DB)).await.expect("assembles"));
    // The first body to write waits for a lock this test holds.
    pool.rows("CREATE SEQUENCE bodies").await.unwrap();
    pool.rows(
        "CREATE FUNCTION hold_first() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN IF nextval('bodies') = 1 THEN PERFORM pg_advisory_xact_lock(4242); END IF; \
         RETURN NEW; END $$",
    )
    .await
    .unwrap();
    pool.rows(
        "CREATE TRIGGER hold_first BEFORE INSERT ON \"counters\" \
         FOR EACH ROW EXECUTE FUNCTION hold_first()",
    )
    .await
    .unwrap();
    let ice = pool.begin().await.unwrap();
    ice.rows("SELECT pg_advisory_xact_lock(4242)")
        .await
        .unwrap();

    enqueue(&pool, "tick", "clock-9:tick@v").await;
    let first = Leases::new(RUNS, BootId::mint(), Duration::from_secs(1));
    let (run, lease) = claim_runs(&first, &pool, 1, &[]).await.unwrap().remove(0);
    let begun = lease.mark().begin(&pool).await.unwrap();
    assert_eq!(begun, Settled::Done);
    let frozen = tokio::spawn({
        let rt = rt.clone();
        async move { execute(&rt, &run, false).await }
    });
    let inside = wait_until(Duration::from_secs(10), || async {
        column(&pool, "SELECT \"is_called\"::text FROM bodies").await == ["true"]
    })
    .await;
    assert!(inside, "the first body never wrote");

    let second = Leases::new(RUNS, BootId::mint(), Duration::from_secs(60));
    let mut taken = Vec::new();
    for _ in 0..50 {
        taken = claim_runs(&second, &pool, 1, &[]).await.unwrap();
        if !taken.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let (run, theirs) = taken.pop().expect("the lease ended");
    assert_eq!(run.attempts, 2);
    assert_eq!(execute(&rt, &run, false).await.unwrap(), Ran::Ended);
    let landed = theirs.settle(&pool, &Settle::Finish).await.unwrap();
    assert_eq!(landed, Settled::Done);

    ice.commit().await.unwrap();
    assert_eq!(frozen.await.unwrap().unwrap(), Ran::AlreadyCommitted);
    let late = lease.settle(&pool, &Settle::Finish).await.unwrap();
    assert_eq!(late, Settled::Lost);
    assert_eq!(
        column(&pool, "SELECT count(*) FROM \"counters\"").await,
        ["1"]
    );
    assert_eq!(routine_groups(&pool, "tick").await.len(), 1);
}

/// A second execution can fail before it reaches the append, on what the
/// first one wrote. It is finished too, and not tried 5 times and
/// dead-lettered. A run that never committed still fails.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeat_that_fails_on_the_first_execution_s_rows_is_finished() {
    use ordo_host::routines::Ran;
    const DB: &str = "ordo_rt_proof_fails_early";
    let pool = deploy(DB, APPENDS).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    pool.rows("CREATE UNIQUE INDEX one_n ON \"counters\" (\"n\")")
        .await
        .unwrap();
    let run = run_of("tick", "clock-1:tick@v");
    assert_eq!(execute(&rt, &run, false).await.unwrap(), Ran::Ended);
    assert_eq!(
        execute(&rt, &run, false).await.unwrap(),
        Ran::AlreadyCommitted
    );
    execute(&rt, &run_of("tick", "clock-2:tick@v"), false)
        .await
        .expect_err("a run with nothing in the chain keeps its failure");
}

/// A replica of the version before opens batches named by the second, so 2
/// batches of 1 second have 1 run key when the first has finished before the
/// second is queued. During a rollout this version may execute both. The
/// second one's changes are its own, and it runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_an_older_version_gave_to_2_runs_runs_both() {
    const DB: &str = "ordo_rt_proof_old_key";
    let pool = deploy(DB, APPENDS).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let sup = rt.start_workers().await.expect("starts");
    for _ in 0..2 {
        enqueue(
            &pool,
            "tick",
            "b-tick:shop.orders.created-1766700000:tick@v",
        )
        .await;
        assert!(drained(&pool).await);
    }
    assert_eq!(
        column(&pool, "SELECT count(*) FROM \"counters\"").await,
        ["2"],
        "the second run's change was dropped"
    );
    let groups = routine_groups(&pool, "tick").await;
    assert_eq!(groups.len(), 2);
    assert!(groups.iter().all(|g| g.correlation.0.starts_with("cg_")));
    assert_eq!(repeats_refused(&rt), 0);
    stop(sup).await;
}

/// A run with nothing to change writes no entry however often it runs, and
/// no execution of it counts as refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_changes_nothing_leaves_no_entry() {
    const DB: &str = "ordo_rt_proof_nothing";
    let pool = deploy(DB, EACH).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let sup = rt.start_workers().await.expect("starts");
    for _ in 0..2 {
        enqueue(&pool, "seeAll", "clock-9:seeAll@v").await;
        assert!(drained(&pool).await);
    }
    assert!(routine_groups(&pool, "seeAll").await.is_empty());
    assert_eq!(repeats_refused(&rt), 0);
    stop(sup).await;
}

/// A `coalesce` routine: each run's entry is found from its own key, and
/// every change is reached.
#[tokio::test(flavor = "multi_thread")]
async fn a_coalesced_run_s_entry_carries_its_run_s_correlation() {
    const DB: &str = "ordo_rt_proof_coalesce";
    let pool = deploy(
        DB,
        "routine reviewNew {
  trigger when shop.orders.created coalesce
  run:
    set orders(reviewed == false) { reviewed: true }
}",
    )
    .await;
    // The run rows go when they finish, so their keys are kept aside.
    pool.rows("CREATE TABLE ran (run_key text)").await.unwrap();
    pool.rows(
        "CREATE FUNCTION keep() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN INSERT INTO ran VALUES (NEW.run_key); RETURN NEW; END $$",
    )
    .await
    .unwrap();
    pool.rows(
        "CREATE TRIGGER keep AFTER INSERT ON \"$triggerruns\" \
         FOR EACH ROW EXECUTE FUNCTION keep()",
    )
    .await
    .unwrap();
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let sup = rt.start_workers().await.expect("starts");
    for day in 1..=6 {
        call(
            &rt,
            &format!("placeOrder($placed: \"2026-01-0{day}T00:00:00Z\")"),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    let all = wait_until(Duration::from_secs(20), || async {
        column(&pool, "SELECT count(*) FROM \"orders\" WHERE \"reviewed\"").await == ["6"]
    })
    .await;
    assert!(all, "a change was lost; census: {}", sup.health());
    assert!(drained(&pool).await);
    let mut from_keys: Vec<String> = column(&pool, "SELECT run_key FROM ran")
        .await
        .iter()
        .map(|k| run_of("reviewNew", k).correlation().unwrap().0)
        .collect();
    let mut in_chain: Vec<String> = routine_groups(&pool, "reviewNew")
        .await
        .into_iter()
        .map(|g| g.correlation.0)
        .collect();
    from_keys.sort();
    in_chain.sort();
    assert!(!in_chain.is_empty());
    assert_eq!(from_keys, in_chain);
    stop(sup).await;
}

/// A program whose routine tells the admins of a note, with 1 note and 1
/// admin who has an address. `host` is where the runtime dials Postgres.
async fn reminders(db: &str, host: Option<String>) -> (Pool, runtime::Runtime) {
    let pool = deploy(
        db,
        "entity notes {
  title: text
  told:  int
  acl (read, write, admin)
}

op addNote($title: text) =
  set notes { title: $title, told: 0 }

routine remind {
  trigger every 1h
  notify admin \"A reminder is due\"
  run($now: datetime):
    set notes(title == \"a\") { told: told + 1 }
}",
    )
    .await;
    let mut cfg = config(db);
    if let Some(host) = host {
        cfg.pg.host = host;
    }
    let rt = runtime::assemble(cfg).await.expect("assembles");
    ordo_host::principal_directory::ensure_table(&pool)
        .await
        .expect("directory");
    ordo_host::contact_email::ensure_table(&pool)
        .await
        .expect("contact");
    ordo_host::mail::ensure_table(&pool).await.expect("outbox");
    for row in [
        r#"INSERT INTO "$principal" ("id", "kind", "display", "created_at")
           VALUES ('p_ada', 'person', 'Ada', 1)"#,
        r#"INSERT INTO "$authenticator" ("authenticator", "principal", "linked_at")
           VALUES ('email:ada@example.com', 'p_ada', 1)"#,
        r#"INSERT INTO "members" ("$space", "id", "rev", "principal", "displayName", "kind",
             "memberCount", "status", "joined")
           VALUES ('acme', 'mem_1', 1, 'p_ada', 'Ada', 'principal', 0, 'active', now())"#,
    ] {
        pool.rows(row).await.expect("a person with an address");
    }
    call(&rt, "addNote($title: \"a\")").await;
    pool.rows(
        "INSERT INTO \"notesAccess\" (\"$space\", \"id\", \"rev\", \"note\", \"member\", \"level\") \
         SELECT 'acme', 'acc_1', 1, \"id\", 'mem_1', 'admin' FROM \"notes\"",
    )
    .await
    .expect("she is an admin of it");
    (pool, rt)
}

const NOTICES: &str = "SELECT count(*) FROM \"$mailoutbox\" WHERE \"kind\" = 'routine.notice'";

/// `notify`: the execution that commits queues the mail, and the refused
/// one queues none.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_repeat_sends_no_notice() {
    use ordo_host::routines::Ran;
    let (pool, rt) = reminders("ordo_rt_proof_notify", None).await;
    let run = run_of("remind", "clock-1:remind@v");
    assert_eq!(execute(&rt, &run, true).await.unwrap(), Ran::Ended);
    assert_eq!(column(&pool, NOTICES).await, ["1"]);
    assert_eq!(
        execute(&rt, &run, true).await.unwrap(),
        Ran::AlreadyCommitted
    );
    assert_eq!(column(&pool, NOTICES).await, ["1"], "told once");
    // The same write in a run of its own tells her again.
    let next = run_of("remind", "clock-2:remind@v");
    assert_eq!(execute(&rt, &next, true).await.unwrap(), Ran::Ended);
    assert_eq!(column(&pool, NOTICES).await, ["2"]);
}

/// A way to Postgres that can lose the answer to a commit. Once armed, the
/// next connection that wrote the command log has its COMMIT passed on, and
/// is cut when the server has answered it.
struct Cut {
    dir: std::path::PathBuf,
    armed: Arc<std::sync::atomic::AtomicBool>,
}

impl Cut {
    async fn open(name: &str) -> Cut {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
        trait Wire: AsyncRead + AsyncWrite + Unpin + Send {}
        impl<T: AsyncRead + AsyncWrite + Unpin + Send> Wire for T {}
        // Short: a socket's path has about 100 bytes.
        let dir = std::path::PathBuf::from(format!("/tmp/ordo-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let env = PoolConfig::from_env();
        let socket = format!(".s.PGSQL.{}", env.port);
        let _ = std::fs::remove_file(dir.join(&socket));
        let listener = tokio::net::UnixListener::bind(dir.join(&socket)).unwrap();
        let armed = Arc::new(AtomicBool::new(false));
        let cut = armed.clone();
        tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                let (cut, host, port, socket) =
                    (cut.clone(), env.host.clone(), env.port, socket.clone());
                tokio::spawn(async move {
                    let mut server: Box<dyn Wire> = if host.starts_with('/') {
                        let at = std::path::Path::new(&host).join(socket);
                        Box::new(tokio::net::UnixStream::connect(at).await.unwrap())
                    } else {
                        Box::new(tokio::net::TcpStream::connect((host, port)).await.unwrap())
                    };
                    let has =
                        |b: &[u8], what: &str| b.windows(what.len()).any(|w| w == what.as_bytes());
                    let (mut up, mut down) = (vec![0u8; 65536], vec![0u8; 65536]);
                    let mut logged = false;
                    loop {
                        tokio::select! {
                            n = client.read(&mut up) => {
                                let Ok(n @ 1..) = n else { return };
                                logged |= has(&up[..n], "INSERT INTO \"$commandlog\"");
                                server.write_all(&up[..n]).await.unwrap();
                                if logged
                                    && has(&up[..n], "COMMIT")
                                    && cut.swap(false, Ordering::SeqCst)
                                {
                                    let _ = server.read(&mut down).await;
                                    return;
                                }
                            }
                            n = server.read(&mut down) => {
                                let Ok(n @ 1..) = n else { return };
                                if client.write_all(&down[..n]).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
            }
        });
        Cut { dir, armed }
    }
}

impl Drop for Cut {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The commit of a run's only execution lands and its answer is lost. The
/// entry in the log is that execution's own, so it is no second execution,
/// and its people are told.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_whose_commit_s_answer_is_lost_still_sends_its_notice() {
    use ordo_host::routines::Ran;
    use std::sync::atomic::Ordering;
    let way = Cut::open("cut").await;
    let host = way.dir.to_string_lossy().into_owned();
    let (pool, rt) = reminders("ordo_rt_proof_commit_lost", Some(host)).await;
    let run = run_of("remind", "clock-1:remind@v");
    way.armed.store(true, Ordering::SeqCst);
    let ran = execute(&rt, &run, true).await.unwrap();
    assert!(!way.armed.load(Ordering::SeqCst), "no commit was cut");
    assert_eq!(ran, Ran::Ended);
    assert_eq!(routine_groups(&pool, "remind").await.len(), 1);
    assert_eq!(column(&pool, NOTICES).await, ["1"], "nobody was told");
    // Run again, it is a second execution.
    assert_eq!(
        execute(&rt, &run, true).await.unwrap(),
        Ran::AlreadyCommitted
    );
    assert_eq!(column(&pool, NOTICES).await, ["1"]);
}

/// The replica of the last attempt committed and stopped. The claim after
/// it finishes the run. One that never committed is dead-lettered as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_committed_run_with_no_attempt_left_is_not_dead_lettered() {
    const DB: &str = "ordo_rt_proof_last_attempt";
    let pool = deploy(DB, APPENDS).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let (did, never) = ("clock-1:tick@v", "clock-2:tick@v");
    execute(&rt, &run_of("tick", did), false).await.unwrap();
    for key in [did, never] {
        enqueue(&pool, "tick", key).await;
    }
    pool.rows(&format!(
        "UPDATE \"$triggerruns\" SET \"attempts\" = {}",
        ordo_exec::triggers::MAX_ATTEMPTS
    ))
    .await
    .unwrap();
    let sup = rt.start_workers().await.expect("starts");
    assert!(drained(&pool).await);
    assert_eq!(
        column(&pool, "SELECT \"run_key\" FROM \"$deadletters\"").await,
        [never]
    );
    stop(sup).await;
}

/// After an image rollback, a run's own entry can be one a newer Ordo wrote.
/// Its correlation says the run committed: it is not dead-lettered, not
/// executed into a second write, and not recorded as skipped.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_whose_entry_a_newer_ordo_wrote_has_committed() {
    use ordo_host::routines::{skips, Ran};
    const DB: &str = "ordo_rt_proof_newer";
    let pool = deploy(DB, APPENDS).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    ordo_host::routines::ensure_tables(&pool)
        .await
        .expect("the skip table");
    let run = run_of("tick", "clock-1:tick@v");
    execute(&rt, &run, false).await.unwrap();
    let store =
        ordo_exec::commandlog::PgStore::new(pool.clone(), tokio::runtime::Handle::current());
    let last = store.try_end(&run.space).await.unwrap() - 1;
    pool.rows(&ordo_conformance::newer_entry_sql(
        "$commandlog",
        SPACE,
        last,
    ))
    .await
    .unwrap();
    assert_eq!(
        execute(&rt, &run, false).await.unwrap(),
        Ran::AlreadyCommitted
    );
    enqueue(&pool, "tick", &run.run_key).await;
    pool.rows(&format!(
        "UPDATE \"$triggerruns\" SET \"attempts\" = {}",
        ordo_exec::triggers::MAX_ATTEMPTS
    ))
    .await
    .unwrap();
    let sup = rt.start_workers().await.expect("starts");
    assert!(drained(&pool).await);
    stop(sup).await;
    pause_tenant(&pool, &rt, 3).await;
    assert_eq!(
        execute(&rt, &run, false).await.unwrap(),
        Ran::AlreadyCommitted
    );
    for table in ["$deadletters", "$routineskips"] {
        let n = column(&pool, &format!("SELECT count(*) FROM \"{table}\"")).await;
        assert_eq!(n, ["0"], "{table}");
    }
    assert!(skips(&pool, SPACE).await.unwrap().is_empty());
    let rows = "SELECT count(*) FROM \"counters\"";
    assert_eq!(column(&pool, rows).await, ["1"]);
}

/// A run committed, its settle was lost, and its tenant was paused before it
/// came due again. It did its work, so no skip is recorded for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_committed_run_is_not_recorded_as_skipped() {
    use ordo_host::routines::{skips, Ran};
    const DB: &str = "ordo_rt_proof_paused";
    let pool = deploy(DB, APPENDS).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let run = run_of("tick", "clock-1:tick@v");
    assert_eq!(execute(&rt, &run, false).await.unwrap(), Ran::Ended);
    ordo_host::routines::ensure_tables(&pool)
        .await
        .expect("the skip table");
    pause_tenant(&pool, &rt, 3).await;
    assert_eq!(
        execute(&rt, &run, false).await.unwrap(),
        Ran::AlreadyCommitted
    );
    // The same for a routine this version no longer declares.
    let gone = ordo_exec::triggers::Run {
        listener: "routine:gone".into(),
        ..run
    };
    assert_eq!(
        execute(&rt, &gone, false).await.unwrap(),
        Ran::AlreadyCommitted
    );
    assert_eq!(skips(&pool, SPACE).await.unwrap().len(), 0);
    let other = run_of("tick", "clock-2:tick@v");
    assert_eq!(execute(&rt, &other, false).await.unwrap(), Ran::Ended);
    let skipped = skips(&pool, SPACE).await.unwrap();
    assert_eq!(skipped.len(), 1, "{skipped:?}");
    assert_eq!(skipped[0].run_key, "clock-2:tick@v");
}

/// A run's write is reverted, and then the run is executed again. The entry
/// is still in the log, so the repeat is refused and the revert stands.
#[tokio::test(flavor = "multi_thread")]
async fn a_reverted_run_executed_again_stays_reverted() {
    use ordo_host::routines::Ran;
    const DB: &str = "ordo_rt_proof_reverted";
    let pool = deploy(DB, APPENDS).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let run = run_of("tick", "clock-1:tick@v");
    assert_eq!(execute(&rt, &run, false).await.unwrap(), Ran::Ended);
    let rows = "SELECT count(*) FROM \"counters\"";
    assert_eq!(column(&pool, rows).await, ["1"]);
    ordo_exec::undo::revert(
        &pool,
        &rt.deployment.current().fixture.schema,
        Some(rt.keys.as_ref()),
        None,
        None,
        &run.space,
        &run.correlation().unwrap(),
        "mem_1",
        ordo_commandlog::Timestamp(1_800_000_001),
    )
    .await
    .expect("reverted");
    assert_eq!(column(&pool, rows).await, ["0"]);
    assert_eq!(
        execute(&rt, &run, false).await.unwrap(),
        Ran::AlreadyCommitted
    );
    assert_eq!(
        column(&pool, rows).await,
        ["0"],
        "the repeat undid a revert"
    );
    chain_verifies(&pool).await;
}

/// A run commits under one version, and is executed again after a redeploy
/// changed its routine. The key is the run's, so the new body is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_key_holds_across_a_redeploy() {
    use ordo_host::routines::Ran;
    const DB: &str = "ordo_rt_proof_redeploy";
    let pool = deploy(DB, APPENDS).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let v1 = rt.deployment.current().version.clone();
    let run = run_of("tick", &format!("clock-1:tick@{v1}"));
    assert_eq!(execute(&rt, &run, false).await.unwrap(), Ran::Ended);

    let v2 = activate_next(&pool, &APPENDS.replace("n: 1, d: 1", "n: 2, d: 2")).await;
    switch_to(&rt, &v2).await;
    assert_eq!(rt.deployment.current().version, v2);
    assert_eq!(
        execute(&rt, &run, false).await.unwrap(),
        Ran::AlreadyCommitted
    );
    let wrote = "SELECT \"n\"::text FROM \"counters\" ORDER BY \"n\"";
    assert_eq!(column(&pool, wrote).await, ["1"]);
    // A run the new version queues has a key of its own.
    let next = run_of("tick", &format!("clock-1:tick@{v2}"));
    assert_eq!(execute(&rt, &next, false).await.unwrap(), Ran::Ended);
    assert_eq!(column(&pool, wrote).await, ["1", "2"]);
}

/// `$fnruns` made by an older version gains the columns that tie a
/// function's attempts to 1 run. A row from before has neither.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_function_run_table_gains_its_run_key_and_attempt() {
    const DB: &str = "ordo_rt_proof_fnruns";
    let pool = deploy(DB, APPENDS).await;
    let ensure = || ordo_host::functions::ensure_tables(&pool);
    ensure().await.expect("made");
    pool.rows(
        "ALTER TABLE \"$fnruns\" DROP COLUMN \"run_key\", DROP COLUMN \"attempt\"; \
         INSERT INTO \"$fnruns\" (\"function\", \"version\", \"space\", \"wake\", \"principal\", \
           \"started_at\", \"wall_ms\", \"cpu_ms\", \"peak_memory\", \"fetches\", \"hosts\", \
           \"bytes_out\", \"bytes_in\", \"outcome\", \"message\", \"logs\") \
         VALUES ('f', 'v', 'acme', 'call', 'p', 1, 1, 1, 1, 0, '', 0, 0, 'ok', '', '[]')",
    )
    .await
    .expect("as an older version left it");
    ensure().await.expect("added");
    ensure().await.expect("a second boot changes nothing");
    let seen = "SELECT coalesce(\"run_key\", '-') || ':' || coalesce(\"attempt\"::text, '-') \
                FROM \"$fnruns\"";
    assert_eq!(column(&pool, seen).await, ["-:-"]);
}

// ── the turn and the tenant's gate ───────────────────────────────────────

/// A run's insert (`n` 0) holds its transaction open for `secs`.
fn slow_for(secs: f64) -> String {
    SLOW_COUNTS.replace("pg_sleep(0.2)", &format!("pg_sleep({secs})"))
}

const SOON: Duration = Duration::from_millis(20);

/// 1 person who writes `op` again and again in `space`, each write once the
/// last has ended and `every` has passed, until `over`.
fn person(
    rt: &Arc<runtime::Runtime>,
    space: &'static str,
    op: &str,
    every: Duration,
    over: &Arc<std::sync::atomic::AtomicBool>,
) -> tokio::task::JoinHandle<Writes> {
    let (rt, op, over) = (rt.clone(), op.to_string(), over.clone());
    tokio::spawn(async move {
        let mut made = Vec::new();
        while !over.load(std::sync::atomic::Ordering::SeqCst) {
            let sent = std::time::Instant::now();
            let wrote = write_op_in(&rt, space, &op).await;
            made.push((sent.elapsed(), wrote.err()));
            tokio::time::sleep(every).await;
        }
        Writes::of(made)
    })
}

async fn count_of(pool: &Pool, what: &str) -> usize {
    let sql = format!("SELECT count(*) FROM {what}");
    column(pool, &sql).await[0].parse().unwrap()
}

/// A run that works for 1.5 s and then changes the row people change. A page
/// that has the row and waits for the run, while the run comes to the row, is
/// a deadlock, and past 1 s Postgres ends the run and not the page. On its
/// last try no page is in the way, whatever row it holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_s_last_try_beside_pages_on_the_same_row_commits() {
    const DB: &str = "ordo_rt_turn_same_row";
    let changes = "op changeShared($d: int) =
  set counters(n == 5) { d: $d }";
    let _pool = deploy(DB, changes).await;
    let mut cfg = config(DB);
    cfg.pg.size = 8;
    let rt = Arc::new(runtime::assemble(cfg).await.expect("assembles"));
    write_op_in(&rt, SPACE, "addCounter($n: 5, $d: 1)")
        .await
        .unwrap();
    let over = Arc::default();
    let people = [1, 2, 3].map(|_| person(&rt, SPACE, "changeShared($d: 2)", SOON, &over));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let tries = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let made = tries.clone();
    let bound = rt.spaces.resolve(SPACE).await.expect("resolves");
    let turn = ordo_exec::turn::write_turn(&bound.view.exec.pool, SPACE, SOON).await;
    let f = bound.view.fixture.clone();
    let wrote = bound
        .view
        .exec
        .platform_write_served(
            bound.log.clone(),
            None,
            Some(turn.expect("nobody has it")),
            move |db, log| {
                made.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                db.rows("SELECT pg_sleep(1.5)")?;
                f.run_write_on(db, log, "changeShared($d: 9)", Some("mem_1"))
            },
        )
        .await;
    over.store(true, std::sync::atomic::Ordering::SeqCst);
    for p in people {
        let page = p.await.unwrap();
        println!("MEASURED same row: a person {page}");
        assert!(page.refused.is_empty(), "{page}");
    }
    let tries = tries.load(std::sync::atomic::Ordering::SeqCst);
    println!("MEASURED same row: {tries} tries");
    assert!(wrote.is_ok(), "{:?}", wrote.err());
    assert_eq!(tries, rt.pool.write_attempts(), "it lost until its last");
}

/// 6 people change 1 row all the time beside a run of 8 s that has first made
/// `run_writes`, with `also` 1 more person beside them. Nobody is refused, and
/// each write is in the log once.
async fn pages_beside_a_slow_run(db: &str, run_writes: Option<&str>, also: Option<&str>) {
    let changes = "op changeShared($d: int) =
  set counters(n == 5) { d: $d }
op changeOther($d: int) =
  set counters(n == 6) { d: $d }";
    let pool = deploy(db, changes).await;
    let mut cfg = config(db);
    cfg.pg.size = 10;
    let rt = Arc::new(runtime::assemble(cfg).await.expect("assembles"));
    for op in ["addCounter($n: 5, $d: 1)", "addCounter($n: 6, $d: 1)"] {
        write_op_in(&rt, SPACE, op).await.unwrap();
    }
    let logged = format!("\"$commandlog\" WHERE \"space\" = '{SPACE}'");
    let before = count_of(&pool, &logged).await;
    let has_written = Arc::new(tokio::sync::Notify::new());
    let bound = rt.spaces.resolve(SPACE).await.expect("resolves");
    let (f, wrote) = (bound.view.fixture.clone(), has_written.clone());
    let writes = run_writes.map(String::from);
    let run = tokio::spawn(async move {
        let log = bound.log.clone();
        let exec = &bound.view.exec;
        exec.platform_write_served(log, None, None, move |db, log| {
            if let Some(op) = &writes {
                f.run_write_on(db, log, op, Some("mem_1"))?;
            }
            wrote.notify_one();
            db.rows("SELECT pg_sleep(8)")?;
            Err("the run ends here and writes nothing".to_string().into())
        })
        .await
        .map(drop)
        .map_err(|e| e.to_string())
    });
    has_written.notified().await;
    let over = Arc::default();
    let often = Duration::from_millis(1);
    let mut people = Vec::new();
    if let Some(op) = also {
        people.push(person(&rt, SPACE, op, often, &over));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    people.extend([0; 6].map(|_| person(&rt, SPACE, "changeShared($d: 2)", often, &over)));
    let ended = run.await.unwrap();
    assert!(ended.is_err_and(|why| why.contains("the run ends here")));
    over.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut landed = 0;
    let mut pages = Vec::new();
    for p in people {
        pages.push(p.await.unwrap());
    }
    for page in &pages {
        println!("MEASURED 1 row beside a slow run: a person {page}");
        landed += page.took.len();
    }
    for page in &pages {
        assert!(page.refused.is_empty(), "{page}");
    }
    assert_eq!(count_of(&pool, &logged).await - before, landed);
}

/// People who change 1 row lose to each other, and beside the run none can
/// have the tenant's gate for itself. Each still goes ahead of the others
/// before its tries are used up.
#[tokio::test(flavor = "multi_thread")]
async fn pages_on_1_row_beside_a_slow_run_are_all_written() {
    pages_beside_a_slow_run("ordo_rt_pages_slow_run", None, None).await;
}

/// And while 1 more person waits for a row the run has changed. That page is
/// not in the way of the ones that want to go ahead.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_that_waits_for_a_run_s_row_is_in_nobody_s_way() {
    let other = "changeOther($d: 7)";
    pages_beside_a_slow_run("ordo_rt_pages_run_s_row", Some(other), Some(other)).await;
}

/// A request whose body takes 2.5 s, where one may be in the way of others for
/// 1 s: on its first try, when it has the gate for itself, and when it is
/// ahead of the other requests beside a run. Each time it is made again out of
/// their way, takes as long as it does, and is in the log once.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_request_gets_out_of_the_way_and_is_written_once() {
    use ordo_write::write::WriteDb as _;
    const NAME: &str = "a_slow_request_gets_out_of_the_way_and_is_written_once";
    if !with_set(NAME, &[("ORDO_WRITE_ALONE_MAX_SECS", "1")]) {
        return;
    }
    const DB: &str = "ordo_rt_slow_request";
    let pool = deploy(DB, COUNTS).await;
    let mut cfg = config(DB);
    cfg.pg.size = 8;
    let rt = runtime::assemble(cfg).await.expect("assembles");
    let bound = rt.spaces.resolve(SPACE).await.expect("resolves");
    // What this try has in hand that another request may want.
    let has = |ns: i32, mode: &str| {
        format!(
            "EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND granted \
             AND pid = pg_backend_pid() AND classid::bigint = {ns} AND mode = '{mode}')"
        )
    };
    use ordo_exec::turn::{GATE_LOCK_NS, REQUESTS_LOCK_NS};
    let how = format!(
        "SELECT CASE WHEN {} THEN 'gate' WHEN {} THEN 'ahead' WHEN {} THEN 'shares' \
         ELSE 'gives way' END",
        has(GATE_LOCK_NS, "ExclusiveLock"),
        has(REQUESTS_LOCK_NS, "ExclusiveLock"),
        has(REQUESTS_LOCK_NS, "ShareLock"),
    );
    for (n, loses, beside_a_run, tries) in [
        (1, 0, false, &["shares", "gives way"][..]),
        (2, 2, false, &["shares", "shares", "gate", "gives way"]),
        (3, 2, true, &["shares", "shares", "ahead", "gives way"]),
    ] {
        let run = rt.pool.begin().await.unwrap();
        if beside_a_run {
            run.rows(&shares_the_gate()).await.unwrap();
        }
        let made = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (f, how, seen) = (bound.view.fixture.clone(), how.clone(), made.clone());
        let log = ordo_conformance::WriteLog::serving(format!("slow{n}_"), Arc::new(|| 1));
        let log = Arc::new(std::sync::Mutex::new(log));
        let exec = &bound.view.exec;
        let wrote = exec.import_batch(log, None, format!("slow-{n}"), move |db, log| {
            let now = db.rows(&how)?[0][0].clone().unwrap_or_default();
            let tried = {
                let mut seen = seen.lock().unwrap();
                seen.push(now);
                seen.len()
            };
            if tried <= loses {
                db.rows("DO $$ BEGIN RAISE EXCEPTION 'lost' USING ERRCODE = '40001'; END $$")?;
            }
            let wrote = f.run_write_on(
                db,
                log,
                &format!("addCounter($n: {n}, $d: 1)"),
                Some("mem_1"),
            )?;
            db.rows("SELECT pg_sleep(2.5)")?;
            Ok(wrote)
        });
        wrote.await.unwrap_or_else(|e| panic!("{n}: {e}"));
        run.rollback().await.unwrap();
        assert_eq!(*made.lock().unwrap(), tries, "{n}");
        let logged = format!("\"$commandlog\" WHERE \"correlation\" = 'slow-{n}'");
        assert_eq!(count_of(&pool, &logged).await, 1, "{n}");
        let rows = format!("\"counters\" WHERE \"n\" = {n}");
        assert_eq!(count_of(&pool, &rows).await, 1, "{n}");
    }
}

/// What a run's write has in hand from its first statement.
fn shares_the_gate() -> String {
    format!(
        "SELECT pg_advisory_xact_lock_shared({}, {})",
        ordo_exec::turn::GATE_LOCK_NS,
        ordo_exec::commandlog::space_lock_key(&ordo_commandlog::SpaceId(SPACE.into()))
    )
}

/// A request that lost twice goes ahead of the tenant's others, and comes to
/// a row that a run in flight has changed. It does not hold up the others
/// while it waits for the run: it is made again beside them, and lands.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_ahead_of_the_others_does_not_hold_them_up_for_a_run_s_row() {
    use ordo_write::write::WriteDb as _;
    const DB: &str = "ordo_rt_ahead_held_row";
    let changes = "op changeShared($d: int) =
  set counters(n == 5) { d: $d }";
    let _pool = deploy(DB, changes).await;
    let mut cfg = config(DB);
    cfg.pg.size = 8;
    let rt = Arc::new(runtime::assemble(cfg).await.expect("assembles"));
    write_op_in(&rt, SPACE, "addCounter($n: 5, $d: 1)")
        .await
        .unwrap();
    let run = rt.pool.begin().await.unwrap();
    run.rows(&shares_the_gate()).await.unwrap();
    run.rows("UPDATE \"counters\" SET \"d\" = 7 WHERE \"n\" = 5")
        .await
        .unwrap();

    // Whether each try was ahead. The first 2 lose.
    let tries = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (made, beside) = (tries.clone(), rt.clone());
    let page = tokio::spawn(async move {
        let bound = beside.spaces.resolve(SPACE).await.expect("resolves");
        let f = bound.view.fixture.clone();
        let ahead = format!(
            "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND granted \
             AND mode = 'ExclusiveLock' AND classid::bigint = {} AND pid = pg_backend_pid()",
            ordo_exec::turn::REQUESTS_LOCK_NS
        );
        let exec = &bound.view.exec;
        // As an import has: a batch open on the tenant's own log would take in
        // the other page's write.
        let log = ordo_conformance::WriteLog::serving("page_", Arc::new(|| 1));
        let log = Arc::new(std::sync::Mutex::new(log));
        exec.import_batch(log, None, "page-1".into(), move |db, log| {
            let is_ahead = db.rows(&ahead)?[0][0].as_deref() == Some("1");
            let n = {
                let mut made = made.lock().unwrap();
                made.push(is_ahead);
                made.len()
            };
            if n <= 2 {
                db.rows("DO $$ BEGIN RAISE EXCEPTION 'lost' USING ERRCODE = '40001'; END $$")?;
            }
            f.run_write_on(db, log, "changeShared($d: 2)", Some("mem_1"))
        })
        .await
        .map(drop)
        .map_err(|e| e.to_string())
    });
    let fourth = || async { tries.lock().unwrap().len() == 4 };
    let again = wait_until(Duration::from_secs(20), fourth).await;
    assert!(again, "tries: {:?}", tries.lock().unwrap());
    assert_eq!(*tries.lock().unwrap(), [false, false, true, false]);
    // The page waits for the run now, and another page does not wait for it.
    let other = write_op_in(&rt, SPACE, "addCounter($n: 6, $d: 1)");
    tokio::time::timeout(Duration::from_secs(10), other)
        .await
        .expect("held up behind the page that waits for the run")
        .unwrap();
    assert!(!page.is_finished(), "it waits for the run's row");
    run.commit().await.unwrap();
    page.await.unwrap().expect("it lands after the run");
}

/// A run of 10 s, and people who write so much beside it that they lose to
/// each other. None of that holds up another tenant for more than the 250 ms
/// 1 write may ask for the whole database, whichever try the run is on.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_run_and_busy_pages_hold_up_no_other_tenant() {
    const DB: &str = "ordo_rt_turn_no_stall";
    let pool = deploy(DB, COUNTS).await;
    add_twin(DB);
    pool.rows(&slow_for(10.0)).await.unwrap();
    let (rt, _, sup) = runner_on(DB, 8, 256).await;
    let rt = Arc::new(rt);
    let over = Arc::default();
    let page = "addCounter($n: 1, $d: 1)";
    // Postgres keeps what every write read for as long as a transaction from
    // before it is open, and refuses all writes when that table is full. At
    // 20 ms this run would fill it.
    let rarely = Duration::from_millis(150);
    let own = [0; 5].map(|_| person(&rt, SPACE, page, rarely, &over));
    let other = person(&rt, TWIN, page, rarely, &over);
    enqueue_counts(&pool, 1).await;
    tokio::time::sleep(Duration::from_secs(22)).await;
    over.store(true, std::sync::atomic::Ordering::SeqCst);
    let other = other.await.unwrap();
    println!(
        "MEASURED no stall: another tenant {other}, longest {:?}",
        other.took.last()
    );
    for p in own {
        println!("MEASURED no stall: a person {}", p.await.unwrap());
    }
    assert!(other.refused.is_empty(), "{other}");
    assert!(other.took.len() > 60, "{other}");
    let longest = *other.took.last().unwrap();
    assert!(longest < Duration::from_millis(1500), "held up {longest:?}");
    drop(rt);
    sup.shutdown(Duration::from_millis(100)).await;
}

/// `name`, in a process of its own with `ORDO_WRITE_RETRIES` set.
fn with_retries(name: &str, retries: &str) -> bool {
    with_set(name, &[("ORDO_WRITE_RETRIES", retries)])
}

/// `name`, in a process of its own with these settings. The pools read them
/// where they are made, and other tests here make some.
fn with_set(name: &str, settings: &[(&str, &str)]) -> bool {
    const INSIDE: &str = "ORDO_TEST_INSIDE";
    if std::env::var(INSIDE).is_ok() {
        return true;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(INSIDE, "1")
        .envs(settings.iter().copied())
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}");
    assert!(said.contains("1 passed"), "{said}");
    false
}

/// With no retries each run's only try is its last. All of them commit beside
/// steady pages, and the pages go on.
#[tokio::test(flavor = "multi_thread")]
async fn runs_with_no_retries_all_commit_beside_steady_pages() {
    if !with_retries("runs_with_no_retries_all_commit_beside_steady_pages", "0") {
        return;
    }
    const DB: &str = "ordo_rt_turn_no_retries";
    let pool = deploy(DB, COUNTS).await;
    pool.rows(SLOW_COUNTS).await.unwrap();
    let (rt, _, sup) = runner_on(DB, 8, 256).await;
    let rt = Arc::new(rt);
    assert_eq!(rt.pool.write_attempts(), 1);
    let over = Arc::default();
    let page = person(&rt, SPACE, "addCounter($n: 1, $d: 1)", SOON, &over);
    enqueue_counts(&pool, 20).await;
    let ended = wait_until(Duration::from_secs(40), || async {
        queued_in(&pool, SPACE).await == 0
    })
    .await;
    over.store(true, std::sync::atomic::Ordering::SeqCst);
    let page = page.await.unwrap();
    println!(
        "MEASURED no retries: a person {page}, {} put back",
        spared(&rt)
    );
    assert!(ended, "census: {}", sup.health());
    assert_eq!(count_of(&pool, "\"counters\" WHERE \"n\" = 0").await, 20);
    assert_eq!(count_of(&pool, "\"$deadletters\"").await, 0);
    assert!(page.took.len() > 10, "{page}");
    drop(rt);
    stop(Arc::new(sup)).await;
}

/// 2 replicas run 1 tenant's slow runs beside steady pages. Each has a line
/// of its own, so 2 runs write at once and can lose to each other. Each run
/// commits once, and none is given up on. The second replica is a process of
/// its own, because the line is the process's: this test started again.
#[tokio::test(flavor = "multi_thread")]
async fn two_replicas_with_one_tenant_s_runs_finish_them_all_once() {
    const DB: &str = "ordo_rt_turn_2_replicas";
    const NAME: &str = "two_replicas_with_one_tenant_s_runs_finish_them_all_once";
    const RUNS: usize = 24;
    if std::env::var_os(FIRST_S_DIR).is_some() {
        let (rt, _, sup) = runner_on(DB, 6, 8).await;
        // Until the first one closes this.
        let wait = || std::io::read_to_string(std::io::stdin());
        tokio::task::spawn_blocking(wait).await.unwrap().unwrap();
        drop(rt);
        return stop(Arc::new(sup)).await;
    }
    let pool = deploy(DB, COUNTS).await;
    pool.rows(SLOW_COUNTS).await.unwrap();
    let (a, _, sup_a) = runner_on(DB, 6, 8).await;
    let mut b = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", NAME, "--nocapture"])
        .env(FIRST_S_DIR, dir())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("the second replica");
    let a = Arc::new(a);
    let over = Arc::default();
    let page = person(&a, SPACE, "addCounter($n: 1, $d: 1)", SOON, &over);
    enqueue_counts(&pool, RUNS).await;
    let started = std::time::Instant::now();
    let seen = std::sync::Mutex::new(std::collections::BTreeSet::new());
    let ended = wait_until(Duration::from_secs(90), || async {
        let by = "SELECT \"claimed_by\" FROM \"$triggerruns\" WHERE \"claimed\"";
        let now = column(&pool, by).await;
        seen.lock().unwrap().extend(now);
        queued_in(&pool, SPACE).await == 0
    })
    .await;
    over.store(true, std::sync::atomic::Ordering::SeqCst);
    println!(
        "MEASURED 2 replicas: {RUNS} runs in {:?}, {} put back here; a person {}",
        started.elapsed(),
        spared(&a),
        page.await.unwrap()
    );
    drop(b.stdin.take());
    let b = b.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&b.stdout);
    assert!(b.status.success(), "{said}");
    assert!(ended, "census: {}", sup_a.health());
    assert_eq!(seen.lock().unwrap().len(), 2, "both replicas had some");
    assert_eq!(count_of(&pool, "\"counters\" WHERE \"n\" = 0").await, RUNS);
    assert_eq!(count_of(&pool, "\"$deadletters\"").await, 0);
    drop(a);
    stop(Arc::new(sup_a)).await;
}

/// Whether a write has a tenant's gate for itself.
const SOMEONE_ALONE: &str = "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' \
     AND granted AND mode = 'ExclusiveLock' AND classid::bigint = 1330792276 \
     AND database = (SELECT oid FROM pg_database WHERE datname = current_database())";

/// A run holds up its tenant with a statement of 20 s, and its limit is 1 s.
/// The pool has no other connection, and the tenant's share none: the
/// statement is ended all the same. It took a connection to end it, got none,
/// and the tenant waited for the statement.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_at_its_limit_is_ended_with_no_connection_left() {
    const NAME: &str = "a_run_at_its_limit_is_ended_with_no_connection_left";
    let set = [
        ("ORDO_WRITE_RETRIES", "0"),
        ("ORDO_WRITE_ALONE_MAX_SECS", "1"),
    ];
    if !with_set(NAME, &set) {
        return;
    }
    const DB: &str = "ordo_rt_limit_full";
    let pool = deploy(DB, COUNTS).await;
    pool.rows(&slow_for(20.0)).await.unwrap();
    let (rt, _, sup) = runner_on(DB, 4, 8).await;
    let rt = Arc::new(rt);
    // Everything but 1 connection, before the run begins: 2 of the 3 the
    // tenant may have, and 1 of the pool's 4. The run gets the last of both.
    // Taken once the run had begun, each had to be dialled within the run's 1
    // s, and a slow dial read as "none left".
    let own = rt.pool.for_space(&ordo_crypto::SpaceId(SPACE.into()));
    let mut taken = Vec::new();
    for from in [&own, &own, &rt.pool] {
        taken.push(from.begin().await.expect("a connection"));
    }
    enqueue_counts(&pool, 1).await;
    let alone = || async { column(&pool, SOMEONE_ALONE).await != ["0"] };
    assert!(wait_until(Duration::from_secs(20), alone).await, "no hold");
    let held = std::time::Instant::now();
    let free = wait_until(Duration::from_secs(15), || async { !alone().await }).await;
    let took = held.elapsed();
    drop(taken);
    assert!(free && took < Duration::from_secs(4), "held for {took:?}");
    drop(rt);
    stop(Arc::new(sup)).await;
}

/// A run is dropped while it holds up its tenant with a statement of 30 s:
/// first because it lost its lease, then because its server stops. The tenant
/// is free at once. It was held until the statement ended.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_dropped_while_it_holds_up_its_tenant_lets_go() {
    const DB: &str = "ordo_rt_dropped_alone";
    if !with_retries("a_run_dropped_while_it_holds_up_its_tenant_lets_go", "0") {
        // That process has stopped its server and ended.
        let pool = Pool::connect(pg_cfg(DB)).await.unwrap();
        let free = || async { column(&pool, SOMEONE_ALONE).await == ["0"] };
        let freed = wait_until(Duration::from_secs(1), free).await;
        assert!(freed, "a stopped server's run still has the gate");
        assert_eq!(count_of(&pool, "\"counters\"").await, 0);
        return;
    }
    let pool = deploy(DB, COUNTS).await;
    pool.rows(&slow_for(30.0)).await.unwrap();
    let (rt, leases, sup) = runner_on(DB, 4, 8).await;
    let alone = || async { column(&pool, SOMEONE_ALONE).await != ["0"] };
    let free = || async { !alone().await };
    enqueue_counts(&pool, 1).await;
    assert!(wait_until(Duration::from_secs(20), alone).await, "no hold");
    pool.rows(
        "UPDATE \"$triggerruns\" SET \"attempts\" = \"attempts\" + 1, \
         \"claim_attempt\" = \"attempts\" + 1, \"claimed_by\" = 'other', \
         \"next_attempt\" = extract(epoch from now())::bigint + 600",
    )
    .await
    .unwrap();
    leases.renew(&pool).await.unwrap();
    let freed = wait_until(Duration::from_millis(1500), free).await;
    assert!(freed, "the run that lost its lease still has the gate");

    pool.rows("DELETE FROM \"$triggerruns\"").await.unwrap();
    enqueue_counts(&pool, 1).await;
    assert!(wait_until(Duration::from_secs(20), alone).await, "no hold");
    drop(rt);
    sup.shutdown(Duration::from_millis(100)).await;
}

/// A run that can never finish: its write takes 30 s, and it may hold up its
/// tenant for 1. It is put back with no attempt counted, and shown. The
/// server restarts after a round, and the count goes on: at 3 rounds, which is
/// the setting, it is dead-lettered with what would let it finish.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_can_never_finish_is_given_up_on_after_its_rounds() {
    const NAME: &str = "a_run_that_can_never_finish_is_given_up_on_after_its_rounds";
    let set = [
        ("ORDO_WRITE_RETRIES", "0"),
        ("ORDO_WRITE_ALONE_MAX_SECS", "1"),
    ];
    if !with_set(NAME, &set) {
        return;
    }
    const DB: &str = "ordo_rt_rounds";
    let pool = deploy(DB, COUNTS).await;
    pool.rows(&slow_for(30.0)).await.unwrap();
    let settings = ordo_host::trigger_runs::ClaimSettings {
        retries: ordo_exec::triggers::Retries {
            max_rounds: 3,
            ..Default::default()
        },
        ..Default::default()
    };
    enqueue_counts(&pool, 1).await;
    let row = "SELECT \"rounds\" || ' ' || (\"attempts\" - \"spared\") FROM \"$triggerruns\" \
               WHERE \"claimed_by\" IS NULL";
    let (rt, _, sup) = runner_with(DB, 4, settings).await;
    let one = || async { column(&pool, row).await == ["1 0"] };
    assert!(wait_until(Duration::from_secs(20), one).await, "a round");
    let shown = || async { sup.health()["triggers.runner"]["runs_losing"] == 1 };
    let shown = wait_until(Duration::from_secs(5), shown).await;
    assert!(shown, "census: {}", sup.health());
    assert_eq!(counted(&rt, "ordo_trigger_rounds_lost_total"), 1);
    assert_eq!(spared(&rt), 0, "it is not counted as busy");
    drop(rt);
    stop(Arc::new(sup)).await;

    let (rt, _, sup) = runner_with(DB, 4, settings).await;
    let dead = || async { count_of(&pool, "\"$deadletters\"").await == 1 };
    let dead = wait_until(Duration::from_secs(30), dead).await;
    assert!(dead, "census: {}", sup.health());
    let why = column(&pool, "SELECT \"reason\" FROM \"$deadletters\"").await;
    for name in [
        "3 round(s)",
        "ORDO_TRIGGERS_MAX_ROUNDS",
        "ORDO_WRITE_ALONE_MAX_SECS",
        "ORDO_WRITE_RETRIES",
    ] {
        assert!(why[0].contains(name), "{name}: {why:?}");
    }
    assert_eq!(queued_in(&pool, SPACE).await, 0);
    let over = || async { sup.health()["triggers.runner"]["runs_losing"].is_null() };
    assert!(
        wait_until(Duration::from_secs(5), over).await,
        "still shown"
    );
    drop(rt);
    stop(Arc::new(sup)).await;
}

/// A run whose own transaction is more than Postgres holds gets 53200 on
/// every try. It reads as busy, so no attempt is used; each time it counts a
/// round, and at the setting it is dead-lettered with the parameter to raise.
/// At 0 it is never given up on.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_postgres_has_no_room_for_is_given_up_on_after_its_rounds() {
    const DB: &str = "ordo_rt_no_room";
    let pool = deploy(DB, COUNTS).await;
    pool.rows(&slow_for(30.0).replace(
        "PERFORM pg_sleep(30)",
        "RAISE EXCEPTION 'out of shared memory' USING ERRCODE = '53200'",
    ))
    .await
    .unwrap();
    let with = |max_rounds| ordo_host::trigger_runs::ClaimSettings {
        retries: ordo_exec::triggers::Retries {
            max_rounds,
            ..Default::default()
        },
        ..Default::default()
    };
    enqueue_counts(&pool, 1).await;
    let row = "SELECT \"rounds\" || ' ' || (\"attempts\" - \"spared\") FROM \"$triggerruns\" \
               WHERE \"claimed_by\" IS NULL";
    let (rt, _, sup) = runner_with(DB, 4, with(0)).await;
    let two = || async { column(&pool, row).await == ["2 0"] };
    assert!(
        wait_until(Duration::from_secs(20), two).await,
        "2 rounds, no attempt: {:?}",
        column(&pool, row).await
    );
    assert_eq!(count_of(&pool, "\"$deadletters\"").await, 0, "0 never");
    drop(rt);
    stop(Arc::new(sup)).await;

    let (rt, _, sup) = runner_with(DB, 4, with(3)).await;
    let dead = || async { count_of(&pool, "\"$deadletters\"").await == 1 };
    let dead = wait_until(Duration::from_secs(30), dead).await;
    assert!(dead, "census: {}", sup.health());
    let why = column(&pool, "SELECT \"reason\" FROM \"$deadletters\"").await;
    for name in [
        "53200",
        "max_pred_locks_per_transaction",
        "ORDO_TRIGGERS_MAX_ROUNDS",
    ] {
        assert!(why[0].contains(name), "{name}: {why:?}");
    }
    assert_eq!(queued_in(&pool, SPACE).await, 0);
    drop(rt);
    stop(Arc::new(sup)).await;
}

/// 2 replicas have a line of runs each in 1 tenant, and every run holds up its
/// tenant for 1.5 s. A page waits for 1 of them and not for one after another:
/// a run leaves the gate to those that waited before it asks for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_waits_for_1_run_however_many_replicas_have_some() {
    const DB: &str = "ordo_rt_gate_2_replicas";
    const NAME: &str = "a_page_waits_for_1_run_however_many_replicas_have_some";
    const RUNS: usize = 12;
    if std::env::var_os(FIRST_S_DIR).is_some() {
        let (rt, _, sup) = runner_on(DB, 6, 1).await;
        // Until the first one closes this.
        let wait = || std::io::read_to_string(std::io::stdin());
        tokio::task::spawn_blocking(wait).await.unwrap().unwrap();
        drop(rt);
        return stop(Arc::new(sup)).await;
    }
    if !with_retries(NAME, "0") {
        return;
    }
    let pool = deploy(DB, COUNTS).await;
    pool.rows(&slow_for(1.5)).await.unwrap();
    let (a, _, sup_a) = runner_on(DB, 6, 1).await;
    let mut b = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", NAME, "--nocapture"])
        .env(FIRST_S_DIR, dir())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("the second replica");
    let a = Arc::new(a);
    enqueue_counts(&pool, RUNS).await;
    let seen = std::sync::Mutex::new(std::collections::BTreeSet::new());
    let both = wait_until(Duration::from_secs(20), || async {
        let by = "SELECT \"claimed_by\" FROM \"$triggerruns\" WHERE \"claimed\"";
        let now = column(&pool, by).await;
        seen.lock().unwrap().extend(now);
        let n = seen.lock().unwrap().len();
        n == 2
    })
    .await;
    let over = Arc::default();
    let page = person(&a, SPACE, "addCounter($n: 1, $d: 1)", SOON, &over);
    let ended = wait_until(Duration::from_secs(90), || async {
        queued_in(&pool, SPACE).await == 0
    })
    .await;
    over.store(true, std::sync::atomic::Ordering::SeqCst);
    let page = page.await.unwrap();
    let longest = page.took.last().copied().unwrap();
    println!("MEASURED gate, 2 replicas: a person {page}, longest {longest:?}");
    drop(b.stdin.take());
    let b = b.wait_with_output().unwrap();
    assert!(b.status.success(), "{}", String::from_utf8_lossy(&b.stdout));
    assert!(both && ended, "census: {}", sup_a.health());
    assert!(page.refused.is_empty(), "{page}");
    // 1 run, the 250 ms one may stand in the queue before it, and the looks.
    assert!(longest < Duration::from_millis(2500), "{longest:?}");
    assert_eq!(count_of(&pool, "\"$deadletters\"").await, 0);
    drop(a);
    stop(Arc::new(sup_a)).await;
}

/// A body that panics, and a run that loses its lease in the middle of its
/// body, both let the next run of the tenant write.
#[tokio::test(flavor = "multi_thread")]
async fn a_panic_and_a_lost_lease_each_give_the_turn_back() {
    const DB: &str = "ordo_rt_turn_given_back";
    let pool = deploy(DB, COUNTS).await;
    let turn = |secs| ordo_exec::turn::write_turn(&pool, SPACE, Duration::from_secs(secs));
    let (rt, leases, sup) = runner_on(DB, 4, 16).await;
    let bound = rt.spaces.resolve(SPACE).await.expect("resolves");
    let taken = turn(1).await.expect("nobody has it");
    let died = tokio::spawn(async move {
        bound
            .view
            .exec
            .platform_write_served(bound.log.clone(), None, Some(taken), |_, _| {
                panic!("in the body")
            })
            .await
            .map(drop)
    });
    assert!(!matches!(died.await, Ok(Ok(()))), "the body panicked");
    drop(turn(5).await.expect("the panic gave it back"));

    pool.rows(&slow_for(8.0)).await.unwrap();
    enqueue_counts(&pool, 1).await;
    let inside = "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() \
                  AND wait_event = 'PgSleep'";
    let began = wait_until(Duration::from_secs(20), || async {
        column(&pool, inside).await != ["0"]
    })
    .await;
    assert!(began, "the body never wrote");
    assert!(turn(1).await.is_none(), "the run has the turn");
    pool.rows(
        "UPDATE \"$triggerruns\" SET \"attempts\" = \"attempts\" + 1, \
         \"claim_attempt\" = \"attempts\" + 1, \"claimed_by\" = 'other', \
         \"next_attempt\" = extract(epoch from now())::bigint + 600",
    )
    .await
    .unwrap();
    leases.renew(&pool).await.unwrap();
    assert!(turn(2).await.is_some(), "the lost run still has the turn");
    drop(rt);
    stop(Arc::new(sup)).await;
}

/// A run waits for its turn for longer than a run may take. The wait is not
/// its own time: with 1 attempt in all, it is not stopped and it commits.
#[tokio::test(flavor = "multi_thread")]
async fn the_wait_for_a_turn_is_not_a_run_s_own_time() {
    const DB: &str = "ordo_rt_turn_clock";
    let pool = deploy(DB, COUNTS).await;
    pool.rows(&slow_for(1.5)).await.unwrap();
    let turn = ordo_exec::turn::write_turn(&pool, SPACE, Duration::from_secs(1))
        .await
        .expect("nobody has it");
    enqueue_counts(&pool, 1).await;
    let settings = ordo_host::trigger_runs::ClaimSettings {
        run_max_secs: 3,
        turn_wait_secs: 20,
        retries: ordo_exec::triggers::Retries {
            max_attempts: 1,
            ..Default::default()
        },
        ..Default::default()
    };
    let (rt, leases, sup) = runner_with(DB, 4, settings).await;
    let lined = wait_until(Duration::from_secs(10), || async {
        leases.lines().contains_key(SPACE)
    })
    .await;
    assert!(lined, "census: {}", sup.health());
    // Then its body would have had 0.8 s left of the 3.
    tokio::time::sleep(Duration::from_millis(2200)).await;
    drop(turn);
    assert!(drained(&pool).await, "census: {}", sup.health());
    assert_eq!(count_of(&pool, "\"$deadletters\"").await, 0);
    assert_eq!(count_of(&pool, "\"counters\" WHERE \"n\" = 0").await, 1);
    assert_eq!(spared(&rt), 0);
    drop(rt);
    stop(Arc::new(sup)).await;
}

/// A server that is stopping begins no run that is still in line, also when
/// the turn comes within the grace. The run is due at once elsewhere.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_in_line_does_not_begin_once_the_server_is_stopping() {
    const DB: &str = "ordo_rt_turn_stopping";
    let pool = deploy(DB, COUNTS).await;
    let turn = ordo_exec::turn::write_turn(&pool, SPACE, Duration::from_secs(1))
        .await
        .expect("nobody has it");
    enqueue_counts(&pool, 3).await;
    let (rt, leases, sup) = runner_on(DB, 4, 256).await;
    let lined = wait_until(Duration::from_secs(10), || async {
        leases.lines().get(SPACE) == Some(&3)
    })
    .await;
    assert!(lined, "census: {}", sup.health());
    let stopping = tokio::spawn(async move { sup.shutdown(Duration::from_secs(5)).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(turn);
    stopping.await.unwrap();
    assert_eq!(count_of(&pool, "\"counters\"").await, 0, "a run began");
    let due = "\"$triggerruns\" WHERE NOT \"claimed\" AND \"attempts\" = \"spared\" \
               AND \"next_attempt\" <= extract(epoch from now())::bigint";
    assert_eq!(count_of(&pool, due).await, 3);
    drop(rt);
}

/// `space`'s stored entries before `idx`, removed as a prune removes them.
async fn cut_before(pool: &Pool, idx: u64) {
    pool.rows(&format!(
        "DELETE FROM \"$commandlog\" WHERE \"space\" = '{SPACE}' AND \"idx\" < {idx}"
    ))
    .await
    .expect("cut");
}

/// "The head" is an index. A routine first deployed after a prune was
/// registered at the number of rows left, and replayed old changes.
#[tokio::test(flavor = "multi_thread")]
async fn a_routine_deployed_after_a_prune_replays_nothing() {
    const DB: &str = "ordo_rt_routine_pruned";
    let pool = deploy(DB, REVIEW_ON_CREATE).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    for day in ["01", "02", "03", "04", "05"] {
        call(
            &rt,
            &format!("placeOrder($placed: \"2026-01-{day}T00:00:00Z\")"),
        )
        .await;
    }
    let sp = ordo_commandlog::SpaceId(SPACE.into());
    let store =
        ordo_exec::commandlog::PgStore::new(pool.clone(), tokio::runtime::Handle::current());
    let end = store.try_end(&sp).await.expect("the end");
    // More rows stay than were cut, so a row count is still an index that
    // is stored, and nothing marks it as a count.
    cut_before(&pool, end - 3).await;

    let version = rt.deployment.current().version.clone();
    let listeners = rt.triggers.listeners.clone();
    let t = ordo_host::routines::Tenants::new(rt.spaces.clone(), SPACE.into(), version.clone());
    t.register(&pool, SPACE, &listeners, true, 0)
        .await
        .expect("registers");
    assert_eq!(
        ordo_exec::triggers::cursor(&pool, &sp, &listeners[0])
            .await
            .expect("cursor"),
        end
    );
    let pass = t
        .drain_pass(&rt.pool, &listeners, &version, 256, 100)
        .await
        .expect("drains");
    assert_eq!(pass.units, 0, "old changes were delivered again");
}

/// A listener at an entry a newer Ordo wrote waits, the pass goes on, and
/// the wait stays on the metrics and `/health/deep` for as long as it lasts,
/// though an idle tenant is not visited again.
#[tokio::test(flavor = "multi_thread")]
async fn a_listener_waiting_at_a_newer_entry_shows_in_health() {
    const DB: &str = "ordo_rt_routine_newer";
    let pool = deploy(DB, REVIEW_ON_CREATE).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let version = rt.deployment.current().version.clone();
    let listeners = rt.triggers.listeners.clone();
    let t = ordo_host::routines::Tenants::new(rt.spaces.clone(), SPACE.into(), version.clone());
    t.register(&pool, SPACE, &listeners, true, 0)
        .await
        .expect("registers");
    call(&rt, "placeOrder($placed: \"2026-01-01T00:00:00Z\")").await;
    call(&rt, "placeOrder($placed: \"2026-01-02T00:00:00Z\")").await;
    let sp = ordo_commandlog::SpaceId(SPACE.into());
    let store =
        ordo_exec::commandlog::PgStore::new(pool.clone(), tokio::runtime::Handle::current());
    let last = store.try_end(&sp).await.expect("the end") - 1;
    pool.rows(&ordo_conformance::newer_entry_sql(
        "$commandlog",
        SPACE,
        last,
    ))
    .await
    .expect("rewrites");

    for now in [100, 101, 102] {
        let pass = t
            .drain_pass(&rt.pool, &listeners, &version, 256, now)
            .await
            .expect("one waiting listener does not fail the pass");
        assert_eq!(pass.waiting.len(), 1, "at {now}: {pass:?}");
        assert!(pass.waiting[0].contains("newer Ordo"), "{pass:?}");
    }
    assert_eq!(
        ordo_exec::triggers::cursor(&pool, &sp, &listeners[0])
            .await
            .expect("cursor"),
        last
    );

    let sup = rt.start_workers().await.expect("starts");
    let shown = wait_until(Duration::from_secs(20), || async {
        sup.health()["triggers.drain"]["waits_on_newer_entry"] == 1
    })
    .await;
    assert!(shown, "{}", sup.health());
    tokio::time::sleep(Duration::from_secs(2)).await;
    let health = sup.health();
    assert_eq!(health["triggers.drain"]["waits_on_newer_entry"], 1);
    assert_eq!(health["triggers.drain"]["failures"], 0, "{health}");
    assert!(rt
        .metrics
        .render_prometheus()
        .contains("ordo_newer_entry_waits{worker=\"triggers.drain\"} 1"));
    stop(sup).await;
}

// ── one tenant fails alone (plan-host-jobs.md C3) ───────────────────────

/// A deployment of [`REVIEW_ON_CREATE`] with tenants beside the first, each
/// with custody and a registry row. `cut` is in a database of its own.
struct Several {
    pool: Pool,
    rt: runtime::Runtime,
    /// The first database's name, and the one `cut` is in.
    dbs: [String; 2],
}

/// The tenant whose own database a test takes away.
const CUT: &str = "cut";

async fn several(db: &str, others: &[&str]) -> Several {
    several_of(db, REVIEW_ON_CREATE, others).await
}

async fn several_of(db: &str, routine: &str, others: &[&str]) -> Several {
    let pool = deploy(db, routine).await;
    let own = format!("{db}_cut");
    let admin = Pool::connect(pg_cfg("postgres")).await.expect("pool");
    let _ = admin.rows(&format!("CREATE DATABASE {own}")).await;
    admin
        .rows(&format!("ALTER DATABASE {own} WITH ALLOW_CONNECTIONS true"))
        .await
        .expect("allowed");
    Pool::connect(pg_cfg(&own))
        .await
        .expect("the platform tables");
    let provider = ordo_crypto::LocalKeyProvider::from_master(
        master(),
        Box::new(ordo_exec::keystore::PgKeyStore::open(pg_cfg(db)).expect("store")),
    );
    ordo_host::tenants::ensure_table(&pool)
        .await
        .expect("registry");
    // The registry is read newest first, so they are visited in this order.
    for (i, space) in others.iter().enumerate() {
        provider
            .create_space(&ordo_crypto::SpaceId(space.to_string()))
            .expect("custody");
        ordo_host::tenants::reserve(&pool, space, space, "me", 100 - i as u64, None)
            .await
            .expect("reserve");
        ordo_host::tenants::activate(&pool, space, 1)
            .await
            .expect("activate");
    }
    if others.contains(&CUT) {
        use ordo_exec::spacedb::{self, DbAttachment, DbCustody};
        let env = pg_cfg(&own);
        spacedb::ensure_table(&pool).await.expect("table");
        spacedb::attach(
            &pool,
            &ordo_crypto::SpaceId(CUT.into()),
            &DbAttachment {
                host: env.host,
                port: env.port,
                user: env.user,
                db: own.clone(),
                credential: "local".into(),
                custody: DbCustody::PlatformManaged,
                attached_at: 1,
                attached_by: "me".into(),
            },
        )
        .await
        .expect("attached");
    }
    let rt = runtime::assemble(config(db)).await.expect("assembles");
    Several {
        pool,
        rt,
        dbs: [db.to_string(), own],
    }
}

impl Several {
    /// The tenants, over a resolver that reaches `cut`'s own database.
    fn tenants(&self) -> ordo_host::routines::Tenants {
        use ordo_exec::route::{AttachedPools, Installed};
        let pools = AttachedPools::new(
            self.pool.clone(),
            self.pool.clone(),
            pg_cfg(&self.dbs[0]),
            Arc::new(Installed::new().as_configured("local")),
        );
        let spaces = ordo_host::spaces::Spaces::routed(
            self.rt.deployment.clone(),
            Arc::new(pools),
            ordo_exec::witness::Witness::new(self.pool.clone()),
        );
        let version = self.rt.deployment.current().version.clone();
        ordo_host::routines::Tenants::new(spaces, SPACE.into(), version)
    }

    /// Nobody can connect to `cut`'s database, and nobody still is.
    async fn cut(&self, away: bool) {
        let own = &self.dbs[1];
        let admin = Pool::connect(pg_cfg("postgres")).await.expect("pool");
        admin
            .rows(&format!(
                "ALTER DATABASE {own} WITH ALLOW_CONNECTIONS {}",
                !away
            ))
            .await
            .expect("altered");
        if away {
            admin
                .rows(&format!(
                    "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
                     WHERE datname = '{own}'"
                ))
                .await
                .expect("ended");
        }
    }

    /// One entry of `space`'s log can be read by no Ordo.
    async fn spoil(&self, space: &str) {
        self.pool
            .rows(&format!(
                "UPDATE \"$commandlog\" SET \"body\" = '\\x00' WHERE \"space\" = '{space}'"
            ))
            .await
            .expect("spoiled");
    }
}

/// F1 of `plan-host-jobs.md`. One tenant's log has an entry that does not
/// decode and another's database went away after it was first reached. Both
/// failed the whole pass, so no tenant after them was drained, on any
/// replica.
#[tokio::test(flavor = "multi_thread")]
async fn one_tenants_fault_does_not_keep_the_drain_from_the_others() {
    let s = several("ordo_rt_routine_alone", &["spoiled", CUT, "fine"]).await;
    let t = s.tenants();
    let listeners = s.rt.triggers.listeners.clone();
    let version = t.version.clone();
    let place = "placeOrder($placed: \"2026-01-01T00:00:00Z\")";
    let drain = |now| t.drain_pass(&s.rt.pool, &listeners, &version, 256, now);
    assert_eq!(drain(100).await.expect("all are reached").visited.len(), 4);

    for space in ["spoiled", "fine"] {
        write_op_in(&s.rt, space, place).await.expect("writes");
    }
    s.spoil("spoiled").await;
    s.cut(true).await;
    let pass = drain(101).await.expect("a tenant's fault fails the pass");
    assert_eq!(pass.visited, [SPACE, "spoiled", CUT, "fine"]);
    assert_eq!(pass.units, 1, "`fine` was not drained: {pass:?}");
    let aside = |t: &ordo_host::routines::Tenants| -> Vec<String> {
        let all = t.aside().json();
        let names = all.as_array().unwrap().iter();
        names.map(|a| a["space"].as_str().unwrap().into()).collect()
    };
    assert_eq!(aside(&t), [CUT, "spoiled"]);
    assert!(
        t.aside().json()[1]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("will not decode")),
        "{}",
        t.aside().json()
    );

    // Each waits longer than the last time, and nobody else does.
    let mut visits = Vec::new();
    for now in 102..=116 {
        let pass = drain(now).await.expect("drains");
        if pass.visited.iter().any(|s| s == CUT) {
            visits.push(now);
        }
    }
    assert_eq!(visits, [103, 107, 115]);

    // The database comes back, and so does its tenant, with no restart.
    s.cut(false).await;
    assert_eq!(drain(131).await.expect("drains").visited.len(), 4);
    assert_eq!(aside(&t), ["spoiled"]);
}

/// A fault of every tenant is the worker's, and so is a registry that cannot
/// be read: it was taken for a deployment of 1 tenant.
#[tokio::test(flavor = "multi_thread")]
async fn a_fault_that_is_no_one_tenants_fails_the_drain() {
    let s = several("ordo_rt_routine_all_fail", &["fine"]).await;
    let t = s.tenants();
    let listeners = s.rt.triggers.listeners.clone();
    let version = t.version.clone();
    let place = "placeOrder($placed: \"2026-01-01T00:00:00Z\")";
    let drain = |now| t.drain_pass(&s.rt.pool, &listeners, &version, 256, now);
    drain(100).await.expect("drains");
    for space in [SPACE, "fine"] {
        write_op_in(&s.rt, space, place).await.expect("writes");
        s.spoil(space).await;
    }
    for now in [101, 102] {
        let e = drain(now).await.expect_err("no tenant can be drained");
        assert!(e.to_string().contains("will not decode"), "{now}: {e}");
    }

    let rename = |from: &str, to: &str| {
        format!("ALTER TABLE \"$spaces\" RENAME COLUMN \"{from}\" TO \"{to}\"")
    };
    s.pool.rows(&rename("state", "gone")).await.unwrap();
    t.list(&s.pool).await.expect_err("the registry is not read");
    s.pool.rows(&rename("gone", "state")).await.unwrap();
}

/// Security review of PR 302. The batches cannot be written, in the
/// deployment's database. The 1 tenant with something to batch was set aside
/// for it, the idle ones were served, and health said `ok`.
#[tokio::test(flavor = "multi_thread")]
async fn a_fault_of_the_deployments_database_is_never_a_tenants() {
    let s = several("ordo_rt_routine_control", &["fine"]).await;
    let t = s.tenants();
    let listeners = s.rt.triggers.listeners.clone();
    let version = t.version.clone();
    let place = "placeOrder($placed: \"2026-01-01T00:00:00Z\")";
    let drain = |now| t.drain_pass(&s.rt.pool, &listeners, &version, 256, now);
    drain(100).await.expect("drains");
    write_op_in(&s.rt, "fine", place).await.expect("writes");

    let rename = |from: &str, to: &str| format!("ALTER TABLE \"{from}\" RENAME TO \"{to}\"");
    s.pool
        .rows(&rename("$triggerbatches", "gone"))
        .await
        .unwrap();
    for now in [101, 102] {
        let e = drain(now).await.expect_err("the batches are not written");
        assert!(e.to_string().contains("$triggerbatches"), "{now}: {e}");
        assert!(t.aside().is_empty(), "{}", t.aside().json());
    }
    s.pool
        .rows(&rename("gone", "$triggerbatches"))
        .await
        .unwrap();
    assert_eq!(drain(103).await.expect("drains").units, 1, "at once");

    // The other way round: 1 tenant's batch is past one of the database's
    // limits. That failed the drain, and slowed it for every tenant.
    let limit = "CREATE FUNCTION too_big() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
                   RAISE EXCEPTION 'too big' USING ERRCODE = '54000'; END $$; \
                 CREATE TRIGGER too_big BEFORE INSERT OR UPDATE ON \"$triggerbatches\" \
                   FOR EACH ROW EXECUTE FUNCTION too_big()";
    s.pool.rows(limit).await.expect("the trigger");
    write_op_in(&s.rt, "fine", place).await.expect("writes");
    drain(104).await.expect("it is the tenant's own");
    assert_eq!(t.aside().json()[0]["space"], "fine");
}

/// The clock and the batches as the supervisor runs them. A run that cannot
/// be queued for anybody is the worker's failure and the tick stays due; one
/// that cannot be queued for 1 tenant is that tenant's.
#[tokio::test(flavor = "multi_thread")]
async fn the_clock_and_the_batches_tell_a_tenants_fault_from_the_deployments() {
    const EVERY_SECOND: &str = "routine sweep {
  trigger every 1s
  run:
    set orders(status == \"new\") { status: \"seen\" }
}";
    let routines = format!("{EVERY_SECOND}\n{REVIEW_ON_CREATE}");
    let s = several_of("ordo_rt_routine_workers", &routines, &["spoiled", "fine"]).await;
    let rename = |from: &str, to: &str| format!("ALTER TABLE \"{from}\" RENAME TO \"{to}\"");
    let place = "placeOrder($placed: \"2026-01-01T00:00:00Z\")";
    write_op_in(&s.rt, "fine", place).await.expect("writes");

    let live = s.rt.routines.clone();
    let workers: Vec<Arc<dyn ordo_host::supervisor::Worker>> = vec![
        Arc::new(ordo_host::workers::TriggersClock::new(live.clone())),
        Arc::new(ordo_host::workers::TriggersBatch::new(live.clone())),
    ];
    // Batched and registered by hand, so the queue is the only thing gone.
    let t = live.current();
    let tenants = t.tenants.clone().expect("tenants");
    let version = tenants.version.clone();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let pass = tenants.drain_pass(&s.pool, &t.listeners, &version, 256, now);
    pass.await.expect("drains");
    write_op_in(&s.rt, "fine", place).await.expect("writes");
    let pass = tenants.drain_pass(&s.pool, &t.listeners, &version, 256, now + 5);
    assert!(pass.await.expect("drains").units > 0);
    ordo_exec::triggers::register_clock(&s.pool, &t.clock, 0)
        .await
        .expect("registered");
    s.pool.rows(&rename("$triggerruns", "gone")).await.unwrap();

    let sup = ordo_host::supervisor::Supervisor::start(
        s.pool.clone(),
        s.rt.keys.clone(),
        s.rt.deployment.clone(),
        s.rt.metrics.clone(),
        s.rt.space.clone(),
        pg_cfg(&s.dbs[0]),
        ordo_host::supervisor::Plan {
            workers,
            ..Default::default()
        },
    )
    .await
    .expect("starts");
    let names = ["triggers.clock", "triggers.batch"];
    let shown = |name: &str| sup.health()[name].clone();
    for name in names {
        let failed = wait_until(Duration::from_secs(20), || async {
            shown(name)["failures"].as_u64() >= Some(2)
        });
        assert!(failed.await, "{name}: {}", shown(name));
        let aside = shown(name)["not_done"].clone();
        let none = aside.as_array().is_none_or(Vec::is_empty);
        assert!(none, "{name}: {aside}");
    }

    s.pool.rows(&rename("gone", "$triggerruns")).await.unwrap();
    s.pool.rows(NO_RUN_FOR_SPOILED).await.expect("the trigger");
    let queued = || async {
        let sql =
            "SELECT DISTINCT \"space\", (\"run_key\" LIKE 'clock-%')::text FROM \"$triggerruns\"";
        let mut rows = s.pool.rows(sql).await.expect("reads");
        rows.sort();
        let cell = |c: &Option<String>| c.clone().unwrap();
        let rows = rows.iter().map(|r| (cell(&r[0]), cell(&r[1])));
        rows.collect::<Vec<_>>()
    };
    let swept = |space: &str| (space.to_string(), "true".to_string());
    let all = wait_until(Duration::from_secs(30), || async {
        let q = queued().await;
        q.contains(&swept(SPACE)) && q.contains(&swept("fine")) && q.len() > 2
    });
    assert!(all.await, "{:?}: {}", queued().await, sup.health());
    let named = wait_until(Duration::from_secs(20), || async {
        shown("triggers.clock")["not_done"][0]["space"] == "spoiled"
    });
    assert!(named.await, "{}", sup.health());
    assert!(!queued().await.contains(&swept("spoiled")));
    stop(Arc::new(sup)).await;
}

/// A trigger that refuses a queued run of `spoiled` alone.
const NO_RUN_FOR_SPOILED: &str = "\
    CREATE FUNCTION no_run() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
      IF NEW.\"space\" = 'spoiled' THEN RAISE EXCEPTION 'no run for it'; END IF; \
      RETURN NEW; END $$; \
    CREATE TRIGGER no_run BEFORE INSERT ON \"$triggerruns\" \
      FOR EACH ROW EXECUTE FUNCTION no_run()";

/// One tenant's run cannot be queued. The clock and the batches queue the
/// others' all the same, and health names the one. The runner is not in the
/// census here: the queue is what is read.
#[tokio::test(flavor = "multi_thread")]
async fn one_tenants_run_that_cannot_be_queued_keeps_no_other_tenants_back() {
    use ordo_exec::triggers;
    let s = several("ordo_rt_routine_unqueued", &["spoiled", "fine"]).await;
    s.pool.rows(NO_RUN_FOR_SPOILED).await.expect("the trigger");
    let id = |s: &str| ordo_commandlog::SpaceId(s.into());
    let spaces = [id(SPACE), id("spoiled"), id("fine")];
    let queued = || async {
        let sql = "SELECT DISTINCT \"space\" FROM \"$triggerruns\" ORDER BY 1";
        column(&s.pool, sql).await
    };

    let clock = triggers::ClockRoutine {
        routine: "tick".into(),
        version: "1".into(),
        schedule: ordo_syntax::trigger::Schedule::parse("every 1h").expect("a schedule"),
    };
    let clock = [clock];
    triggers::register_clock(&s.pool, &clock, 0).await.unwrap();
    let fired = triggers::fire_clock_in(&s.pool, &spaces, &clock, 7200, None)
        .await
        .expect("one tenant fails the tick");
    assert_eq!(fired.runs.len(), 2, "{fired:?}");
    assert_eq!(fired.failed[0].0, id("spoiled"));
    assert_eq!(queued().await, [SPACE, "fine"]);

    // Nobody's run can be queued: the tick stays due.
    let fired = triggers::fire_clock_in(&s.pool, &spaces[1..2], &clock, 14_400, None)
        .await
        .expect("answers");
    assert_eq!((fired.runs.len(), fired.failed.len()), (0, 1));
    assert!(triggers::clock_due(&s.pool, &clock, 14_400).await.unwrap());

    s.pool.rows("DELETE FROM \"$triggerruns\"").await.unwrap();
    for (i, space) in ["fine", "spoiled", SPACE].iter().enumerate() {
        let l = s.rt.triggers.listeners[0].key();
        s.pool
            .rows(&format!(
                "INSERT INTO \"$triggerbatches\" VALUES \
                 ('{space}', '{l}', 'b{i}', 1, 1, 'o{i}', '')"
            ))
            .await
            .expect("a batch");
    }
    let workers = ordo_host::workers::TriggersBatch::new(s.rt.routines.clone());
    let sup = ordo_host::supervisor::Supervisor::start(
        s.pool.clone(),
        s.rt.keys.clone(),
        s.rt.deployment.clone(),
        s.rt.metrics.clone(),
        s.rt.space.clone(),
        pg_cfg(&s.dbs[0]),
        ordo_host::supervisor::Plan {
            workers: vec![Arc::new(workers)],
            ..Default::default()
        },
    )
    .await
    .expect("starts");
    let others = wait_until(Duration::from_secs(20), || async {
        queued().await == [SPACE, "fine"]
    })
    .await;
    assert!(others, "{:?} {}", queued().await, sup.health());
    let shown = || sup.health()["triggers.batch"].clone();
    let named = wait_until(Duration::from_secs(20), || async {
        shown()["not_done"][0]["space"] == "spoiled"
    })
    .await;
    assert!(named, "{}", shown());
    assert_eq!(shown()["failures"], 0, "{}", shown());

    // Its batch was kept, and fires once it can.
    s.pool
        .rows("DROP TRIGGER no_run ON \"$triggerruns\"")
        .await
        .unwrap();
    let back = wait_until(Duration::from_secs(30), || async {
        queued().await.len() == 3 && shown()["not_done"].is_null()
    })
    .await;
    assert!(back, "{:?} {}", queued().await, shown());
    sup.shutdown(Duration::from_secs(5)).await;
}

/// Owner, 2026-12-30: a scheduled run that was missed is recorded as skipped
/// and not run late. One was run for them all, however late, and nothing said
/// how many there had been.
#[tokio::test(flavor = "multi_thread")]
async fn a_scheduled_run_that_was_missed_is_recorded_and_never_run_late() {
    use ordo_exec::triggers;
    use ordo_host::routines::{skips, SKIP_MISSED};
    let s = several("ordo_rt_routine_missed", &["fine"]).await;
    s.pool
        .rows("DROP TABLE IF EXISTS \"$routineskips\"")
        .await
        .unwrap();
    let id = |s: &str| ordo_commandlog::SpaceId(s.into());
    let spaces = [id(SPACE), id("fine")];
    let clock = [triggers::ClockRoutine {
        routine: "tick".into(),
        version: "1".into(),
        schedule: ordo_syntax::trigger::Schedule::parse("every 1h").expect("a schedule"),
    }];
    triggers::register_clock(&s.pool, &clock, 0).await.unwrap();
    let fire = |now| triggers::fire_clock_in(&s.pool, &spaces, &clock, now, None);
    let missed = |space: &'static str| {
        let pool = s.pool.clone();
        async move {
            let all = skips(&pool, space).await.unwrap();
            assert!(all.iter().all(|s| s.reason == SKIP_MISSED), "{all:?}");
            let one = |s: ordo_host::routines::Skip| (s.run_key, s.count);
            all.into_iter().map(one).collect::<Vec<_>>()
        }
    };

    // On time, to the second and a short restart later.
    assert_eq!(fire(3600).await.unwrap().runs.len(), 2);
    assert_eq!(fire(7260).await.unwrap().runs.len(), 2);
    assert!(missed(SPACE).await.is_empty());

    // Nothing ran the clock for 3 periods. The last is on time still.
    let fired = fire(3 * 3600 + 2 * 3600 + 30).await.unwrap();
    assert_eq!(fired.runs.len(), 2, "1 run for each tenant: {fired:?}");
    let first = ("missed-10800-14400:tick@1".to_string(), 2);
    for space in [SPACE, "fine"] {
        assert_eq!(missed(space).await, std::slice::from_ref(&first), "{space}");
    }

    // An hour and 6 minutes: past ORDO_TRIGGERS_CLOCK_LATE_SECS. Nobody's.
    let fired = fire(7 * 3600 + 360).await.unwrap();
    assert!(fired.runs.is_empty(), "a run is late: {fired:?}");
    let second = ("missed-21600-25200:tick@1".to_string(), 2);
    assert_eq!(missed("fine").await, [first, second]);
    assert!(!triggers::clock_due(&s.pool, &clock, 8 * 3600 - 1)
        .await
        .unwrap());
    assert_eq!(fire(8 * 3600).await.unwrap().runs.len(), 2, "back on time");

    // One tenant's cannot be queued while the other's is: it lost the tick,
    // and nothing said so.
    let only = NO_RUN_FOR_SPOILED.replace("'spoiled'", "'fine'");
    s.pool.rows(&only).await.expect("the trigger");
    // One entry, however often it happens.
    assert_eq!(fire(9 * 3600).await.unwrap().runs.len(), 1);
    assert_eq!(fire(10 * 3600).await.unwrap().runs.len(), 1);
    let last = ("unqueued:tick@1".to_string(), 2);
    assert_eq!(missed("fine").await.last(), Some(&last));
    assert_eq!(missed("fine").await.len(), 3);
    assert_eq!(missed(SPACE).await.len(), 2);

    // The record is kept for `ORDO_ROUTINE_SKIPS_RETENTION_DAYS`.
    let old = ordo_exec::skips::forget_before(&s.pool, 7 * 3600, 1).await;
    assert_eq!(old.unwrap(), 1, "at most as many as it is asked");
    let old = ordo_exec::skips::forget_before(&s.pool, 7 * 3600, 100).await;
    assert_eq!(old.unwrap(), 1);
    assert_eq!(missed("fine").await.len(), 2);
}

const EACH_SECOND: &str = "routine sweep {
  trigger every 1s
  run:
    set orders(status == \"new\") { status: \"seen\" }
}";

/// A pool on `db` whose database clock stands still until [`later`] moves it.
/// The first tick is due half a second on.
async fn standing_still(s: &Several, db: &str) -> Pool {
    s.pool
        .rows(&format!(
            "CREATE TABLE public.\"stood\" (\"ms\" bigint NOT NULL); \
             INSERT INTO public.\"stood\" VALUES (1000000000500); \
             CREATE FUNCTION public.clock_timestamp() RETURNS timestamptz LANGUAGE sql \
               AS $$ SELECT to_timestamp(\"ms\" / 1000.0) FROM public.\"stood\" $$; \
             ALTER DATABASE {db} SET search_path = public, pg_catalog"
        ))
        .await
        .expect("the database's clock");
    let pool = Pool::connect(pg_cfg(db)).await.expect("a pool");
    let schedules = &s.rt.routines.current().clock;
    ordo_exec::triggers::register_clock(&pool, schedules, 1_000_000_000)
        .await
        .expect("registered");
    pool
}

async fn later(pool: &Pool, by: Duration) -> Result<(), ordo_exec::PoolError> {
    let ms = by.as_nanos().div_ceil(1_000_000);
    let sql = format!("UPDATE public.\"stood\" SET \"ms\" = \"ms\" + {ms}");
    pool.rows(&sql).await.map(drop)
}

async fn goes_on(pool: &Pool, db: &str) {
    pool.rows(&format!(
        "ALTER DATABASE {db} RESET search_path; DROP FUNCTION public.clock_timestamp()"
    ))
    .await
    .expect("the clock goes on");
}

/// The clock's worker, driven by hand on a database clock that stands still
/// until [`ByHand::pass`] moves it.
struct ByHand {
    clock: ordo_host::workers::TriggersClock,
    pool: Pool,
    /// The second each part began at, once all is done.
    began: std::sync::Mutex<Option<[u64; 3]>>,
}

/// How long a pass takes on that clock.
const PASS_MS: u64 = 120;
/// For how many seconds the first part looks.
const ON_TIME: u64 = 30;

impl ByHand {
    /// 1 pass, and the wait after it. Answers the second it looked in.
    async fn pass(
        &self,
        ctx: &ordo_host::supervisor::WorkerCtx,
    ) -> Result<u64, ordo_host::supervisor::WorkerError> {
        use ordo_host::supervisor::{Cadence, Worker as _};
        let Cadence::Tick(tick) = self.clock.cadence() else {
            panic!("the clock has a tick");
        };
        let looked = self.pool.now_secs().await?;
        self.clock.run(ctx).await?;
        let took = Duration::from_millis(PASS_MS);
        let rest = self.clock.rests(tick, std::time::Instant::now() + took);
        later(&self.pool, took + rest).await?;
        Ok(looked)
    }
}

impl ordo_host::supervisor::Worker for ByHand {
    fn name(&self) -> &'static str {
        "test.by_hand"
    }
    fn cadence(&self) -> ordo_host::supervisor::Cadence {
        ordo_host::supervisor::Cadence::Tick(Duration::from_millis(50))
    }
    fn run<'a>(
        &'a self,
        ctx: &'a ordo_host::supervisor::WorkerCtx,
    ) -> ordo_host::supervisor::BoxFut<
        'a,
        Result<ordo_host::supervisor::Progress, ordo_host::supervisor::WorkerError>,
    > {
        use ordo_host::supervisor::Progress;
        Box::pin(async move {
            if self.began.lock().unwrap().is_some() {
                return Ok(Progress::idle());
            }
            let first = self.pool.now_secs().await?;
            while self.pass(ctx).await? < first + ON_TIME {}

            // 1 look comes 3 s after the last.
            let last = self.pool.now_secs().await?;
            self.clock.run(ctx).await?;
            later(&self.pool, Duration::from_secs(3)).await?;
            self.clock.run(ctx).await?;

            // Another replica leads for 3 s, and starts nothing.
            let led = self.pool.now_secs().await?;
            self.clock.stands_down();
            later(&self.pool, Duration::from_secs(3)).await?;
            self.clock.run(ctx).await?;
            *self.began.lock().unwrap() = Some([first, last, led]);
            Ok(Progress::did(1))
        })
    }
}

/// The clock slept its period after each pass, so every look was later than
/// the last by the length of a pass, and in time one second had none. An
/// `every 1s` routine then missed a run on a server where nothing was wrong,
/// and the record said that nothing could start it.
#[tokio::test(flavor = "multi_thread")]
async fn a_clock_whose_passes_take_time_misses_no_second_and_says_when_a_look_was_late() {
    use ordo_host::routines::{SKIP_LATE, SKIP_MISSED};
    const DB: &str = "ordo_rt_routine_each_second";
    let s = several_of(DB, EACH_SECOND, &["fine"]).await;
    let pool = standing_still(&s, DB).await;
    let by_hand = Arc::new(ByHand {
        clock: ordo_host::workers::TriggersClock::new(s.rt.routines.clone()),
        pool: pool.clone(),
        began: Default::default(),
    });
    let sup = ordo_host::supervisor::Supervisor::start(
        pool.clone(),
        s.rt.keys.clone(),
        s.rt.deployment.clone(),
        s.rt.metrics.clone(),
        s.rt.space.clone(),
        pg_cfg(DB),
        ordo_host::supervisor::Plan {
            workers: vec![by_hand.clone()],
            ..Default::default()
        },
    )
    .await
    .expect("starts");
    let done = || async { by_hand.began.lock().unwrap().is_some() };
    let done = wait_until(Duration::from_secs(60), done).await;
    let health = sup.health();
    sup.shutdown(Duration::from_secs(5)).await;
    let keys = "SELECT \"run_key\" FROM \"$triggerruns\" WHERE \"space\" = 'fine' ORDER BY 1";
    let ran = column(&pool, keys).await;
    let skips = ordo_host::routines::skips(&pool, "fine").await.unwrap();
    goes_on(&pool, DB).await;
    assert!(done, "{health}");
    let [first, last, led] = by_hand.began.lock().unwrap().unwrap();

    let ran: Vec<u64> = ran
        .iter()
        .map(|k| {
            k["clock-".len()..]
                .split(':')
                .next()
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect();
    let on_time: Vec<u64> = (first + 1..=first + ON_TIME).collect();
    let ran_then: Vec<u64> = ran
        .iter()
        .copied()
        .filter(|t| *t <= first + ON_TIME)
        .collect();
    assert_eq!(ran_then, on_time, "1 run each second; skipped: {skips:?}");
    let said: Vec<_> = skips
        .iter()
        .map(|k| {
            let times = k.run_key.split(':').next().unwrap();
            (&*k.reason, times.to_string(), k.count)
        })
        .collect();
    let between = |why: &str, at: u64| format!("{why}-{}-{}", at + 1, at + 2);
    assert_eq!(
        said,
        [
            (SKIP_LATE, between(SKIP_LATE, last), 2),
            (SKIP_MISSED, between(SKIP_MISSED, led), 2),
        ],
        "{skips:?}"
    );
    assert_eq!(ran.last(), Some(&(led + 3)), "the latest runs");
}

/// The clock's worker, whose pass goes on until the test lets it end.
struct Held {
    clock: ordo_host::workers::TriggersClock,
    looks: std::sync::atomic::AtomicU64,
    end: tokio::sync::Semaphore,
}

impl ordo_host::supervisor::Worker for Held {
    fn name(&self) -> &'static str {
        "test.held"
    }
    fn cadence(&self) -> ordo_host::supervisor::Cadence {
        ordo_host::supervisor::Cadence::Tick(Duration::from_millis(10))
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn stands_down(&self) {
        self.clock.stands_down();
    }
    fn run<'a>(
        &'a self,
        ctx: &'a ordo_host::supervisor::WorkerCtx,
    ) -> ordo_host::supervisor::BoxFut<
        'a,
        Result<ordo_host::supervisor::Progress, ordo_host::supervisor::WorkerError>,
    > {
        Box::pin(async move {
            let done = self.clock.run(ctx).await?;
            self.looks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.end.acquire().await.expect("open").forget();
            Ok(done)
        })
    }
}

impl Held {
    /// [`Held`] in a supervisor of its own that looks at the lead 10 times a
    /// second.
    async fn start(
        s: &Several,
        pool: &Pool,
        db: &str,
    ) -> (Arc<Held>, ordo_host::supervisor::Supervisor) {
        use ordo_host::supervisor::{Plan, Supervisor, Timing};
        let held = Arc::new(Held {
            clock: ordo_host::workers::TriggersClock::new(s.rt.routines.clone()),
            looks: Default::default(),
            end: tokio::sync::Semaphore::new(0),
        });
        let plan = Plan {
            workers: vec![held.clone()],
            timing: Timing {
                leader_tick: Duration::from_millis(100),
                ..Default::default()
            },
            ..Default::default()
        };
        let sup = Supervisor::start(
            pool.clone(),
            s.rt.keys.clone(),
            s.rt.deployment.clone(),
            s.rt.metrics.clone(),
            s.rt.space.clone(),
            pg_cfg(db),
            plan,
        );
        (held, sup.await.expect("starts"))
    }

    async fn looked(&self, times: u64) -> bool {
        let seen = || async { self.looks.load(std::sync::atomic::Ordering::SeqCst) >= times };
        wait_until(Duration::from_secs(20), seen).await
    }
}

/// The reason and the count of each skip of the tenant `fine`.
async fn why_skipped(pool: &Pool) -> Vec<(String, u64)> {
    let all = ordo_host::routines::skips(pool, "fine").await.unwrap();
    all.into_iter().map(|k| (k.reason, k.count)).collect()
}

/// Review of PR 321. The lead is lost and is back before the clock's next
/// pass, so its loop never sees that it was gone. No replica had a clock at
/// work all that time, and the record said that a look was late.
#[tokio::test(flavor = "multi_thread")]
async fn runs_due_while_the_lead_was_lost_and_regained_are_missed_and_not_late() {
    const DB: &str = "ordo_rt_routine_lead_back";
    let s = several_of(DB, EACH_SECOND, &["fine"]).await;
    let pool = standing_still(&s, DB).await;
    let (held, sup) = Held::start(&s, &pool, DB).await;
    let looked = held.looked(1).await;

    // 6096213 is `LEAD_NS` in `ordo_pool::jobs`.
    let killed = pool
        .rows(
            "SELECT pg_terminate_backend(pid) FROM pg_locks \
             WHERE locktype = 'advisory' AND classid = 6096213 \
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
        )
        .await
        .expect("asked");
    let back = wait_until(Duration::from_secs(20), || async {
        sup.is_leader() && sup.overview()["leadership"]["changes"].as_u64() >= Some(3)
    })
    .await;
    later(&pool, Duration::from_secs(3)).await.unwrap();
    held.end.add_permits(1);
    let again = held.looked(2).await;
    let (why, shown) = (why_skipped(&pool).await, sup.overview());
    held.end.add_permits(100);
    sup.shutdown(Duration::from_secs(5)).await;
    goes_on(&pool, DB).await;
    assert!(looked && back && again, "{looked} {back} {again} {shown}");
    assert_eq!(killed.len(), 1, "the leader's session");
    assert_eq!(why, [("missed".to_string(), 2)]);
}

/// Review of PR 321. The runs are queued, and then the read of what is due
/// next fails. The pass counted as failed: it was put off, and what fell due
/// meanwhile was recorded as if nothing could start it.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_that_queued_its_runs_worked_though_the_next_due_time_cannot_be_read() {
    const DB: &str = "ordo_rt_routine_due_unread";
    let s = several_of(DB, EACH_SECOND, &["fine"]).await;
    let pool = standing_still(&s, DB).await;
    // The schedules are gone once the runs are queued.
    pool.rows(
        "CREATE FUNCTION public.hide() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
           ALTER TABLE IF EXISTS \"$schedules\" RENAME TO \"hidden\"; RETURN NEW; END $$; \
         CREATE TRIGGER hide BEFORE INSERT ON \"$triggerruns\" \
           FOR EACH ROW EXECUTE FUNCTION public.hide()",
    )
    .await
    .expect("the trigger");
    later(&pool, Duration::from_secs(1)).await.unwrap();
    let (held, sup) = Held::start(&s, &pool, DB).await;
    let looked = held.looked(1).await;
    let shown = sup.health()["test.held"].clone();
    let hidden = pool.table_exists("hidden").await.expect("asked");
    pool.rows(
        "DROP TRIGGER hide ON \"$triggerruns\"; \
         ALTER TABLE IF EXISTS \"hidden\" RENAME TO \"$schedules\"",
    )
    .await
    .expect("they are back");
    later(&pool, Duration::from_secs(3)).await.unwrap();
    held.end.add_permits(1);
    let again = held.looked(2).await;
    let why = why_skipped(&pool).await;
    held.end.add_permits(100);
    sup.shutdown(Duration::from_secs(5)).await;
    goes_on(&pool, DB).await;
    assert!(hidden, "the read did not fail");
    assert!(looked && again, "{looked} {again} {shown}");
    assert_eq!(shown["failures"], 0, "{shown}");
    assert_eq!(why, [("late".to_string(), 2)]);
}

/// Review of PR 306. The lead goes to a replica whose clock is an hour ahead.
/// It called a run late that was on time, and skipped it. The database here
/// is an hour behind this process, which is the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_replicas_own_clock_makes_no_run_late() {
    const DB: &str = "ordo_rt_routine_skew";
    const HOURLY: &str = "routine sweep {
  trigger every 1h
  run:
    set orders(status == \"new\") { status: \"seen\" }
}";
    let s = several_of(DB, HOURLY, &["fine"]).await;
    s.pool
        .rows(&format!(
            "CREATE OR REPLACE FUNCTION public.clock_timestamp() RETURNS timestamptz LANGUAGE sql \
               AS $$ SELECT pg_catalog.clock_timestamp() - interval '1 hour' $$; \
             ALTER DATABASE {DB} SET search_path = public, pg_catalog"
        ))
        .await
        .expect("the database's clock");
    let pool = ordo_exec::Pool::connect(pg_cfg(DB)).await.expect("a pool");
    let behind = pool.now_secs().await.expect("its time");
    let schedules = &s.rt.routines.current().clock;
    ordo_exec::triggers::register_clock(&pool, schedules, behind)
        .await
        .unwrap();
    pool.rows(&format!(
        "DELETE FROM \"$routineskips\"; DELETE FROM \"$triggerruns\"; \
         UPDATE \"$schedules\" SET \"next_due\" = {} WHERE \"name\" LIKE '%sweep%'",
        behind - 1
    ))
    .await
    .unwrap();
    let clock = ordo_host::workers::TriggersClock::new(s.rt.routines.clone());
    let sup = ordo_host::supervisor::Supervisor::start(
        pool.clone(),
        s.rt.keys.clone(),
        s.rt.deployment.clone(),
        s.rt.metrics.clone(),
        s.rt.space.clone(),
        pg_cfg(DB),
        ordo_host::supervisor::Plan {
            workers: vec![Arc::new(clock)],
            ..Default::default()
        },
    )
    .await
    .expect("starts");
    let shown = || sup.health()["triggers.clock"].clone();
    let ran = wait_until(Duration::from_secs(20), || async {
        shown()["units"].as_u64() > Some(0)
    })
    .await;
    sup.shutdown(Duration::from_secs(5)).await;
    let skips = ordo_host::routines::skips(&pool, "fine").await.unwrap();
    pool.rows(&format!(
        "ALTER DATABASE {DB} RESET search_path; DROP FUNCTION public.clock_timestamp()"
    ))
    .await
    .unwrap();
    assert!(ran, "{} {skips:?}", shown());
    assert!(skips.is_empty(), "{skips:?}");
}

/// Review of PR 302. Every write of a table is refused. Each tenant with work
/// was set aside for it, the idle one was served, and health said `ok`.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_every_tenant_with_work_meets_is_the_jobs_fault() {
    let s = several("ordo_rt_routine_shared", &["spoiled", "fine"]).await;
    let refuses = NO_RUN_FOR_SPOILED.replace("NEW.\"space\" = 'spoiled'", "true");
    s.pool.rows(&refuses).await.expect("the trigger");
    let l = s.rt.triggers.listeners[0].key();
    // The first tenant has nothing to do.
    for (i, space) in ["fine", "spoiled"].iter().enumerate() {
        s.pool
            .rows(&format!(
                "INSERT INTO \"$triggerbatches\" VALUES \
                 ('{space}', '{l}', 'b{i}', 1, 1, 'o{i}', '')"
            ))
            .await
            .expect("a batch");
    }
    let workers = ordo_host::workers::TriggersBatch::new(s.rt.routines.clone());
    let sup = ordo_host::supervisor::Supervisor::start(
        s.pool.clone(),
        s.rt.keys.clone(),
        s.rt.deployment.clone(),
        s.rt.metrics.clone(),
        s.rt.space.clone(),
        pg_cfg(&s.dbs[0]),
        ordo_host::supervisor::Plan {
            workers: vec![Arc::new(workers)],
            ..Default::default()
        },
    )
    .await
    .expect("starts");
    let shown = || sup.health()["triggers.batch"].clone();
    let failed = wait_until(Duration::from_secs(20), || async {
        shown()["failures"].as_u64() >= Some(2)
    });
    assert!(failed.await, "{}", shown());
    assert_eq!(sup.failing(), ["triggers.batch"], "{}", shown());

    s.pool
        .rows("DROP TRIGGER no_run ON \"$triggerruns\"")
        .await
        .unwrap();
    let back = wait_until(Duration::from_secs(30), || async {
        shown()["not_done"].is_null() && sup.failing().is_empty()
    });
    assert!(back.await, "{}", shown());
    sup.shutdown(Duration::from_secs(5)).await;
}

// ── triggered functions (plan-backend-functions.md increment 5) ─────────

/// The serving version's functions, loaded as the deploy listener loads
/// them when the door starts.
async fn load_functions(rt: &runtime::Runtime) {
    let live = rt.deployment.current();
    rt.functions
        .reload(&rt.pool, &live.version, &live.fixture.schema)
        .await
        .expect("the functions load");
}

/// Every `$fnruns` row of `function`: wake, principal, outcome, logs and
/// blocked calls, oldest first.
async fn fn_runs(pool: &Pool, function: &str) -> Vec<Vec<String>> {
    match pool
        .rows(&format!(
            "SELECT \"wake\", \"principal\", \"outcome\", \"logs\", \"blocked\" FROM \"$fnruns\" \
             WHERE \"function\" = '{function}' ORDER BY \"seq\""
        ))
        .await
    {
        Ok(rows) => rows
            .into_iter()
            .map(|r| r.into_iter().map(Option::unwrap_or_default).collect())
            .collect(),
        Err(_) => Vec::new(),
    }
}

const DIGEST_FNS: &str = "function digest in shop {
  trigger every 2s
  code \"fn/digest.js\"
}

function onOrder in shop {
  trigger when shop.orders.created
  code \"fn/on-order.js\"
}";

const DIGEST_CODE: &[(&str, &str)] = &[
    (
        "fn/digest.js",
        "export default { async call(input, ctx) {
           console.log(`woken ${input.trigger} attempt ${input.attempt} run ${ctx.runId}`);
           try { await fetch(\"https://not-listed.example.com/digest\"); }
           catch (e) { console.log(\"refused\"); }
           return { sent: false };
         } };",
    ),
    (
        "fn/on-order.js",
        "export default { async call(input, ctx) {
           console.log(`woken ${input.trigger} ids ${input.ids.join(\",\")}`);
           return null;
         } };",
    ),
];

/// A function on a schedule runs per tenant as `function:<name>@<version>`
/// with the trigger as its input, and a call to a host it does not list is
/// refused and kept on the run. A function woken by a change runs for the
/// changed row. Neither is reachable from the page.
#[tokio::test(flavor = "multi_thread")]
async fn a_triggered_function_runs_on_its_schedule_and_on_a_change() {
    const DB: &str = "ordo_rt_fn_triggered";
    let pool = deploy_with_code(DB, DIGEST_FNS, DIGEST_CODE).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    assert_eq!(
        rt.triggers.clock.len(),
        1,
        "the function's schedule is wired"
    );
    assert_eq!(
        rt.triggers.listeners.len(),
        1,
        "the function's listener is wired"
    );
    // `ordo triggers` reads it as live, so it is not retired unforced.
    let live = rt.deployment.current();
    assert_eq!(
        ordo_host::routines::listener_keys(&live.fixture.schema, &live.version),
        std::collections::HashSet::from([rt.triggers.listeners[0].key()])
    );
    // The startup line names them, though the program has no routine.
    assert_eq!(
        ordo_host::routines::describe(&rt.deployment.current().fixture.schema),
        "2 declared: function digest (every 2s); function onOrder (when shop.orders.created)"
    );
    load_functions(&rt).await;
    use ordo_api::functions::FunctionRunner as _;
    assert!(
        rt.functions.spec("digest").is_none(),
        "a triggered function has no door"
    );
    let version = rt.deployment.current().version.clone();
    let sup = rt.start_workers().await.expect("starts");

    let ran = wait_until(Duration::from_secs(25), || async {
        !fn_runs(&pool, "digest").await.is_empty()
    })
    .await;
    assert!(
        ran,
        "the scheduled function never ran; census: {}",
        sup.health()
    );
    let run = &fn_runs(&pool, "digest").await[0];
    assert_eq!(run[0], "trigger");
    assert_eq!(run[1], format!("function:digest@{version}"));
    assert_eq!(run[2], "ok", "{run:?}");
    assert!(
        run[3].contains("woken every 2s attempt 1 run "),
        "{}",
        run[3]
    );
    assert!(run[3].contains("refused"), "{}", run[3]);
    assert!(
        run[4].contains("not-listed.example.com"),
        "the refused call is kept on the run: {}",
        run[4]
    );

    call(&rt, "placeOrder($placed: \"2026-01-02T00:00:00Z\")").await;
    let id = column(&pool, "SELECT \"id\" FROM \"orders\"").await;
    let fired = wait_until(Duration::from_secs(25), || async {
        !fn_runs(&pool, "onOrder").await.is_empty()
    })
    .await;
    assert!(
        fired,
        "the change never woke the function; census: {}",
        sup.health()
    );
    let run = &fn_runs(&pool, "onOrder").await[0];
    assert_eq!(run[1], format!("function:onOrder@{version}"));
    assert!(
        run[3].contains(&format!("woken when shop.orders.created ids {}", id[0])),
        "{}",
        run[3]
    );
    stop(sup).await;
}

/// A function that throws is retried with backoff and dead-lettered at its
/// last attempt, by the same code a routine's run goes through. Each
/// attempt is a `$fnruns` row.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_triggered_function_is_retried_then_dead_lettered() {
    const DB: &str = "ordo_rt_fn_failing";
    let pool = deploy_with_code(
        DB,
        "function flaky in shop {\n  trigger every 1s\n  code \"fn/flaky.js\"\n}",
        &[(
            "fn/flaky.js",
            "export default { async call() { throw new Error(\"the far end is down\"); } };",
        )],
    )
    .await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    load_functions(&rt).await;
    let sup = rt.start_workers().await.expect("starts");
    let attempts = "SELECT coalesce(max(\"attempts\"), 0) FROM \"$triggerruns\"";
    let retried = wait_until(Duration::from_secs(25), || async {
        column(&pool, attempts)
            .await
            .first()
            .and_then(|a| a.parse::<i64>().ok())
            .unwrap_or(0)
            >= 2
    })
    .await;
    assert!(
        retried,
        "the failing run was not retried; census: {}",
        sup.health()
    );
    // Skip the rest of the backoff: the next failure is the last attempt.
    pool.rows(&format!(
        "UPDATE \"$triggerruns\" SET \"attempts\" = {}, \"next_attempt\" = 0 WHERE NOT \"claimed\"",
        ordo_exec::triggers::MAX_ATTEMPTS - 1
    ))
    .await
    .expect("fast-forward");
    let dead = wait_until(Duration::from_secs(25), || async {
        !ordo_exec::triggers::dead_letters(&pool, &ordo_commandlog::SpaceId(SPACE.into()))
            .await
            .unwrap_or_default()
            .is_empty()
    })
    .await;
    assert!(
        dead,
        "the run was never dead-lettered; census: {}",
        sup.health()
    );
    let letters = ordo_exec::triggers::dead_letters(&pool, &ordo_commandlog::SpaceId(SPACE.into()))
        .await
        .expect("dead letters");
    assert!(
        letters[0].reason.contains("function flaky")
            && letters[0].reason.contains("the far end is down"),
        "{letters:?}"
    );
    let runs = fn_runs(&pool, "flaky").await;
    assert!(runs.len() >= 2, "{runs:?}");
    assert!(runs.iter().all(|r| r[2] == "function_error"), "{runs:?}");
    stop(sup).await;
}

/// A paused tenant's function runs are skipped and recorded as a routine's
/// are, unless the function says `nopause`.
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_tenants_triggered_function_is_skipped_and_the_skip_recorded() {
    const DB: &str = "ordo_rt_fn_paused";
    const QUIET: &str = "export default { async call() { return null; } };";
    let pool = deploy_with_code(
        DB,
        "function tick in shop {\n  trigger every 1s\n  code \"fn/tick.js\"\n}\n\n\
         function tickAnyway in shop {\n  trigger every 1s\n  code \"fn/tick.js\"\n  nopause\n}",
        &[("fn/tick.js", QUIET)],
    )
    .await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    load_functions(&rt).await;
    use ordo_host::tenants;
    tenants::ensure_table(&pool).await.expect("registry");
    tenants::reserve(&pool, SPACE, "acme", "operator:routines", 1, None)
        .await
        .expect("reserve");
    tenants::activate(&pool, SPACE, 2).await.expect("activate");
    tenants::pause(
        &pool,
        SPACE,
        tenants::PAUSED_BY_DEPLOYMENT,
        "maintenance",
        3,
    )
    .await
    .expect("pause");
    rt.spaces.hold_paused(ordo_host::pause::PauseRecord {
        space: SPACE.into(),
        at: 3,
        by: tenants::PAUSED_BY_DEPLOYMENT.into(),
        note: "maintenance".into(),
    });
    let sup = rt.start_workers().await.expect("starts");
    let skipped = wait_until(Duration::from_secs(20), || async {
        ordo_host::routines::skips(&pool, SPACE)
            .await
            .map(|s| {
                s.iter()
                    .any(|k| k.routine == "tick" && k.reason == "paused")
            })
            .unwrap_or(false)
    })
    .await;
    assert!(skipped, "no skip was recorded; census: {}", sup.health());
    let anyway = wait_until(Duration::from_secs(20), || async {
        !fn_runs(&pool, "tickAnyway").await.is_empty()
    })
    .await;
    assert!(
        anyway,
        "the nopause function did not run in the paused tenant"
    );
    assert!(
        fn_runs(&pool, "tick").await.is_empty(),
        "the paused tenant's function ran"
    );
    let dead = ordo_exec::triggers::dead_letters(&pool, &ordo_commandlog::SpaceId(SPACE.into()))
        .await
        .expect("dead letters");
    assert!(dead.is_empty(), "{dead:?}");
    stop(sup).await;
}

/// The ops, and the functions that call them. `diary` is guarded: only the
/// person in `who` may read or write a row.
const OPS_FNS: &str = "entity diary {
  who:  text
  body: text
  access read  who == $caller
  access write who == $caller
}

op writeDiary($who: text, $body: text) =
  set diary { who: $who, body: $body }

op pages =
  diary[id, who, body] sort body

op redact =
  set diary(body != \"\") { body: \"redacted\" }

op review =
  set orders(reviewed == false) { reviewed: true }

op archive($id: id) =
  set orders { id: $id, archived: true }

op freshen =
  set lines(stale == true) { stale: false }

op bump =
  set counters(n >= 0) { n: 100 }

op allOrders =
  orders[id, status] sort id

op allCounters =
  counters[id, n] sort n

function nightly in shop {
  trigger every 1h
  code \"fn/nightly.js\"
  uses writeDiary, pages, redact
}

function onOrder in shop {
  trigger when shop.orders.created
  code \"fn/on-order.js\"
  uses review, archive, freshen, bump, allOrders, allCounters
}

function onOrderWide in shop {
  trigger when shop.orders.created
  code \"fn/wide.js\"
  uses review, addCounter
  unguarded
}

function slow in shop {
  trigger every 1h
  code \"fn/slow.js\"
  limit wall 1s
}";

const OPS_CODE: &[(&str, &str)] = &[
    (
        "fn/nightly.js",
        "export default { async call(input, ctx) {
           await ctx.op(\"writeDiary\", { who: \"ana\", body: \"digest\" });
           const rows = await ctx.op(\"pages\", {});
           console.log(`${ctx.trigger} read ${rows.map((r) => r.body).join(\",\")}`);
           try { await ctx.op(\"placeOrder\", { placed: \"2026-01-01T00:00:00Z\" }); }
           catch (e) { console.log(`refused ${e.code}`); }
           await ctx.op(\"redact\", {});
         } };",
    ),
    (
        "fn/on-order.js",
        "export default { async call(input, ctx) {
           await ctx.op(\"review\", {});
           for (const id of (await ctx.op(\"allOrders\", {})).map((r) => r.id)) {
             console.log(`saw ${id}`);
             await ctx.op(\"archive\", { id });
           }
           // An order the change did not touch, named by its id.
           const other = \"OTHER\";
           await ctx.op(\"archive\", { id: other });
           await ctx.op(\"freshen\", {});
           await ctx.op(\"bump\", {});
           console.log(`${ctx.trigger} counters ${(await ctx.op(\"allCounters\", {})).length}`);
         } };",
    ),
    (
        "fn/wide.js",
        "export default { async call(input, ctx) {
           await ctx.op(\"review\", {});
           await ctx.op(\"addCounter\", { n: 7, d: 7 });
         } };",
    ),
    (
        "fn/slow.js",
        "export default { async call() { for (;;) {} } };",
    ),
];

/// One run of `function`, handed to the runner as the worker hands it, for
/// the rows `ids`.
async fn run_function(rt: &runtime::Runtime, function: &str, ids: &[String]) -> Result<(), String> {
    run_function_on(rt, rt.functions.clone(), function, ids)
        .await
        .map_err(|e| e.to_string())
}

/// [`run_function`] on a given engine, with the failure as the worker reads it.
async fn run_function_on(
    rt: &runtime::Runtime,
    functions: Arc<ordo_host::functions::HostFunctions>,
    function: &str,
    ids: &[String],
) -> Result<(), ordo_fault::Fail> {
    use ordo_host::routines::{trigger_key, FunctionSlot, RoutineRunner};
    let live = rt.deployment.current();
    let decl = live
        .fixture
        .schema
        .functions
        .iter()
        .find(|f| f.name.name == function)
        .expect("declared");
    let (trigger, _) = decl.trigger.as_ref().expect("a trigger");
    let slot = FunctionSlot::default();
    assert!(slot.set(functions).is_ok());
    let runner = RoutineRunner {
        spaces: rt.spaces.clone(),
        each_max: 500,
        mail: false,
        functions: slot,
    };
    let run = ordo_exec::triggers::Run {
        space: ordo_commandlog::SpaceId(SPACE.into()),
        run_key: format!("run-{function}"),
        listener: trigger_key(function, trigger, "shop", &live.version),
        attempts: 1,
        batch: String::new(),
        ids: ids.to_vec(),
        events: Vec::new(),
    };
    runner
        .run(&run, &rt.pool, &|| 1_800_000_000, None)
        .await
        .map(|_| ())
}

/// Every command group in the tenant's chain made by `function` itself.
async fn function_groups(pool: &Pool, function: &str) -> Vec<ordo_commandlog::CommandGroup> {
    let store =
        ordo_exec::commandlog::PgStore::new(pool.clone(), tokio::runtime::Handle::current());
    store
        .try_entries(&ordo_commandlog::SpaceId(SPACE.into()), 0, 10_000)
        .await
        .expect("the chain reads")
        .into_iter()
        .map(|e| e.group)
        .filter(|g| {
            g.actor
                .to_string()
                .starts_with(&format!("function:{function}@"))
        })
        .collect()
}

/// A function on a schedule writes and reads through the ops in its `uses`
/// as `function:<name>@<version>`, with guards passing: it reads and
/// changes a row only `ana` may touch, holding no person's authority. An op
/// not in `uses` is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_scheduled_function_writes_through_its_ops_as_itself() {
    const DB: &str = "ordo_rt_fn_ops_clock";
    let pool = deploy_with_code(DB, OPS_FNS, OPS_CODE).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    load_functions(&rt).await;
    run_function(&rt, "nightly", &[]).await.expect("it runs");

    let run = &fn_runs(&pool, "nightly").await[0];
    let version = rt.deployment.current().version.clone();
    assert_eq!(run[1], format!("function:nightly@{version}"));
    assert_eq!(run[2], "ok", "{run:?}");
    assert!(run[3].contains("schedule read digest"), "{}", run[3]);
    assert!(run[3].contains("refused op_not_in_uses"), "{}", run[3]);
    assert_eq!(
        column(&pool, "SELECT \"body\" FROM \"diary\"").await,
        ["redacted"]
    );
    assert!(column(&pool, "SELECT \"id\" FROM \"orders\"")
        .await
        .is_empty());
    let groups = function_groups(&pool, "nightly").await;
    assert_eq!(groups.len(), 2, "one group per write: {groups:?}");
    assert!(groups
        .iter()
        .all(|g| g.actor == Actor::Function(format!("nightly@{version}"))));
}

/// A function woken by a change reaches, through its ops, the changed rows
/// and one ref away: not another order that matches the op's condition,
/// not one named by its id, and not an entity the change does not lead to.
/// `unguarded` lifts that.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_functions_ops_reach_only_the_changed_rows() {
    const DB: &str = "ordo_rt_fn_ops_change";
    // The code names the untouched order, so it is stored after the seed.
    let pool = deploy_with_code(DB, OPS_FNS, OPS_CODE).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let place = "placeOrder($placed: \"2026-01-02T00:00:00Z\")";
    let made = |v: serde_json::Value| v[0]["created"].as_str().expect("a create").to_string();
    let old = made(call(&rt, place).await);
    let new = made(call(&rt, place).await);
    for order in [&old, &new] {
        call(&rt, &format!("addLine($order: \"{order}\", $qty: 1)")).await;
    }
    call(&rt, "addCounter($n: 1, $d: 1)").await;
    pool.rows(&format!(
        "UPDATE \"$fncode\" SET \"code\" = replace(\"code\", 'OTHER', '{old}')"
    ))
    .await
    .expect("the code names the old order");
    load_functions(&rt).await;

    run_function(&rt, "onOrder", std::slice::from_ref(&new))
        .await
        .expect("it runs");
    let run = &fn_runs(&pool, "onOrder").await[0];
    assert_eq!(run[2], "ok", "{run:?}");
    assert!(run[3].contains(&format!("saw {new}")), "{}", run[3]);
    assert!(!run[3].contains(&format!("saw {old}")), "{}", run[3]);
    assert!(run[3].contains("change counters 0"), "{}", run[3]);
    let changed = "SELECT \"id\" FROM \"orders\" WHERE \"reviewed\" AND \"archived\"";
    let touched = "SELECT \"id\" FROM \"orders\" WHERE \"reviewed\" OR \"archived\"";
    assert_eq!(column(&pool, changed).await, std::slice::from_ref(&new));
    assert_eq!(column(&pool, touched).await, std::slice::from_ref(&new));
    // One ref away: the changed order's line, and not the other's.
    assert_eq!(
        column(&pool, "SELECT \"order\" FROM \"lines\" WHERE NOT \"stale\"").await,
        std::slice::from_ref(&new)
    );
    assert_eq!(column(&pool, "SELECT \"n\" FROM \"counters\"").await, ["1"]);

    // The same change, with the bound lifted on purpose.
    run_function(&rt, "onOrderWide", std::slice::from_ref(&new))
        .await
        .expect("it runs");
    assert_eq!(
        column(&pool, "SELECT count(*) FROM \"orders\" WHERE \"reviewed\"").await,
        ["2"]
    );
    assert_eq!(
        column(&pool, "SELECT \"n\" FROM \"counters\" ORDER BY \"n\"").await,
        ["1", "7"]
    );
}

/// A triggered function over its own `limit wall` ends as
/// `function_timeout`, and the failure the engine keeps says what to raise.
#[tokio::test(flavor = "multi_thread")]
async fn a_triggered_function_over_its_wall_time_names_what_to_raise() {
    const DB: &str = "ordo_rt_fn_ops_wall";
    let pool = deploy_with_code(DB, OPS_FNS, OPS_CODE).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    load_functions(&rt).await;
    let e = run_function(&rt, "slow", &[]).await.expect_err("it loops");
    assert!(
        e.contains("wall time of 1000 ms") && e.contains("`limit wall`"),
        "{e}"
    );
    assert_eq!(fn_runs(&pool, "slow").await[0][2], "function_timeout");
}

struct NoFetch;

#[async_trait::async_trait]
impl ordo_fn::FnFetch for NoFetch {
    async fn fetch(
        &self,
        _: &str,
        _: ordo_fn::FnFetchRequest,
    ) -> Result<ordo_fn::FnFetchResponse, ordo_fn::FetchError> {
        panic!("no outbound call here")
    }

    async fn mac(
        &self,
        _space: &str,
        _req: ordo_fn::FnMacRequest,
    ) -> Result<ordo_fn::FnMacAnswer, ordo_fn::FetchError> {
        panic!("this double holds no secret")
    }
}

/// A replica that runs all the calls it may puts a triggered run back, with
/// no attempt counted, and runs it once a slot is free.
#[tokio::test(flavor = "multi_thread")]
async fn a_triggered_run_waits_out_a_full_replica_and_loses_no_attempt() {
    const DB: &str = "ordo_rt_fn_full_replica";
    let pool = deploy_with_code(DB, DIGEST_FNS, DIGEST_CODE).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    load_functions(&rt).await;
    // Another tenant's calls hold every slot, with nothing set.
    let host = rt.functions.host().await.expect("the engine starts");
    let mut full: Vec<_> = (0..host.config().per_process)
        .map(|_| host.slot("spc_other").expect("a tenant alone has them all"))
        .collect();
    let refused = host.slot(SPACE).expect_err("a page call does not wait");
    assert!(
        refused.to_string().contains("ORDO_FN_PER_REPLICA is 100;"),
        "{refused}"
    );
    let sup = rt.start_workers().await.expect("starts");
    call(&rt, "placeOrder($placed: \"2026-01-02T00:00:00Z\")").await;
    let put_back = wait_until(Duration::from_secs(30), || async {
        column(
            &pool,
            "SELECT \"run_key\" FROM \"$triggerruns\" \
             WHERE \"listener\" LIKE 'onOrder%' AND \"spared\" >= 2",
        )
        .await
        .len()
            == 1
    })
    .await;
    assert!(
        put_back,
        "the run was not put back twice; census: {}",
        sup.health()
    );
    assert!(fn_runs(&pool, "onOrder").await.is_empty(), "it has not run");
    full.pop();
    let ran = wait_until(Duration::from_secs(30), || async {
        !fn_runs(&pool, "onOrder").await.is_empty()
    })
    .await;
    assert!(ran, "it never ran; census: {}", sup.health());
    assert_eq!(fn_runs(&pool, "onOrder").await[0][2], "ok");
    let attempt = column(
        &pool,
        "SELECT \"attempt\" FROM \"$fnruns\" WHERE \"function\" = 'onOrder'",
    )
    .await;
    assert_eq!(
        attempt,
        ["1"],
        "the times it was put back count for nothing"
    );
    drop(full);
    stop(sup).await;
}

/// A run the engine has no room for, or whose function this node has not
/// loaded, executed nothing. It answers its store's class, which the worker
/// puts back with no attempt counted, and leaves no `$fnruns` row.
#[tokio::test(flavor = "multi_thread")]
async fn a_triggered_function_with_no_room_or_not_loaded_is_not_a_failed_run() {
    const DB: &str = "ordo_rt_fn_no_room";
    let pool = deploy_with_code(DB, OPS_FNS, OPS_CODE).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    let full = Arc::new(ordo_host::functions::HostFunctions::new(
        ordo_fn::HostConfig {
            per_space: Some(0),
            ..ordo_fn::HostConfig::default()
        },
        Default::default(),
        rt.spaces.clone(),
        pool.clone(),
        Arc::new(NoFetch),
        Arc::new(ordo_host::functions::NoCallScrub),
    ));
    let not_loaded = run_function_on(&rt, full.clone(), "nightly", &[])
        .await
        .expect_err("no code is loaded");
    assert!(
        not_loaded.store_class().is_some() && not_loaded.to_string().contains("not loaded yet"),
        "{not_loaded}"
    );
    let live = rt.deployment.current();
    full.reload(&pool, &live.version, &live.fixture.schema)
        .await
        .expect("the functions load");
    let busy = run_function_on(&rt, full, "nightly", &[])
        .await
        .expect_err("the tenant has no room");
    assert_eq!(
        busy.store_class(),
        Some(ordo_fault::FaultClass::Busy),
        "{busy}"
    );
    assert!(
        busy.to_string().contains("ORDO_FN_PER_TENANT is 0;"),
        "the refusal names the setting and its value: {busy}"
    );
    assert!(fn_runs(&pool, "nightly").await.is_empty());
}

// ── replaying a dead letter (`plan-host-jobs.md`, C8) ────────────────────

const DEPLOYMENT_OWNER: &str = "usr_owner";

/// The deployment owner's op, as the door of `rt` answers it. Each value is a
/// replica's: 2 of them share nothing but the database.
fn replays(
    rt: &runtime::Runtime,
) -> (
    ordo_host::command_log_ops::CommandLogOps,
    Arc<ordo_secevent::Recorder>,
) {
    let stream = Arc::new(ordo_secevent::Recorder::default());
    let ops = ordo_host::command_log_ops::CommandLogOps {
        control: rt.pool.clone(),
        pools: rt.spaces.pools().clone(),
        home: "home".into(),
        served: Arc::new(|_: &str| None),
        spaces: rt.spaces.clone(),
        pipeline: None,
        verifier: None,
        log_keys: Default::default(),
        stream: Some(stream.clone()),
        now: Arc::new(|| 1_800_000_000),
    };
    (ops, stream)
}

async fn replay(
    ops: &ordo_host::command_log_ops::CommandLogOps,
    mut ask: serde_json::Value,
) -> Result<serde_json::Value, ordo_api::ExecError> {
    if ask["tenant"].is_null() {
        ask["tenant"] = serde_json::json!(SPACE);
    }
    let bound = ordo_api::BoundParams(ask.as_object().expect("an object").clone());
    let op = ordo_host::command_log_ops::REPLAY_DEAD_LETTERS;
    let out = ops.execute(op, "home", &bound, DEPLOYMENT_OWNER).await?;
    Ok(out.rows[0].clone())
}

async fn bury(pool: &Pool, listener: &str, key: &str) {
    pool.rows(&format!(
        "INSERT INTO \"$deadletters\" (\"space\", \"run_key\", \"listener\", \"payload\", \
           \"attempts\", \"at\", \"reason\") \
         VALUES ('{SPACE}', '{key}', '{listener}', 'clock-1', 5, 1700000000, 'the reason')"
    ))
    .await
    .expect("a dead letter");
}

async fn buried(pool: &Pool) -> Vec<String> {
    column(
        pool,
        "SELECT \"run_key\" FROM \"$deadletters\" ORDER BY \"run_key\"",
    )
    .await
}

/// 2 replicas are asked to replay one dead letter at the same moment. One
/// does. The run commits once, the record says who replayed it and when, and
/// a letter that is replayed is not there to replay again.
#[tokio::test(flavor = "multi_thread")]
async fn a_dead_letter_replayed_by_2_callers_runs_once_and_is_recorded() {
    const DB: &str = "ordo_rt_replay_once";
    const KEY: &str = "clock-9:tick@v";
    let pool = deploy(DB, APPENDS).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    call(&rt, "addCounter($n: 7, $d: 7)").await;
    register_tenant(&pool).await;
    bury(&pool, "routine:tick", KEY).await;

    let ((a, heard), (b, _)) = (replays(&rt), replays(&rt));
    let ask = serde_json::json!({ "run": KEY });
    let (one, two) = tokio::join!(replay(&a, ask.clone()), replay(&b, ask.clone()));
    let (done, refused) = match (one, two) {
        (Ok(done), Err(e)) | (Err(e), Ok(done)) => (done, e),
        both => panic!("one of 2 replays it: {both:?}"),
    };
    assert_eq!(refused.code, ordo_api::ErrorCode::NotFound, "{refused:?}");
    assert_eq!(done["replayed"][0]["run"], KEY, "{done}");
    assert_eq!(done["replayed"][0]["reason"], "the reason", "{done}");
    assert!(buried(&pool).await.is_empty());

    let sup = rt.start_workers().await.expect("starts");
    assert!(drained(&pool).await, "the run finishes");
    assert_eq!(routine_groups(&pool, "tick").await.len(), 1);
    // A letter of a run that had committed after all changes nothing.
    bury(&pool, "routine:tick", KEY).await;
    replay(&a, ask).await.expect("replayed");
    assert!(drained(&pool).await, "the repeat finishes");
    assert_eq!(routine_groups(&pool, "tick").await.len(), 1);
    assert!(buried(&pool).await.is_empty());
    stop(sup).await;

    // The deployment's record committed with the replay.
    let stored =
        ordo_exec::secevent::PgSecurityStore::new(pool.clone(), tokio::runtime::Handle::current())
            .try_entries(&ordo_secevent::Scope::Deployment, 0, 1000)
            .await
            .expect("the stream reads");
    let stored = format!("{stored:?}");
    for part in [
        "dead-letter-replayed",
        DEPLOYMENT_OWNER,
        "attempts=5 dead_since=1700000000 reason=the_reason",
    ] {
        assert!(stored.contains(part), "{part}: {stored}");
    }
    // The tenant's own goes through the recorder of the door that replayed.
    let heard = format!(
        "{:?}",
        heard.drain_all(ordo_commandlog::Timestamp(1_900_000_000))
    );
    assert!(heard.contains("dead-letter-replayed"), "{heard}");
    // The tenant reads that one, and a run's reason may be a lower layer's.
    assert!(!heard.contains("the_reason"), "{heard}");
}

/// What a replay would only skip stays a dead letter: a run whose routine the
/// tenant's version does not declare, or declares under another trigger, and
/// any run of a paused tenant. The refusal says why.
#[tokio::test(flavor = "multi_thread")]
async fn a_dead_letter_that_would_be_skipped_is_refused_and_stays() {
    const DB: &str = "ordo_rt_replay_refused";
    let anyway = "routine tickAnyway {
  trigger every 1h
  run nopause:
    set counters { n: 2, d: 2 }
}";
    let pool = deploy(DB, &format!("{APPENDS}\n\n{anyway}")).await;
    let rt = runtime::assemble(config(DB)).await.expect("assembles");
    call(&rt, "addCounter($n: 7, $d: 7)").await;
    register_tenant(&pool).await;
    bury(&pool, "routine:gone", "clock-1:gone@v").await;
    bury(&pool, "routine:tick", "clock-2:tick@v").await;
    bury(&pool, "tick:*.orders.created", "b-3:tick@v").await;
    let all = buried(&pool).await;
    let (ops, heard) = replays(&rt);
    let version = rt.deployment.current().version.clone();
    for (ask, names) in [
        (
            serde_json::json!({ "run": "clock-1:gone@v" }),
            "routine:gone",
        ),
        (serde_json::json!({ "routine": "gone" }), "`gone`"),
        (
            serde_json::json!({ "run": "b-3:tick@v" }),
            "tick:*.orders.created",
        ),
    ] {
        let e = replay(&ops, ask).await.expect_err("it would run nothing");
        assert_eq!(e.code, ordo_api::ErrorCode::TenantRefused, "{e:?}");
        assert!(e.message.contains(names), "{}", e.message);
        assert!(e.message.contains(&version), "{}", e.message);
    }
    for ask in [
        serde_json::json!({}),
        serde_json::json!({ "run": "clock-2:tick@v", "routine": "tick" }),
    ] {
        let e = replay(&ops, ask).await.expect_err("one of the 2");
        assert_eq!(e.code, ordo_api::ErrorCode::InvalidParam, "{e:?}");
    }

    // Paused in the registry, which this replica has not heard of yet.
    pause_registered(&pool, &rt, 3).await;
    rt.spaces.replace_paused(Vec::new());
    for ask in [
        serde_json::json!({ "run": "clock-2:tick@v" }),
        serde_json::json!({ "routine": "tick" }),
    ] {
        let e = replay(&ops, ask).await.expect_err("the tenant is paused");
        assert!(format!("{e:?}").to_lowercase().contains("paused"), "{e:?}");
    }
    assert_eq!(buried(&pool).await, all, "nothing was replayed");
    // A name that is no tenant's is refused before all that, and recorded.
    let nobody = serde_json::json!({ "tenant": "nobody", "run": "clock-2:tick@v" });
    let e = replay(&ops, nobody).await.expect_err("no such tenant");
    assert_eq!(e.code, ordo_api::ErrorCode::NotFound, "{e:?}");
    let heard = format!(
        "{:?}",
        heard.drain_all(ordo_commandlog::Timestamp(1_900_000_000))
    );
    for part in [
        "space=nobody run=clock-2:tick@v result=refused",
        "routine=tick result=refused",
    ] {
        assert!(heard.contains(part), "{part}: {heard}");
    }

    // A `nopause` routine runs in the paused tenant, so its letters are
    // replayed there, and the run is not skipped.
    bury(&pool, "routine:tickAnyway", "clock-4:tickAnyway@v").await;
    bury(&pool, "routine:tickAnyway", "clock-5:tickAnyway@v").await;
    for ask in [
        serde_json::json!({ "run": "clock-4:tickAnyway@v" }),
        serde_json::json!({ "routine": "tickAnyway" }),
    ] {
        let done = replay(&ops, ask).await.expect("it says nopause");
        assert_eq!(done["replayed"].as_array().map(Vec::len), Some(1), "{done}");
    }
    assert_eq!(buried(&pool).await, all);
    let sup = rt.start_workers().await.expect("starts");
    assert!(drained(&pool).await, "the runs finish");
    stop(sup).await;
    assert_eq!(routine_groups(&pool, "tickAnyway").await.len(), 2);

    // Once it is resumed the routine's own letter goes. The one of a trigger
    // it had before stays, and the answer counts it.
    resume_tenant(&pool, &rt, 4).await;
    let done = replay(&ops, serde_json::json!({ "routine": "tick" }))
        .await
        .expect("replayed");
    assert_eq!(done["replayed"].as_array().map(Vec::len), Some(1), "{done}");
    assert_eq!(
        (&done["left"], &done["otherTrigger"]),
        (&0.into(), &1.into())
    );
    assert_eq!(buried(&pool).await, ["b-3:tick@v", "clock-1:gone@v"]);
}
