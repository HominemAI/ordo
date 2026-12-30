//! The workers that carry out queued runs: claim them, renew the claims,
//! settle them, and take over the ones an older version left behind
//! (`docs/plan-run-claims.md`).
//!
//! A claim is a lease (`ordo_pool::lease`). A replica that stops renews
//! nothing, so its runs come due again within one lease and any replica
//! runs them.
//!
//! Runs go in parallel, beside requests, and nothing here limits how many
//! are running. What limits them is what they use: a database's connections,
//! a tenant's share of them. No order between runs is promised.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures::FutureExt;
use ordo_env::Number;
use ordo_exec::lease::{self, Claim, Gone, Lease, Leases, Settle, Settled};
use ordo_exec::triggers::{self, Retries, Run};
use ordo_exec::{Pool, PoolConfig, PoolError};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::metrics::Metrics;
use crate::settings_declared as declared;
use crate::worker::{
    BoxFut, Cadence, Progress, RunHandler, Start, Worker, WorkerCtx, WorkerError,
    TRIGGER_CLAIMS_FAILING, TRIGGER_DEADLETTERS, TRIGGER_LOST_CLAIMS, TRIGGER_ROUNDS_LOST,
    TRIGGER_RUNS_LOSING, TRIGGER_SPARED,
};

// The periods below are not settings: nothing a deployment has or does
// makes another value right. Each says why it has the one it has.

/// How often the runner looks for due runs when the last look found all of
/// them. `ORDO_WORKER_TRIGGERS_RUNNER_TICK_MS` changes it.
const LOOK_EVERY: Duration = Duration::from_millis(250);

/// How often it looks for room when enough of its claims are still waiting.
/// It reads memory only, so sooner than anything it waits for is soon enough.
const ROOM_EVERY: Duration = Duration::from_millis(10);

/// The longest wait after a claim that failed. Not a setting: 1 cheap
/// statement every 5 s is no load on any database, and when it is back, due
/// runs are already late.
const CLAIM_RETRY_MAX: Duration = Duration::from_secs(5);

/// How long a run that was lost before is left when another such run is
/// running here. Not a setting: it only spaces out the looks of the few runs
/// that were lost twice, and what limits those is `ORDO_TRIGGERS_RUN_MAX_SECS`.
const APART_WAIT_SECS: u64 = 8;

/// How often a replica looks for runs an older version claimed. Small beside
/// the grace it then gives them, 60 s at the least, and it reads an empty
/// index. Not a setting: the grace is the one that says when they run.
const ADOPT_EVERY: Duration = Duration::from_secs(30);

/// How long shutdown waits for a run it has cut to stop, and then for
/// settles still being tried. Beside the shutdown's own grace, which is the
/// setting: a body that was cut stops at its next statement.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

/// The three workers' names.
pub const RUNNER: &str = "triggers.runner";
pub const RENEW: &str = "triggers.renew";
pub const ADOPT: &str = "triggers.adopt";

// ── settings ─────────────────────────────────────────────────────────────

pub const LEASE_ENV: &str = declared::TRIGGERS_LEASE.name;
pub const ADOPT_GRACE_ENV: &str = declared::TRIGGERS_ADOPT_GRACE.name;

pub const CLAIM_ROWS_ENV: &str = declared::TRIGGERS_CLAIM_ROWS.name;
pub const MAX_ATTEMPTS_ENV: &str = declared::TRIGGERS_MAX_ATTEMPTS.name;
pub use ordo_exec::triggers::MAX_ROUNDS_ENV;
pub const BACKOFF_MAX_ENV: &str = declared::TRIGGERS_BACKOFF_MAX.name;
pub const BUSY_WAIT_ENV: &str = declared::TRIGGERS_BUSY_WAIT.name;
pub const TURN_WAIT_ENV: &str = declared::TRIGGERS_TURN_WAIT.name;
pub const RUN_MAX_ENV: &str = declared::TRIGGERS_RUN_MAX.name;
pub const QUEUE_POOL_SIZE_ENV: &str = declared::PG_QUEUE_POOL_SIZE.name;
/// How runs are claimed, tried and given up on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimSettings {
    /// `ORDO_TRIGGERS_LEASE_SECS`: how long a claimed run stays hidden
    /// without a renewal.
    pub lease_secs: u64,
    /// `ORDO_TRIGGERS_ADOPT_GRACE_SECS`: how long a run an older version
    /// claimed is left before it is due again. Unset, 1800 or the longest a
    /// function may run plus 61, whichever is more.
    pub adopt_grace_secs: u64,
    /// `ORDO_TRIGGERS_CLAIM_ROWS`: the most claimed runs that wait to begin
    /// here at once, and so the most 1 claim takes. Not a limit on running
    /// ones.
    pub claim_rows: u64,
    /// `ORDO_TRIGGERS_MAX_ATTEMPTS`, `ORDO_TRIGGERS_BACKOFF_MAX_SECS` and
    /// `ORDO_TRIGGERS_MAX_ROUNDS`.
    pub retries: Retries,
    /// `ORDO_TRIGGERS_BUSY_WAIT_SECS`: how long a run waits after the
    /// deployment was too busy for it.
    pub busy_wait_secs: u64,
    /// `ORDO_TRIGGERS_TURN_WAIT_SECS`: how long a run waits for its tenant's
    /// turn to write before it is put back.
    pub turn_wait_secs: u64,
    /// `ORDO_TRIGGERS_RUN_MAX_SECS`: the longest 1 run may take. Unset, the
    /// longest a function may run plus 60.
    pub run_max_secs: u64,
    /// `ORDO_PG_QUEUE_POOL_SIZE`: the connections claims, renewals and
    /// settles use, apart from the ones requests and runs share.
    pub queue_pool_size: u64,
}

impl Default for ClaimSettings {
    fn default() -> Self {
        ClaimSettings {
            lease_secs: declared::TRIGGERS_LEASE.default(),
            adopt_grace_secs: 1800,
            claim_rows: declared::TRIGGERS_CLAIM_ROWS.default(),
            retries: Retries::default(),
            busy_wait_secs: declared::TRIGGERS_BUSY_WAIT.default(),
            turn_wait_secs: declared::TRIGGERS_TURN_WAIT.default(),
            run_max_secs: 960,
            queue_pool_size: declared::PG_QUEUE_POOL_SIZE.default(),
        }
    }
}

impl ClaimSettings {
    /// Reads each through `get`. A value out of range refuses the boot,
    /// naming the setting and its default. So does a grace a function on an
    /// older replica could outlast, and a run limit a function here could:
    /// `fn_wall_ceiling_secs` is `ORDO_FN_WALL_CEILING_SECS`.
    pub fn from_vars(
        get: &dyn Fn(&str) -> Option<String>,
        fn_wall_ceiling_secs: u64,
    ) -> Result<ClaimSettings, (&'static str, String)> {
        let d = ClaimSettings::default();
        let given = |n: Number| n.given(get(n.name).as_deref());
        let read = |n: Number| n.from_raw(get(n.name).as_deref());
        let lease_secs = read(declared::TRIGGERS_LEASE)?;
        let longest = fn_wall_ceiling_secs + 60;
        // Unset, it follows the ceiling, so a deployment that raised the
        // ceiling before this setting existed still boots.
        let follows = d.adopt_grace_secs.max(longest + 1);
        let adopt_grace_secs = given(declared::TRIGGERS_ADOPT_GRACE)?.unwrap_or(follows);
        let ceiling_env = crate::functions::WALL_CEILING_ENV;
        if adopt_grace_secs <= longest {
            return Err((
                ADOPT_GRACE_ENV,
                format!(
                    "{adopt_grace_secs} s is not over {longest} s, which is {ceiling_env} \
                     ({fn_wall_ceiling_secs}) plus 60: a function an older replica is still \
                     running would be run again. Set {ADOPT_GRACE_ENV} to {} or more, unset it, or \
                     lower {ceiling_env}",
                    longest + 1,
                ),
            ));
        }
        let run_max_secs = given(declared::TRIGGERS_RUN_MAX)?.unwrap_or(longest.max(30));
        if run_max_secs <= fn_wall_ceiling_secs {
            return Err((
                RUN_MAX_ENV,
                format!(
                    "{run_max_secs} s is not over {ceiling_env} ({fn_wall_ceiling_secs}): a \
                     function would be cut before its own limit. Set {RUN_MAX_ENV} to {} or \
                     more, unset it, or lower {ceiling_env}",
                    fn_wall_ceiling_secs + 1,
                ),
            ));
        }
        Ok(ClaimSettings {
            lease_secs,
            adopt_grace_secs,
            claim_rows: read(declared::TRIGGERS_CLAIM_ROWS)?,
            retries: Retries {
                max_attempts: read(declared::TRIGGERS_MAX_ATTEMPTS)? as i32,
                backoff_max_secs: read(declared::TRIGGERS_BACKOFF_MAX)?,
                max_rounds: read(declared::TRIGGERS_MAX_ROUNDS)? as i32,
            },
            busy_wait_secs: read(declared::TRIGGERS_BUSY_WAIT)?,
            turn_wait_secs: read(declared::TRIGGERS_TURN_WAIT)?,
            run_max_secs,
            queue_pool_size: read(declared::PG_QUEUE_POOL_SIZE)?,
        })
    }

    /// The queue's own pool on the deployment's database. A statement on it
    /// waits for a connection as long as a renewal may take, and not the
    /// shorter time a request is given: runs that all end at once must not
    /// be refused their settles.
    pub fn queue_pool(&self, pg: &PoolConfig) -> PoolConfig {
        PoolConfig {
            size: self.queue_pool_size as usize,
            acquire_timeout: Duration::from_secs(self.lease_secs) / 6,
            ..pg.clone()
        }
    }
}

/// The workers an `ORDO_WORKERS` list names. `triggers.runner` brings the two
/// that keep its claims: without the renewal, every run longer than the
/// lease would be dropped. A list written before they existed stays right.
pub fn allowed(list: &str) -> Vec<String> {
    let mut names: Vec<String> = list
        .split(',')
        .map(|w| w.trim().to_string())
        .filter(|w| !w.is_empty())
        .collect();
    if names.iter().any(|w| w == RUNNER) {
        names.extend([RENEW.to_string(), ADOPT.to_string()]);
    }
    names
}

/// The three workers over one set of claims. `live` holds the handler in
/// force. `queue` is [`ClaimSettings::queue_pool`], so runs and requests
/// that fill the deployment's pool cannot stop a renewal or a settle.
pub fn workers(
    live: Arc<crate::routines::LiveRoutines>,
    settings: ClaimSettings,
    queue: Pool,
) -> [Arc<dyn Worker>; 3] {
    let leases = Leases::new(
        triggers::RUNS,
        lease::BootId::mint(),
        Duration::from_secs(settings.lease_secs),
    );
    [
        Arc::new(TriggersRunner::new(
            live,
            leases.clone(),
            queue.clone(),
            settings,
        )),
        Arc::new(TriggersRenew::new(leases, queue.clone())),
        Arc::new(TriggersAdopt {
            grace_secs: settings.adopt_grace_secs,
            every: ADOPT_EVERY,
            queue,
        }),
    ]
}

// ── triggers.runner ──────────────────────────────────────────────────────

/// Claim due runs and start each as a task of its own.
///
/// Enabled **only when a `RunHandler` is registered**. A runner that
/// started, claimed runs and dead-lettered every one of them would look
/// like a working trigger system destroying work.
///
/// **Running runs are not counted.** The one rule is against hoarding: a
/// claimed run is hidden from a replica that has room for it, so at most
/// `claim_rows` claims wait here for their run to begin ([`Start::begin`]),
/// and a pass claims only what is missing from that.
///
/// **Tenants take turns.** Runs are claimed oldest first, so a tenant with a
/// backlog would keep the others waiting behind all of it. Each claim takes
/// at most half of the free places, and at least every [`LOOK_EVERY`] a round
/// of claims leaves out the tenants that already had theirs ([`Round`]).
///
/// **A run in its tenant's line does not count as waiting to begin.** It holds
/// no connection, and it waits for its own tenant's runs, not for room here
/// ([`Start::write_turn`]). Counted, 1 tenant's line would stop the claims of
/// every other. Not counted at all, claims would pile that tenant's runs up
/// here. So a tenant with [`Runs::long_line`] runs in line has no more
/// claimed until the line is shorter.
///
/// A run that ends as busy is put back and spared. One refused at its
/// tenant's share of the connections, or by a database of the tenant's own,
/// has that tenant left alone for a busy wait. So has one that waited for a
/// function slot and got none: the replica gives those out itself, fewest
/// running first (`ordo_fn::slots`). One refused by the pool
/// everyone shares stops the claiming for as long. One that could not reach its
/// tenant's database has not begun, and is spared too, for longer each time.
///
/// **A run that was lost before runs apart.** When a replica stops, every run
/// it had begun loses an attempt, whichever of them stopped it. Those that
/// were lost twice begin 1 at a time on each replica, so from then on only
/// the one that does it is there when it does.
pub struct TriggersRunner {
    runs: Arc<Runs>,
    /// A task for each run in hand, until it is settled.
    tasks: Mutex<JoinSet<()>>,
    /// The task that renews through a shutdown is there.
    keeping: AtomicBool,
}

/// What the runner and its runs share.
struct Runs {
    /// The handler in force now. None while the active version declares no
    /// routine, and then the runner claims nothing.
    live: Arc<crate::routines::LiveRoutines>,
    leases: Arc<Leases>,
    queue: Pool,
    settings: ClaimSettings,
    /// Tenants that were busy, and until when their runs are left alone.
    busy: Mutex<HashMap<String, Instant>>,
    /// Tenants whose database could not be reached: how often in a row, and
    /// until when their runs are left alone.
    away: Mutex<HashMap<String, (i32, Instant)>>,
    /// The deployment was busy, or its database away: claim nothing until
    /// then.
    paused: Mutex<Option<Instant>>,
    /// Whether the pool everyone shares has room for a run here.
    room: Mutex<Room>,
    /// Claims that failed since the last that did not.
    failed_claims: AtomicU64,
    round: Mutex<Round>,
    /// Held by the 1 run that was lost before and is running now.
    apart: tokio::sync::Mutex<()>,
    /// Runs finished since the last pass reported them.
    finished: AtomicU64,
}

/// Whether this replica has room, by what became of its runs on the pool
/// everyone shares.
#[derive(Default)]
struct Room {
    /// When a run last ended here, and so gave back what the next one needs.
    ended: Option<Instant>,
    /// There was none: claim nothing until then, or until a run ends.
    none_until: Option<Instant>,
}

impl Room {
    fn ended(&mut self, now: Instant) {
        *self = Room {
            ended: Some(now),
            none_until: None,
        };
    }

    /// The pool refused a run that had waited here `since` then. Answers
    /// whether there was room for others meanwhile. If not, the next claim
    /// comes after that run is due again.
    fn refused(&mut self, since: Instant, now: Instant, busy_wait_secs: u64) -> bool {
        let had = self.ended.is_some_and(|at| at >= since);
        if !had {
            self.none_until = Some(now + pause_with_no_room(busy_wait_secs));
        }
        had
    }

    fn is_none(&self, now: Instant) -> bool {
        self.none_until.is_some_and(|until| until > now)
    }
}

/// Which tenants have had their turn.
struct Round {
    /// Tenants whose runs were claimed since every tenant with due runs was
    /// last known to have had some.
    served: HashSet<String>,
    /// When the ones left out are looked for next. Not on every claim: that
    /// look reads past the whole backlog of the served.
    next: Instant,
    /// The tenants whose lines were too long when a look found nothing else.
    /// Until 1 is shorter, or `next`, another look would find the same.
    in_line: Vec<String>,
}

/// How a claim is made: how many it may take, and whose runs it leaves.
struct Look {
    n: usize,
    skip: Vec<String>,
    /// It leaves the tenants already served.
    of_the_rest: bool,
    /// The tenants it leaves because their lines are long.
    in_line: Vec<String>,
}

fn held<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl TriggersRunner {
    /// `queue` is the pool the queue's own statements use.
    pub fn new(
        live: Arc<crate::routines::LiveRoutines>,
        leases: Arc<Leases>,
        queue: Pool,
        settings: ClaimSettings,
    ) -> TriggersRunner {
        TriggersRunner {
            runs: Arc::new(Runs {
                live,
                leases,
                queue,
                settings,
                busy: Mutex::default(),
                away: Mutex::default(),
                paused: Mutex::default(),
                room: Mutex::default(),
                failed_claims: AtomicU64::new(0),
                round: Mutex::new(Round {
                    served: HashSet::new(),
                    next: Instant::now(),
                    in_line: Vec::new(),
                }),
                apart: tokio::sync::Mutex::default(),
                finished: AtomicU64::new(0),
            }),
            tasks: Mutex::new(JoinSet::new()),
            keeping: AtomicBool::new(false),
        }
    }

    /// Start the one task that renews the claims once the supervisor has
    /// stopped the workers, `triggers.renew` among them. Runs still have the
    /// shutdown's grace then, and it may be longer than the lease.
    fn keep_through_shutdown(&self, ctx: &WorkerCtx) {
        if self.keeping.swap(true, Ordering::SeqCst) {
            return;
        }
        let (runs, cancel) = (self.runs.clone(), ctx.cancel.clone());
        tokio::spawn(async move {
            while !cancel.is_cancelled() {
                cancel.sleep(Duration::from_secs(1)).await;
            }
            while !runs.leases.is_closed() {
                let wait = match runs.leases.renew(&runs.queue).await {
                    Ok(_) => runs.leases.renew_every(),
                    Err(_) => runs.leases.renew_retry(),
                };
                tokio::time::sleep(wait).await;
            }
        });
    }
}

/// The claim went to another replica, or ran out: say so and count it.
/// Nothing else is done to the row.
fn lost(metrics: &Metrics, run: &Run, why: &str) {
    eprintln!(
        "worker {RUNNER}: run {} in {} (attempt {}) is no longer this replica's: {why}",
        run.run_key, run.space.0, run.attempts
    );
    metrics.incr(TRIGGER_LOST_CLAIMS, &[("listener", &run.listener)]);
}

/// Count what a settle that landed did. Answers whether the run finished.
fn settled(metrics: &Metrics, run: &Run, how: &Settle, landed: Settled) -> bool {
    match (landed, how) {
        (Settled::Lost, _) => {
            lost(metrics, run, "its settle matched nothing");
            false
        }
        (Settled::Done, Settle::Finish) => true,
        (Settled::Done, Settle::Retry { .. } | Settle::Spare { .. } | Settle::Round { .. }) => {
            false
        }
        (Settled::Done, Settle::Take { .. }) => {
            metrics.incr(TRIGGER_DEADLETTERS, &[("listener", &run.listener)]);
            false
        }
    }
}

/// Show how many runs have lost a round and are still queued. Counted when a
/// run here has lost one or ends after that, and every [`ADOPT_EVERY`] for what
/// the other replicas did.
async fn show_losing(ctx: &WorkerCtx, queue: &Pool) {
    match triggers::runs_losing(queue).await {
        Ok(n) => ctx
            .metrics
            .gauge(TRIGGER_RUNS_LOSING, &[("worker", RUNNER)], n),
        Err(e) => eprintln!("worker {RUNNER}: the runs that lost a round were not counted: {e}"),
    }
}

/// `how` again, unless it dead-letters a run whose writes are committed: that
/// run finishes. `None` when it cannot be told now. The run is then left
/// unsettled, and comes due again when its lease ends.
async fn before_a_dead_letter(handler: &dyn RunHandler, run: &Run, how: Settle) -> Option<Settle> {
    if !matches!(how, Settle::Take { .. }) {
        return Some(how);
    }
    match handler.committed(run).await {
        Ok(false) => Some(how),
        Ok(true) => {
            eprintln!(
                "worker {RUNNER}: run {} in {} is finished and not dead-lettered: an earlier \
                 attempt had committed",
                run.run_key, run.space.0
            );
            Some(Settle::Finish)
        }
        Err(why) => {
            eprintln!(
                "worker {RUNNER}: run {} in {} is not dead-lettered yet: whether it committed \
                 could not be read. It is looked at again when its lease ends: {why}",
                run.run_key, run.space.0
            );
            None
        }
    }
}

/// Why a body was stopped before it ended.
enum Cut {
    Gone(Gone),
    /// It ran for `ORDO_TRIGGERS_RUN_MAX_SECS`.
    TooLong,
}

/// Whether the database will refuse the same statement until someone changes
/// the schema, a grant or the program: SQLSTATE class 42 (a table or column
/// that is missing, no permission, a statement it cannot read), and a schema
/// or database that does not exist. Every other refusal can pass by itself.
fn needs_a_change(e: &PoolError) -> bool {
    e.sqlstate()
        .is_some_and(|s| s.starts_with("42") || s == "3F000" || s == "3D000")
}

/// Whether the run's write lost every one of its tries to other writes, or
/// stood outside while one of them was alone.
fn raced(why: &ordo_fault::Fail) -> bool {
    matches!(
        why.store().and_then(ordo_exec::pool_cause),
        Some(PoolError::RetryExhausted { .. } | PoolError::LockTimeout(_))
    )
}

/// Postgres had no room for the run (SQLSTATE 53200). Busy, but counted.
fn out_of_memory(why: &ordo_fault::Fail) -> bool {
    why.store()
        .and_then(ordo_exec::pool_cause)
        .is_some_and(PoolError::is_out_of_memory)
}

/// How often a run may be lost beside others before it runs apart: twice, or
/// once when that leaves it no attempt. After the first loss the runs that
/// were lost together go in parallel again, because 1 lost replica is far more
/// often an accident than a run, and a replica can have had hundreds.
fn apart_after(retries: &Retries) -> i32 {
    (retries.max_attempts - 1).clamp(1, 2)
}

/// How long a run that was put back waits: from half of the busy wait to one
/// and a half, by the random `draw`, in whole seconds rounded up.
fn put_back_secs(busy_wait_secs: u64, draw: u64) -> u64 {
    let wait_ms = busy_wait_secs * 1000;
    (wait_ms / 2 + draw % (wait_ms + 1)).div_ceil(1000)
}

/// How long a replica with no room claims nothing: the longest
/// [`put_back_secs`], and 2 looks. The run is settled in the first, and in the
/// second another replica finds it.
fn pause_with_no_room(busy_wait_secs: u64) -> Duration {
    let longest = put_back_secs(busy_wait_secs, busy_wait_secs * 1000);
    Duration::from_secs(longest) + 2 * LOOK_EVERY
}

impl Runs {
    /// How long a claim counts as waiting. Reaching a tenant and opening its
    /// write each wait for a connection once, for at most the acquire budget.
    /// A run held up for longer is held up by something of its own (a
    /// tenant's database that does not answer), and must not stop the claims
    /// of every other tenant.
    fn waits_at_most(ctx: &WorkerCtx) -> Duration {
        ctx.pool.config().acquire_timeout * 2
    }

    /// The tenants to leave alone now.
    fn left_alone(&self) -> Vec<String> {
        let now = Instant::now();
        let mut busy = held(&self.busy);
        busy.retain(|_, until| *until > now);
        let away = held(&self.away);
        let away = away.iter().filter(|(_, (_, until))| *until > now);
        busy.keys().chain(away.map(|(t, _)| t)).cloned().collect()
    }

    /// The next claim to make, or `None` while there is no room for one.
    fn look(&self, ctx: &WorkerCtx) -> Option<Look> {
        let most = self.settings.claim_rows as usize;
        let room = most.saturating_sub(self.leases.waiting(Runs::waits_at_most(ctx)));
        let lines = self.leases.lines();
        let is_long = |t: &String| lines.get(t).is_some_and(|n| *n >= self.long_line());
        let round = held(&self.round);
        let due = round.next <= Instant::now();
        if !due && !round.in_line.is_empty() && round.in_line.iter().all(is_long) {
            return None;
        }
        let of_the_rest = !round.served.is_empty() && due;
        // A round takes what room there is. Otherwise not for a few at a
        // time: 3 quarters of the most are waiting, so nothing stands idle.
        if room == 0 || (!of_the_rest && room * 4 < most) {
            return None;
        }
        let in_line: Vec<String> = lines.keys().filter(|t| is_long(t)).cloned().collect();
        let mut skip = self.left_alone();
        skip.extend(in_line.iter().cloned());
        if of_the_rest {
            skip.extend(round.served.iter().cloned());
        }
        Some(Look {
            // Fewer while there is a line, or 1 claim would make it long.
            n: match lines.is_empty() {
                true => room.div_ceil(2),
                false => room.div_ceil(2).min(self.long_line()),
            },
            skip,
            of_the_rest,
            in_line,
        })
    }

    /// `look` claimed runs of these tenants. Answers whether to look again at
    /// once.
    fn looked<'a>(&self, look: &Look, of: impl ExactSizeIterator<Item = &'a str>) -> bool {
        let full = of.len() == look.n;
        let mut round = held(&self.round);
        round.served.extend(of.map(String::from));
        if !full {
            // Nobody is left out: the next round starts from the front.
            round.served.clear();
            round.next = Instant::now() + LOOK_EVERY;
            round.in_line = look.in_line.clone();
        } else {
            round.in_line.clear();
        }
        full || look.of_the_rest || !look.in_line.is_empty()
    }

    /// From how many runs in line on a tenant has no more claimed. An eighth
    /// of what 1 claim may take: enough that a line of short runs does not
    /// run dry between 2 looks.
    fn long_line(&self) -> usize {
        (self.settings.claim_rows as usize).div_ceil(8)
    }

    /// A claim could not be made: try on, after a wait that is twice as long
    /// each time up to [`CLAIM_RETRY_MAX`]. How many failed in a row shows in
    /// the metrics and in the health answer.
    ///
    /// Most refusals pass: a database that is away, busy, read-only after a
    /// failover or out of disk. A quarantine lasts until the next restart, so
    /// the supervisor hears only of what no waiting mends
    /// ([`needs_a_change`]), and of a busy database, which it never counts and
    /// raises when it lasts.
    async fn claim_failed(&self, ctx: &WorkerCtx, e: &PoolError) -> Result<(), WorkerError> {
        let n = self.failed_claims.fetch_add(1, Ordering::Relaxed) + 1;
        ctx.metrics
            .gauge(TRIGGER_CLAIMS_FAILING, &[("worker", RUNNER)], n);
        let wait = LOOK_EVERY
            .saturating_mul(1 << n.min(16))
            .min(CLAIM_RETRY_MAX);
        if needs_a_change(e) || e.is_busy() {
            ctx.cancel.sleep(wait).await;
            let what = format!("the database refused to have runs claimed, {n} in a row");
            return Err(ordo_exec::store_fault_in(&what, e.clone()).into());
        }
        *held(&self.paused) = Some(Instant::now() + wait);
        eprintln!(
            "worker {RUNNER}: no runs could be claimed ({n} in a row), trying again in \
             {} ms: {e}",
            wait.as_millis()
        );
        Ok(())
    }

    fn claims_work(&self, ctx: &WorkerCtx) {
        if self.failed_claims.swap(0, Ordering::Relaxed) > 0 {
            ctx.metrics
                .gauge(TRIGGER_CLAIMS_FAILING, &[("worker", RUNNER)], 0);
        }
    }

    /// Wait to be the only run here that was lost before, for at most a busy
    /// wait. `Err` when another is running.
    async fn apart(
        &self,
        claim: &Claim,
    ) -> Result<Option<tokio::sync::MutexGuard<'_, ()>>, tokio::time::error::Elapsed> {
        if claim.lost < apart_after(&self.settings.retries) {
            return Ok(None);
        }
        let wait = Duration::from_secs(self.settings.busy_wait_secs);
        tokio::time::timeout(wait, self.apart.lock())
            .await
            .map(Some)
    }

    /// One run, from its claim to its settle.
    async fn carry_out(
        self: Arc<Self>,
        ctx: Arc<WorkerCtx>,
        handler: Arc<dyn RunHandler>,
        run: Run,
        lease: Lease,
    ) {
        let _apart;
        let how = match triggers::past_last_attempt(lease.claim(), &self.settings.retries) {
            Some(why) => {
                eprintln!(
                    "worker {RUNNER}: run {} in {} does not run again: {why}",
                    run.run_key, run.space.0
                );
                triggers::dead_letter(lease.claim().counted(), &why)
            }
            None => {
                // Kept until the run is settled.
                _apart = match self.apart(lease.claim()).await {
                    Ok(turn) => turn,
                    Err(_) => {
                        let how = Settle::Spare {
                            wait_secs: APART_WAIT_SECS,
                        };
                        self.settle(&ctx, &run, &lease, &how).await;
                        return;
                    }
                };
                match self.execute(&ctx, handler.clone(), &run, &lease).await {
                    Some(how) => how,
                    None => return,
                }
            }
        };
        if let Some(how) = before_a_dead_letter(handler.as_ref(), &run, how).await {
            self.settle(&ctx, &run, &lease, &how).await;
        }
    }

    /// Settle the run, trying until it lands or its lease ends.
    async fn settle(&self, ctx: &WorkerCtx, run: &Run, lease: &Lease, how: &Settle) {
        let landed = match lease.settle(&self.queue, how).await {
            Ok(landed) => landed,
            Err(e) => {
                eprintln!(
                    "worker {RUNNER}: run {} in {} was not settled, trying again: {e}",
                    run.run_key, run.space.0
                );
                match lease.settle_until_gone(&self.queue, how).await {
                    Ok(landed) => landed,
                    Err(e) => {
                        eprintln!(
                            "worker {RUNNER}: run {} in {} could not be settled before its \
                             lease ended, and runs again: {e}",
                            run.run_key, run.space.0
                        );
                        return;
                    }
                }
            }
        };
        if settled(&ctx.metrics, run, how, landed) {
            self.finished.fetch_add(1, Ordering::Relaxed);
        }
        if lease.claim().rounds > 0 || matches!(how, Settle::Round { .. }) {
            show_losing(ctx, &self.queue).await;
        }
    }

    /// Run the body. Answers how the run settles, or `None` when it is no
    /// longer this replica's to settle.
    async fn execute(
        &self,
        ctx: &WorkerCtx,
        handler: Arc<dyn RunHandler>,
        run: &Run,
        lease: &Lease,
    ) -> Option<Settle> {
        let since = Instant::now();
        let start = Start::new(
            lease.mark(),
            self.queue.clone(),
            Duration::from_secs(self.settings.turn_wait_secs),
            ctx.cancel.clone(),
        );
        let longest = Duration::from_secs(self.settings.run_max_secs);
        // What a run waited for before it began is not its own time.
        let too_long = async {
            let to_begin = longest + Duration::from_secs(self.settings.turn_wait_secs);
            tokio::select! {
                _ = start.has_begun() => tokio::time::sleep(longest).await,
                _ = tokio::time::sleep(to_begin) => {}
            }
        };
        // Being cut drops the handler, and a routine's open transaction
        // never commits.
        let outcome = tokio::select! {
            biased;
            out = std::panic::AssertUnwindSafe(handler.carry_out(run, ctx, &start))
                .catch_unwind() => Ok(out),
            why = lease.lost() => Err(Cut::Gone(why)),
            _ = too_long => Err(Cut::TooLong),
        };
        if start.begun() {
            // 17n M1a: an attempt executed a body whichever way it ended,
            // so it is counted on every arm.
            ctx.metrics.usage_worker_run(&run.space.0);
            held(&self.away).remove(&run.space.0);
            // One the pool refused after it began gave nothing back, and one
            // in a database of the tenant's own says nothing about this pool.
            let refused = matches!(&outcome, Ok(Ok(Err(why)))
                if why.store_class().is_some_and(|c| c.is_busy()));
            if !refused && self.live.shares(&ctx.pool, &run.space.0).await {
                held(&self.room).ended(Instant::now());
            }
        }
        let why = match outcome {
            Ok(Ok(Ok(()))) => return Some(Settle::Finish),
            Ok(Ok(Err(why))) => {
                if out_of_memory(&why) {
                    return Some(self.no_room_in_postgres(ctx, run, lease.claim(), &why));
                }
                if why.store_class().is_some_and(|c| c.is_busy()) {
                    return Some(self.spare(ctx, run, &why, since).await);
                }
                if start.passed_over() {
                    // The tenant's other runs were still writing. It did not
                    // begin, and the tenant is not busy: they go on.
                    return Some(self.put_back(ctx, run));
                }
                if raced(&why) {
                    return Some(self.lost_a_round(ctx, run, lease.claim(), &why));
                }
                if !start.begun() && !start.refused() && why.store_class().is_some() {
                    return Some(self.not_reached(ctx, run, &why));
                }
                if start.refused() && !start.begun() {
                    // The body never executed.
                    if lease.gone().is_none() && !ctx.cancel.is_cancelled() {
                        eprintln!(
                            "worker {RUNNER}: run {} in {} did not begin: {why}",
                            run.run_key, run.space.0
                        );
                    }
                    return Some(self.put_back(ctx, run));
                }
                why
            }
            Ok(Err(panic)) => {
                let what = panic
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "a panic with no message".into());
                format!("the run panicked: {what}").into()
            }
            // It waited that long to begin.
            Err(Cut::TooLong) if !start.begun() => return Some(self.put_back(ctx, run)),
            Err(Cut::TooLong) => format!(
                "the run was stopped after {} s, the most {RUN_MAX_ENV} allows",
                longest.as_secs()
            )
            .into(),
            Err(Cut::Gone(Gone::Released)) => {
                eprintln!(
                    "worker {RUNNER}: run {} in {} was cut by the shutdown and given back",
                    run.run_key, run.space.0
                );
                return None;
            }
            Err(Cut::Gone(why)) => {
                lost(&ctx.metrics, run, &why.to_string());
                return None;
            }
        };
        // A failing body is the run's failure, not this worker's. The
        // reason is logged so the deployment owner sees it before the dead
        // letter does, with its store's class when the store is what
        // failed.
        let class = why
            .store_class()
            .map(|c| format!(", store {c}"))
            .unwrap_or_default();
        eprintln!(
            "worker {RUNNER}: run {} in {} failed (attempt {}{class}): {why}",
            run.run_key, run.space.0, run.attempts
        );
        Some(self.failed(lease.claim(), &why.to_string()))
    }

    /// The run could not begin, because its tenant's database could not be
    /// reached. The run is put back with no attempt counted, and the tenant's
    /// runs are left alone: 2 s, then twice as long each time.
    fn not_reached(&self, ctx: &WorkerCtx, run: &Run, why: &ordo_fault::Fail) -> Settle {
        let now = Instant::now();
        let mut away = held(&self.away);
        let (n, until) = away.entry(run.space.0.clone()).or_insert((0, now));
        // The runs claimed together find out together: that is 1 time.
        if *until <= now {
            *n = n.saturating_add(1);
            let wait = triggers::backoff_secs(*n, self.settings.retries.backoff_max_secs);
            *until = now + Duration::from_secs(wait);
            eprintln!(
                "worker {RUNNER}: the runs of tenant {} wait {wait} s: {why}",
                run.space.0
            );
        }
        let wait_secs = (*until - now).as_secs() + 1;
        ctx.metrics
            .incr(TRIGGER_SPARED, &[("listener", &run.listener)]);
        Settle::Spare { wait_secs }
    }

    /// Every try lost to other writes, the last one too, and nothing the run
    /// did landed. It is put back with no attempt counted, a set number of
    /// times ([`triggers::settle_round`]). That is rare once, so each is said.
    fn lost_a_round(
        &self,
        ctx: &WorkerCtx,
        run: &Run,
        claim: &Claim,
        why: &ordo_fault::Fail,
    ) -> Settle {
        let mut how = triggers::settle_round(claim, &why.to_string(), &self.settings.retries);
        let next = match &mut how {
            Settle::Round { wait_secs } => {
                if ctx.cancel.is_cancelled() {
                    // Another replica may have it now.
                    *wait_secs = 0;
                }
                format!("is tried again in {wait_secs} s")
            }
            _ => "is given up on".to_string(),
        };
        eprintln!(
            "worker {RUNNER}: run {} in {} lost every try to other writes of its tenant, for the \
             {} time, and {next}: {why}",
            run.run_key,
            run.space.0,
            claim.rounds + 1
        );
        ctx.metrics
            .incr(TRIGGER_ROUNDS_LOST, &[("listener", &run.listener)]);
        how
    }

    /// A round, as [`Runs::lost_a_round`] counts one: a run whose own
    /// transaction is too large would else be spared for ever.
    fn no_room_in_postgres(
        &self,
        ctx: &WorkerCtx,
        run: &Run,
        claim: &Claim,
        why: &ordo_fault::Fail,
    ) -> Settle {
        let mut how =
            triggers::settle_out_of_memory(claim, &why.to_string(), &self.settings.retries);
        let next = match &mut how {
            Settle::Round { wait_secs } => {
                if ctx.cancel.is_cancelled() {
                    // Another replica may have it now.
                    *wait_secs = 0;
                }
                format!("is tried again in {wait_secs} s")
            }
            _ => "is given up on".to_string(),
        };
        eprintln!(
            "worker {RUNNER}: Postgres had no room for run {} in {} (SQLSTATE 53200), for the {} \
             time, and it {next}: {why}",
            run.run_key,
            run.space.0,
            claim.rounds.saturating_add(1)
        );
        ctx.metrics
            .incr(TRIGGER_ROUNDS_LOST, &[("listener", &run.listener)]);
        how
    }

    fn failed(&self, claim: &Claim, why: &str) -> Settle {
        triggers::settle_failed(claim, why, &self.settings.retries)
    }

    /// The deployment was too busy for this run. Say to whom that applies,
    /// and put the run back. It had waited here `since` then.
    ///
    /// When no run ended here in all that time, this replica has no room. Its
    /// next claim then comes after the run is due again, or when a run here
    /// ends ([`Room`]), so a replica that has room is the first to look. With the same wait for both, this one could
    /// claim the same run again and again, and hold it each time until the
    /// pool refused.
    async fn spare(
        &self,
        ctx: &WorkerCtx,
        run: &Run,
        why: &ordo_fault::Fail,
        since: Instant,
    ) -> Settle {
        let now = Instant::now();
        let until = now + Duration::from_secs(self.settings.busy_wait_secs);
        let full = why.store().and_then(ordo_exec::pool_cause);
        // The pool everyone shares, or something of this tenant's alone.
        if matches!(full, Some(PoolError::Saturated))
            && self.live.shares(&ctx.pool, &run.space.0).await
        {
            if held(&self.room).refused(since, now, self.settings.busy_wait_secs) {
                *held(&self.paused) = Some(until);
            }
        } else {
            held(&self.busy).insert(run.space.0.clone(), until);
        }
        self.put_back(ctx, run)
    }

    /// Due again after the busy wait, from half of it to one and a half, so
    /// runs refused together do not come back together. No attempt counted.
    fn put_back(&self, ctx: &WorkerCtx, run: &Run) -> Settle {
        ctx.metrics
            .incr(TRIGGER_SPARED, &[("listener", &run.listener)]);
        if ctx.cancel.is_cancelled() {
            // Another replica may have it now.
            return Settle::Spare { wait_secs: 0 };
        }
        Settle::Spare {
            wait_secs: put_back_secs(self.settings.busy_wait_secs, ordo_exec::random_u64()),
        }
    }
}

impl Worker for TriggersRunner {
    fn name(&self) -> &'static str {
        RUNNER
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(LOOK_EVERY)
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            self.keep_through_shutdown(ctx);
            while held(&self.tasks).try_join_next().is_some() {}
            let runs = &self.runs;
            let units = runs.finished.swap(0, Ordering::Relaxed);
            let look_again = |more| Ok(Progress { units, more });
            let Some(handler) = runs.live.current().handler.clone() else {
                return look_again(false);
            };
            let now = Instant::now();
            if held(&runs.paused).is_some_and(|until| until > now) || held(&runs.room).is_none(now)
            {
                return look_again(false);
            }
            let Some(look) = runs.look(ctx) else {
                ctx.cancel.sleep(ROOM_EVERY).await;
                return look_again(true);
            };
            let claimed =
                triggers::claim_runs(&runs.leases, &runs.queue, look.n as i64, &look.skip).await;
            let claimed = match claimed {
                Ok(claimed) => claimed,
                Err(e) => {
                    runs.claim_failed(ctx, &e).await?;
                    return look_again(false);
                }
            };
            runs.claims_work(ctx);
            if ctx.cancel.is_cancelled() {
                // None was started, and this process is stopping: another
                // replica takes them now. If this fails, their leases end.
                let unused = claimed.into_iter().map(|(_, lease)| lease).collect();
                let _ = runs.leases.give_back(&runs.queue, unused).await;
                return look_again(false);
            }
            let more = runs.looked(&look, claimed.iter().map(|(run, _)| run.space.0.as_str()));
            let shared = Arc::new(ctx.clone());
            let mut tasks = held(&self.tasks);
            for (run, lease) in claimed {
                tasks.spawn(
                    runs.clone()
                        .carry_out(shared.clone(), handler.clone(), run, lease),
                );
            }
            look_again(more)
        })
    }
    /// Runs in hand have until the shutdown's grace ends. The ones that did
    /// not end are given back, due at once on another replica, with no
    /// attempt counted.
    fn on_shutdown<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<(), WorkerError>> {
        Box::pin(async move {
            let mut tasks = std::mem::take(&mut *held(&self.tasks));
            let stop_by = ctx.cancel.stop_by().unwrap_or_else(Instant::now);
            let _ = tokio::time::timeout_at(stop_by, async {
                while tasks.join_next().await.is_some() {}
            })
            .await;
            let released = self
                .runs
                .leases
                .release_all(&self.runs.queue, SHUTDOWN_WAIT)
                .await;
            // Settles still being tried.
            let _ = tokio::time::timeout(SHUTDOWN_WAIT, async {
                while tasks.join_next().await.is_some() {}
            })
            .await;
            ordo_exec::gave_way(SHUTDOWN_WAIT).await;
            let released = released?;
            if released > 0 {
                println!("shutdown: {released} unfinished run(s) given back");
            }
            Ok(())
        })
    }
}

// ── triggers.renew ───────────────────────────────────────────────────────

/// Renew this replica's claims, every third of the lease.
///
/// **A renewal that fails is not this worker's failure.** Ten in a row
/// would quarantine it, and a runner whose claims nobody renews drops every
/// long run for the life of the process. It is logged and tried again within
/// a second, so one that hangs does not cost the lease; each run's own
/// deadline is what keeps it correct meanwhile.
///
/// `Continuous`, because its period follows from the lease: a tick
/// override longer than the lease would drop every long run.
pub struct TriggersRenew {
    leases: Arc<Leases>,
    queue: Pool,
    /// The last renewal failed.
    failed: AtomicBool,
}

impl TriggersRenew {
    pub fn new(leases: Arc<Leases>, queue: Pool) -> TriggersRenew {
        TriggersRenew {
            leases,
            queue,
            failed: AtomicBool::new(false),
        }
    }
}

impl Worker for TriggersRenew {
    fn name(&self) -> &'static str {
        RENEW
    }
    fn cadence(&self) -> Cadence {
        Cadence::Continuous
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let wait = if self.failed.load(Ordering::Relaxed) {
                self.leases.renew_retry()
            } else {
                self.leases.renew_every()
            };
            ctx.cancel.sleep(wait).await;
            let renewed = self.leases.renew(&self.queue).await;
            self.failed.store(renewed.is_err(), Ordering::Relaxed);
            match renewed {
                Ok(n) => Ok(Progress::did(n as u64)),
                Err(e) => {
                    eprintln!("worker {RENEW}: the claims were not renewed, trying again: {e}");
                    Ok(Progress::idle())
                }
            }
        })
    }
}

// ── triggers.adopt ───────────────────────────────────────────────────────

/// Give an end to runs claimed by a version older than leases, so the ones
/// whose replica stopped run again.
///
/// Every replica with a runner does this, and none leads for it: the
/// statement is safe to run twice, and reads an index that is empty after a
/// rollout. There is one leadership for the whole deployment. A process that
/// runs only the trigger workers must not take it from the one that has the
/// clock and the checkpoints, and a leader with no runner would adopt nothing.
/// Goes one release after the lease does, with `$triggerruns_old_claims`. What
/// it shows beside that ([`show_losing`]) then needs another tick.
pub struct TriggersAdopt {
    pub grace_secs: u64,
    pub every: Duration,
    pub queue: Pool,
}

impl Worker for TriggersAdopt {
    fn name(&self) -> &'static str {
        ADOPT
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.every)
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            show_losing(ctx, &self.queue).await;
            let n = lease::adopt(&self.queue, &triggers::RUNS, self.grace_secs).await?;
            if n > 0 {
                println!(
                    "worker {ADOPT}: {n} run(s) claimed by an older version run again in {} s \
                     unless it finishes them first",
                    self.grace_secs
                );
            }
            Ok(Progress::did(n as u64))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(vars: &[(&str, &str)], ceiling: u64) -> Result<ClaimSettings, (&'static str, String)> {
        ClaimSettings::from_vars(
            &|k| {
                vars.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            },
            ceiling,
        )
    }

    #[test]
    fn the_claim_settings_hold_their_ranges_and_name_themselves() {
        assert_eq!(read(&[], 900).unwrap(), ClaimSettings::default());
        assert_eq!(read(&[(LEASE_ENV, " 15 ")], 900).unwrap().lease_secs, 15);
        for bad in ["14", "3601", "a minute"] {
            let (var, why) = read(&[(LEASE_ENV, bad)], 900).unwrap_err();
            assert_eq!(var, LEASE_ENV);
            assert!(
                why.contains(bad) && why.contains("the default, 60"),
                "{why}"
            );
        }
        for bad in ["59", "90001"] {
            let (var, why) = read(&[(ADOPT_GRACE_ENV, bad)], 1).unwrap_err();
            assert_eq!(var, ADOPT_GRACE_ENV);
            assert!(why.contains("the default, 1800"), "{why}");
        }
        let rounds = |n| read(&[(MAX_ROUNDS_ENV, n)], 900).map(|s| s.retries.max_rounds);
        assert_eq!((rounds("1"), rounds("1000")), (Ok(1), Ok(1000)));
        assert_eq!(rounds("0"), Ok(0), "0 never gives up");
        for bad in ["-1", "1001"] {
            let (var, why) = rounds(bad).unwrap_err();
            assert_eq!(var, MAX_ROUNDS_ENV);
            assert!(why.contains("the default, 20"), "{why}");
        }
    }

    #[test]
    fn the_runner_s_settings_hold_their_ranges_and_name_themselves() {
        for (var, default, below, above) in [
            (CLAIM_ROWS_ENV, "256", "0", "4097"),
            (MAX_ATTEMPTS_ENV, "5", "0", "21"),
            (BACKOFF_MAX_ENV, "64", "0", "86401"),
            (BUSY_WAIT_ENV, "1", "0", "301"),
            (TURN_WAIT_ENV, "10", "0", "301"),
            (
                RUN_MAX_ENV,
                "ORDO_FN_WALL_CEILING_SECS plus 60",
                "29",
                "90001",
            ),
            (QUEUE_POOL_SIZE_ENV, "2", "0", "33"),
        ] {
            for bad in [below, above, "some"] {
                let (named, why) = read(&[(var, bad)], 900).unwrap_err();
                assert_eq!(named, var);
                assert!(
                    why.contains(bad) && why.contains(&format!("the default, {default}")),
                    "{why}"
                );
            }
        }
        let set = read(
            &[
                (CLAIM_ROWS_ENV, "1"),
                (MAX_ATTEMPTS_ENV, "20"),
                (BACKOFF_MAX_ENV, "86400"),
                (BUSY_WAIT_ENV, "300"),
                (TURN_WAIT_ENV, "1"),
                (RUN_MAX_ENV, "901"),
                (QUEUE_POOL_SIZE_ENV, "32"),
            ],
            900,
        )
        .unwrap();
        assert_eq!(set.claim_rows, 1);
        assert_eq!(
            set.retries,
            Retries {
                max_attempts: 20,
                backoff_max_secs: 86_400,
                max_rounds: 20,
            }
        );
        assert_eq!((set.busy_wait_secs, set.run_max_secs), (300, 901));
        assert_eq!(set.turn_wait_secs, 1);
        assert_eq!(set.queue_pool(&PoolConfig::from_env()).size, 32);
    }

    #[test]
    fn a_run_may_take_longer_than_the_longest_function() {
        for (ceiling, most) in [(1, 61), (900, 960), (86_400, 86_460)] {
            assert_eq!(read(&[], ceiling).unwrap().run_max_secs, most);
        }
        let (var, why) = read(&[(RUN_MAX_ENV, "900")], 900).unwrap_err();
        assert_eq!(var, RUN_MAX_ENV);
        for part in [RUN_MAX_ENV, "ORDO_FN_WALL_CEILING_SECS", "901"] {
            assert!(why.contains(part), "{part}: {why}");
        }
    }

    /// Every run a full replica puts back is due, and was looked for by the
    /// others, before that replica claims again.
    #[test]
    fn a_replica_with_no_room_claims_after_its_runs_are_due_elsewhere() {
        for busy in [1, 2, 3, 7, 300] {
            let pause = pause_with_no_room(busy);
            for draw in (0..=busy * 1000).chain([u64::MAX]) {
                let due = Duration::from_secs(put_back_secs(busy, draw));
                assert!(pause >= due + 2 * LOOK_EVERY, "{busy} {draw}");
            }
        }
        assert_eq!((put_back_secs(1, 0), put_back_secs(1, 1000)), (1, 2));
    }

    /// At the floor and the cap of the busy wait: a replica that had no room
    /// claims once the longest wait is over, or as soon as a run ends here.
    /// One where a run ended while the refused one waited is not held back.
    #[test]
    fn a_replica_with_no_room_claims_again_when_a_run_ends() {
        let busy = declared::TRIGGERS_BUSY_WAIT;
        let at = |n: &str| busy.from_raw(Some(n)).unwrap();
        assert!(busy.from_raw(Some("0")).is_err() && busy.from_raw(Some("301")).is_err());
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        for (wait, pause) in [(at("1"), 2_500), (at("300"), 450_500)] {
            let mut room = Room::default();
            assert!(!room.is_none(t0));
            assert!(!room.refused(t0, ms(2_000), wait));
            assert!(room.is_none(ms(2_000 + pause - 1)));
            assert!(!room.is_none(ms(2_000 + pause)));

            room.ended(ms(2_100));
            assert!(!room.is_none(ms(2_100)), "a run ended, so claim now");

            assert!(room.refused(ms(2_050), ms(4_050), wait), "one ended since");
            assert!(!room.is_none(ms(4_050)));
            assert!(!room.refused(ms(2_200), ms(4_200), wait), "none since");
            assert!(room.is_none(ms(4_200)));
        }
    }

    #[test]
    fn a_process_allowed_the_runner_renews_its_claims() {
        assert_eq!(
            allowed("triggers.drain, triggers.runner,"),
            ["triggers.drain", RUNNER, RENEW, ADOPT]
        );
        assert_eq!(allowed("mail.send"), ["mail.send"]);
    }

    #[test]
    fn the_adoption_grace_outlasts_the_longest_function() {
        // Unset, it follows a raised ceiling.
        for (ceiling, grace) in [(900, 1800), (1739, 1800), (1800, 1861), (86_400, 86_461)] {
            assert_eq!(read(&[], ceiling).unwrap().adopt_grace_secs, grace);
        }
        // Set too low, it is refused, naming both and the value to set.
        let (var, why) = read(&[(ADOPT_GRACE_ENV, "1800")], 1800).unwrap_err();
        assert_eq!(var, ADOPT_GRACE_ENV);
        for part in [ADOPT_GRACE_ENV, "ORDO_FN_WALL_CEILING_SECS", "1861"] {
            assert!(why.contains(part), "{part}: {why}");
        }
        // The highest ceiling leaves room under the cap.
        assert!(read(&[(ADOPT_GRACE_ENV, "90000")], 86_400).is_ok());
    }
}
