//! A run whose replica stops is run by another
//! (`docs/plan-run-claims.md` section 11, tests 11 to 15; board task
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
use ordo_exec::{sql_lit, Pool, PoolConfig};
use ordo_host::metrics::Metrics;
use ordo_host::routines::{LiveRoutines, TriggerWiring};
use ordo_host::supervisor::{
    BoxFut, Cadence, Plan, Progress, RunHandler, Supervisor, Worker, WorkerCtx, WorkerError,
};
use ordo_host::trigger_runs::{TriggersAdopt, TriggersRenew, TriggersRunner};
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

struct Handler {
    act: Act,
    began: Mutex<Vec<Run>>,
    /// Bodies cut before they ended.
    cut: Arc<AtomicUsize>,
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
            let mut cut = CountCut(Some(self.cut.clone()));
            let out = (self.act)(run, &ctx.pool).await;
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
}

/// How a replica runs.
struct With {
    act: Act,
    lease: Duration,
    /// Whether its claims are renewed. A frozen process renews nothing.
    renews: bool,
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
            act,
            lease: Duration::from_secs(lease_secs),
            renews: true,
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
            began: Mutex::default(),
            cut: Arc::default(),
            committed: Mutex::new(with.committed),
        });
        let metrics = Arc::new(Metrics::new());
        let (db, h, m) = (db.to_string(), handler.clone(), metrics.clone());
        let sup = rt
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
                let leases = Leases::new(triggers::RUNS, BootId::mint(), with.lease);
                let mut workers: Vec<Arc<dyn Worker>> = vec![
                    Arc::new(TriggersBatch { live: live.clone() }),
                    Arc::new(TriggersRunner::new(live, leases.clone())),
                ];
                if with.renews {
                    workers.push(Arc::new(TriggersRenew::new(leases)));
                }
                workers.extend(with.others);
                if let Some(grace_secs) = with.adopts {
                    workers.push(Arc::new(TriggersAdopt {
                        grace_secs,
                        every: Duration::from_millis(200),
                    }));
                }
                // A replica that renews nothing is slow to claim again too, as
                // a frozen one is, so the other replica gets the run.
                let ticks = [("triggers.runner".to_string(), Duration::from_secs(4))];
                let plan = Plan {
                    workers,
                    ticks: ticks.into_iter().filter(|_| !with.renews).collect(),
                    ..Plan::default()
                };
                Supervisor::start(pool, keys, deployment, m, space, pg_cfg(&db), plan)
                    .await
                    .expect("the supervisor starts")
            })
            .await
            .expect("the replica starts");
        Replica {
            rt: Some(rt),
            sup: Arc::new(sup),
            handler,
            metrics,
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
        until(Duration::from_secs(20), "a body begins", || async {
            self.began().len() >= n
        })
        .await;
    }

    fn cut(&self) -> usize {
        self.handler.cut.load(Ordering::SeqCst)
    }

    fn lost_claims(&self) -> u64 {
        self.metrics
            .render_prometheus()
            .lines()
            .filter(|l| l.starts_with("ordo_trigger_lost_claims_total"))
            .filter_map(|l| l.rsplit(' ').next()?.parse::<u64>().ok())
            .sum()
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
    let a = Replica::start(DB, With::new(hangs(), 2)).await;
    a.has_begun(1).await;
    let b = Replica::start(DB, With::new(finishes(), 2)).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(b.began(), [], "a live replica's run was taken");
    assert_eq!((a.cut(), a.lost_claims()), (0, 0));

    a.kill();
    let killed = Instant::now();
    b.has_begun(1).await;
    // The lease, its second of rounding, and a tick.
    let took = killed.elapsed();
    assert!(took < Duration::from_secs(6), "{took:?}");
    until(Duration::from_secs(5), "the run finishes", || async {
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
            ..With::new(finishes(), 30)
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

/// A process that runs only the trigger workers adopts, and never takes the
/// deployment's one leadership from the process that has the other workers.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_with_only_the_runner_adopts_and_never_leads() {
    const DB: &str = "ordo_claims_leader";
    let pool = database(DB).await;
    let strand = "UPDATE \"$triggerruns\" SET \"claimed\" = true, \"attempts\" = 1";
    enqueue(&pool, "before").await;
    pool.rows(strand).await.unwrap();
    let runner = Replica::start(
        DB,
        With {
            adopts: Some(1),
            ..With::new(finishes(), 30)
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
            ..With::new(hangs(), 30)
        },
    )
    .await;
    until(Duration::from_secs(15), "the full one leads", || async {
        clock.0.load(Ordering::SeqCst) > 0
    })
    .await;
    assert!(full.sup.is_leader() && !runner.sup.is_leader());
    full.kill();
    enqueue(&pool, "after").await;
    pool.rows(&format!("{strand} WHERE \"run_key\" = 'after'"))
        .await
        .unwrap();
    until(Duration::from_secs(10), "the second finishes", || async {
        queued(&pool).await == 0
    })
    .await;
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
    until(Duration::from_secs(5), "the first body is cut", || async {
        (a.cut(), a.lost_claims()) == (1, 1)
    })
    .await;
    until(Duration::from_secs(5), "the run finishes", || async {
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
    let a = Replica::start(DB, With::new(act, 30)).await;
    enqueue(&pool, "settles").await;
    until(Duration::from_secs(5), "the settle is refused", || async {
        a.lost_claims() == 1
    })
    .await;
    assert_eq!(a.cut(), 0);
    enqueue(&pool, "hangs").await;
    until(Duration::from_secs(20), "the renewal says so", || async {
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
    let a = Replica::start(DB, With::new(finishes(), 30)).await;
    a.has_begun(4).await;
    until(Duration::from_secs(5), "the others finish", || async {
        cell(
            &pool,
            "SELECT count(*) FROM \"$triggerruns\" WHERE \"run_key\" <> 'a_bad'",
        )
        .await
            == "0"
    })
    .await;
    until(Duration::from_secs(10), "it settles", || async {
        queued(&pool).await == 0
    })
    .await;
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
    until(Duration::from_secs(10), "it dead-letters", || async {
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

/// The runs behind one that stops its replica every time are not claimed
/// with it, so none of them loses an attempt to it.
#[tokio::test(flavor = "multi_thread")]
async fn runs_behind_one_that_stops_its_replica_keep_their_attempts() {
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
            Ok(())
        })
    });
    let mut others = Vec::new();
    for attempt in 1..=triggers::MAX_ATTEMPTS {
        let r = Replica::start(DB, With::new(act.clone(), 1)).await;
        let poison = ("a_poison".to_string(), attempt);
        until(Duration::from_secs(20), "the poison begins", || async {
            r.began().contains(&poison)
        })
        .await;
        others.extend(r.began().into_iter().filter(|b| *b != poison));
        r.kill();
    }
    let last = Replica::start(DB, With::new(act, 1)).await;
    until(Duration::from_secs(20), "the queue empties", || async {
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
/// claimed back at once, with no attempt counted. What waited behind it was
/// never claimed. The lease is a minute, so
/// only the release explains the next replica having the runs in seconds.
#[tokio::test(flavor = "multi_thread")]
async fn a_shutdown_gives_unfinished_runs_back_at_once() {
    const DB: &str = "ordo_claims_shutdown";
    let pool = database(DB).await;
    enqueue(&pool, "a").await;
    enqueue(&pool, "b").await;
    let a = Replica::start(DB, With::new(hangs(), 60)).await;
    a.has_begun(1).await;
    a.stop(Duration::from_millis(300)).await;
    assert_eq!(a.cut(), 1);
    assert_eq!(a.lost_claims(), 0, "a release is not a lost claim");
    let left = "SELECT string_agg(\"run_key\" || \"attempts\" || \"spared\", ' ' \
                ORDER BY \"run_key\") FROM \"$triggerruns\" \
                WHERE NOT \"claimed\" AND \"claimed_by\" IS NULL";
    assert_eq!(cell(&pool, left).await, "a11 b00");
    let b = Replica::start(DB, With::new(finishes(), 60)).await;
    until(Duration::from_secs(5), "both finish", || async {
        queued(&pool).await == 0
    })
    .await;
    assert_eq!(b.began().len(), 2);
}
