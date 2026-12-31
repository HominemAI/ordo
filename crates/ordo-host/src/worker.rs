//! The worker contract: what a supervised worker is, what it is given and
//! what it returns.
//!
//! Split out of [`crate::supervisor`] so a worker names this leaf and not the
//! registry that runs it. The supervisor names the workers; the workers name
//! only the contract. Every item here is re-exported at its old path,
//! `crate::supervisor::*`.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ordo_crypto::{KeyProvider, SpaceId};
use ordo_exec::lease::{Mark, Settled};
use ordo_exec::triggers::{self, Run};
use ordo_exec::{Pool, PoolError};
use ordo_fault::{FaultClass, Faulty, StoreFault};

use crate::busy_database::BusyDatabase;
use crate::deploy::Deployment;
use crate::metrics::{Metrics, NEWER_ENTRY_WAITS};
use crate::set_aside::SetAside;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// `ordo_trigger_deadletters_total{listener}`.
pub const TRIGGER_DEADLETTERS: &str = "ordo_trigger_deadletters_total";
/// `ordo_trigger_lost_claims_total{listener}`: runs this replica had
/// claimed and no longer has.
pub const TRIGGER_LOST_CLAIMS: &str = "ordo_trigger_lost_claims_total";
/// `ordo_trigger_spared_total{listener}`: runs put back because the
/// deployment was busy, with no attempt counted.
pub const TRIGGER_SPARED: &str = "ordo_trigger_spared_total";
/// `ordo_trigger_rounds_lost_total{listener}`: runs put back, or given up on,
/// because they lost every try to other writes of their tenant or were over
/// `ORDO_WRITE_ALONE_MAX_SECS`. Not in `ordo_trigger_spared_total`.
pub const TRIGGER_ROUNDS_LOST: &str = "ordo_trigger_rounds_lost_total";
/// `ordo_trigger_runs_losing{worker}`: how many queued runs of the deployment
/// have lost such a round.
pub const TRIGGER_RUNS_LOSING: &str = "ordo_trigger_runs_losing";
/// `ordo_trigger_claims_failing{worker}`: how many claims of due runs failed
/// in a row. 0 once one works.
pub const TRIGGER_CLAIMS_FAILING: &str = "ordo_trigger_claims_failing";
/// `ordo_trigger_repeats_refused_total{listener}`: executions of a run whose
/// write was already in the command log. They wrote nothing.
pub const TRIGGER_REPEATS_REFUSED: &str = "ordo_trigger_repeats_refused_total";

/// `ordo_worker_tenants_set_aside{worker}`: how many tenants a worker left
/// aside because their own work fails, while the others go on.
pub const WORKER_TENANTS_SET_ASIDE: &str = "ordo_worker_tenants_set_aside";

// ── the contract ─────────────────────────────────────────────────────────

/// What a worker did, and whether there is more waiting.
///
/// `more` is what makes obligation 3 cheap: a chunked pass returns
/// `more: true` and the supervisor re-enters `run` immediately instead of
/// waiting out the tick, so a re-seal pass gets a throttle knob (`units`
/// per chunk) without an inner loop the supervisor cannot cancel.
#[derive(Debug, Default, Clone, Copy)]
pub struct Progress {
    pub units: u64,
    pub more: bool,
}

impl Progress {
    pub fn idle() -> Progress {
        Progress::default()
    }
    pub fn did(units: u64) -> Progress {
        Progress { units, more: false }
    }
}

/// How often a worker runs.
pub enum Cadence {
    /// Fixed interval, this replica's own clock.
    Tick(Duration),
    /// A named row in `$schedules`, claimed by `claim_schedule`. Obligation
    /// 2: the name and the period travel together, so two cadences can
    /// never advance one another's `next_due`.
    Schedule {
        name: &'static str,
        period: Duration,
    },
    /// Runs continuously; `run` blocks on its own source.
    Continuous,
}

/// A worker's pass failed: the fault of the store under it, with its class
/// and its cause (AGENTS.md rule 9).
///
/// The supervisor reads the class and nothing else. Busy
/// ([`WorkerError::is_busy`]) is the database turning the pass away: it is
/// tried again and never counted (owner, 2026-12-25). Anything else is
/// counted toward quarantine.
///
/// There is no `From<String>`: an owned string is almost always an error
/// flattened on the way, which lost its class. Keep the error, or make a
/// [`StoreFault`] with its class.
#[derive(Debug)]
pub struct WorkerError(StoreFault);

impl WorkerError {
    /// An error that knows its class, with itself kept as the cause.
    pub fn of(e: impl Faulty + std::error::Error + Send + Sync + 'static) -> WorkerError {
        let (class, words, text) = (e.fault_class(), e.words(), e.to_string());
        WorkerError(StoreFault::caused_by(class, text, e).saying(words))
    }

    pub fn class(&self) -> FaultClass {
        self.0.class()
    }

    /// Was the database busy, and nothing broken?
    pub fn is_busy(&self) -> bool {
        self.0.is_busy()
    }
}

impl From<StoreFault> for WorkerError {
    fn from(f: StoreFault) -> WorkerError {
        WorkerError(f)
    }
}

impl From<PoolError> for WorkerError {
    fn from(e: PoolError) -> WorkerError {
        WorkerError(ordo_exec::store_fault(e))
    }
}

/// A sentence a worker wrote itself. It has no class, so it is broken.
impl From<&str> for WorkerError {
    fn from(why: &str) -> WorkerError {
        WorkerError(StoreFault::from(why))
    }
}

impl std::fmt::Display for WorkerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for WorkerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        std::error::Error::source(&self.0)
    }
}

/// The supervisor's own clock: how long a failure backs off per unit of
/// `backoff_secs`, and how often leadership and the orphan census are
/// looked at again.
///
/// `backoff_unit` is one second in production, which makes the backoff
/// exactly `triggers::backoff_secs` and so the platform's one backoff. A
/// test shrinks the unit to reach the tenth consecutive failure in seconds
/// rather than in five minutes; the sequence and the threshold stay the
/// production ones.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub backoff_unit: Duration,
    /// §3.5's slow tick: re-acquisition while a follower, a liveness probe
    /// of the lock's own session while the leader.
    pub leader_tick: Duration,
    /// How often the orphaned-cursor census is re-read.
    pub census_every: Duration,
    /// Failures in a row before a worker is quarantined
    /// (`ORDO_WORKER_QUARANTINE_AFTER`).
    pub quarantine_after: u64,
    /// The longest wait between two tries of a quarantined worker
    /// (`ORDO_WORKER_RETRY_MAX_SECS`). Zero stops it for good.
    pub retry_max: Duration,
    /// How long the database may turn a worker away as busy before it is
    /// raised (`ORDO_WORKER_BUSY_RAISE_SECS`).
    pub busy_raise_after: Duration,
    /// How long a leader whose job keeps failing leaves the lead to another
    /// that takes it (`ORDO_LEADER_STEP_DOWN_SECS`). Zero: it keeps it.
    pub step_down: Duration,
    /// How long Postgres keeps the lead for a replica whose machine went away
    /// (`ORDO_LEADER_LOST_SECS`).
    pub lost: Duration,
    /// How long a job that was quarantined goes without a failure before
    /// health calls it well (`ORDO_WORKER_SETTLE_SECS`).
    pub settle: Duration,
}

impl Default for Timing {
    fn default() -> Timing {
        Timing {
            backoff_unit: Duration::from_secs(1),
            leader_tick: Duration::from_secs(5),
            census_every: Duration::from_secs(60),
            quarantine_after: crate::supervisor::QUARANTINE_AFTER,
            retry_max: Duration::from_secs(crate::settings_declared::WORKER_RETRY_MAX.default()),
            busy_raise_after: Duration::from_secs(
                crate::settings_declared::WORKER_BUSY_RAISE.default(),
            ),
            step_down: Duration::from_secs(crate::settings_declared::LEADER_STEP_DOWN.default()),
            lost: Duration::from_secs(crate::settings_declared::LEADER_LOST.default()),
            settle: Duration::from_secs(crate::settings_declared::WORKER_SETTLE.default()),
        }
    }
}

impl Timing {
    pub(crate) fn backoff(&self, attempts: u64) -> Duration {
        self.backoff_unit
            .saturating_mul(
                triggers::backoff_secs(attempts as i32, triggers::BACKOFF_MAX_SECS) as u32,
            )
    }
}

/// Everything a worker is given.
///
/// It holds the `Arc<Deployment>` rather than a snapshot, so a worker reads
/// the **live** program — the same reason `PlatformState` holds the
/// deployment rather than the registry.
///
/// `Clone` for work that outlives the pass that started it: every field is a
/// handle.
#[derive(Clone)]
pub struct WorkerCtx {
    pub pool: Pool,
    pub keys: Arc<dyn KeyProvider>,
    pub deployment: Arc<Deployment>,
    pub metrics: Arc<Metrics>,
    pub space: SpaceId,
    pub cancel: Cancel,
    pub(crate) now: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub(crate) timing: Timing,
    pub(crate) busy: Arc<BusyDatabase>,
}

/// What [`WorkerCtx::newer_entry_waits`] last recorded for `worker`.
pub(crate) fn newer_entry_waits(metrics: &Metrics, worker: &str) -> u64 {
    gauge_of(metrics, NEWER_ENTRY_WAITS, worker)
}

/// What `worker`'s gauge `name` says now.
pub(crate) fn gauge_of(metrics: &Metrics, name: &str, worker: &str) -> u64 {
    metrics
        .gauge_snapshot()
        .into_iter()
        .find(|(n, labels, _)| n == name && labels.iter().any(|(_, v)| v == worker))
        .map_or(0, |(_, _, n)| n)
}

impl WorkerCtx {
    pub fn now(&self) -> u64 {
        (self.now)()
    }

    /// The pass that claimed `schedule` until `claimed` did not work, and is
    /// not tried again here: it is due again, for the next pass, the replica
    /// that leads next or after a restart.
    pub(crate) async fn give_back(&self, schedule: &str, claimed: i64) {
        let now = self.now() as i64;
        let given = self.pool.give_back_schedule(schedule, claimed, now);
        if let Err(e) = given.await {
            eprintln!(
                "worker: the schedule {schedule} could not be given back, so its failed pass \
                 waits for the next period: {e}"
            );
        }
    }

    /// Record how many of `worker`'s parts wait at a log entry a newer Ordo
    /// wrote, and log `why` when that number changes. A wait is not a
    /// failure: ten of those stop the whole worker, and here the rest of its
    /// work goes on.
    pub(crate) fn newer_entry_waits(&self, worker: &str, n: u64, why: &str) {
        let before = newer_entry_waits(&self.metrics, worker);
        if n > 0 || before > 0 {
            self.metrics
                .gauge(NEWER_ENTRY_WAITS, &[("worker", worker)], n);
        }
        if n != before {
            if n > 0 {
                eprintln!("worker {worker}: {n} waiting: {why}");
            } else {
                eprintln!("worker {worker}: no longer waits at an entry from a newer Ordo");
            }
        }
    }
}

/// Write what `job` did, or could not do, in the deployment's security events.
pub(crate) fn record_act(stream: &ordo_secevent::Recorder, job: &str, action: String, now: u64) {
    stream.observe(
        ordo_secevent::Observation {
            space: None,
            subject: ordo_secevent::Subject::platform(job),
            op: job.into(),
            kind: ordo_secevent::EventKind::CustodyAction { action },
            at: ordo_commandlog::Timestamp(now),
            correlation: ordo_secevent::correlation::mint(),
        },
        ordo_secevent::Relationship::Custodian,
    );
}

/// One unit of supervised work.
///
/// A trait rather than a closure for three mechanical reasons: the name has
/// to be `'static` because it is a metric label; the cadence has to be
/// inspectable *before* the worker runs, for the startup log's
/// enabled/disabled census; and `on_shutdown` has to exist on every worker
/// without every registration site carrying a second closure it will forget
/// to supply.
pub trait Worker: Send + Sync + 'static {
    /// Stable. It is a metric label, a startup-log line and a
    /// `/health/deep` key.
    fn name(&self) -> &'static str;
    fn cadence(&self) -> Cadence;
    fn requires_leadership(&self) -> bool {
        false
    }
    /// How long to wait for the next pass after one that worked and `ended`
    /// now. `tick` is the period in force. Each pass then starts later than
    /// the last by its own length: a worker that must be there at a moment
    /// says when that is.
    fn rests(&self, tick: Duration, _ended: std::time::Instant) -> Duration {
        tick
    }
    /// This replica lost the lead since the last pass, also when it has it
    /// back by now. Another may have led meanwhile, or none: what the worker
    /// knows of its last pass is no longer the last one.
    fn stands_down(&self) {}
    /// Whether this worker is tried again at its own period however often it
    /// failed, and not at the slow rate of a quarantined one. For a cheap
    /// read whose age matters: the lists the door answers from.
    fn keeps_its_period(&self) -> bool {
        false
    }
    /// The tenants this worker left aside, for one that walks tenants.
    fn set_aside(&self) -> Option<Arc<SetAside>> {
        None
    }
    /// One unit of work. Returns what it did and whether there is more —
    /// **never loops internally**, or the cancellation token cannot reach
    /// it.
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>>;
    /// Obligation 4. Runs once, between "workers cancelled" and "drain
    /// flushed".
    fn on_shutdown<'a>(&'a self, _ctx: &'a WorkerCtx) -> BoxFut<'a, Result<(), WorkerError>> {
        Box::pin(async { Ok(()) })
    }
}

/// Cancellation, and never a deadline (obligation 3).
///
/// A deadline would kill a chunked pass mid-chunk; a token lets it finish
/// the unit it is on and stop. `tokio_util::sync::CancellationToken` is the
/// obvious type and would be a new dependency for two fields.
#[derive(Clone, Default)]
pub struct Cancel {
    flag: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
    stop_by: Arc<std::sync::OnceLock<tokio::time::Instant>>,
}

impl Cancel {
    pub fn new() -> Cancel {
        Cancel::default()
    }
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
    /// [`Cancel::cancel`], saying when the shutdown's grace ends.
    pub fn cancel_by(&self, stop_by: tokio::time::Instant) {
        let _ = self.stop_by.set(stop_by);
        self.cancel();
    }
    /// When the shutdown's grace ends: what a final act that waits for work
    /// in flight waits until. `None` when nothing gave one.
    pub fn stop_by(&self) -> Option<tokio::time::Instant> {
        self.stop_by.get().copied()
    }
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
    /// Sleep, unless cancelled first.
    pub async fn sleep(&self, d: Duration) {
        // Before the flag is read: a cancel between the two is then heard.
        let told = self.notify.notified();
        if self.is_cancelled() {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(d) => {}
            _ = told => {}
        }
    }
}

// ── the run handler seam ─────────────────────────────────────────────────

/// What executes a routine body. **12a's**, not R3's.
///
/// `Run::context(at)` already builds the `$trigger` a body would receive
/// and `triggers::reachable` already resolves `$trigger.ids` into the row
/// bound R-G20 requires. The handler is the one thing missing.
///
/// A run that failed answers why as a [`ordo_fault::Fail`]: refused in
/// words, or its store's fault with the class kept (AGENTS.md rule 9). A
/// busy fault is not the run's failure, and neither is any store fault before
/// [`Start::begin`]: the run is put back and no attempt is counted.
pub trait RunHandler: Send + Sync + 'static {
    fn handle<'a>(
        &'a self,
        run: &'a Run,
        ctx: &'a WorkerCtx,
    ) -> BoxFut<'a, Result<(), ordo_fault::Fail>>;

    /// Whether an earlier attempt of `run` committed its writes. Asked
    /// before a run is dead-lettered: a run that did its work is finished,
    /// whatever became of the replica that did it. An error means it is not
    /// known. A handler that keeps no such record answers no.
    fn committed<'a>(&'a self, _run: &'a Run) -> BoxFut<'a, Result<bool, ordo_fault::Fail>> {
        Box::pin(async { Ok(false) })
    }

    /// What the runner calls: [`RunHandler::handle`], with the attempt
    /// counted first. That is right for any handler, and is why there is a
    /// default. A handler whose runs wait for something before they execute
    /// (a connection) has its own, and calls [`Start::begin`] once it has it,
    /// before the body does anything. A run that was still waiting when its
    /// replica stopped has then lost no attempt.
    fn carry_out<'a>(
        &'a self,
        run: &'a Run,
        ctx: &'a WorkerCtx,
        start: &'a Start,
    ) -> BoxFut<'a, Result<(), ordo_fault::Fail>> {
        Box::pin(async move {
            start.begin().await?;
            self.handle(run, ctx).await
        })
    }
}

/// The moment a run begins. An attempt is counted there and nowhere before
/// (`ordo_pool::lease`).
#[derive(Clone)]
pub struct Start {
    mark: Mark,
    queue: Pool,
    refused: Arc<AtomicBool>,
    /// How long the run may wait for its tenant's turn to write.
    turn_wait: std::time::Duration,
    passed_over: Arc<AtomicBool>,
    /// Told once the attempt is counted.
    began: Arc<tokio::sync::Notify>,
    /// The process is stopping: nothing begins any more.
    cancel: Cancel,
}

impl Start {
    /// For the run under `mark`, writing through `queue`. It waits for its
    /// tenant's turn to write for at most `turn_wait`. After `cancel` it does
    /// not begin.
    pub fn new(mark: Mark, queue: Pool, turn_wait: std::time::Duration, cancel: Cancel) -> Start {
        Start {
            mark,
            queue,
            refused: Arc::default(),
            turn_wait,
            passed_over: Arc::default(),
            began: Arc::default(),
            cancel,
        }
    }

    /// Wait for the tenant's turn to write, with no connection in hand.
    /// Taken before the body, and before [`Start::begin`]. An error means it
    /// did not come in time: the run is put back and no attempt is counted.
    pub async fn write_turn(
        &self,
        exec: &ordo_exec::Executor,
    ) -> Result<ordo_exec::turn::WriteTurn, ordo_fault::Fail> {
        // Also when this is dropped while it waits.
        struct InLine<'a>(&'a Mark);
        impl Drop for InLine<'_> {
            fn drop(&mut self) {
                self.0.in_line(false);
            }
        }
        self.mark.in_line(true);
        let _in_line = InLine(&self.mark);
        let turn = tokio::select! {
            turn = ordo_exec::turn::write_turn(&exec.pool, &exec.space.0, self.turn_wait) => turn,
            _ = self.cancel.sleep(self.turn_wait) => None,
        };
        match turn {
            Some(turn) if !self.cancel.is_cancelled() => Ok(turn),
            _ => {
                self.passed_over.store(true, Ordering::SeqCst);
                Err(format!(
                    "the tenant's turn to write did not come within {} s",
                    self.turn_wait.as_secs()
                )
                .into())
            }
        }
    }

    /// The tenant's turn did not come in time.
    pub fn passed_over(&self) -> bool {
        self.passed_over.load(Ordering::SeqCst)
    }

    /// Count the attempt. An error means the body must not execute. Calls
    /// after the first that succeeded do nothing.
    pub async fn begin(&self) -> Result<(), ordo_fault::Fail> {
        if self.cancel.is_cancelled() && !self.begun() {
            self.refused.store(true, Ordering::SeqCst);
            return Err("the server is stopping".into());
        }
        let refusal = match self.mark.begin(&self.queue).await {
            Ok(Settled::Done) => {
                self.began.notify_one();
                return Ok(());
            }
            Ok(Settled::Lost) => "the run is no longer this replica's".into(),
            Err(e) => ordo_exec::store_fault_in("marking the run as begun", e).into(),
        };
        self.refused.store(true, Ordering::SeqCst);
        Err(refusal)
    }

    /// [`Start::begin`], from the blocking thread a write's body runs on.
    pub fn begin_blocking(&self) -> Result<(), ordo_fault::Fail> {
        tokio::runtime::Handle::current().block_on(self.begin())
    }

    /// Ends once the attempt was counted.
    pub async fn has_begun(&self) {
        if !self.begun() {
            self.began.notified().await;
        }
    }

    /// The attempt was counted.
    pub fn begun(&self) -> bool {
        self.mark.begun()
    }

    /// The attempt could not be counted, so the body did not execute.
    pub fn refused(&self) -> bool {
        self.refused.load(Ordering::SeqCst)
    }
}
