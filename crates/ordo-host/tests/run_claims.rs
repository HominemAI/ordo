//! A run whose replica stops is run by another
//! (`docs/plan-run-claims.md` section 11, tests 11 to 16 and 18 to 22; board task
//! `a-routine-run-claimed-by-a`).
//!
//! Each replica here is a tokio runtime of its own with its own pool and
//! supervisor. A kill is that runtime torn down: its tasks end where they
//! stand, nothing is released and nothing more is renewed, which is all the
//! database sees of a killed process.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ordo_commandlog::SpaceId;
use ordo_exec::lease::{BootId, Leases};
use ordo_exec::triggers::{self, Listener, Run};
use ordo_exec::{sql_lit, Pool, PoolConfig, PoolError};
use ordo_host::metrics::Metrics;
use ordo_host::routines::{LiveRoutines, TriggerWiring};
use ordo_host::supervisor::{
    BoxFut, Cadence, Plan, Progress, RunHandler, Start, Supervisor, Timing, Worker, WorkerCtx,
    WorkerError,
};
use ordo_host::trigger_runs::{ClaimSettings, TriggersAdopt, TriggersRenew, TriggersRunner};
use ordo_host::workers::TriggersBatch;

const SPACE: &str = "acme";

fn pg_cfg(db: &str) -> PoolConfig {
    PoolConfig {
        db: db.to_string(),
        size: 4,
        ..PoolConfig::from_env()
    }
}

/// An empty database with the platform's tables.
async fn database(db: &str) -> Pool {
    let _ = ordo_conformance::Pg::named(db);
    let pool = Pool::connect(pg_cfg(db)).await.expect("pool");
    for t in [
        "$triggerruns",
        "$triggerbatches",
        "$triggerdrains",
        "$deadletters",
    ] {
        // Not a DELETE: a test that failed can leave its row trigger behind.
        pool.rows(&format!("TRUNCATE \"{t}\"")).await.unwrap();
    }
    pool
}

async fn cell(pool: &Pool, sql: &str) -> String {
    pool.rows(sql)
        .await
        .expect("query")
        .first()
        .and_then(|r| r.first().cloned().flatten())
        .unwrap_or_default()
}

async fn queued(pool: &Pool) -> usize {
    cell(pool, "SELECT count(*) FROM \"$triggerruns\"")
        .await
        .parse()
        .unwrap()
}

async fn enqueue(pool: &Pool, key: &str) {
    pool.rows(&format!(
        "INSERT INTO \"$triggerruns\" (\"space\", \"run_key\", \"listener\", \"payload\") \
         VALUES ('{SPACE}', {}, 'l', 'b')",
        sql_lit(key)
    ))
    .await
    .expect("enqueued");
}

async fn dead(pool: &Pool) -> Vec<triggers::DeadLetter> {
    triggers::dead_letters(pool, &SpaceId(SPACE.into()))
        .await
        .expect("dead letters")
}

/// The lease, in seconds, of a test whose runs must end by some other way
/// than their lease ending.
const LEASE: u64 = 30;

/// How long a test waits for what must happen. Far more than a slow machine
/// needs, and less than [`LEASE`], so a run that was only freed by its lease
/// ending is not taken for one that went as it should.
const SOON: Duration = Duration::from_secs(LEASE - 5);

async fn until<F, Fut>(limit: Duration, what: &str, mut done: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + limit;
    while !done().await {
        assert!(Instant::now() < deadline, "not within {limit:?}: {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// What a handler does with each run, after writing it down.
type Act = Arc<dyn Fn(&Run, &Pool) -> BoxFut<'static, Result<(), ordo_fault::Fail>> + Send + Sync>;

/// Finish at once.
fn finishes() -> Act {
    Arc::new(|_, _| Box::pin(async { Ok(()) }))
}

/// Never end.
fn hangs() -> Act {
    Arc::new(|_, _| Box::pin(std::future::pending()))
}

/// What the handler waits for before a body begins, as a routine waits for a
/// connection: this many at once, each for at most 2 s, then busy.
type Gate = Arc<tokio::sync::Semaphore>;

/// The pool's refusal, as a handler answers it.
fn busy(e: PoolError) -> ordo_fault::Fail {
    ordo_exec::store_fault(e).into()
}

/// A tenant whose database cannot be reached until the flag says so.
type Away = (&'static str, Arc<std::sync::atomic::AtomicBool>);

struct Handler {
    act: Act,
    gate: Option<Gate>,
    away: Option<Away>,
    began: Mutex<Vec<Run>>,
    /// Bodies cut before they ended.
    cut: Arc<AtomicUsize>,
    running: AtomicUsize,
    /// The most bodies running at once.
    peak: AtomicUsize,
    /// What it answers when asked whether a run committed, in turn. `None`
    /// is a read that failed. It answers no when they are used up.
    committed: Mutex<Vec<Option<bool>>>,
}

struct CountCut(Option<Arc<AtomicUsize>>);
impl Drop for CountCut {
    fn drop(&mut self) {
        if let Some(n) = &self.0 {
            n.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl RunHandler for Handler {
    fn handle<'a>(
        &'a self,
        run: &'a Run,
        ctx: &'a WorkerCtx,
    ) -> BoxFut<'a, Result<(), ordo_fault::Fail>> {
        Box::pin(async move {
            self.began.lock().unwrap().push(run.clone());
            let running = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(running, Ordering::SeqCst);
            let mut cut = CountCut(Some(self.cut.clone()));
            let out = (self.act)(run, &ctx.pool).await;
            self.running.fetch_sub(1, Ordering::SeqCst);
            cut.0 = None;
            out
        })
    }

    fn committed<'a>(&'a self, _run: &'a Run) -> BoxFut<'a, Result<bool, ordo_fault::Fail>> {
        let mut answers = self.committed.lock().unwrap();
        let next = match answers.is_empty() {
            true => Some(false),
            false => answers.remove(0),
        };
        Box::pin(async move { next.ok_or_else(|| "the log did not answer".into()) })
    }

    fn carry_out<'a>(
        &'a self,
        run: &'a Run,
        ctx: &'a WorkerCtx,
        start: &'a Start,
    ) -> BoxFut<'a, Result<(), ordo_fault::Fail>> {
        Box::pin(async move {
            if let Some((tenant, back)) = &self.away {
                if run.space.0 == *tenant && !back.load(Ordering::SeqCst) {
                    return Err(busy(PoolError::db("connection refused")));
                }
            }
            // The run that stops its replica gets through at once, so what is
            // claimed beside it is still waiting when it does.
            let gate = self.gate.as_ref().filter(|_| run.run_key != "a_poison");
            let _room = match gate {
                None => None,
                Some(gate) => Some(
                    tokio::time::timeout(Duration::from_secs(2), gate.acquire())
                        .await
                        .map_err(|_| busy(PoolError::Saturated))?
                        .unwrap(),
                ),
            };
            start.begin().await?;
            self.handle(run, ctx).await
        })
    }
}

/// How a replica runs.
struct With {
    timing: Timing,
    act: Act,
    gate: Option<Gate>,
    away: Option<Away>,
    settings: ClaimSettings,
    lease: Duration,
    /// Whether its claims are renewed. A frozen process renews nothing.
    renews: bool,
    /// How often it looks for due runs, when not as often as it does by itself.
    looks_every: Option<Duration>,
    /// How long it leaves runs an older version claimed.
    adopts: Option<u64>,
    listeners: Vec<Listener>,
    /// Workers beside the trigger ones.
    others: Vec<Arc<dyn Worker>>,
    /// [`Handler::committed`].
    committed: Vec<Option<bool>>,
}

impl With {
    fn new(act: Act, lease_secs: u64) -> With {
        With {
            timing: Default::default(),
            act,
            gate: None,
            away: None,
            settings: ClaimSettings::default(),
            lease: Duration::from_secs(lease_secs),
            renews: true,
            looks_every: None,
            adopts: None,
            listeners: Vec::new(),
            others: Vec::new(),
            committed: Vec::new(),
        }
    }
}

struct Replica {
    rt: Option<tokio::runtime::Runtime>,
    sup: Arc<Supervisor>,
    handler: Arc<Handler>,
    metrics: Arc<Metrics>,
    leases: Arc<Leases>,
    /// The pool runs and requests share here.
    pool: Pool,
}

impl Replica {
    async fn start(db: &str, with: With) -> Replica {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a runtime");
        let handler = Arc::new(Handler {
            act: with.act,
            gate: with.gate,
            away: with.away,
            began: Mutex::default(),
            cut: Arc::default(),
            running: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            committed: Mutex::new(with.committed),
        });
        let metrics = Arc::new(Metrics::new());
        let (db, h, m) = (db.to_string(), handler.clone(), metrics.clone());
        let leases = Leases::new(triggers::RUNS, BootId::mint(), with.lease);
        let claims = leases.clone();
        let (sup, pool) = rt
            .spawn(async move {
                let pool = Pool::connect(pg_cfg(&db)).await.expect("pool");
                let space = ordo_crypto::SpaceId(SPACE.into());
                let keys: Arc<dyn ordo_crypto::KeyProvider> =
                    Arc::new(ordo_crypto::TestProvider::with_space(SPACE));
                let deployment =
                    ordo_host::deploy::Deployment::empty(space.clone(), pool.clone(), keys.clone())
                        .expect("an empty deployment");
                let wiring = TriggerWiring {
                    listeners: with.listeners.clone(),
                    clock: Vec::new(),
                    handler: Some(h),
                    tenants: None,
                };
                let live = Arc::new(LiveRoutines::fixed(
                    wiring,
                    ordo_host::spaces::Spaces::new(deployment.clone()),
                ));
                let queue = Pool::connect_without_ddl(with.settings.queue_pool(&pg_cfg(&db)))
                    .await
                    .expect("the queue's pool");
                let mut workers: Vec<Arc<dyn Worker>> = vec![
                    Arc::new(TriggersBatch { live: live.clone() }),
                    Arc::new(TriggersRunner::new(
                        live,
                        claims.clone(),
                        queue.clone(),
                        with.settings,
                    )),
                ];
                if with.renews {
                    workers.push(Arc::new(TriggersRenew::new(claims, queue.clone())));
                }
                workers.extend(with.others);
                if let Some(grace_secs) = with.adopts {
                    workers.push(Arc::new(TriggersAdopt {
                        grace_secs,
                        every: Duration::from_millis(200),
                        queue,
                    }));
                }
                // A replica that renews nothing is slow to claim again too, as
                // a frozen one is, so the other replica gets the run.
                let frozen = (!with.renews).then_some(Duration::from_secs(4));
                let ticks = with.looks_every.or(frozen);
                let ticks = ticks.map(|every| ("triggers.runner".to_string(), every));
                let plan = Plan {
                    workers,
                    ticks: ticks.into_iter().collect(),
                    timing: with.timing,
                    ..Plan::default()
                };
                let shared = pool.clone();
                let sup = Supervisor::start(pool, keys, deployment, m, space, pg_cfg(&db), plan)
                    .await
                    .expect("the supervisor starts");
                (sup, shared)
            })
            .await
            .expect("the replica starts");
        Replica {
            rt: Some(rt),
            sup: Arc::new(sup),
            handler,
            metrics,
            leases,
            pool,
        }
    }

    /// (run, attempt) for every body begun here.
    fn began(&self) -> Vec<(String, i32)> {
        let seen = self.handler.began.lock().unwrap();
        seen.iter()
            .map(|r| (r.run_key.clone(), r.attempts))
            .collect()
    }

    async fn has_begun(&self, n: usize) {
        until(SOON, "a body begins", || async { self.began().len() >= n }).await;
    }

    fn cut(&self) -> usize {
        self.handler.cut.load(Ordering::SeqCst)
    }

    fn counter(&self, name: &str) -> u64 {
        self.metrics
            .render_prometheus()
            .lines()
            .filter(|l| l.starts_with(name))
            .filter_map(|l| l.rsplit(' ').next()?.parse::<u64>().ok())
            .sum()
    }

    fn lost_claims(&self) -> u64 {
        self.counter("ordo_trigger_lost_claims_total")
    }

    fn kill(mut self) {
        self.rt.take().unwrap().shutdown_background();
    }

    /// Shut down the way a deploy does it.
    async fn stop(&self, grace: Duration) {
        let sup = self.sup.clone();
        self.rt
            .as_ref()
            .unwrap()
            .spawn(async move { sup.shutdown(grace).await })
            .await
            .expect("shut down");
    }
}

impl Drop for Replica {
    fn drop(&mut self) {
        // A runtime may not be dropped where tests await.
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

/// Test 11. The replica that claimed a run is killed while the body runs.
/// While it lived, its renewals kept the run past several leases; once it is
/// gone, another replica runs it within one.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_whose_replica_is_killed_is_run_by_another() {
    const DB: &str = "ordo_claims_killed";
    let pool = database(DB).await;
    enqueue(&pool, "r").await;
    let a_lease = Duration::from_secs(2);
    let a = Replica::start(DB, With::new(hangs(), 2)).await;
    a.has_begun(1).await;
    let b = Replica::start(DB, With::new(finishes(), 2)).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(b.began(), [], "a live replica's run was taken");
    assert_eq!((a.cut(), a.lost_claims()), (0, 0));

    a.kill();
    let killed = Instant::now();
    b.has_begun(1).await;
    // The lease, its second of rounding, and a tick, on a slow machine.
    let took = killed.elapsed();
    assert!(took < 5 * a_lease, "{took:?}");
    until(SOON, "the run finishes", || async {
        queued(&pool).await == 0
    })
    .await;
    assert_eq!(b.began(), [("r".to_string(), 2)]);
    assert!(dead(&pool).await.is_empty());
}

fn coalesced() -> Listener {
    Listener {
        domain: "market".into(),
        pattern: ordo_syntax::trigger::ListenerPattern::parse("market.orders.*").unwrap(),
        routine: "tally".into(),
        version: "1".into(),
        modifiers: ordo_syntax::trigger::Modifiers::parse("coalesce").unwrap(),
    }
}

/// One change to `row`, read into the listener's open batch.
async fn change(pool: &Pool, row: &str) {
    let event = triggers::Event {
        space: SpaceId(SPACE.into()),
        entity: "orders".into(),
        row_id: row.into(),
        kinds: Default::default(),
        group: format!("cg_{row}"),
        event_id: format!("cmd_{row}"),
        at: 1,
    };
    let tx = pool.begin().await.unwrap();
    triggers::accumulate(&tx, &coalesced(), &event, 1)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

fn ids(r: &Replica) -> Vec<Vec<String>> {
    let seen = r.handler.began.lock().unwrap();
    seen.iter().map(|r| r.ids.clone()).collect()
}

/// Test 12, the reported defect: a `coalesce` listener keeps one pending
/// run, so a run nobody would ever finish stopped it for good.
#[tokio::test(flavor = "multi_thread")]
async fn a_coalesce_listener_starts_again_after_its_run_s_replica_is_killed() {
    const DB: &str = "ordo_claims_coalesce";
    let pool = database(DB).await;
    let with = |act| With {
        listeners: vec![coalesced()],
        ..With::new(act, 2)
    };
    change(&pool, "ord_1").await;
    let a = Replica::start(DB, with(hangs())).await;
    a.has_begun(1).await;
    // A change while that run is in flight waits for it.
    change(&pool, "ord_2").await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(queued(&pool).await, 1, "at most one pending run");
    a.kill();

    let b = Replica::start(DB, with(finishes())).await;
    b.has_begun(2).await;
    assert_eq!(ids(&b), [["ord_1"], ["ord_2"]]);
}

/// The same listener, stalled before the upgrade: its run was claimed by a
/// version that never frees it. The adoption gives the claim an end.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_stranded_by_an_older_version_is_adopted_and_its_listener_starts_again() {
    const DB: &str = "ordo_claims_stranded";
    let pool = database(DB).await;
    change(&pool, "ord_1").await;
    let tx = pool.begin().await.unwrap();
    triggers::fire_due(&tx, &[coalesced()], 1).await.unwrap();
    tx.commit().await.unwrap();
    // What the version before wrote when it claimed, and all it ever wrote.
    pool.rows("UPDATE \"$triggerruns\" SET \"claimed\" = true, \"attempts\" = 1")
        .await
        .unwrap();
    change(&pool, "ord_2").await;
    let b = Replica::start(
        DB,
        With {
            listeners: vec![coalesced()],
            adopts: Some(2),
            ..With::new(finishes(), LEASE)
        },
    )
    .await;
    b.has_begun(2).await;
    assert_eq!(ids(&b), [["ord_1"], ["ord_2"]]);
    assert_eq!(b.began()[0].1, 2, "the stranded attempt stays counted");
}

/// A worker only the leader runs, as the clock and the checkpoints are.
#[derive(Default)]
struct LeaderOnly(AtomicUsize);

impl Worker for LeaderOnly {
    fn name(&self) -> &'static str {
        "leader.only"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(Duration::from_millis(100))
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, _: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(Progress::idle()) })
    }
}

/// A run a version older than leases claimed, and all it ever wrote. In 1
/// statement: a run that is due for a moment first can be claimed by a
/// replica that was just killed, whose last statement is still on the way.
/// It then has a lease, and nothing adopts it.
async fn stranded(pool: &Pool, key: &str) {
    pool.rows(&format!(
        "INSERT INTO \"$triggerruns\" \
           (\"space\", \"run_key\", \"listener\", \"payload\", \"claimed\", \"attempts\") \
         VALUES ('{SPACE}', {}, 'l', 'b', true, 1)",
        sql_lit(key)
    ))
    .await
    .expect("stranded");
}

/// A process that runs only the trigger workers adopts, and never takes the
/// deployment's one leadership from the process that has the other workers.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_with_only_the_runner_adopts_and_never_leads() {
    const DB: &str = "ordo_claims_leader";
    let pool = database(DB).await;
    stranded(&pool, "before").await;
    let runner = Replica::start(
        DB,
        With {
            adopts: Some(1),
            ..With::new(finishes(), LEASE)
        },
    )
    .await;
    // Alone, with nobody to lead, it adopts and runs.
    runner.has_begun(1).await;
    assert!(!runner.sup.is_leader(), "{}", runner.sup.overview());

    // The full process starts second and still leads. Its own list has no
    // adoption, and the runner's goes on beside it.
    let clock = Arc::new(LeaderOnly::default());
    let full = Replica::start(
        DB,
        With {
            others: vec![clock.clone()],
            ..With::new(hangs(), LEASE)
        },
    )
    .await;
    until(SOON, "the full one leads", || async {
        clock.0.load(Ordering::SeqCst) > 0
    })
    .await;
    assert!(full.sup.is_leader() && !runner.sup.is_leader());
    full.kill();
    stranded(&pool, "after").await;
    until(SOON, "the second finishes", || async {
        queued(&pool).await == 0
    })
    .await;
    let adopted = [("before".to_string(), 2), ("after".to_string(), 2)];
    assert_eq!(
        runner.began(),
        adopted,
        "the stranded attempt stays counted"
    );
    assert!(!runner.sup.is_leader());
}

/// One renewal that hangs does not cost the run. The table is locked from
/// before the first renewal (4 s) until after a bound of a third of the
/// lease would have cut it (8 s); trying again a third later would be at
/// the deadline (12 s).
#[tokio::test(flavor = "multi_thread")]
async fn a_renewal_that_hangs_once_does_not_lose_the_run() {
    const DB: &str = "ordo_claims_hung_renewal";
    let pool = database(DB).await;
    enqueue(&pool, "r").await;
    let a = Replica::start(DB, With::new(hangs(), 12)).await;
    a.has_begun(1).await;
    let began = Instant::now();
    let tx = pool.begin().await.unwrap();
    tx.rows("LOCK TABLE \"$triggerruns\" IN EXCLUSIVE MODE")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(8300).saturating_sub(began.elapsed())).await;
    tx.commit().await.unwrap();
    tokio::time::sleep(Duration::from_millis(14_000).saturating_sub(began.elapsed())).await;
    assert_eq!((a.cut(), a.lost_claims()), (0, 0));
    assert_eq!(a.began().len(), 1);
}

/// Test 13. A replica that renews nothing for a lease, as a frozen one does,
/// loses its run to another. It drops the body, changes nothing in the
/// queue, counts the loss, and goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_replica_that_stops_renewing_drops_the_run_another_completes() {
    const DB: &str = "ordo_claims_paused";
    let pool = database(DB).await;
    enqueue(&pool, "r").await;
    let first_hangs: Act = Arc::new(|run, _| {
        let hang = run.run_key == "r";
        Box::pin(async move {
            if hang {
                std::future::pending::<()>().await;
            }
            Ok(())
        })
    });
    let a = Replica::start(
        DB,
        With {
            renews: false,
            ..With::new(first_hangs, 2)
        },
    )
    .await;
    a.has_begun(1).await;
    let b = Replica::start(DB, With::new(finishes(), 2)).await;
    b.has_begun(1).await;
    assert_eq!(b.began(), [("r".to_string(), 2)]);
    until(SOON, "the first body is cut", || async {
        (a.cut(), a.lost_claims()) == (1, 1)
    })
    .await;
    until(SOON, "the run finishes", || async {
        queued(&pool).await == 0
    })
    .await;
    b.kill();
    enqueue(&pool, "next").await;
    a.has_begun(2).await;
    assert_eq!(a.lost_claims(), 1);
    assert!(dead(&pool).await.is_empty());
}

/// Another replica's claim of `key`, as the database shows it.
async fn claimed_elsewhere(pool: &Pool, key: &str) {
    pool.rows(&format!(
        "UPDATE \"$triggerruns\" SET \"attempts\" = \"attempts\" + 1, \
         \"claim_attempt\" = \"attempts\" + 1, \"claimed_by\" = 'other' \
         WHERE \"run_key\" = {}",
        sql_lit(key)
    ))
    .await
    .unwrap();
}

/// Test 13's two other ways to hear of it: a renewal that names the run, and
/// a settle that matches nothing. The other replica's row is left alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_claim_taken_elsewhere_is_heard_from_the_renewal_or_the_settle() {
    const DB: &str = "ordo_claims_taken";
    let pool = database(DB).await;
    let act: Act = Arc::new(|run, pool| {
        let (key, pool) = (run.run_key.clone(), pool.clone());
        Box::pin(async move {
            claimed_elsewhere(&pool, &key).await;
            if key == "hangs" {
                std::future::pending::<()>().await;
            }
            Ok(())
        })
    });
    // Its own deadline is 30 s off, so it is the renewal at 10 s that says.
    let a = Replica::start(DB, With::new(act, LEASE)).await;
    enqueue(&pool, "settles").await;
    until(SOON, "the settle is refused", || async {
        a.lost_claims() == 1
    })
    .await;
    assert_eq!(a.cut(), 0);
    enqueue(&pool, "hangs").await;
    until(SOON, "the renewal says so", || async {
        a.lost_claims() == 2
    })
    .await;
    assert_eq!(a.cut(), 1);
    let rows = cell(
        &pool,
        "SELECT count(*) FROM \"$triggerruns\" \
         WHERE \"claimed_by\" = 'other' AND \"attempts\" = 2 AND \"claimed\"",
    )
    .await;
    assert_eq!(rows, "2");
}

/// Test 14. The database refuses one run's settle a few times. That run is
/// settled in the end and not run again, the runs behind it do not wait for
/// it, and the worker is not failing.
#[tokio::test(flavor = "multi_thread")]
async fn a_settle_that_fails_is_tried_again_and_stops_nothing_else() {
    const DB: &str = "ordo_claims_settle";
    let pool = database(DB).await;
    // A sequence keeps its count through the refused statement's rollback.
    pool.rows(
        "DROP SEQUENCE IF EXISTS refusals; CREATE SEQUENCE refusals; \
         CREATE OR REPLACE FUNCTION refuse_settle() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN \
           IF OLD.run_key = 'a_bad' AND nextval('refusals') <= 4 THEN \
             RAISE EXCEPTION 'refused for the test'; \
           END IF; \
           RETURN OLD; \
         END $$; \
         DROP TRIGGER IF EXISTS refuse_settle ON \"$triggerruns\"; \
         CREATE TRIGGER refuse_settle BEFORE DELETE ON \"$triggerruns\" \
         FOR EACH ROW EXECUTE FUNCTION refuse_settle()",
    )
    .await
    .unwrap();
    for k in ["a_bad", "b", "c", "d"] {
        enqueue(&pool, k).await;
    }
    let a = Replica::start(DB, With::new(finishes(), LEASE)).await;
    a.has_begun(4).await;
    until(SOON, "the others finish", || async {
        cell(
            &pool,
            "SELECT count(*) FROM \"$triggerruns\" WHERE \"run_key\" <> 'a_bad'",
        )
        .await
            == "0"
    })
    .await;
    until(SOON, "it settles", || async { queued(&pool).await == 0 }).await;
    assert_eq!(cell(&pool, "SELECT last_value FROM refusals").await, "5");
    assert_eq!(a.began().len(), 4, "nothing ran twice: {:?}", a.began());
    let health = a.sup.health();
    assert_eq!(health["triggers.runner"]["failures"], 0, "{health}");
    assert_eq!(a.lost_claims(), 0);
}

/// No attempt is left, and whether the last one committed cannot be read. The
/// run is not dead-lettered on a guess: it is asked again when its lease
/// ends, and finishes when the answer is that it committed. The body never
/// runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_may_have_committed_waits_for_the_answer() {
    const DB: &str = "ordo_claims_unknown";
    let pool = database(DB).await;
    enqueue(&pool, "did").await;
    pool.rows(&format!(
        "UPDATE \"$triggerruns\" SET \"attempts\" = {}",
        triggers::MAX_ATTEMPTS
    ))
    .await
    .unwrap();
    let with = With {
        committed: vec![None, None, Some(true)],
        ..With::new(finishes(), 1)
    };
    let r = Replica::start(DB, with).await;
    until(Duration::from_secs(20), "it finishes", || async {
        queued(&pool).await == 0
    })
    .await;
    assert!(dead(&pool).await.is_empty());
    assert_eq!(r.began(), []);
    assert!(r.handler.committed.lock().unwrap().is_empty());
}

/// Test 15. A run that stops its replica every time ends in the dead
/// letters, and the replica that puts it there does not run it.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_stops_its_replica_every_time_is_dead_lettered() {
    const DB: &str = "ordo_claims_poison";
    let pool = database(DB).await;
    enqueue(&pool, "poison").await;
    for attempt in 1..=triggers::MAX_ATTEMPTS {
        let r = Replica::start(DB, With::new(hangs(), 1)).await;
        r.has_begun(1).await;
        assert_eq!(r.began(), [("poison".to_string(), attempt)]);
        r.kill();
    }
    let last = Replica::start(DB, With::new(finishes(), 1)).await;
    until(SOON, "it dead-letters", || async {
        !dead(&pool).await.is_empty()
    })
    .await;
    assert_eq!(last.began(), []);
    assert_eq!(queued(&pool).await, 0);
    let dead = dead(&pool).await;
    assert_eq!(
        dead[0].reason,
        "the replica running attempt 5 stopped; no attempt is left"
    );
}

/// Runs that ended beside one that stops its replica every time are not run
/// again when it does. The ones that had begun and not ended lose the
/// attempt, so the first replica stops once the others are settled. The ones
/// still waiting are in the test with 300 of them.
#[tokio::test(flavor = "multi_thread")]
async fn runs_that_ended_beside_one_that_stops_its_replica_are_not_run_again() {
    const DB: &str = "ordo_claims_behind_poison";
    let pool = database(DB).await;
    enqueue(&pool, "a_poison").await;
    for n in 0..15 {
        enqueue(&pool, &format!("b{n:02}")).await;
    }
    let act: Act = Arc::new(|run, _| {
        let poison = run.run_key == "a_poison";
        Box::pin(async move {
            if poison {
                std::future::pending::<()>().await;
            }
            // Longer than the poison takes to begin.
            tokio::time::sleep(Duration::from_millis(100)).await;
            Ok(())
        })
    });
    let mut others = Vec::new();
    for attempt in 1..=triggers::MAX_ATTEMPTS {
        let r = Replica::start(DB, With::new(act.clone(), 1)).await;
        let poison = ("a_poison".to_string(), attempt);
        until(SOON, "the poison begins", || async {
            r.began().contains(&poison)
        })
        .await;
        until(SOON, "the others settle", || async {
            queued(&pool).await == 1
        })
        .await;
        others.extend(r.began().into_iter().filter(|b| *b != poison));
        r.kill();
    }
    let last = Replica::start(DB, With::new(act, 1)).await;
    until(SOON, "the queue empties", || async {
        queued(&pool).await == 0
    })
    .await;
    others.extend(last.began());
    others.sort();
    let once: Vec<_> = (0..15).map(|n| (format!("b{n:02}"), 1)).collect();
    assert_eq!(others, once, "each ran once, at its first attempt");
    let dead = dead(&pool).await;
    assert_eq!(dead.len(), 1, "only the poison dead-letters");
}

/// A shutdown cuts what did not end in its grace and gives everything it had
/// claimed back at once, with no attempt counted. The lease is a minute, so
/// only the release explains the next replica having the runs in seconds.
#[tokio::test(flavor = "multi_thread")]
async fn a_shutdown_gives_unfinished_runs_back_at_once() {
    const DB: &str = "ordo_claims_shutdown";
    let pool = database(DB).await;
    enqueue(&pool, "a").await;
    enqueue(&pool, "b").await;
    let a = Replica::start(DB, With::new(hangs(), 60)).await;
    a.has_begun(2).await;
    a.stop(Duration::from_millis(300)).await;
    assert_eq!(a.cut(), 2);
    assert_eq!(a.lost_claims(), 0, "a release is not a lost claim");
    let left = "SELECT string_agg(\"run_key\" || \"attempts\" || \"spared\", ' ' \
                ORDER BY \"run_key\") FROM \"$triggerruns\" \
                WHERE NOT \"claimed\" AND \"claimed_by\" IS NULL";
    assert_eq!(cell(&pool, left).await, "a11 b11");
    let b = Replica::start(DB, With::new(finishes(), 60)).await;
    until(SOON, "both finish", || async { queued(&pool).await == 0 }).await;
    let mut began = b.began();
    began.sort();
    let first = |k: &str| (k.to_string(), 1);
    assert_eq!(began, [first("a"), first("b")], "no attempt was counted");
}

// ── in parallel ──────────────────────────────────────────────────────────

/// `n` runs named `<prefix>0000` and on, in `space`, due now.
async fn enqueue_many(pool: &Pool, space: &str, prefix: &str, n: usize) {
    pool.rows(&format!(
        "INSERT INTO \"$triggerruns\" (\"space\", \"run_key\", \"listener\", \"payload\") \
         SELECT '{space}', '{prefix}' || lpad(i::text, 4, '0'), 'l', 'b' \
         FROM generate_series(0, {n} - 1) AS i"
    ))
    .await
    .expect("enqueued");
}

async fn drains(pool: &Pool, limit: Duration) {
    until(limit, "the queue empties", || async {
        queued(pool).await == 0
    })
    .await;
}

/// Test 16. Runs do not wait for each other, and nothing counts the ones
/// that are running: 1000 of half a second each end in a few seconds on 1
/// replica, with more of them running at once than 1 claim takes.
#[tokio::test(flavor = "multi_thread")]
async fn runs_go_in_parallel_with_no_limit_on_how_many() {
    const DB: &str = "ordo_claims_parallel";
    let pool = database(DB).await;
    enqueue_many(&pool, SPACE, "r", 1000).await;
    let act: Act = Arc::new(|_, _| {
        Box::pin(async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            Ok(())
        })
    });
    let started = Instant::now();
    let a = Replica::start(DB, With::new(act, LEASE)).await;
    drains(&pool, SOON).await;
    let peak = a.handler.peak.load(Ordering::SeqCst);
    println!(
        "1000 runs of 500 ms in {:?}, {peak} at once",
        started.elapsed()
    );
    assert!(peak > 256, "{peak} at once");
    assert_eq!(a.began().len(), 1000);
}

/// An attempt is spent by a run that began, and by no other. One run stops
/// its replica on every attempt while 300 wait beside it for a connection.
/// Every one of those was claimed each time, and none has lost an attempt.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_stops_its_replica_costs_the_ones_waiting_beside_it_nothing() {
    const DB: &str = "ordo_claims_poison_many";
    let pool = database(DB).await;
    enqueue_many(&pool, SPACE, "b", 300).await;
    // Sorts first, so every claim has it.
    enqueue(&pool, "a_poison").await;
    let hangs_only: Act = Arc::new(|run, _| {
        let poison = run.run_key == "a_poison";
        Box::pin(async move {
            if poison {
                std::future::pending::<()>().await;
            }
            Ok(())
        })
    });
    let counted = "SELECT count(*) FROM \"$triggerruns\" \
                   WHERE \"run_key\" <> 'a_poison' AND \"attempts\" <> \"spared\"";
    for attempt in 1..=triggers::MAX_ATTEMPTS {
        let r = Replica::start(
            DB,
            With {
                // No other body begins, so all that are claimed wait.
                gate: Some(Arc::new(tokio::sync::Semaphore::new(0))),
                ..With::new(hangs_only.clone(), 1)
            },
        )
        .await;
        let poison = ("a_poison".to_string(), attempt);
        until(
            Duration::from_secs(30),
            "the poison runs and others wait",
            || async {
                r.began().contains(&poison) && r.leases.waiting(Duration::from_secs(60)) > 0
            },
        )
        .await;
        assert_eq!(r.began(), [poison], "no other body began");
        r.kill();
        assert_eq!(cell(&pool, counted).await, "0", "after attempt {attempt}");
    }
    let last = Replica::start(DB, With::new(hangs_only, 1)).await;
    drains(&pool, SOON).await;
    let mut others = last.began();
    others.sort();
    let once: Vec<_> = (0..300).map(|n| (format!("b{n:04}"), 1)).collect();
    assert_eq!(others, once, "each ran once, at its first attempt");
    let dead = dead(&pool).await;
    assert_eq!(dead.len(), 1, "only the poison dead-letters");
    assert_eq!(dead[0].attempts, triggers::MAX_ATTEMPTS);
}

/// At most 1 claim's worth of runs waits here to begin, however many are
/// due, so a replica that has room finds the rest.
#[tokio::test(flavor = "multi_thread")]
async fn a_replica_with_no_room_leaves_the_rest_to_one_that_has() {
    const DB: &str = "ordo_claims_hoard";
    let pool = database(DB).await;
    enqueue_many(&pool, SPACE, "r", 200).await;
    let full = Replica::start(
        DB,
        With {
            gate: Some(Arc::new(tokio::sync::Semaphore::new(0))),
            settings: ClaimSettings {
                claim_rows: 20,
                ..ClaimSettings::default()
            },
            ..With::new(finishes(), LEASE)
        },
    )
    .await;
    let claimed = "SELECT count(*) FROM \"$triggerruns\" WHERE \"claimed\"";
    for _ in 0..20 {
        let n: usize = cell(&pool, claimed).await.parse().unwrap();
        assert!(n <= 20, "{n} claimed");
        assert!(full.leases.waiting(Duration::from_secs(60)) <= 20);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let free = Replica::start(DB, With::new(finishes(), LEASE)).await;
    drains(&pool, SOON).await;
    assert_eq!(free.began().len(), 200);
    assert_eq!(full.began(), []);
}

/// 2 replicas: the one with no room looks for due runs 25 times as often as
/// the one with room, and so comes first to every run it put back that is due
/// while it looks. It leaves them alone until the other has looked.
#[tokio::test(flavor = "multi_thread")]
async fn a_replica_with_no_room_does_not_take_back_the_runs_it_gave_up() {
    const DB: &str = "ordo_claims_taken_back";
    let pool = database(DB).await;
    enqueue_many(&pool, SPACE, "r", 400).await;
    let full = Replica::start(
        DB,
        With {
            gate: Some(Arc::new(tokio::sync::Semaphore::new(0))),
            looks_every: Some(Duration::from_millis(10)),
            ..With::new(finishes(), LEASE)
        },
    )
    .await;
    until(SOON, "the full one has a claim's worth", || async {
        full.leases.waiting(Duration::from_secs(60)) >= 192
    })
    .await;
    let free = Replica::start(DB, With::new(finishes(), LEASE)).await;
    drains(&pool, SOON).await;
    assert_eq!(free.began().len(), 400);
    assert_eq!(full.began(), []);
}

/// Test 18. The replica has room for 10 runs and refuses the rest as busy.
/// All finish, and the only attempt any of them has is the one that ran.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_refused_as_busy_waits_and_no_attempt_is_counted() {
    const DB: &str = "ordo_claims_busy";
    let pool = database(DB).await;
    enqueue_many(&pool, SPACE, "r", 100).await;
    let room = Arc::new(tokio::sync::Semaphore::new(10));
    let act: Act = Arc::new(move |_, _| {
        let room = room.clone();
        Box::pin(async move {
            let _one = room.try_acquire().map_err(|_| busy(PoolError::Saturated))?;
            tokio::time::sleep(Duration::from_millis(100)).await;
            Ok(())
        })
    });
    let a = Replica::start(DB, With::new(act, LEASE)).await;
    drains(&pool, Duration::from_secs(60)).await;
    assert!(dead(&pool).await.is_empty());
    let spared = a.counter("ordo_trigger_spared_total");
    assert_eq!(a.began().len() as u64, 100 + spared);
    assert!(
        spared > 5,
        "many were refused, some more than 5 times: {spared}"
    );
    let first = a.began().iter().all(|(_, attempt)| *attempt == 1);
    assert!(first, "a busy one counted: {:?}", a.began());
}

/// Test 19. One tenant is busy every time, at its own share of the
/// connections. The other tenant's runs behind it finish meanwhile, and the
/// busy one's are never given up on.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_tenant_holds_up_no_other_and_is_never_dead_lettered() {
    const DB: &str = "ordo_claims_busy_tenant";
    let pool = database(DB).await;
    // The busy tenant's are first in the queue, and more than 1 claim takes.
    enqueue_many(&pool, "tenant_x", "a", 100).await;
    enqueue_many(&pool, "tenant_y", "b", 100).await;
    let act: Act = Arc::new(|run, _| {
        let x = run.space.0 == "tenant_x";
        Box::pin(async move {
            if x {
                return Err(busy(PoolError::SpaceSaturated));
            }
            Ok(())
        })
    });
    let a = Replica::start(
        DB,
        With {
            settings: ClaimSettings {
                claim_rows: 20,
                ..ClaimSettings::default()
            },
            ..With::new(act, LEASE)
        },
    )
    .await;
    let started = Instant::now();
    until(SOON, "tenant_y's finish", || async {
        cell(
            &pool,
            "SELECT count(*) FROM \"$triggerruns\" WHERE \"space\" = 'tenant_y'",
        )
        .await
            == "0"
    })
    .await;
    println!("the free tenant's 100 runs took {:?}", started.elapsed());
    // Left alone between its refusals, not bounced on every pass.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let refused = a.counter("ordo_trigger_spared_total");
    assert!((20..=400).contains(&refused), "{refused} refusals");
    let kept = "SELECT count(*) || ' ' || max(\"attempts\" - \"spared\") \
                FROM \"$triggerruns\" WHERE NOT \"claimed\" OR \"attempts\" >= \"spared\"";
    assert_eq!(
        cell(&pool, kept).await.split(' ').next(),
        Some("100"),
        "all of the busy tenant's runs are still queued"
    );
    assert!(a
        .handler
        .began
        .lock()
        .unwrap()
        .iter()
        .all(|r| r.attempts == 1));
    assert!(dead(&pool).await.is_empty());
}

/// Test 20, the other half: a run that ends within the shutdown's grace is
/// finished, though the grace is longer than the lease and the worker that
/// renews has stopped. Nothing new is claimed meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_ends_within_the_shutdown_s_grace_is_finished() {
    const DB: &str = "ordo_claims_grace";
    let pool = database(DB).await;
    enqueue(&pool, "r").await;
    let act: Act = Arc::new(|_, _| {
        Box::pin(async {
            tokio::time::sleep(Duration::from_secs(6)).await;
            Ok(())
        })
    });
    let a = Replica::start(DB, With::new(act, 2)).await;
    a.has_begun(1).await;
    let late = pool.clone();
    let enqueues = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        enqueue(&late, "late").await;
    });
    let stopping = Instant::now();
    let grace = Duration::from_secs(20);
    a.stop(grace).await;
    enqueues.await.unwrap();
    let took = stopping.elapsed();
    assert!(took > Duration::from_secs(4), "it was waited for: {took:?}");
    assert!(took < grace, "and no longer: {took:?}");
    assert_eq!((a.cut(), a.lost_claims()), (0, 0));
    let left = "SELECT string_agg(\"run_key\" || \"attempts\", ' ') FROM \"$triggerruns\"";
    assert_eq!(cell(&pool, left).await, "late0");
}

/// Test 21, and a body that panics. Each fails its own attempt and is tried
/// again; the runs beside them and the worker go on.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_hangs_or_panics_is_dropped_and_tried_again() {
    const DB: &str = "ordo_claims_run_max";
    let pool = database(DB).await;
    for k in ["fine", "hangs", "panics"] {
        enqueue(&pool, k).await;
    }
    let act: Act = Arc::new(|run, _| {
        let (key, first) = (run.run_key.clone(), run.attempts == 1);
        Box::pin(async move {
            match key.as_str() {
                "hangs" if first => std::future::pending().await,
                "panics" if first => panic!("for the test"),
                _ => Ok(()),
            }
        })
    });
    let a = Replica::start(
        DB,
        With {
            settings: ClaimSettings {
                run_max_secs: 2,
                ..ClaimSettings::default()
            },
            ..With::new(act, LEASE)
        },
    )
    .await;
    drains(&pool, SOON).await;
    let mut began = a.began();
    began.sort();
    let run = |k: &str, n: i32| (k.to_string(), n);
    assert_eq!(
        began,
        [
            run("fine", 1),
            run("hangs", 1),
            run("hangs", 2),
            run("panics", 1),
            run("panics", 2)
        ]
    );
    assert_eq!(a.cut(), 2);
    let health = a.sup.health();
    assert_eq!(health["triggers.runner"]["failures"], 0, "{health}");
}

/// Test 22. Every connection runs and requests share is held for longer than
/// a lease. The claims are still renewed and the runs that end are settled,
/// on the queue's own connections.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_pool_stops_neither_renewals_nor_settles() {
    const DB: &str = "ordo_claims_full_pool";
    let pool = database(DB).await;
    enqueue(&pool, "long").await;
    let end = Arc::new(tokio::sync::Notify::new());
    let ends = end.clone();
    let act: Act = Arc::new(move |run, _| {
        let (long, ends) = (run.run_key == "long", ends.clone());
        Box::pin(async move {
            if long {
                ends.notified().await;
            }
            Ok(())
        })
    });
    let a = Replica::start(DB, With::new(act, 3)).await;
    a.has_begun(1).await;
    let began = Instant::now();
    let mut all = Vec::new();
    for _ in 0..4 {
        all.push(a.pool.begin().await.expect("a connection"));
    }
    assert!(matches!(
        a.pool.rows("SELECT 1").await,
        Err(PoolError::Saturated)
    ));
    enqueue_many(&pool, SPACE, "short", 50).await;
    until(SOON, "the short ones settle", || async {
        queued(&pool).await == 1
    })
    .await;
    // The long one goes on past 2 of its leases.
    tokio::time::sleep(Duration::from_secs(7).saturating_sub(began.elapsed())).await;
    end.notify_one();
    drains(&pool, SOON).await;
    assert_eq!((a.cut(), a.lost_claims()), (0, 0));
    assert_eq!(a.began().len(), 51);
    drop(all);
}

/// A run whose write lost every try to other writes did nothing. It is put
/// back, although its body began, and no attempt is counted. It waits longer
/// each time.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_loses_every_race_is_put_back_uncounted() {
    const DB: &str = "ordo_claims_raced";
    let pool = database(DB).await;
    enqueue(&pool, "r").await;
    let tries = Arc::new(AtomicUsize::new(0));
    let made = tries.clone();
    let act: Act = Arc::new(move |_, _| {
        let lost = made.fetch_add(1, Ordering::SeqCst) < 3;
        Box::pin(async move {
            if lost {
                return Err(busy(PoolError::RetryExhausted {
                    attempts: 6,
                    last: Box::new(PoolError::Serialization("for the test".to_string().into())),
                }));
            }
            Ok(())
        })
    });
    let with = With {
        settings: ClaimSettings {
            retries: triggers::Retries {
                max_attempts: 2,
                ..Default::default()
            },
            ..ClaimSettings::default()
        },
        ..With::new(act, LEASE)
    };
    let started = Instant::now();
    let a = Replica::start(DB, with).await;
    drains(&pool, SOON).await;
    assert_eq!(a.began(), vec![("r".to_string(), 1); 4]);
    // 1, 2 and 4 s, and the queue's clock has whole seconds.
    let took = started.elapsed();
    assert!(took > Duration::from_secs(5), "no longer waits: {took:?}");
    assert!(dead(&pool).await.is_empty());
}

/// A run that loses every try while its replica stops is due at once, for
/// another replica, however often it lost before.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_loses_its_round_during_the_shutdown_is_due_at_once() {
    const DB: &str = "ordo_claims_raced_stop";
    let pool = database(DB).await;
    enqueue(&pool, "r").await;
    let tries = Arc::new(AtomicUsize::new(0));
    let act: Act = Arc::new(move |_, _| {
        let nth = tries.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if nth == 2 {
                tokio::time::sleep(Duration::from_millis(1500)).await;
            }
            let last = Box::new(PoolError::Serialization("for the test".into()));
            Err(busy(PoolError::RetryExhausted { attempts: 6, last }))
        })
    });
    let a = Replica::start(DB, With::new(act, LEASE)).await;
    a.has_begun(3).await;
    a.stop(Duration::from_secs(5)).await;
    let due = "SELECT count(*) FROM \"$triggerruns\" WHERE NOT \"claimed\" \
               AND \"attempts\" = \"spared\" \
               AND \"next_attempt\" <= extract(epoch from now())::bigint";
    assert_eq!(pool.rows(due).await.unwrap()[0][0].as_deref(), Some("1"));
}

/// One tenant's database is away for 10 s, twice as long as 5 attempts a
/// second apart last. Its runs have not begun, so none is given up on. They
/// all run once it is back, and another tenant's never waited.
#[tokio::test(flavor = "multi_thread")]
async fn runs_of_a_tenant_whose_database_is_away_wait_and_none_is_given_up_on() {
    const DB: &str = "ordo_claims_away";
    let pool = database(DB).await;
    enqueue_many(&pool, "tenant_x", "a", 60).await;
    enqueue_many(&pool, "tenant_y", "b", 60).await;
    let back = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let a = Replica::start(
        DB,
        With {
            away: Some(("tenant_x", back.clone())),
            settings: ClaimSettings {
                retries: triggers::Retries {
                    backoff_max_secs: 1,
                    ..Default::default()
                },
                ..ClaimSettings::default()
            },
            ..With::new(finishes(), LEASE)
        },
    )
    .await;
    until(SOON, "tenant_y's runs", || async { a.began().len() == 60 }).await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(a.began().len(), 60, "tenant_x's cannot begin");
    assert!(dead(&pool).await.is_empty());
    assert_eq!(queued(&pool).await, 60);
    back.store(true, Ordering::SeqCst);
    drains(&pool, SOON).await;
    assert!(dead(&pool).await.is_empty());
    assert_eq!(a.began().len(), 120);
    assert!(a.began().iter().all(|(_, attempt)| *attempt == 1));
}

/// Reads the deployment's database on every pass, and fails when it cannot.
struct Reads;

impl Worker for Reads {
    fn name(&self) -> &'static str {
        "test.reads"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(Duration::from_millis(50))
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            ctx.pool.rows("SELECT 1").await?;
            Ok(Progress::idle())
        })
    }
}

/// The database is away for 5 s, as in a restart. Far more than 10 claims
/// fail. The runner, and a worker that only fails, go on by themselves.
#[tokio::test(flavor = "multi_thread")]
async fn the_runner_goes_on_by_itself_after_the_database_was_away() {
    const DB: &str = "ordo_claims_db_away";
    let pool = database(DB).await;
    let admin = Pool::connect(pg_cfg("postgres")).await.unwrap();
    let a = Replica::start(
        DB,
        With {
            others: vec![Arc::new(Reads)],
            ..With::new(finishes(), LEASE)
        },
    )
    .await;
    enqueue(&pool, "before").await;
    drains(&pool, SOON).await;
    let allow = |yes: bool| format!("ALTER DATABASE {DB} WITH ALLOW_CONNECTIONS {yes}");
    let end =
        format!("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{DB}'");
    admin.rows(&allow(false)).await.unwrap();
    let away = Instant::now();
    while away.elapsed() < Duration::from_secs(5) {
        admin.rows(&end).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    admin.rows(&allow(true)).await.unwrap();
    until(SOON, "it can be reached", || async {
        pool.rows("SELECT 1").await.is_ok()
    })
    .await;
    enqueue(&pool, "after").await;
    drains(&pool, SOON).await;
    assert_eq!(a.began().last().unwrap().0, "after");
    let health = a.sup.health();
    for w in ["triggers.runner", "triggers.renew", "test.reads"] {
        assert_eq!(health[w]["quarantined"], false, "{w}: {health}");
    }
    assert!(
        health["triggers.runner"]["claims_failing"].is_null(),
        "{health}"
    );
}

/// Reads the database on every pass. A pass that could not does not end until
/// the test lets it, so the test says what the database does at that moment.
struct ReadsHeld {
    failed: AtomicUsize,
    end: tokio::sync::Semaphore,
}

impl Worker for ReadsHeld {
    fn name(&self) -> &'static str {
        "test.reads_held"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(Duration::from_millis(20))
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            if let Err(e) = ctx.pool.rows("SELECT 1").await {
                self.failed.fetch_add(1, Ordering::SeqCst);
                self.end.acquire().await.unwrap().forget();
                return Err(e.into());
            }
            Ok(Progress::did(1))
        })
    }
}

/// The failure that reaches `ORDO_WORKER_QUARANTINE_AFTER` ends just after the
/// database came back. The ones before it were the outage's, so the worker is
/// not quarantined and goes on by itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_whose_last_failure_ends_as_the_database_returns_is_not_quarantined() {
    const DB: &str = "ordo_claims_db_returns";
    const AFTER: usize = 3;
    let _pool = database(DB).await;
    let admin = Pool::connect(pg_cfg("postgres")).await.unwrap();
    let reads = Arc::new(ReadsHeld {
        failed: AtomicUsize::new(0),
        end: tokio::sync::Semaphore::new(0),
    });
    let timing = Timing {
        quarantine_after: AFTER as u64,
        ..Default::default()
    };
    let a = Replica::start(
        DB,
        With {
            others: vec![reads.clone()],
            timing,
            ..With::new(finishes(), LEASE)
        },
    )
    .await;
    let worker = || a.sup.health()["test.reads_held"].clone();
    let units = || worker()["units"].as_u64().unwrap();
    until(SOON, "it works", || async { units() > 0 }).await;

    let allow = |yes: bool| format!("ALTER DATABASE {DB} WITH ALLOW_CONNECTIONS {yes}");
    let end =
        format!("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{DB}'");
    admin.rows(&allow(false)).await.unwrap();
    admin.rows(&end).await.unwrap();
    for n in 1..=AFTER {
        until(SOON, "a pass fails", || async {
            reads.failed.load(Ordering::SeqCst) >= n
        })
        .await;
        if n < AFTER {
            reads.end.add_permits(1);
        }
    }

    // The last failed pass is still held. It ends with the database back.
    admin.rows(&allow(true)).await.unwrap();
    until(SOON, "it can be reached", || async {
        a.pool.rows("SELECT 1").await.is_ok()
    })
    .await;
    let before = units();
    reads.end.add_permits(1);
    until(SOON, "it goes on or is quarantined", || async {
        units() > before || worker()["quarantined"] == true
    })
    .await;
    assert_eq!(worker()["quarantined"], false, "{}", worker());
}

/// A database that has no such column is no outage: waiting does not mend
/// it. The metric and the health answer say so from the first one,
/// and the runner is quarantined as any worker that only fails.
#[tokio::test(flavor = "multi_thread")]
async fn a_claim_the_database_refuses_each_time_shows_and_quarantines_the_runner() {
    const DB: &str = "ordo_claims_refused";
    let pool = database(DB).await;
    let timing = Timing {
        quarantine_after: 3,
        ..Default::default()
    };
    let with = With {
        timing,
        ..With::new(finishes(), LEASE)
    };
    let a = Replica::start(DB, with).await;
    enqueue(&pool, "before").await;
    drains(&pool, SOON).await;
    let rename = |from: &str, to: &str| {
        format!("ALTER TABLE \"$triggerruns\" RENAME COLUMN \"{from}\" TO \"{to}\"")
    };
    pool.rows(&rename("claim_attempt", "gone")).await.unwrap();
    let runner = || a.sup.health()["triggers.runner"].clone();
    until(SOON, "the failure shows", || async {
        runner()["claims_failing"].as_u64() > Some(0)
    })
    .await;
    assert!(a.counter("ordo_trigger_claims_failing") > 0);
    until(Duration::from_secs(60), "it is quarantined", || async {
        runner()["quarantined"] == true
    })
    .await;
    pool.rows(&rename("gone", "claim_attempt")).await.unwrap();
}

/// The database answers and is read-only for 30 s, as after a failover. That
/// passes: it shows, far more than 3 claims fail, nothing is quarantined, and
/// the runner goes on by itself.
#[tokio::test(flavor = "multi_thread")]
async fn the_runner_goes_on_by_itself_after_the_database_was_read_only() {
    const DB: &str = "ordo_claims_read_only";
    let pool = database(DB).await;
    let admin = Pool::connect(pg_cfg("postgres")).await.unwrap();
    let timing = Timing {
        quarantine_after: 3,
        ..Default::default()
    };
    let with = With {
        timing,
        ..With::new(finishes(), LEASE)
    };
    let a = Replica::start(DB, with).await;
    enqueue(&pool, "before").await;
    drains(&pool, SOON).await;
    let read_only = |yes: &str| {
        format!(
            "ALTER DATABASE {DB} SET default_transaction_read_only = {yes}; \
             SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{DB}'"
        )
    };
    let runner = || a.sup.health()["triggers.runner"].clone();
    admin.rows(&read_only("on")).await.unwrap();
    until(SOON, "it shows", || async {
        runner()["claims_failing"].as_u64() > Some(1)
    })
    .await;
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert!(
        runner()["claims_failing"].as_u64() > Some(5),
        "{}",
        runner()
    );
    admin.rows(&read_only("off")).await.unwrap();
    until(SOON, "it can be reached", || async {
        pool.rows("SELECT 1").await.is_ok()
    })
    .await;
    enqueue(&pool, "after").await;
    drains(&pool, SOON).await;
    let health = a.sup.health();
    for w in ["triggers.runner", "triggers.renew"] {
        assert_eq!(health[w]["quarantined"], false, "{w}: {health}");
    }
}

/// A run stops its replica each time while others are running beside it, so
/// they lose an attempt with it. After 2 of those they run apart from it, and
/// it alone ends in the dead letters.
#[tokio::test(flavor = "multi_thread")]
async fn runs_begun_beside_one_that_stops_its_replica_survive_it() {
    const DB: &str = "ordo_claims_poison_begun";
    let pool = database(DB).await;
    enqueue_many(&pool, SPACE, "b", 8).await;
    enqueue(&pool, "a_poison").await;
    let act: Act = Arc::new(|run, _| {
        let poison = run.run_key == "a_poison";
        Box::pin(async move {
            if poison {
                std::future::pending::<()>().await;
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
            Ok(())
        })
    });
    let mut most = 0;
    for attempt in 1..=triggers::MAX_ATTEMPTS {
        let r = Replica::start(DB, With::new(act.clone(), 1)).await;
        let poison = ("a_poison".to_string(), attempt);
        until(Duration::from_secs(60), "the poison runs", || async {
            r.began().contains(&poison)
        })
        .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        if attempt == 1 {
            assert_eq!(r.began().len(), 9, "all were begun beside it");
        }
        most = most.max(r.began().iter().map(|b| b.1).max().unwrap());
        r.kill();
    }
    assert_eq!(most, triggers::MAX_ATTEMPTS);
    let last = Replica::start(DB, With::new(act, 1)).await;
    drains(&pool, Duration::from_secs(60)).await;
    drop(last);
    let dead = dead(&pool).await;
    let dead: Vec<_> = dead.iter().map(|d| d.run_key.as_str()).collect();
    assert_eq!(dead, ["a_poison"]);
}

/// A tenant's backlog that moves fast, so none of it is ever refused, is
/// ahead of another tenant's only run. That run does not wait for it.
#[tokio::test(flavor = "multi_thread")]
async fn one_tenant_s_backlog_does_not_hold_up_another_tenant_s_run() {
    const DB: &str = "ordo_claims_turns";
    const BACKLOG: usize = 6000;
    let pool = database(DB).await;
    enqueue_many(&pool, "tenant_x", "a", BACKLOG).await;
    enqueue_many(&pool, "tenant_y", "b", 1).await;
    let act: Act = Arc::new(|_, _| {
        Box::pin(async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(())
        })
    });
    let a = Replica::start(
        DB,
        With {
            // About 1000 a second.
            gate: Some(Arc::new(tokio::sync::Semaphore::new(20))),
            ..With::new(act, LEASE)
        },
    )
    .await;
    let started = Instant::now();
    let single = ("b0000".to_string(), 1);
    until(SOON, "the single run", || async {
        a.began().contains(&single)
    })
    .await;
    let ahead = a.began().len();
    println!(
        "the single run began after {:?}, behind {ahead}",
        started.elapsed()
    );
    assert!(ahead < BACKLOG / 4, "{ahead} of the backlog went first");
    assert_eq!(
        a.counter("ordo_trigger_spared_total"),
        0,
        "none was refused"
    );
}

/// A `coalesce` listener has 1 run at a time in a tenant with 2 replicas
/// too, and each change is in exactly 1 run.
#[tokio::test(flavor = "multi_thread")]
async fn a_coalesce_listener_has_1_run_at_a_time_on_2_replicas() {
    const DB: &str = "ordo_claims_coalesce_2";
    let pool = database(DB).await;
    let running = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    let (now, peak) = (running.clone(), most.clone());
    let act: Act = Arc::new(move |_, _| {
        let (now, peak) = (now.clone(), peak.clone());
        Box::pin(async move {
            peak.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(300)).await;
            now.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        })
    });
    let with = || With {
        listeners: vec![coalesced()],
        ..With::new(act.clone(), LEASE)
    };
    let a = Replica::start(DB, with()).await;
    let b = Replica::start(DB, with()).await;
    let made: Vec<String> = (0..20).map(|n| format!("ord_{n:02}")).collect();
    for id in &made {
        change(&pool, id).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let seen = || {
        let mut all: Vec<String> = ids(&a).into_iter().chain(ids(&b)).flatten().collect();
        all.sort();
        all
    };
    until(SOON, "every change is run", || async {
        seen().len() >= made.len() && queued(&pool).await == 0
    })
    .await;
    assert_eq!(seen(), made);
    assert_eq!(most.load(Ordering::SeqCst), 1);
}
