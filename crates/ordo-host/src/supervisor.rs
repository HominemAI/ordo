//! R3 — the worker supervisor.
//!
//! Every loop *step* in this platform was built and tested, and none of
//! them was called from a long-running task: `drain_listener`, `fire_due`,
//! `claim_runs`, `fire_clock`, the checkpoint and attestation cadences, the
//! security-event retention pass, `prune`. This is the thing that calls
//! them.
//!
//! # The five obligations, and where each is discharged
//!
//! `plan-production-ops.md` names this supervisor three times without
//! defining it. Five obligations fall out of those three sentences:
//!
//! 1. **A worker is registered, not spawned inline** — [`Supervisor::start`]
//!    takes a set.
//! 2. **The supervisor owns the tick; the worker owns the cadence
//!    semantics.** K1 and M1 both name `claim_schedule` explicitly, and
//!    `claim_due` advances every due schedule by whichever period the
//!    *caller* passed — so two cadences through one call means the loser
//!    adopts the winner's. A supervisor that owned periods would
//!    reintroduce that bug one layer up. Hence [`Cadence::Schedule`]
//!    carries its own name and period and the loop claims per worker.
//! 3. **Chunked work must not be killed by a tick.** A worker gets a
//!    cancellation token and never a deadline, and [`Progress::more`] lets
//!    a chunked pass re-enter immediately instead of waiting out its
//!    cadence.
//! 4. **A worker may register a final act** — [`Worker::on_shutdown`], run
//!    between "workers cancelled" and "drain flushed".
//! 5. **Per-space where the work is per-space** — [`WorkerCtx`] carries the
//!    space.
//!
//! And three more this module adds:
//!
//! 6. **A worker panic must not take the door down** — and, less obviously,
//!    must not be *silent*. The default is worse than a crash: a panic in a
//!    spawned tokio task kills that task alone and nothing anywhere
//!    notices. A trigger runner that panicked once on a malformed payload
//!    would stop delivering forever while the door kept answering 200 and
//!    `/health/ready` kept saying ready.
//! 7. **Restart with backoff, and the restart is counted.**
//! 8. **A worker that is not running is named as not running** — in the
//!    startup log and on `/health/deep`, with the reason.
//!
//! # What this cannot deliver, said now rather than discovered later
//!
//! There is no routine *body* executor on any production path.
//! `Actor::Routine` has no producer, and the declaration forms are
//! checklist 12a. So R3 ships the **delivery loop** — event to batch to run
//! to claim to disposition — and a [`RunHandler`] seam where 12a's executor
//! plugs in. With no handler registered `triggers.runner` does not start,
//! and the census says why: a runner that started, claimed runs and
//! dead-lettered every one of them would look like a working trigger system
//! destroying work.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ordo_crypto::{KeyProvider, SpaceId};
use ordo_exec::clock::now_secs;
use ordo_exec::jobs::Leadership;
use ordo_exec::triggers;
use ordo_exec::{Pool, PoolConfig};

use crate::busy_database::BusyDatabase;
use crate::deploy::Deployment;
use crate::door_lists::{DoorLists, ListWatch, Traffic};
use crate::metrics::Metrics;
use crate::set_aside::answers;

// The worker contract lives in the leaf `crate::worker`; its old paths stay.
pub use crate::worker::{
    BoxFut, Cadence, Cancel, Progress, RunHandler, Start, Timing, Worker, WorkerCtx, WorkerError,
    TRIGGER_DEADLETTERS, TRIGGER_LOST_CLAIMS, TRIGGER_SPARED, WORKER_TENANTS_SET_ASIDE,
};
// ── metrics ──────────────────────────────────────────────────────────────

/// `ordo_worker_runs_total{worker,outcome}`: `ok`, `error`, `panic`, or
/// `busy` for a pass the database turned away as busy.
pub const WORKER_RUNS: &str = "ordo_worker_runs_total";
/// `ordo_worker_restarts_total{worker,reason}` — obligation 7.
pub const WORKER_RESTARTS: &str = "ordo_worker_restarts_total";
/// `ordo_worker_units_total{worker}`.
///
/// Deliberately separate from `runs_total`: a drain that runs a thousand
/// times and moves zero units looks healthy on the first series and is the
/// actual failure. The same distinction `DrainHealth` already draws between
/// `appended` and `failures`.
pub const WORKER_UNITS: &str = "ordo_worker_units_total";
/// `ordo_worker_database_busy_raised_total`: how many times a busy database
/// was raised ([`BusyDatabase`]).
pub const DATABASE_BUSY_RAISED: &str = "ordo_worker_database_busy_raised_total";
/// `ordo_worker_failing{worker}`: 1 while the worker keeps failing on this
/// replica, or did until less than `ORDO_WORKER_SETTLE_SECS` ago.
pub const WORKER_FAILING: &str = "ordo_worker_failing";
/// `ordo_supervisor_leader{}`: 1 while this replica holds leadership, 0
/// while it does not. Set only by a supervisor that has a leader-only
/// worker to run, so an absent series is a replica that never competed.
pub const SUPERVISOR_LEADER: &str = "ordo_supervisor_leader";
/// `ordo_supervisor_leadership_changes_total{to}`, `to` being `leader` or
/// `follower`. A counter beside the gauge because a scrape interval can
/// miss a flap that lasted one leadership tick, and a flapping leader is
/// the fault the operator is looking for.
pub const SUPERVISOR_LEADERSHIP_CHANGES: &str = "ordo_supervisor_leadership_changes_total";

/// How many consecutive failures before a worker is quarantined, when
/// `ORDO_WORKER_QUARANTINE_AFTER` does not say. A quarantined worker is
/// tried slowly: each wait is twice the one before, up to
/// `ORDO_WORKER_RETRY_MAX_SECS` (owner, 2026-12-30: "Retries should be
/// allowed for the possibility of self-heal."). One pass that works puts it
/// back on its cadence. A failure while the database does not answer is
/// never counted, and the count starts over at it ([`Job::fail`]). A pass a
/// busy database turned away is not counted ([`Job::turned_away`]).
///
/// The slow rate is what keeps a dependency that stays broken from flooding
/// the log and hiding every other fault. Nothing is dropped meanwhile: a
/// quarantined `triggers.drain` does not advance its listener cursor, which
/// pins the pruning floor, so its delivery is late and not lost.
pub const QUARANTINE_AFTER: u64 = crate::settings_declared::WORKER_QUARANTINE_AFTER.default();

/// A loop the supervisor reports on and does not run.
///
/// It exists for `secevent.drain`, and the reason that drain is not a
/// [`Worker`] is on `start_supervisor` in [`crate::runtime`]: its guarantees
/// are about *when* it stops and flushes, and those are the two things a
/// supervised worker hands over to the supervisor. An external appears in
/// the census with `supervised: false` beside whatever its own health says.
#[derive(Clone)]
pub struct External {
    pub name: &'static str,
    pub health: Arc<dyn Fn() -> serde_json::Value + Send + Sync>,
}

// ── per-worker status ────────────────────────────────────────────────────

/// What `/health/deep` reports for one worker.
///
/// **Atomics, not a `Mutex`** — deliberately. The supervisor catches
/// worker panics, and a panic while holding a `std::sync::Mutex` poisons
/// it; accounting behind one would let a caught worker fault break the
/// health surface that exists to report it. Panic-free by construction is
/// the only version of this that survives its own purpose.
#[derive(Default)]
pub struct WorkerStatus {
    pub name: &'static str,
    pub enabled: AtomicBool,
    /// Why it is not enabled, when it is not. `''` when it is.
    pub reason: std::sync::Mutex<String>,
    /// Past the failure limit and tried slowly, or stopped where
    /// `ORDO_WORKER_RETRY_MAX_SECS` is 0.
    pub quarantined: AtomicBool,
    /// Unix seconds of the first failure since the last pass that worked, or
    /// 0.
    pub failing_since_secs: AtomicU64,
    /// Unix seconds of a quarantined worker's next try, or 0.
    pub next_try_secs: AtomicU64,
    pub runs: AtomicU64,
    pub units: AtomicU64,
    pub failures: AtomicU64,
    /// Passes a busy database turned away. Not failures.
    pub busy: AtomicU64,
    /// Consecutive failures that count toward quarantine, reset once the
    /// worker has gone on without one for longer than the current backoff,
    /// and by a failure while the database does not answer.
    pub consecutive: AtomicU64,
    /// Failures in a row while the database did not answer. They set the
    /// backoff and nothing else.
    pub away: AtomicU64,
    pub last_success_secs: AtomicU64,
    /// Unix seconds of the last pass that failed, or 0, and its error. Both
    /// stay when it works again.
    pub last_failure_secs: AtomicU64,
    pub last_error: std::sync::Mutex<String>,
    /// A pass is under way.
    pub running: AtomicBool,
    /// A pass of its schedule is still to be done: it was due and failed.
    pub owed: AtomicBool,
    /// The same moment by the clock that only goes forward.
    last_success: std::sync::Mutex<Option<std::time::Instant>>,
    pub leader: AtomicBool,
    /// How many times this replica lost the lead. It can lose it and have it
    /// back within one rest of the worker, which then never sees `leader` off.
    lost: AtomicU64,
    /// Unix seconds until which a worker that was quarantined still counts as
    /// failing, or 0. So one that works and fails by turns does not make
    /// health go back and forth.
    settles_at_secs: AtomicU64,
    /// This replica gave the lead away over this worker, which has not
    /// worked since, here or where the lead went.
    gave_away: AtomicBool,
    /// It failed here again after that, and the lead stays here all the same.
    kept: AtomicBool,
    /// Told each time leadership comes or goes, so a worker in a long wait
    /// hears of it.
    moved: tokio::sync::Notify,
}

impl WorkerStatus {
    pub(crate) fn reason(&self) -> String {
        self.reason
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    fn succeeded(&self, now: u64) {
        self.last_success_secs.store(now, Ordering::Relaxed);
        self.gave_away.store(false, Ordering::Relaxed);
        self.kept.store(false, Ordering::Relaxed);
        if self.settles_at_secs.load(Ordering::Relaxed) <= now {
            self.settles_at_secs.store(0, Ordering::Relaxed);
        }
        let mut last = self.last_success.lock().unwrap_or_else(|e| e.into_inner());
        *last = Some(std::time::Instant::now());
    }

    pub(crate) fn last_success(&self) -> Option<std::time::Instant> {
        *self.last_success.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A pass failed at `now` with `what`.
    fn failed(&self, now: u64, what: &str) {
        self.last_failure_secs.store(now, Ordering::Relaxed);
        let mut last = self.last_error.lock().unwrap_or_else(|e| e.into_inner());
        *last = what.to_string();
    }

    /// What it does now, in 1 word. `standby`: only the leader runs it, and
    /// this replica does not lead. `stopped`: until the next restart.
    fn state(&self, leader_only: bool) -> &'static str {
        let on = |b: &AtomicBool| b.load(Ordering::Relaxed);
        let some = |n: &AtomicU64| n.load(Ordering::Relaxed) > 0;
        if !on(&self.enabled) {
            "stopped"
        } else if leader_only && !on(&self.leader) {
            "standby"
        } else if on(&self.quarantined) {
            "quarantined"
        } else if some(&self.failing_since_secs) || some(&self.away) {
            "retrying"
        } else if on(&self.running) {
            "running"
        } else {
            "waiting"
        }
    }

    /// This job in a replica's `$nodes` row ([`ordo_exec::nodes`]'s `all`).
    fn row(&self, leader_only: bool) -> serde_json::Value {
        let state = self.state(leader_only);
        let mut o = serde_json::json!({ "job": self.name, "state": state });
        if leader_only {
            o["leader_only"] = serde_json::json!(true);
        }
        if self.owed.load(Ordering::Relaxed) {
            o["owed"] = serde_json::json!(true);
        }
        let n = |n: &AtomicU64| n.load(Ordering::Relaxed);
        let tries = match state {
            "quarantined" | "retrying" | "stopped" => n(&self.consecutive) + n(&self.away),
            _ => 0,
        };
        for (field, n) in [
            ("failed_in_a_row", tries),
            ("last_success_secs", n(&self.last_success_secs)),
            ("last_failure_secs", n(&self.last_failure_secs)),
            ("next_try_secs", n(&self.next_try_secs)),
            ("settles_at_secs", n(&self.settles_at_secs)),
        ] {
            if n > 0 {
                o[field] = serde_json::json!(n);
            }
        }
        let last = self.last_error.lock().unwrap_or_else(|e| e.into_inner());
        if !last.is_empty() {
            o["last_error"] = serde_json::json!(shown(&last));
        }
        o
    }

    fn set_reason(&self, why: String) {
        match self.reason.lock() {
            Ok(mut r) => *r = why,
            Err(p) => *p.into_inner() = why,
        }
    }

    /// No longer failing. Answers whether it was quarantined.
    fn leave_quarantine(&self) -> bool {
        self.failing_since_secs.store(0, Ordering::Relaxed);
        self.next_try_secs.store(0, Ordering::Relaxed);
        let was = self.quarantined.swap(false, Ordering::Relaxed);
        if was {
            self.set_reason(String::new());
        }
        was
    }

    /// Whether health counts it as failing at `now`: it is quarantined, or
    /// was and has not settled.
    fn failing(&self, now: u64) -> bool {
        self.quarantined.load(Ordering::Relaxed)
            || self.settles_at_secs.load(Ordering::Relaxed) > now
    }

    /// The `/health/deep` shape, mirroring the security drain's section —
    /// including the posture that **not running is a first-class value**.
    pub fn json(&self) -> serde_json::Value {
        let mut o = serde_json::json!({
            "enabled": self.enabled.load(Ordering::Relaxed),
            "runs": self.runs.load(Ordering::Relaxed),
            "units": self.units.load(Ordering::Relaxed),
            "failures": self.failures.load(Ordering::Relaxed),
            "quarantined": self.quarantined.load(Ordering::Relaxed),
        });
        let reason = self.reason();
        if !reason.is_empty() {
            o["reason"] = serde_json::Value::String(reason);
        }
        for (field, n) in [
            ("busy", &self.busy),
            ("last_success_secs", &self.last_success_secs),
            ("failing_since_secs", &self.failing_since_secs),
            ("next_try_secs", &self.next_try_secs),
            ("settles_at_secs", &self.settles_at_secs),
        ] {
            let n = n.load(Ordering::Relaxed);
            if n > 0 {
                o[field] = serde_json::json!(n);
            }
        }
        if self.leader.load(Ordering::Relaxed) {
            o["leader"] = serde_json::json!(true);
        }
        if self.gave_away.load(Ordering::Relaxed) {
            o["gave_lead_away"] = serde_json::json!(true);
        }
        o
    }
}

// ── leadership, on a connection of its own ───────────────────────────────

/// What this replica knows about leadership, for `/health/deep` and the
/// metrics. Atomics for the reason [`WorkerStatus`] gives.
#[derive(Default)]
pub struct LeaderState {
    /// Whether any registered worker needs leadership. A supervisor with
    /// none never dials the lock, so a replacement replica never waits on
    /// it.
    pub wanted: bool,
    pub leader: AtomicBool,
    /// Transitions in either direction since start.
    pub changes: AtomicU64,
    /// Unix seconds of the last transition, or 0.
    pub since_secs: AtomicU64,
    /// Why the last attempt could not ask the question at all (the dial
    /// failed), as distinct from "another replica is leader". Empty when
    /// the last attempt got an answer.
    pub last_error: std::sync::Mutex<String>,
    /// Why the lead stays here while a job only the leader runs keeps
    /// failing: another replica cannot run all of the leader's jobs. Empty
    /// when nothing of the kind is in the way.
    pub kept_because: std::sync::Mutex<String>,
}

impl LeaderState {
    fn json(&self) -> serde_json::Value {
        if !self.wanted {
            return serde_json::json!({ "wanted": false });
        }
        let mut o = serde_json::json!({
            "wanted": true,
            "leader": self.leader.load(Ordering::Relaxed),
            "changes": self.changes.load(Ordering::Relaxed),
        });
        let since = self.since_secs.load(Ordering::Relaxed);
        if since > 0 {
            o["since_secs"] = serde_json::json!(since);
        }
        let err = self
            .last_error
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone());
        if !err.is_empty() {
            o["last_error"] = serde_json::Value::String(err);
        }
        let kept = self.kept_because.lock().unwrap_or_else(|e| e.into_inner());
        if !kept.is_empty() {
            o["kept_because"] = serde_json::json!(*kept);
        }
        o
    }

    /// Say why the lead stays here, in the log too when it is new.
    fn keeps(&self, why: String) {
        let mut kept = self.kept_because.lock().unwrap_or_else(|e| e.into_inner());
        if *kept != why {
            if !why.is_empty() {
                eprintln!("supervisor: the lead stays here though a job keeps failing: {why}");
            }
            *kept = why;
        }
    }

    fn set_error(&self, e: String) {
        match self.last_error.lock() {
            Ok(mut g) => *g = e,
            Err(p) => *p.into_inner() = e,
        }
    }
}

/// The lead as this replica gave it away last.
#[derive(Default)]
struct Away {
    /// Since when this replica leaves the lead to the others.
    since: Option<std::time::Instant>,
    /// The jobs it did so over, until another replica has the lead.
    over: Vec<Arc<WorkerStatus>>,
    /// The replicas that could take it then.
    to: Vec<String>,
    /// Since when it is known that none of `to` did.
    untaken: Option<std::time::Instant>,
}

impl Away {
    /// Whether one of `to` has not already let the lead go by. One that did
    /// is asked again after `wait`, and never when that is zero: each time
    /// costs [`HANDOVER_TICKS`] with nobody leading.
    fn any_new(&self, to: &[String], wait: Duration) -> bool {
        let lately = |t: std::time::Instant| wait.is_zero() || t.elapsed() < wait;
        let passed = self.untaken.is_some_and(lately);
        to.iter().any(|n| !passed || !self.to.contains(n))
    }
}

/// How many dead letters `/health/deep` lists, newest first. The total is
/// reported beside them, so the cut is visible.
const DEAD_LETTERS_SHOWN: usize = 10;

/// How much of a failing job's last error a replica's `$nodes` row keeps, in
/// characters. The whole of it is on that replica's own `/health/deep`.
const REASON_SHOWN: usize = 200;

fn shown(why: &str) -> String {
    why.chars().take(REASON_SHOWN).collect()
}

/// The host of a webhook destination, and nothing after it.
fn destination_host(url: &str) -> String {
    ordo_egress::HttpsUrl::parse(url)
        .map(|u| u.host().to_string())
        .unwrap_or_else(|_| "-".to_string())
}

/// The dead-letter half of the census.
#[derive(Default, Clone)]
struct DeadLetters {
    total: usize,
    recent: Vec<triggers::DeadLetter>,
    /// Attestation webhook deliveries that ran out of attempts, across
    /// every tenant (owner ruling 2026-10-05: readable by the deployment
    /// owner). The total, and the newest [`DEAD_LETTERS_SHOWN`].
    attest_total: u64,
    attest_recent: Vec<ordo_exec::webhook::DeadLetter>,
}

/// One orphaned listener cursor: registered, non-evictable, and not a
/// listener this deployment serves. §3.7: reported, never acted on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Orphan {
    pub consumer: String,
    pub position: u64,
    pub advanced_at: u64,
}

// ── the supervisor ───────────────────────────────────────────────────────

/// A registered worker and everything the supervisor knows about it.
pub struct Registered {
    pub worker: Arc<dyn Worker>,
    pub status: Arc<WorkerStatus>,
    /// The tick this worker actually runs on: its own, unless the operator
    /// overrode it (`ORDO_WORKER_<NAME>_TICK_MS`, [`tick_overrides`]). Held
    /// here rather than recomputed, so the census prints the number the loop
    /// is using.
    pub tick: Duration,
}

/// The running set.
pub struct Supervisor {
    ctx: Arc<WorkerCtx>,
    registered: Vec<Registered>,
    /// Taken by [`Supervisor::shutdown`], which is why this is behind a lock
    /// and the method takes `&self`.
    ///
    /// **It takes `&self` because the running supervisor is shared.**
    /// `PlatformState` holds an `Arc<Supervisor>` so `/health/deep` can
    /// answer the census, and the router holds a clone of that state. A
    /// shutdown that consumed `self` therefore had to reach the value
    /// through `Arc::into_inner`, which returns `None` whenever any of those
    /// clones is still alive: at the point `serve` shuts down, they all are.
    /// The whole of §1.5 step 3 and obligation 4 then took the `None` arm,
    /// silently, and the process exited 0 having cancelled nothing, run no
    /// final act, and released leadership only when its socket closed. A
    /// `&self` shutdown cannot be defeated by a handle somebody else holds.
    ///
    /// The lock is held only long enough to `take` the vector, never across
    /// an `await`, and a poisoned guard is unwrapped into its value for the
    /// reason [`WorkerStatus`] gives: nothing in the supervisor's own
    /// accounting may panic because of a panic it caught.
    tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Held by the overseer task between ticks and taken by
    /// [`Supervisor::shutdown`] at §1.5 step 5. A `tokio` mutex because the
    /// overseer probes the lock's session while holding it.
    leadership: Arc<tokio::sync::Mutex<Option<Leadership>>>,
    lead: Arc<LeaderState>,
    orphans: Arc<std::sync::Mutex<Vec<Orphan>>>,
    dead: Arc<std::sync::Mutex<DeadLetters>>,
    external: Vec<External>,
    /// Workers the census names as not running, with the reason.
    pub disabled: Vec<(String, String)>,
    lists: Option<Arc<DoorLists>>,
}

/// What the supervisor was asked to run.
#[derive(Default)]
pub struct Plan {
    pub workers: Vec<Arc<dyn Worker>>,
    /// Names the operator excluded (`ORDO_WORKERS`), or `None` for "every
    /// worker whose enabling condition holds".
    pub allow: Option<Vec<String>>,
    pub disabled: Vec<(String, String)>,
    /// Loops reported in the census and run by somebody else.
    pub external: Vec<External>,
    /// The keys (`Listener::key`) of every listener this deployment serves.
    /// A `listener`-kind cursor in `$logconsumers` that is not among them is
    /// an orphan (§3.7).
    pub listeners: Vec<String>,
    pub timing: Timing,
    /// Per-worker tick overrides, keyed by [`Worker::name`]. Built from the
    /// environment by [`tick_overrides`]; empty means every worker runs its
    /// own default.
    pub ticks: std::collections::HashMap<String, Duration>,
    /// The watch over the lists the door answers from. `None` in a process
    /// that serves no door.
    pub lists: Option<ListWatch>,
}

/// `ORDO_WORKER_<NAME>_TICK_MS` for each of `names`, where `<NAME>` is the
/// worker's name uppercased with `.` written `_`: `triggers.drain` is
/// `ORDO_WORKER_TRIGGERS_DRAIN_TICK_MS`.
///
/// **An unreadable value is a refusal, not a default.** A variable that is
/// set, ignored and never mentioned is the configuration equivalent of a
/// worker that is not running and says nothing, which is the defect
/// obligation 8 exists to prevent. Zero is refused for the same reason it
/// would be a bug rather than a fast tick: a worker with a zero tick spins.
///
/// The override moves the **tick**, never a [`Cadence::Schedule`] period.
/// The period is what `claim_schedule` writes into `$schedules.next_due`,
/// and obligation 2 is that the worker owns it: a supervisor that let an
/// environment variable change it would be the `claim_due` bug one layer
/// up. On a scheduled worker the override changes only how often the
/// replica asks whether the schedule is due.
pub fn tick_overrides<'a>(
    names: impl IntoIterator<Item = &'a str>,
) -> Result<std::collections::HashMap<String, Duration>, String> {
    let mut out = std::collections::HashMap::new();
    for name in names {
        let var = format!(
            "ORDO_WORKER_{}_TICK_MS",
            name.replace('.', "_").to_uppercase()
        );
        let Ok(raw) = std::env::var(&var) else {
            continue;
        };
        let ms: u64 = raw.trim().parse().map_err(|_| {
            format!("{var} is `{raw}`, which is not a whole number of milliseconds")
        })?;
        if ms == 0 {
            return Err(format!("{var} is 0, and a worker with no tick spins"));
        }
        out.insert(name.to_string(), Duration::from_millis(ms));
    }
    Ok(out)
}

/// The tables `ensure_platform_tables` deliberately does not create.
///
/// Called by [`Supervisor::start`] and again by whoever registers a
/// listener before starting one — **two callers of an idempotent DDL guard
/// is the correct number when two independent things both need the table**,
/// and `register_listener` writes a `$logconsumers` row, so it cannot run
/// before this has.
pub async fn bootstrap(pool: &Pool) -> Result<(), String> {
    ordo_exec::prune::ensure_tables(pool)
        .await
        .map_err(|e| format!("$logconsumers: {e}"))?;
    ordo_exec::cadence::ensure_tables(pool)
        .await
        .map_err(|e| format!("$attestations: {e}"))?;
    // K1: the re-seal pass table. Written by `ordo keys rotate` and by the
    // worker, and read by both; created by whoever starts the worker, for
    // the same reason `$logconsumers` is.
    ordo_exec::reseal::ensure_tables(pool)
        .await
        .map_err(|e| format!("$reseal: {e}"))?;
    Ok(())
}

impl Supervisor {
    /// Create `$logconsumers` and `$attestations`, then start every worker.
    ///
    /// **The bootstrap DDL goes here, not in `ensure_platform_tables`**, and
    /// the checklist already made that trade deliberately: the trigger
    /// tables are in `ensure_platform_tables` because accumulation rides the
    /// write transaction and must exist before the first write, while a
    /// cursor is registered by whoever starts the listener. The supervisor
    /// **is** whoever starts the listener. Moving `$logconsumers` down would
    /// create it in every process that opens a pool — the playground, every
    /// conformance suite, every `ordo` command — for a table only listeners
    /// and the pruner use, and would quietly reverse a decision somebody
    /// wrote down.
    pub async fn start(
        pool: Pool,
        keys: Arc<dyn KeyProvider>,
        deployment: Arc<Deployment>,
        metrics: Arc<Metrics>,
        space: SpaceId,
        pg: PoolConfig,
        plan: Plan,
    ) -> Result<Supervisor, String> {
        bootstrap(&pool).await?;

        let cancel = Cancel::new();
        let ctx = Arc::new(WorkerCtx {
            pool,
            keys,
            deployment,
            metrics,
            space: space.clone(),
            cancel: cancel.clone(),
            now: Arc::new(now_secs),
            timing: plan.timing,
            busy: Arc::new(BusyDatabase::new(plan.timing.busy_raise_after)),
        });

        let mut disabled = plan.disabled;
        let mut omitted = Vec::new();
        let mut registered = Vec::new();
        let mut tasks = Vec::new();
        let mut wants_leader = false;
        let mut leader_only = Vec::new();

        for worker in plan.workers {
            let name = worker.name();
            if let Some(allow) = &plan.allow {
                if !allow.iter().any(|a| a == name) {
                    disabled.push((name.into(), "not in ORDO_WORKERS".into()));
                    omitted.push(name);
                    continue;
                }
            }
            // Obligation 2's `$schedules` row must exist before `claim`
            // (`jobs::claim_schedule`) can ever find it due: the claim is
            // an `UPDATE ... WHERE name IN (SELECT ...)`, which matches
            // nothing for a name nobody has inserted, so a `Cadence::
            // Schedule` worker with no prior row would idle forever. This
            // is the one seed, `ON CONFLICT DO NOTHING` (`jobs::schedule`)
            // so a replica joining a deployment that already has the row
            // never resets a cycle in progress, and `next_due = 0` so the
            // replica that DOES create it runs at once rather than waiting
            // out a full period first. `usage.rollup` is the first worker
            // through this path; `keys.reseal` (K1) rides the same one.
            if let Cadence::Schedule { name: sched, .. } = worker.cadence() {
                let tx = ctx.pool.begin().await.map_err(|e| e.to_string())?;
                tx.schedule(sched, 0).await.map_err(|e| e.to_string())?;
                tx.commit().await.map_err(|e| e.to_string())?;
            }
            wants_leader |= worker.requires_leadership();
            let status = Arc::new(WorkerStatus {
                name,
                enabled: AtomicBool::new(true),
                ..WorkerStatus::default()
            });
            if worker.requires_leadership() {
                leader_only.push(status.clone());
            }
            registered.push(Registered {
                worker: worker.clone(),
                status: status.clone(),
                tick: resolve_tick(worker.cadence(), plan.ticks.get(name).copied()),
            });
        }

        // One leadership claim for the whole supervisor, contended only if
        // some worker wants it: a deployment running nothing leader-only
        // should not hold a lock a replacement replica then waits on.
        let lead = Arc::new(LeaderState {
            wanted: wants_leader,
            ..LeaderState::default()
        });
        let leadership = Arc::new(tokio::sync::Mutex::new(None));
        let orphans = Arc::new(std::sync::Mutex::new(Vec::new()));
        let dead = Arc::new(std::sync::Mutex::new(DeadLetters::default()));

        // The first attempt and the first census happen here, before
        // `start` returns, so the startup log and the first `/health/deep`
        // already answer. The overseer repeats both on its slow tick.
        let lists = plan.lists.map(|w| {
            Arc::new(DoorLists::new(
                w,
                &registered,
                &omitted,
                plan.timing.leader_tick,
            ))
        });
        let overseer = Overseer {
            ctx: ctx.clone(),
            lists: lists.clone(),
            pg,
            lead: lead.clone(),
            leadership: leadership.clone(),
            leader_only,
            every: registered
                .iter()
                .map(|r| (r.worker.clone(), r.status.clone()))
                .collect(),
            away: std::sync::Mutex::default(),
            led_since: std::sync::Mutex::new(None),
            orphans: orphans.clone(),
            dead: dead.clone(),
            listeners: plan.listeners,
        };
        overseer.contend().await;
        overseer.census().await;
        tasks.push(tokio::spawn(overseer.run()));

        // The loops start after the first leadership answer, so a
        // leader-only worker on the replica that won begins at once rather
        // than one leadership tick later.
        for r in &registered {
            tasks.push(tokio::spawn(worker_loop(
                r.worker.clone(),
                r.status.clone(),
                ctx.clone(),
                cancel.clone(),
                r.tick,
            )));
        }

        Ok(Supervisor {
            ctx,
            registered,
            tasks: std::sync::Mutex::new(tasks),
            leadership,
            lead,
            orphans,
            dead,
            external: plan.external,
            disabled,
            lists,
        })
    }

    /// Whether this replica currently holds leadership.
    pub fn is_leader(&self) -> bool {
        self.lead.leader.load(Ordering::Relaxed)
    }

    /// The orphaned listener cursors the last census found.
    pub fn orphans(&self) -> Vec<Orphan> {
        self.orphans
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    /// The `/health/deep` `supervisor` section: leadership and the
    /// orphaned-cursor census. Separate from [`Supervisor::health`] because
    /// that section is keyed by worker name, and neither of these is a
    /// worker.
    pub fn overview(&self) -> serde_json::Value {
        let now = now_secs();
        let orphans: Vec<serde_json::Value> = self
            .orphans()
            .into_iter()
            .map(|o| {
                serde_json::json!({
                    "consumer": o.consumer,
                    "position": o.position,
                    "advanced_at": o.advanced_at,
                    "idle_secs": now.saturating_sub(o.advanced_at),
                })
            })
            .collect();
        let dead = self
            .dead
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone());
        serde_json::json!({
            "leadership": self.lead.json(),
            // §3.7: listed, never removed. Removing one is an operator act
            // (`ordo triggers deregister`, over `prune::deregister_consumer`),
            // because a replica on the next
            // version deregistering a listener a replica on this one still
            // serves would reset its at-least-once guarantee.
            "orphaned_listeners": orphans,
            // §3.6: dead letters are an operator alert, and this is where
            // the alert can be read. Paging stays the deployment's.
            "dead_letters": {
                "total": dead.total,
                "recent": dead.recent.iter().map(|d| serde_json::json!({
                    "run_key": d.run_key,
                    "listener": d.listener,
                    "attempts": d.attempts,
                    "at": d.at,
                    "reason": d.reason,
                })).collect::<Vec<_>>(),
            },
            // Attestation deliveries that gave up, every tenant's, newest
            // first. Read only: there is no retry for these yet. The
            // destination is shown as its host alone, because a webhook URL
            // often carries a token in its path, and that is the tenant owner's to read (`std.space.attestationDeadLetters`)
            // rather than every reader of this page's.
            "attestation_dead_letters": {
                "total": dead.attest_total,
                "recent": dead.attest_recent.iter().map(|d| serde_json::json!({
                    "space": d.space.0,
                    "upto": d.upto,
                    "host": destination_host(&d.destination),
                    "attempts": d.attempts,
                    "at": d.at,
                    "reason": d.reason,
                })).collect::<Vec<_>>(),
            },
        })
    }

    /// The `/health/deep` `workers` section.
    pub fn health(&self) -> serde_json::Value {
        let mut o = serde_json::Map::new();
        for r in &self.registered {
            let mut v = r.status.json();
            let waits = crate::worker::newer_entry_waits(&self.ctx.metrics, r.status.name);
            if waits > 0 {
                v["waits_on_newer_entry"] = serde_json::json!(waits);
            }
            if let Some(aside) = r.worker.set_aside().filter(|a| !a.is_empty()) {
                v["not_done"] = aside.json();
            }
            for (field, gauge) in [
                ("claims_failing", crate::worker::TRIGGER_CLAIMS_FAILING),
                ("runs_losing", crate::worker::TRIGGER_RUNS_LOSING),
            ] {
                let n = crate::worker::gauge_of(&self.ctx.metrics, gauge, r.status.name);
                if n > 0 {
                    v[field] = serde_json::json!(n);
                }
            }
            o.insert(r.status.name.to_string(), v);
        }
        for x in &self.external {
            let mut v = (x.health)();
            if !v.is_object() {
                v = serde_json::json!({ "detail": v });
            }
            v["enabled"] = serde_json::json!(true);
            v["supervised"] = serde_json::json!(false);
            o.insert(x.name.to_string(), v);
        }
        for (name, why) in &self.disabled {
            o.insert(
                name.clone(),
                serde_json::json!({ "enabled": false, "reason": why }),
            );
        }
        serde_json::Value::Object(o)
    }

    /// The `/health/deep` `database.busy` answer: the database has been busy
    /// for longer than `ORDO_WORKER_BUSY_RAISE_SECS`, or `None`.
    pub fn busy_database(&self) -> Option<serde_json::Value> {
        self.ctx.busy.raised()
    }

    /// Names and statuses, for the startup log's census.
    pub fn running(&self) -> Vec<&'static str> {
        self.registered.iter().map(|r| r.status.name).collect()
    }

    /// The running half of the startup log: each worker with the cadence it
    /// is actually on.
    ///
    /// The number is printed because a tick is overridable
    /// ([`tick_overrides`]) and an operator who set one needs to see it took
    /// effect. Printing it for every worker rather than only the overridden
    /// ones is the same posture as the DISABLED lines: a default nobody
    /// states is a default somebody will assume is something else.
    pub fn census(&self) -> Vec<(&'static str, String)> {
        self.registered
            .iter()
            .map(|r| {
                let how = match r.worker.cadence() {
                    Cadence::Tick(_) => format!("tick {}ms", r.tick.as_millis()),
                    Cadence::Schedule { name, period } => format!(
                        "schedule {name} every {}s, polled {}ms",
                        period.as_secs(),
                        r.tick.as_millis()
                    ),
                    Cadence::Continuous => "continuous".to_string(),
                };
                let how = if r.worker.requires_leadership() {
                    format!("{how}, leader only")
                } else {
                    how
                };
                (r.status.name, how)
            })
            .chain(self.external.iter().map(|x| {
                (
                    x.name,
                    "unsupervised: its own tick, its own flush".to_string(),
                )
            }))
            // An `External` is a loop this process runs and does not
            // supervise, and it belongs in the log for the same reason it
            // belongs on `/health/deep`: the census's claim is "these are the
            // loops in this process", and `secevent.drain` is one. Saying
            // `unsupervised` rather than nothing keeps the two surfaces
            // agreeing, where `/health/deep` says `supervised: false`.
            .collect()
    }

    /// Registered workers that are **quarantined**: past
    /// `ORDO_WORKER_QUARANTINE_AFTER` consecutive failures and tried slowly
    /// ([`QUARANTINE_AFTER`]).
    ///
    /// For `/health/ready`'s "the workers that must run are running" check.
    /// Atomic loads over an in-memory `Vec`, so this is cheap enough to run
    /// on every probe — no dial, no lock that a worker's own fault could
    /// hold. A worker this supervisor never registered (nothing runs it) is
    /// not this check's business: quarantine is a fact about a worker that
    /// runs and fails, not about coverage.
    pub fn quarantined(&self) -> Vec<&'static str> {
        self.registered
            .iter()
            .filter(|r| r.status.quarantined.load(Ordering::Relaxed))
            .map(|r| r.status.name)
            .collect()
    }

    /// The workers `/health/deep` counts as failing here: the quarantined,
    /// those that were less than `ORDO_WORKER_SETTLE_SECS` ago, and those
    /// with a tenant whose work failed again.
    pub fn failing(&self) -> Vec<&'static str> {
        let now = self.ctx.now();
        self.registered
            .iter()
            .filter(|r| r.status.failing(now) || tenants_failing(&r.worker) > 0)
            .map(|r| r.status.name)
            .collect()
    }

    /// This replica's name in `$nodes`, where it has a row.
    pub fn node(&self) -> Option<String> {
        self.lists.as_ref().map(|l| l.node().node())
    }

    /// What answers whether this replica could serve, its lists aside: its
    /// `$nodes` row says that it does only then.
    pub(crate) fn judged_by(&self, ready: crate::door_lists::Ready) {
        if let Some(l) = &self.lists {
            l.judged_by(ready);
        }
    }

    /// Whether this replica belongs in traffic, by the age of the lists its
    /// door answers from.
    pub async fn traffic(&self) -> Traffic {
        match &self.lists {
            Some(l) => l.traffic(&self.ctx.pool, self.ctx.now()).await,
            None => Traffic::Fresh,
        }
    }

    /// The door's lists past their limit, for `/health/deep`.
    pub fn stale_lists(&self) -> serde_json::Value {
        match &self.lists {
            Some(l) => l.json(),
            None => serde_json::json!([]),
        }
    }

    /// §1.5 steps 3 and 5: cancel, let each worker finish its current unit,
    /// run every final act, then release leadership.
    ///
    /// `&self`, not `self`, and the field doc on `tasks` says why: the
    /// running supervisor is shared with `/health/deep`, so a shutdown that
    /// needed sole ownership did nothing at all in the shipped binary.
    /// Returns how many final acts ran, which is the number `serve` prints.
    pub async fn shutdown(&self, grace: Duration) -> usize {
        let deadline = tokio::time::Instant::now() + grace;
        self.ctx.cancel.cancel_by(deadline);
        // Locked only to take the vector. Awaiting a join handle while
        // holding a `std::sync::Mutex` would hold it across an await.
        let tasks = std::mem::take(&mut *self.tasks.lock().unwrap_or_else(|e| e.into_inner()));
        for t in tasks {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if tokio::time::timeout(left, t).await.is_err() {
                eprintln!("supervisor: a worker did not stop within the grace");
            }
        }
        // Obligation 4, after cancellation and before the security drain
        // flushes — M1's partial period belongs in the record the drain is
        // about to write.
        let mut acts = 0;
        for r in &self.registered {
            match r.worker.on_shutdown(&self.ctx).await {
                Ok(()) => acts += 1,
                Err(e) => eprintln!("supervisor: {}'s final act failed: {e}", r.status.name),
            }
        }
        // Explicit, before the pool goes: closing the leadership connection
        // is what lets the replacement replica take over in milliseconds
        // rather than at TCP timeout.
        // The overseer has been joined above, so nothing re-acquires after
        // this.
        if self.leadership.lock().await.take().is_some() {
            self.lead.leader.store(false, Ordering::Relaxed);
            self.ctx.metrics.set(SUPERVISOR_LEADER, &[], 0);
        }
        acts
    }
}

/// How many leadership ticks the other replicas get to take a lead that was
/// left to them, before the one that left it asks whether any did.
const HANDOVER_TICKS: u32 = 3;

/// The supervisor's own background task: leadership on §3.5's slow tick,
/// and the orphaned-cursor census.
///
/// **Why a probe and not only `acquire`.** A leader cannot learn it has
/// lost the lock by trying to take it again: advisory locks are re-entrant
/// per session, so the question has to be asked on the session that holds
/// it, and the only way a session-scoped lock is lost is that the session
/// ends. So the leader asks "is my session still there" each tick, bounded
/// by the tick, and a follower asks "can I take the lock" each tick. Both
/// answers update the per-worker `leader` flag the worker loops read, so a
/// follower that wins starts its leader-only workers on their next pass and
/// a leader whose session died stops them before their next unit.
struct Overseer {
    ctx: Arc<WorkerCtx>,
    lists: Option<Arc<DoorLists>>,
    pg: PoolConfig,
    lead: Arc<LeaderState>,
    leadership: Arc<tokio::sync::Mutex<Option<Leadership>>>,
    leader_only: Vec<Arc<WorkerStatus>>,
    every: Vec<(Arc<dyn Worker>, Arc<WorkerStatus>)>,
    away: std::sync::Mutex<Away>,
    /// Since when this replica leads.
    led_since: std::sync::Mutex<Option<std::time::Instant>>,
    orphans: Arc<std::sync::Mutex<Vec<Orphan>>>,
    dead: Arc<std::sync::Mutex<DeadLetters>>,
    listeners: Vec<String>,
}

impl Overseer {
    async fn run(self) {
        tokio::join!(self.leads(), self.watches());
    }

    /// Apart from [`Overseer::watches`], and with nothing in it unbounded: a
    /// leader that is cut off from the database has to ask for its lock again
    /// before `ORDO_LEADER_LOST_SECS`, when another may have it.
    async fn leads(&self) {
        let timing = &self.ctx.timing;
        loop {
            self.ctx.cancel.sleep(timing.leader_tick).await;
            if self.ctx.cancel.is_cancelled() {
                return;
            }
            self.contend().await;
            self.within(async {
                self.forgive().await;
                self.report().await;
            })
            .await;
        }
    }

    /// How long one act on the database may hold up the next look at the
    /// lead.
    fn bound(&self) -> Duration {
        self.ctx.timing.leader_tick.max(Duration::from_secs(1))
    }

    async fn within<T>(&self, act: impl std::future::Future<Output = T>) -> Option<T> {
        tokio::time::timeout(self.bound(), act).await.ok()
    }

    async fn watches(&self) {
        let tick = self.ctx.timing.leader_tick;
        let census_every = self.ctx.timing.census_every;
        let mut last_census = tokio::time::Instant::now();
        loop {
            self.ctx.cancel.sleep(tick).await;
            if self.ctx.cancel.is_cancelled() {
                return;
            }
            if let Some(lists) = &self.lists {
                lists.look(&self.ctx.pool, self.ctx.now()).await;
            }
            if last_census.elapsed() >= census_every {
                self.census().await;
                last_census = tokio::time::Instant::now();
            }
        }
    }

    /// One leadership step: probe if leader, try to acquire if not.
    async fn contend(&self) {
        if !self.lead.wanted {
            return;
        }
        let bound = self.bound();
        let mut held = self.leadership.lock().await;
        if let Some(l) = held.as_ref() {
            let alive = tokio::time::timeout(bound, l.is_held())
                .await
                .unwrap_or(false);
            if !alive {
                // Dropping it closes whatever is left of the session. The
                // loss is recorded before the retry below, so a lock that
                // was lost and retaken inside one tick still shows as two
                // transitions rather than as nothing.
                *held = None;
                self.flip(false);
            }
        }
        if held.is_some() && self.steps_down().await {
            // The others read that it holds off before they can take it.
            self.within(self.report()).await;
            // Closing the session gives the lock back.
            *held = None;
            self.flip(false);
        }
        if held.is_none() && self.held_off().await {
            self.ctx.metrics.set(SUPERVISOR_LEADER, &[], 0);
            return;
        }
        if held.is_none() {
            let dial = Leadership::acquire(&self.pg, &self.ctx.space.0, self.ctx.timing.lost);
            match tokio::time::timeout(bound, dial).await {
                Ok(Ok(l)) => {
                    self.lead.set_error(String::new());
                    if l.is_some() {
                        self.nobody_took_it();
                    }
                    self.flip(l.is_some());
                    *held = l;
                }
                Ok(Err(e)) => {
                    self.lead.set_error(e);
                    self.flip(false);
                }
                Err(_) => {
                    self.lead
                        .set_error("the leadership dial did not answer within its tick".into());
                    self.flip(false);
                }
            }
        }
        self.ctx
            .metrics
            .set(SUPERVISOR_LEADER, &[], u64::from(held.is_some()));
    }

    /// Does a job only the leader runs keep failing here, so another replica
    /// should try it (owner, 2026-12-30)? Once for each job, until it has
    /// worked: a cause every replica shares moves the lead once from each and
    /// then stays where it is, and health says so.
    async fn steps_down(&self) -> bool {
        let away = self.ctx.timing.step_down;
        let quarantined = |s: &&Arc<WorkerStatus>| s.quarantined.load(Ordering::Relaxed);
        let (tried, failing): (Vec<_>, Vec<_>) = self
            .leader_only
            .iter()
            .filter(quarantined)
            .partition(|s| s.gave_away.load(Ordering::Relaxed));
        for s in tried {
            if !s.kept.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "worker {}: it fails here again after this replica gave the lead away over \
                     it. The lead stays here now, and it is tried slowly until it works",
                    s.name
                );
            }
        }
        if away.is_zero() || failing.is_empty() {
            self.lead.keeps(String::new());
            return false;
        }
        let to = match self.takers().await {
            Ok(to) => to,
            Err(why) => {
                self.lead.keeps(why);
                return false;
            }
        };
        self.lead.keeps(String::new());
        if !self.away().any_new(&to, self.ctx.timing.retry_max) {
            return false;
        }
        let names: Vec<_> = failing.iter().map(|s| s.name).collect();
        eprintln!(
            "supervisor: {} keeps failing here, so this replica leaves the lead to another for \
             {} s ({})",
            names.join(", "),
            away.as_secs(),
            crate::settings_declared::LEADER_STEP_DOWN.name
        );
        *self.away() = Away {
            since: Some(std::time::Instant::now()),
            over: failing.into_iter().cloned().collect(),
            to,
            untaken: None,
        };
        true
    }

    fn away(&self) -> std::sync::MutexGuard<'_, Away> {
        self.away.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The lead came back. If no other replica had it meanwhile, no job was
    /// tried anywhere else, so none has used up its once.
    fn nobody_took_it(&self) {
        let over = {
            let mut away = self.away();
            away.since = None;
            if away.over.is_empty() {
                return;
            }
            away.untaken = Some(std::time::Instant::now());
            std::mem::take(&mut away.over)
        };
        self.record("leadership-not-taken", &over, "");
    }

    /// Replica `to` has the lead this one gave away: the once is used up.
    fn taken_by(&self, to: &str) {
        let over = std::mem::take(&mut self.away().over);
        if over.is_empty() {
            return;
        }
        for s in &over {
            s.gave_away.store(true, Ordering::Relaxed);
        }
        self.record("leadership-given-away", &over, &format!(" to {to}"));
    }

    fn record(&self, act: &str, over: &[Arc<WorkerStatus>], to: &str) {
        let Some(lists) = &self.lists else { return };
        let jobs: Vec<_> = over.iter().map(|s| s.name).collect();
        let action = format!("{act}{to} over {}", jobs.join(", "));
        eprintln!("supervisor: {action}");
        crate::worker::record_act(lists.stream(), "supervisor", action, self.ctx.now());
    }

    /// The other replicas whose rows are of now.
    async fn others(&self) -> Vec<ordo_exec::nodes::Node> {
        let Some(lists) = &self.lists else {
            return Vec::new();
        };
        let me = lists.node().node();
        let live = self.within(ordo_exec::nodes::live(&self.ctx.pool)).await;
        let mut all = live.and_then(Result::ok).unwrap_or_default();
        all.retain(|n| n.node != me && n.heard_now());
        all
    }

    /// The replicas the lead could go to, or why it must stay. Each that
    /// could take it has to run every job it is for, because this one does
    /// not choose which does: one that `ORDO_WORKERS` gives fewer jobs, or
    /// that does not say which it has, would leave the rest with nobody. One
    /// that gave the lead away itself takes nothing now.
    async fn takers(&self) -> Result<Vec<String>, String> {
        let others = self.others().await;
        // This replica has the lock, so a row that says so is an old one. It
        // must not be read as that replica taking the lead afterwards.
        if others.iter().any(|n| n.jobs_say("leader")) {
            return Ok(Vec::new());
        }
        let mut to = Vec::new();
        for n in others.iter().filter(|n| !n.jobs_say("holds_off")) {
            let Some(can) = n.jobs_under("can_lead") else {
                return Err(format!(
                    "replica {} does not say which jobs it runs, as one of an older version",
                    n.node
                ));
            };
            let missing = self.leader_only.iter().find(|s| !can.contains(&s.name));
            match missing {
                _ if can.is_empty() => {}
                Some(s) => {
                    return Err(format!(
                        "replica {} could take it and does not run {} (its ORDO_WORKERS)",
                        n.node, s.name
                    ));
                }
                None => to.push(n.node.clone()),
            }
        }
        Ok(to)
    }

    /// Does this replica leave the lead to the others now? For as long as the
    /// setting says, and no longer than one of them holds it: a replica that
    /// was to take it and was killed leaves nobody.
    async fn held_off(&self) -> bool {
        let (since, waits) = {
            let away = self.away();
            (away.since, !away.over.is_empty())
        };
        if since.is_none() && !waits {
            return false;
        }
        let others = self.others().await;
        let leads = others.iter().find(|n| n.jobs_say("leader"));
        if let Some(n) = leads {
            self.taken_by(&n.node);
        }
        let timing = &self.ctx.timing;
        let holds = since.is_some_and(|since| {
            since.elapsed() < timing.step_down
                && (since.elapsed() < timing.leader_tick * HANDOVER_TICKS || leads.is_some())
        });
        if !holds {
            self.away().since = None;
        }
        holds
    }

    /// Forget that the lead was given away over a job once it has worked on
    /// the replica that leads now: its next trouble is a new one.
    async fn forgive(&self) {
        let gave = |s: &&Arc<WorkerStatus>| s.gave_away.load(Ordering::Relaxed);
        let gave: Vec<_> = self.leader_only.iter().filter(gave).collect();
        if gave.is_empty() || self.lead.leader.load(Ordering::Relaxed) {
            return;
        }
        let others = self.others().await;
        let leads = others.iter().find(|n| n.jobs_say("leader"));
        let worked = leads.and_then(|n| n.jobs_under("worked"));
        for s in gave {
            if worked.iter().flatten().any(|w| *w == s.name) {
                s.gave_away.store(false, Ordering::Relaxed);
            }
        }
    }

    /// Say which jobs keep failing here: in the metrics, and in this
    /// replica's `$nodes` row, where every other replica reads it.
    async fn report(&self) {
        let now = self.ctx.now();
        let (mut all, mut every) = (Vec::new(), Vec::new());
        for (worker, s) in &self.every {
            let (failing, tenants) = (s.failing(now), tenants_failing(worker));
            let mut row = s.row(worker.requires_leadership());
            if let Some((space, why)) = worker.set_aside().and_then(|a| a.worst()) {
                row["tenants"] = serde_json::json!(tenants);
                row["tenant_error"] = serde_json::json!(shown(&format!("{space}: {why}")));
            }
            every.push(row);
            self.ctx.metrics.gauge(
                WORKER_FAILING,
                &[("worker", s.name)],
                u64::from(failing || tenants > 0),
            );
            if !failing && tenants == 0 {
                continue;
            }
            let mut o = serde_json::json!({ "job": s.name });
            let since = s.failing_since_secs.load(Ordering::Relaxed);
            if since > 0 {
                o["failing_since_secs"] = serde_json::json!(since);
            }
            if tenants > 0 {
                o["tenants"] = serde_json::json!(tenants);
            }
            let reason = shown(&s.reason());
            if !reason.is_empty() {
                o["reason"] = serde_json::json!(reason);
            }
            all.push(o);
        }
        let Some(lists) = &self.lists else { return };
        let leads = self.lead.leader.load(Ordering::Relaxed);
        let since = *self.led_since.lock().unwrap_or_else(|e| e.into_inner());
        let named = |which: &dyn Fn(&WorkerStatus) -> bool| -> Vec<&str> {
            let these = self.leader_only.iter().filter(|s| which(s));
            these.map(|s| s.name).collect()
        };
        let jobs = serde_json::json!({
            "leader": leads,
            "failing": all,
            "all": every,
            "can_lead": named(&|_| true),
            "holds_off": self.away().since.is_some(),
            "gave_away": named(&|s| s.gave_away.load(Ordering::Relaxed)),
            "worked": named(&|s| leads && since.is_some() && s.last_success() >= since),
        });
        if lists.node().jobs(jobs) {
            lists.node().write().await;
        }
    }

    /// Record this replica's leadership, and count it if it changed.
    ///
    /// The per-worker flags are written first, so a leader-only worker has
    /// stopped taking new units by the time anything reports the loss.
    fn flip(&self, now: bool) {
        for s in &self.leader_only {
            if s.leader.swap(now, Ordering::SeqCst) && !now {
                s.lost.fetch_add(1, Ordering::SeqCst);
            }
        }
        if self.lead.leader.swap(now, Ordering::SeqCst) != now {
            let to = if now { "leader" } else { "follower" };
            if !now {
                self.lead.keeps(String::new());
            }
            *self.led_since.lock().unwrap_or_else(|e| e.into_inner()) =
                now.then(std::time::Instant::now);
            for s in &self.leader_only {
                s.moved.notify_one();
            }
            self.lead.changes.fetch_add(1, Ordering::Relaxed);
            self.lead.since_secs.store(now_secs(), Ordering::Relaxed);
            self.ctx
                .metrics
                .incr(SUPERVISOR_LEADERSHIP_CHANGES, &[("to", to)]);
            eprintln!("supervisor: this replica is now the {to}");
        }
    }

    /// Re-read the dead letters and the orphaned listener cursors. A failure
    /// keeps the last answer: a census that blanked itself whenever the
    /// database blinked would report "no orphans" at exactly the wrong
    /// moment.
    async fn census(&self) {
        if let Err(e) = ordo_exec::nodes::forget_gone(&self.ctx.pool).await {
            eprintln!("supervisor: the rows of replicas that are gone were not deleted: {e}");
        }
        let space = ordo_commandlog::SpaceId(self.ctx.space.0.clone());
        if let Ok(all) = triggers::dead_letters(&self.ctx.pool, &space).await {
            let total = all.len();
            let recent: Vec<_> = all.into_iter().rev().take(DEAD_LETTERS_SHOWN).collect();
            match self.dead.lock() {
                Ok(mut g) => {
                    g.total = total;
                    g.recent = recent;
                }
                Err(p) => {
                    let mut g = p.into_inner();
                    g.total = total;
                    g.recent = recent;
                }
            }
        }
        if let Ok((total, recent)) =
            ordo_exec::webhook::recent_dead_letters(&self.ctx.pool, DEAD_LETTERS_SHOWN).await
        {
            match self.dead.lock() {
                Ok(mut g) => {
                    g.attest_total = total;
                    g.attest_recent = recent;
                }
                Err(p) => {
                    let mut g = p.into_inner();
                    g.attest_total = total;
                    g.attest_recent = recent;
                }
            }
        }
        let Ok(all) = ordo_exec::prune::consumers(&self.ctx.pool, &space).await else {
            return;
        };
        let found: Vec<Orphan> = all
            .into_iter()
            .filter(|c| c.kind == ordo_exec::prune::ConsumerKind::Listener)
            .filter(|c| !self.listeners.iter().any(|k| k == &c.name))
            .map(|c| Orphan {
                consumer: c.name,
                position: c.position,
                advanced_at: c.advanced_at,
            })
            .collect();
        match self.orphans.lock() {
            Ok(mut g) => *g = found,
            Err(p) => *p.into_inner() = found,
        }
    }
}

/// One worker's loop. Every obligation that is not about scheduling is
/// discharged here.
async fn worker_loop(
    worker: Arc<dyn Worker>,
    status: Arc<WorkerStatus>,
    ctx: Arc<WorkerCtx>,
    cancel: Cancel,
    tick: Duration,
) {
    use futures::FutureExt;

    let name = worker.name();
    let job = Job {
        ctx: &ctx,
        status: &status,
        name,
        cancel: &cancel,
        tick,
        keeps_its_period: worker.keeps_its_period(),
    };
    // Since when every pass has succeeded.
    let mut well_since: Option<std::time::Instant> = None;
    // The schedule was claimed until this moment, and the pass did not work:
    // it is still owed, and the schedule would not say so for a period.
    let mut owed: Option<Claimed> = None;

    let mut lost = 0;

    while !cancel.is_cancelled() {
        let now_lost = status.lost.load(Ordering::SeqCst);
        if now_lost != lost {
            lost = now_lost;
            worker.stands_down();
        }
        // Leader-only workers idle rather than exit when this replica is a
        // follower: leadership can move, and a worker that exited would
        // need a restart to notice. The overseer flips the flag; this is
        // where "start" and "stop" take effect, between units.
        if worker.requires_leadership() && !status.leader.load(Ordering::Relaxed) {
            // The replica that leads now runs it, and says how it does.
            give_back(&ctx, owed.take()).await;
            status.owed.store(false, Ordering::Relaxed);
            status.leave_quarantine();
            status.settles_at_secs.store(0, Ordering::Relaxed);
            status.consecutive.store(0, Ordering::Relaxed);
            if let Some(aside) = worker.set_aside() {
                aside.keep([]);
            }
            not_busy(&ctx, name);
            job.rest(ctx.timing.leader_tick).await;
            continue;
        }
        // Obligation 2: the schedule is claimed with the worker's OWN
        // period, so two cadences cannot advance one another's `next_due`.
        if let Cadence::Schedule {
            name: sched,
            period,
        } = worker.cadence()
        {
            // An owed pass asks too: where it is due again, this is both.
            match claim(&ctx, sched, period).await {
                Ok(Some(claimed)) => owed = Some(claimed),
                Ok(None) if owed.is_some() => {}
                Ok(None) => {
                    not_busy(&ctx, name);
                    cancel.sleep(tick).await;
                    continue;
                }
                Err(e) if e.is_busy() => {
                    well_since = None;
                    job.turned_away(&WorkerError::from(e)).await;
                    continue;
                }
                Err(e) => {
                    not_busy(&ctx, name);
                    let what = format!(
                        "the schedule could not be claimed (store {}): {e}",
                        e.class()
                    );
                    well_since = None;
                    if job.fail("error", &what, None).await == Then::Stop {
                        break;
                    }
                    continue;
                }
            }
        }

        let started = std::time::Instant::now();
        // Obligation 6. `futures` is already a dependency and the workspace
        // sets no `panic = "abort"`, so unwinding is available.
        status.running.store(true, Ordering::Relaxed);
        let outcome = std::panic::AssertUnwindSafe(worker.run(&ctx))
            .catch_unwind()
            .await;
        status.running.store(false, Ordering::Relaxed);

        let busy = matches!(&outcome, Ok(Err(e)) if e.is_busy());
        if matches!(outcome, Ok(Ok(_))) {
            owed = None;
        }
        status.owed.store(owed.is_some(), Ordering::Relaxed);
        if !busy {
            not_busy(&ctx, name);
        }

        if let Some(aside) = worker.set_aside() {
            ctx.metrics.gauge(
                WORKER_TENANTS_SET_ASIDE,
                &[("worker", name)],
                aside.len() as u64,
            );
        }

        let failed = match outcome {
            Ok(Ok(progress)) => {
                status.runs.fetch_add(1, Ordering::Relaxed);
                ctx.metrics
                    .incr(WORKER_RUNS, &[("worker", name), ("outcome", "ok")]);
                if progress.units > 0 {
                    status.units.fetch_add(progress.units, Ordering::Relaxed);
                    ctx.metrics
                        .incr_by(WORKER_UNITS, &[("worker", name)], progress.units);
                }
                status.succeeded(ctx.now());
                status.away.store(0, Ordering::Relaxed);
                if status.leave_quarantine() {
                    eprintln!("worker {name}: works again, and is back on its own period");
                    // The next failure is the first again, so it waits 1
                    // backoff and not the slow wait this pass ended.
                    status.consecutive.store(0, Ordering::Relaxed);
                    let settles = ctx.now() + ctx.timing.settle.as_secs();
                    status.settles_at_secs.store(settles, Ordering::Relaxed);
                }
                // **The reset rule.** Consecutive failures reset once the
                // worker *has gone on succeeding for longer than the current
                // backoff*, not on any success: a worker that fails after
                // doing one unit of work would otherwise sit at attempt 1
                // forever and hammer a broken dependency at one-second
                // intervals while reporting progress. Measured over passes
                // and not within one: most passes are short, and a worker
                // whose passes are would count failures days apart as
                // consecutive.
                let well = *well_since.get_or_insert(started);
                let attempts = status.consecutive.load(Ordering::Relaxed);
                if attempts == 0 || well.elapsed() >= ctx.timing.backoff(attempts) {
                    status.consecutive.store(0, Ordering::Relaxed);
                }
                if progress.more {
                    // Obligation 3: re-enter immediately rather than wait
                    // out the tick.
                    continue;
                }
                if !matches!(worker.cadence(), Cadence::Continuous) {
                    let rest = worker.rests(tick, std::time::Instant::now());
                    cancel.sleep(rest).await;
                }
                None
            }
            Ok(Err(e)) if busy => {
                well_since = None;
                job.turned_away(&e).await;
                None
            }
            Ok(Err(e)) => Some(("error", e.to_string())),
            Err(panic) => {
                let what = panic
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "a panic with no message".into());
                Some(("panic", what))
            }
        };
        if let Some((outcome, what)) = failed {
            well_since = None;
            let at_most = worker.set_aside().and_then(|a| a.shares_a_fault());
            if job.fail(outcome, &what, at_most).await == Then::Stop {
                break;
            }
        }
    }
    give_back(&ctx, owed).await;
}

/// A schedule this replica claimed: its name, and when it is due next.
type Claimed = (&'static str, i64);

/// Give back a claim whose pass did not work ([`WorkerCtx::give_back`]).
async fn give_back(ctx: &WorkerCtx, owed: Option<Claimed>) {
    if let Some((name, claimed)) = owed {
        ctx.give_back(name, claimed).await;
    }
}

/// The tick a worker's loop sleeps for, and where an override lands.
///
/// A `Schedule` worker polls at its period, capped at thirty seconds, so a
/// daily schedule is still picked up promptly by whichever replica is leader
/// when it falls due. The cap is a poll interval and never the period: the
/// period goes to `claim_schedule`, which is what advances `next_due`, and
/// obligation 2 keeps that the worker's.
///
/// `Continuous` blocks on its own source, so its tick is zero and an
/// override of it would be meaningless.
pub(crate) fn resolve_tick(cadence: Cadence, override_ms: Option<Duration>) -> Duration {
    match (cadence, override_ms) {
        (Cadence::Continuous, _) => Duration::from_millis(0),
        (_, Some(d)) => d,
        (Cadence::Tick(d), None) => d,
        (Cadence::Schedule { period, .. }, None) => period.min(Duration::from_secs(30)),
    }
}

/// Claim `name`'s schedule when it is due, and answer the claim. A store that failed keeps its
/// class, so the log says whether it was busy.
async fn claim(
    ctx: &WorkerCtx,
    name: &'static str,
    period: Duration,
) -> Result<Option<Claimed>, ordo_fault::StoreFault> {
    let tx = ctx.pool.begin().await.map_err(ordo_exec::store_fault)?;
    let (now, period) = (ctx.now() as i64, period.as_secs() as i64);
    let due = tx
        .claim_schedule(name, now, period)
        .await
        .map_err(ordo_exec::store_fault)?;
    tx.commit().await.map_err(ordo_exec::store_fault)?;
    Ok(due.then_some((name, now + period)))
}

/// How many of `worker`'s tenants failed again when they were tried again.
fn tenants_failing(worker: &Arc<dyn Worker>) -> usize {
    worker.set_aside().map_or(0, |a| a.failing())
}

/// What a worker's loop does after a failed pass.
#[derive(Debug, PartialEq, Eq)]
enum Then {
    Go,
    /// Quarantined, and `ORDO_WORKER_RETRY_MAX_SECS` is 0. Never for a worker
    /// that [keeps its period](Worker::keeps_its_period).
    Stop,
}

/// One worker's loop, as what follows a pass that did not work sees it.
struct Job<'a> {
    ctx: &'a WorkerCtx,
    status: &'a WorkerStatus,
    name: &'static str,
    cancel: &'a Cancel,
    tick: Duration,
    /// [`Worker::keeps_its_period`].
    keeps_its_period: bool,
}

impl Job<'_> {
    /// Wait, or until leadership comes or goes.
    async fn rest(&self, wait: Duration) {
        tokio::select! {
            () = self.cancel.sleep(wait) => {}
            () = self.status.moved.notified() => {}
        }
    }

    /// The database was busy and turned the pass away. That is no fault of
    /// the worker's: the pass is tried again after a backoff and is not
    /// counted toward quarantine (owner, 2026-12-25). It is not logged each
    /// time either. Past `ORDO_WORKER_BUSY_RAISE_SECS` it is raised once
    /// (owner, 2026-12-27; [`BusyDatabase`]).
    async fn turned_away(&self, why: &WorkerError) {
        let Job { ctx, status, .. } = self;
        status.runs.fetch_add(1, Ordering::Relaxed);
        status.busy.fetch_add(1, Ordering::Relaxed);
        ctx.metrics
            .incr(WORKER_RUNS, &[("worker", self.name), ("outcome", "busy")]);
        let turn = ctx.busy.turned_away(self.name, &why.to_string(), ctx.now());
        if let Some(line) = turn.raise {
            ctx.metrics.incr(DATABASE_BUSY_RAISED, &[]);
            eprintln!("{line}");
        }
        let wait = retry_wait(ctx.timing.backoff(turn.in_a_row), self.tick);
        // Not past the moment it is to be raised, so that is not late.
        self.cancel
            .sleep(turn.raise_in.map_or(wait, |d| wait.min(d)))
            .await;
    }

    /// The pass failed. Whether that is the worker's own failure is asked at
    /// each one, not at the last: the failures of an outage would otherwise
    /// be counted, and the last of them can end just after the database
    /// returned. A database that is away is no fault of the worker's: the
    /// count starts over and the worker keeps trying. A panic is always the
    /// worker's own.
    ///
    /// `at_most` bounds the slow wait below `ORDO_WORKER_RETRY_MAX_SECS`.
    async fn fail(&self, outcome: &'static str, what: &str, at_most: Option<Duration>) -> Then {
        let Job {
            ctx, status, name, ..
        } = self;
        status.runs.fetch_add(1, Ordering::Relaxed);
        status.failures.fetch_add(1, Ordering::Relaxed);
        status.failed(ctx.now(), what);
        ctx.metrics
            .incr(WORKER_RUNS, &[("worker", name), ("outcome", outcome)]);
        ctx.metrics
            .incr(WORKER_RESTARTS, &[("worker", name), ("reason", outcome)]);

        if outcome != "panic" && !answers(&ctx.pool).await {
            status.leave_quarantine();
            status.consecutive.store(0, Ordering::Relaxed);
            let n = status.away.fetch_add(1, Ordering::Relaxed) + 1;
            eprintln!(
                "worker {name}: {outcome} (the database does not answer, {n} in a row, \
                 not counted toward quarantine) — {what}"
            );
            self.cancel
                .sleep(retry_wait(ctx.timing.backoff(n), self.tick))
                .await;
            return Then::Go;
        }
        status.away.store(0, Ordering::Relaxed);
        if status.settles_at_secs.load(Ordering::Relaxed) > 0 {
            let settles = ctx.now() + ctx.timing.settle.as_secs();
            status.settles_at_secs.store(settles, Ordering::Relaxed);
        }
        let _ = status.failing_since_secs.compare_exchange(
            0,
            ctx.now(),
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
        let n = status.consecutive.fetch_add(1, Ordering::Relaxed) + 1;
        let limit = ctx.timing.quarantine_after;
        if n < limit {
            eprintln!("worker {name}: {outcome} ({n} consecutive) — {what}");
            // The platform's ONE backoff, called rather than re-derived; the
            // unit is one second outside a test (see `Timing`).
            self.cancel
                .sleep(retry_wait(ctx.timing.backoff(n), self.tick))
                .await;
            return Then::Go;
        }

        status.set_reason(format!(
            "quarantined after {n} consecutive failures: {what}"
        ));
        let first = !status.quarantined.swap(true, Ordering::Relaxed);
        let mut timing = ctx.timing;
        if timing.retry_max.is_zero() && self.keeps_its_period {
            // The door would go on answering from what it read last.
            timing.retry_max = Timing::default().retry_max;
        }
        if timing.retry_max.is_zero() {
            status.enabled.store(false, Ordering::Relaxed);
            eprintln!(
                "worker {name}: {outcome}, QUARANTINED after {n} consecutive failures, the \
                 most {} allows, and stopped until the next restart because {} is 0. \
                 Nothing is dropped: its work waits — {what}",
                crate::settings_declared::WORKER_QUARANTINE_AFTER.name,
                crate::settings_declared::WORKER_RETRY_MAX.name,
            );
            return Then::Stop;
        }
        timing.retry_max = timing.retry_max.min(at_most.unwrap_or(Duration::MAX));
        let slow = slow_wait(&timing, n - limit, self.tick);
        let wait = if self.keeps_its_period {
            retry_wait(ctx.timing.backoff(n), self.tick).min(slow)
        } else {
            spread(slow)
        };
        let next = ctx.now() + wait.as_secs();
        status.next_try_secs.store(next, Ordering::Relaxed);
        if first {
            eprintln!(
                "worker {name}: {outcome}, QUARANTINED after {n} consecutive failures, the \
                 most {} allows. It keeps trying, each wait twice the one before, up to {} \
                 ({} s). Nothing is dropped: its work waits — {what}",
                crate::settings_declared::WORKER_QUARANTINE_AFTER.name,
                crate::settings_declared::WORKER_RETRY_MAX.name,
                timing.retry_max.as_secs(),
            );
        } else if says(n - limit, wait, slow) {
            eprintln!(
                "worker {name}: {outcome} ({n} consecutive, quarantined, next try in {} s) — \
                 {what}",
                next.saturating_sub(ctx.now())
            );
        }
        self.rest(wait).await;
        Then::Go
    }
}

/// `worker` is not being turned away by a busy database now.
fn not_busy(ctx: &WorkerCtx, name: &'static str) {
    if let Some(line) = ctx.busy.answered(name) {
        eprintln!("{line}");
    }
}

/// How long a failed worker waits before its next attempt: the backoff,
/// never longer than the worker's own period. A worker that ticks every
/// second must not sleep 64 s after an error, because that is slower than
/// the work it normally does. A zero tick (`Continuous`) has no period to
/// cap by.
fn retry_wait(backoff: Duration, tick: Duration) -> Duration {
    if tick.is_zero() {
        backoff
    } else {
        backoff.min(tick)
    }
}

/// How long a quarantined worker waits, `past` failures after the one that
/// quarantined it: twice the wait before it, up to
/// `ORDO_WORKER_RETRY_MAX_SECS`.
fn slow_wait(timing: &Timing, past: u64, tick: Duration) -> Duration {
    let from = retry_wait(timing.backoff(timing.quarantine_after), tick);
    let doublings = past.saturating_add(1).min(31) as u32;
    from.saturating_mul(1 << doublings).min(timing.retry_max)
}

/// `wait`, less up to a fifth of it at random, so the replicas of a
/// deployment do not all try again at one moment.
fn spread(wait: Duration) -> Duration {
    let mut b = [0u8; 1];
    // Without randomness they try together, and nothing else is lost.
    let _ = getrandom::getrandom(&mut b);
    wait - wait.mul_f64(f64::from(b[0]) / 255.0 / 5.0)
}

/// Whether the failure `past` the one that quarantined the worker is logged.
/// One line for each slow wait: a worker that keeps its own period is tried
/// more often than that, and its tries between are counted and not logged.
fn says(past: u64, wait: Duration, slow: Duration) -> bool {
    let tries = (slow.as_millis() / wait.as_millis().max(1)).max(1);
    u128::from(past).is_multiple_of(tries)
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[test]
    fn a_quarantined_worker_waits_twice_as_long_each_time_up_to_the_ceiling() {
        let timing = Timing::default();
        let tick = Duration::from_secs(1);
        let waits: Vec<u64> = (0..12)
            .map(|past| slow_wait(&timing, past, tick).as_secs())
            .collect();
        assert_eq!(
            waits,
            [2, 4, 8, 16, 32, 64, 128, 256, 512, 900, 900, 900],
            "from its own period of 1 s"
        );
        for past in [40, u64::MAX] {
            assert_eq!(slow_wait(&timing, past, tick), timing.retry_max);
        }
        for _ in 0..200 {
            let w = spread(timing.retry_max);
            assert!(w <= timing.retry_max && w >= timing.retry_max.mul_f64(0.799));
        }
    }

    #[test]
    fn a_quarantined_worker_logs_one_line_a_slow_wait_whatever_its_own_period() {
        let timing = Timing::default();
        let minute = Duration::from_secs(60);
        assert!((1..100).all(|past| {
            let slow = slow_wait(&timing, past, minute);
            says(past, slow, slow) && says(past, slow.mul_f64(0.8), slow)
        }));
        // The deny list, read every 15 s: a day of failures is 5760 tries.
        let own = Duration::from_secs(15);
        let lines = (1..5760)
            .filter(|&past| says(past, own, slow_wait(&timing, past, own)))
            .count();
        assert!((90..=110).contains(&lines), "{lines} lines in a day");
    }

    #[test]
    fn an_erroring_worker_backs_off_with_each_failure_and_never_waits_longer_than_its_period() {
        let timing = Timing::default();
        for period in [
            Duration::from_secs(1),
            Duration::from_secs(10),
            Duration::from_secs(600),
        ] {
            let mut last = Duration::ZERO;
            for n in 1..QUARANTINE_AFTER {
                let wait = retry_wait(timing.backoff(n), period);
                assert!(wait >= last, "attempt {n} waited less than the one before");
                assert!(
                    wait <= period,
                    "attempt {n} waited {wait:?}, past {period:?}"
                );
                assert!(!wait.is_zero(), "attempt {n} did not wait at all");
                last = wait;
            }
        }
        // A 600 s worker still backs off from 2 s upward, and a continuous
        // worker (no period) keeps the plain backoff.
        assert_eq!(
            retry_wait(timing.backoff(1), Duration::from_secs(600)),
            Duration::from_secs(2)
        );
        assert_eq!(
            retry_wait(timing.backoff(3), Duration::ZERO),
            Duration::from_secs(8)
        );
    }
}
