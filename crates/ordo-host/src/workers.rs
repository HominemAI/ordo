//! The worker set: the loops that finally call the steps.
//!
//! Five of these rows carry a decision rather than a transcription, and the
//! decisions are on the types.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use ordo_commandlog::{Ed25519Signer, SpaceId as LogSpace, Timestamp};
use ordo_exec::reseal;
use ordo_exec::route;
use ordo_exec::spacedb;
use ordo_exec::triggers;
use ordo_exec::usage;

use crate::auth::store_failure::auth_fault;
pub use crate::key_needs::KeyChange;
use crate::key_needs::Signing;
use crate::metrics::{Metrics, UsageCounters};
use crate::quotas::PgQuotas;
use crate::set_aside::{is_the_rows, SetAside};
use crate::settings_declared;
use crate::worker::{BoxFut, Cadence, Progress, Worker, WorkerCtx, WorkerError};
use ordo_exec::cadence::CHECKPOINT_SCHEDULE;
use ordo_fault::{FaultClass, StoreFault};

/// A task of a worker's that did not come back.
fn stopped(what: &str, e: tokio::task::JoinError) -> StoreFault {
    StoreFault::caused_by(FaultClass::Broken, format!("{what}: {e}"), e)
}

/// How much log one drain pass reads. `Progress::more` carries the rest, so
/// this is a chunk size and not a ceiling.
const DRAIN_LIMIT: usize = 256;

// ── triggers.drain ───────────────────────────────────────────────────────

/// Log → batches, cursor last.
///
/// **No leadership, and the module doc is why.** Two replicas draining the
/// same listener both read forward from the same cursor and both accumulate
/// the same events. The second finds the listener's drained position moved
/// and adds nothing (`ordo_exec::triggers::drain_listener_to`), which is
/// also what covers a replica that crashed before it moved the cursor.
/// Adding leadership here would buy nothing and would make a leader's death
/// a delivery stall.
pub struct TriggersDrain {
    /// The listeners and tenants in force now, read on every pass so a
    /// version switch changes them with no restart. A wiring with no
    /// tenants drains the one space this process booted with, on the
    /// control database.
    pub live: Arc<crate::routines::LiveRoutines>,
    pub store: ordo_exec::commandlog::PgStore,
}

impl Worker for TriggersDrain {
    fn name(&self) -> &'static str {
        "triggers.drain"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(Duration::from_secs(1))
    }
    fn set_aside(&self) -> Option<Arc<SetAside>> {
        self.live.current().tenants.as_ref().map(|t| t.aside())
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let now = ctx.now();
            let mut units = 0;
            let mut more = false;
            let wiring = self.live.current();
            if wiring.listeners.is_empty() {
                return Ok(Progress::idle());
            }
            if let Some(tenants) = &wiring.tenants {
                // A tenant whose chain has not moved is visited less often,
                // and a routine's cursor under an earlier trigger is retired
                // once caught up (audit 2026-10-08 finding 7).
                let live = ctx.deployment.current();
                let pass = tenants
                    .drain_pass(
                        &ctx.pool,
                        &wiring.listeners,
                        &live.version,
                        DRAIN_LIMIT,
                        now,
                    )
                    .await?;
                // `pass.held` names the paused tenants left alone; a pause is
                // a decision somebody made and is logged where it is taken,
                // not once a second here. A tenant set aside is logged once,
                // where it is set aside.
                for (space, old) in &pass.retired {
                    eprintln!(
                        "worker triggers.drain: retired listener cursor `{old}` in {space}: \
                         the routine's new trigger has passed it"
                    );
                }
                ctx.newer_entry_waits(
                    self.name(),
                    pass.waiting.len() as u64,
                    &pass.waiting.join("; "),
                );
                return Ok(Progress {
                    units: pass.units,
                    more: pass.more,
                });
            }
            // The one space this process booted with, paused: its cursors
            // hold, as a registry tenant's do above.
            if self.live.paused(&ctx.space.0) {
                return Ok(Progress::idle());
            }
            let mut waiting = Vec::new();
            for l in wiring.listeners.iter() {
                let drained = triggers::drain_listener(
                    &ctx.pool,
                    &self.store,
                    &LogSpace(ctx.space.0.clone()),
                    l,
                    DRAIN_LIMIT,
                    now,
                )
                .await;
                let read = match drained {
                    Ok(read) => read,
                    // This listener waits at an entry a newer Ordo wrote.
                    // The others go on.
                    Err(e @ ordo_exec::PoolError::NewerForm(_)) => {
                        waiting.push(format!("listener `{}`: {e}", l.key()));
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                };
                units += read as u64;
                more |= read == DRAIN_LIMIT;
            }
            ctx.newer_entry_waits(self.name(), waiting.len() as u64, &waiting.join("; "));
            Ok(Progress { units, more })
        })
    }
}

/// Set aside each tenant whose run could not be queued, and take back each
/// one whose run was. An error is no one tenant's: a fault of the deployment's
/// database, or no tenant can be served.
async fn settle_fired(
    ctx: &WorkerCtx,
    aside: &SetAside,
    wiring: &crate::routines::TriggerWiring,
    fired: triggers::Fired,
) -> Result<Progress, WorkerError> {
    let units = fired.runs.len() as u64;
    for (schedule, n, why) in &fired.missed {
        let how = match *why {
            crate::routines::SKIP_LATE => "before the clock looked again, which was late",
            _ => "while nothing could start it",
        };
        eprintln!(
            "worker {}: `{schedule}` was due {n} time(s) {how}. Those runs are skipped, not run \
             late, and written down in $routineskips as `{why}`",
            aside.worker(),
        );
    }
    if units > 0 {
        aside.did();
    }
    let mut last = None;
    for (space, e) in fired.failed {
        last = Some(e.clone());
        // Every run is a row of one table.
        if units > 0 {
            aside.alone(&space.0, &e, ctx.now());
        } else {
            aside
                .take(&ctx.pool, &ctx.pool, &space.0, e, ctx.now())
                .await?;
        }
    }
    for (space, _) in &fired.runs {
        aside.works(&space.0);
    }
    if let Some(e) = last {
        let all = match &wiring.tenants {
            Some(t) => t.list(&ctx.pool).await?,
            None => vec![ctx.space.0.clone()],
        };
        aside.keep(all.iter().map(String::as_str));
        if aside.holds_all(all.iter().map(String::as_str)) {
            return Err(e.into());
        }
    }
    Ok(Progress::did(units))
}

// ── triggers.batch ───────────────────────────────────────────────────────

/// Batches → runs, one transaction, in which one tenant's failure undoes its
/// own part alone ([`triggers::Fired`]).
///
/// **Separate from `triggers.drain`, and that is not tidiness.** `fire_due`
/// closes a debounce window, and a window closes on the *clock*: `batch_due`
/// is true when `now - last_at >= window`. A batch whose last event arrived
/// five minutes ago with no writes since must still fire. A
/// drain-triggered-only design would leave every debounced batch of a quiet
/// listener open forever — the failure that looks exactly like "the trigger
/// did not match".
pub struct TriggersBatch {
    pub live: Arc<crate::routines::LiveRoutines>,
    aside: Arc<SetAside>,
}

impl TriggersBatch {
    pub fn new(live: Arc<crate::routines::LiveRoutines>) -> TriggersBatch {
        TriggersBatch {
            live,
            aside: Arc::new(SetAside::new("triggers.batch")),
        }
    }
}

impl Worker for TriggersBatch {
    fn name(&self) -> &'static str {
        "triggers.batch"
    }
    fn set_aside(&self) -> Option<Arc<SetAside>> {
        Some(self.aside.clone())
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(Duration::from_secs(1))
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let wiring = self.live.current();
            if wiring.listeners.is_empty() {
                return Ok(Progress::idle());
            }
            // A paused tenant's batches hold: due or not, they fire on the
            // first pass after the resume (`plan-tenant-pause.md` §5).
            let (resting, retried) = self.aside.split(ctx.now());
            let mut held = self.live.paused_spaces();
            held.extend(resting);
            let held: Vec<LogSpace> = held.into_iter().map(LogSpace).collect();
            let tx = ctx.pool.begin().await?;
            let fired =
                triggers::fire_due_holding(&tx, &wiring.listeners, ctx.now(), &held).await?;
            tx.commit().await?;
            // Tried, or with no batch left: either way nothing of it failed.
            for space in &retried {
                if !fired.failed.iter().any(|(s, _)| s.0 == *space) {
                    self.aside.works(space);
                }
            }
            settle_fired(ctx, &self.aside, &wiring, fired).await
        })
    }
}

// ── triggers.clock ───────────────────────────────────────────────────────

/// `$schedules` → runs.
///
/// **The only trigger worker that takes leadership, and it takes it as an
/// optimisation rather than for correctness.** `fire_clock` claims each
/// routine's schedule on its own, and the claim is fires-once by
/// `FOR UPDATE SKIP LOCKED` plus the committed `next_due` advance.
/// Leadership keeps a hundred replicas from all trying at once; a
/// supervisor whose leadership is broken is wasteful, not wrong.
pub struct TriggersClock {
    /// The clock routines and tenants in force now. A due schedule enqueues
    /// one run per tenant; a wiring with no tenants enqueues for the boot
    /// space alone.
    pub live: Arc<crate::routines::LiveRoutines>,
    aside: Arc<SetAside>,
    /// The last look, while every one since worked and this replica led.
    looked: Mutex<Option<Look>>,
}

/// One look of the clock at the schedules.
#[derive(Clone, Copy)]
struct Look {
    /// When it was: by the database's clock in milliseconds, and by this
    /// process's, which says how long ago that is.
    millis: u64,
    at: Instant,
    /// When a schedule is next due.
    due: Option<u64>,
}

impl Look {
    /// How long after `ended` the next look is: at the next whole `tick` of
    /// the database's clock, or when a schedule is due if that is sooner. Not
    /// a `tick` after the pass, or each look would be later than the last by
    /// the length of one, and in time a second would have no look. At `least`
    /// that much, or passes longer than a `tick` would follow each other with
    /// no rest for the database.
    fn rests(&self, tick: Duration, least: Duration, ended: Instant) -> Duration {
        let tick = (tick.as_millis() as u64).max(1);
        let boundary = self.millis - self.millis % tick + tick;
        // One that is due already could not be claimed: not again at once.
        let due = self.due.map(|secs| secs * 1000);
        let due = due.filter(|due| *due > self.millis);
        let next = due.map_or(boundary, |due| due.min(boundary));
        Duration::from_millis(next - self.millis)
            .saturating_sub(ended.saturating_duration_since(self.at))
            .max(least)
    }
}

impl TriggersClock {
    fn looked(&self) -> MutexGuard<'_, Option<Look>> {
        self.looked.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn new(live: Arc<crate::routines::LiveRoutines>) -> TriggersClock {
        TriggersClock {
            live,
            aside: Arc::new(SetAside::new("triggers.clock")),
            looked: Mutex::default(),
        }
    }
}

impl Worker for TriggersClock {
    fn name(&self) -> &'static str {
        "triggers.clock"
    }
    fn set_aside(&self) -> Option<Arc<SetAside>> {
        Some(self.aside.clone())
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(Duration::from_secs(1))
    }
    fn rests(&self, tick: Duration, ended: Instant) -> Duration {
        let least = settings_declared::CLOCK_REST.checked_duration();
        self.looked().map_or(tick, |l| l.rests(tick, least, ended))
    }
    fn stands_down(&self) {
        *self.looked() = None;
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            // Put back only by a pass that works: after one that did not, or
            // a break in this replica's lead, what fell due had no clock.
            let before = self.looked().take();
            let looked = before.map(|l| l.millis / 1000);
            // Read the schedules first and list the tenants only when one is
            // due, so an idle clock costs one query a second whatever the
            // number of tenants (audit 2026-10-08 finding 7).
            let wiring = self.live.current();
            if wiring.clock.is_empty() {
                return Ok(Progress::idle());
            }
            // The database's: see `triggers::register_clock`.
            let millis = ctx.pool.now_millis().await?;
            let (now, at) = (millis / 1000, Instant::now());
            let due = triggers::clock_next_due(&ctx.pool, &wiring.clock).await?;
            if due.is_none_or(|due| due > now) {
                *self.looked() = Some(Look { millis, at, due });
                return Ok(Progress::idle());
            }
            // What is due next is read once what is due now has been claimed.
            // The runs are queued by then, so a read that fails is no failure
            // of the pass: the next look is at the next tick.
            let clock = &wiring.clock;
            let settled = |done: Progress| async move {
                let due = triggers::clock_next_due(&ctx.pool, clock).await;
                let due = due.unwrap_or_default();
                *self.looked() = Some(Look { millis, at, due });
                Ok(done)
            };
            // A paused tenant is listed too. Its run is enqueued and the
            // runner's handler skips it and writes the skip down
            // (`routines.rs`, `$routineskips`, reason `paused`), so a clock
            // tick during a pause is recorded and not caught up on resume,
            // and a routine marked `nopause` still runs. One mechanism for
            // the clock and the runner (`plan-tenant-pause.md` §5).
            let Some(t) = &wiring.tenants else {
                let spaces = vec![LogSpace(ctx.space.0.clone())];
                let fired =
                    triggers::fire_clock_in(&ctx.pool, &spaces, &wiring.clock, now, looked).await?;
                return settled(settle_fired(ctx, &self.aside, &wiring, fired).await?).await;
            };
            // The schedules are the union over served versions
            // (`plan-versions.md` §1.10): each one enqueues a run only for
            // the tenants whose own version declares it. A registry that
            // cannot be read claims no schedule: every tenant it did not
            // name would lose the tick.
            let all = t.list(&ctx.pool).await?;
            self.aside.keep(all.iter().map(String::as_str));
            let mut fired = triggers::Fired::default();
            for r in wiring.clock.iter() {
                let key = r.key();
                let spaces: Vec<LogSpace> = all
                    .iter()
                    .filter(|s| t.declares(s, &key))
                    .cloned()
                    .map(LogSpace)
                    .collect();
                let r = std::slice::from_ref(r);
                let one = triggers::fire_clock_in(&ctx.pool, &spaces, r, now, looked).await?;
                fired.runs.extend(one.runs);
                fired.failed.extend(one.failed);
                fired.missed.extend(one.missed);
            }
            settled(settle_fired(ctx, &self.aside, &wiring, fired).await?).await
        })
    }
}

// ── commandlog.checkpoint / commandlog.attest ────────────────────────────

/// Sign a marker at the head, on the program's own checkpoint cadence.
pub struct CommandlogCheckpoint {
    pub signer: Arc<Ed25519Signer>,
    pub policy: ordo_exec::cadence::LogPolicy,
    /// The control database's record of every signed head
    /// (`restore-witness`, R2d-i). Built from `Runtime.pool`, which is the
    /// control pool; not optional, because an unwitnessed checkpoint is
    /// what the ruling removes.
    pub witness: ordo_exec::witness::Witness,
    /// Which database each tenant is in, for [`KeyChange`].
    pub pools: Arc<dyn route::PoolResolver>,
    pub key_change: KeyChange,
}

/// [`KeyChange`] from the settings, checked at boot.
pub fn key_change_from_env() -> KeyChange {
    KeyChange::new(
        settings_declared::KEY_CHANGE_PAUSE.checked_duration(),
        settings_declared::KEY_CHANGE.checked_duration(),
        settings_declared::KEY_CHANGE_AT_ONCE.checked() as usize,
    )
    .timed(crate::key_needs::Times {
        round: settings_declared::KEY_CHANGE_ROUND.checked_duration(),
        taken: settings_declared::KEY_CHANGE_TAKEN.checked_duration(),
        again: settings_declared::KEY_CHANGE_AGAIN.checked_duration(),
    })
}

/// One [`KeyChange`] round over the command logs.
async fn change_key(
    ctx: &WorkerCtx,
    change: &KeyChange,
    pools: &dyn route::PoolResolver,
    signing: Signing<'_>,
) -> Result<crate::key_needs::Round, WorkerError> {
    let stopped = ctx.cancel.sleep(Duration::MAX);
    let round = change.round(&ctx.pool, pools, signing, ctx.now(), stopped);
    let round = round.await?;
    for line in &round.said {
        eprintln!("worker commandlog: {line}");
    }
    Ok(round)
}

/// Looks for what still needs an earlier key where the server holds no key to
/// sign with, so that `ordo checkpoint --keys` can say which logs to sign by
/// hand.
pub struct CommandlogKeys {
    pub keys: ordo_commandlog::CheckpointVerifier,
    pub pools: Arc<dyn route::PoolResolver>,
    pub key_change: KeyChange,
}

impl Worker for CommandlogKeys {
    fn name(&self) -> &'static str {
        "commandlog.keys"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(Duration::from_secs(5))
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let signing = Signing::Nothing {
                log: crate::key_needs::Log::Command,
                keys: &self.keys,
            };
            let round = change_key(ctx, &self.key_change, self.pools.as_ref(), signing).await?;
            Ok(Progress {
                units: round.looked,
                more: round.more,
            })
        })
    }
}

impl Worker for CommandlogCheckpoint {
    fn name(&self) -> &'static str {
        "commandlog.checkpoint"
    }
    fn cadence(&self) -> Cadence {
        // A `Tick`, not a `Schedule`, because `claim_checkpoint_tick` IS the
        // schedule claim and it advances by `policy.checkpoint` — the
        // worker's own period. Letting the supervisor claim as well would
        // be two claims of one row with two periods, which is precisely the
        // bug obligation 2 exists to prevent.
        Cadence::Tick(Duration::from_secs(5))
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let now = ctx.now();
            let signing = Signing::Command {
                signer: &self.signer,
                witness: &self.witness,
            };
            let round = change_key(ctx, &self.key_change, self.pools.as_ref(), signing).await?;
            let did = |signed: u64| Progress {
                units: round.signed + signed,
                more: round.more,
            };
            if round.stopped {
                return Ok(did(0));
            }
            if !ordo_exec::cadence::claim_checkpoint_tick(&ctx.pool, &self.policy, now as i64)
                .await?
            {
                return Ok(did(0));
            }
            let space = LogSpace(ctx.space.0.clone());
            match ordo_exec::cadence::checkpoint_due(
                &ctx.pool,
                &space,
                &self.signer,
                Timestamp(now),
                &self.witness,
            )
            .await
            {
                Ok(ordo_exec::undo::Checkpointed::AlreadyAt(_)) => Ok(did(0)),
                Ok(_) => Ok(did(1)),
                Err(e) => {
                    let claimed = now + self.policy.checkpoint.as_secs();
                    ctx.give_back(CHECKPOINT_SCHEDULE, claimed as i64).await;
                    Err(WorkerError::of(e))
                }
            }
        })
    }
}

/// Publish an attestation: **volume or time, whichever lands first.**
///
/// The deployment's own space, and every tenant that set a destination
/// (`std.space.attestTo`), on one schedule. The destination is in the control
/// database; the tenant's chain and its attestations are in its own. A tenant
/// with no destination is not read at all.
///
/// A tenant's attestation is put in the outbox here, in the pass that signs
/// it, so `attest.deliver` need not open every tenant's database each tick.
/// A pass that stops between the two loses nothing: the next one puts in the
/// outbox whatever the sink's cursor has not passed.
///
/// **A period is owed to each space until that space is done**
/// ([`ordo_exec::cadence::attest_owed`]), in the control database. So a pass
/// that was stopped, killed or failed part way is finished by the next one,
/// here or on the next leader, and what it had signed is not visited again.
/// A replica that lost the lead and has not noticed may walk beside the new
/// leader: a head is stored once whoever signs it, so its receiver gets one.
///
/// A paused tenant is signed for like any other: what it wrote before the
/// pause is still owed (`plan-tenant-pause.md` §5). One that cannot be
/// reached is [set aside](SetAside) and tried again before the next period.
pub struct CommandlogAttest {
    signer: Arc<Ed25519Signer>,
    policy: ordo_exec::cadence::LogPolicy,
    /// Which database each tenant is in.
    pools: Arc<dyn route::PoolResolver>,
    aside: Arc<SetAside>,
    /// The tenants' databases known to have the table attestations go in.
    prepared: std::sync::Mutex<std::collections::HashSet<String>>,
    /// `ORDO_ATTEST_DATABASE_WAIT_SECS`.
    wait: Duration,
}

/// Which database `pool` reaches, as one word.
fn database(pool: &ordo_exec::Pool) -> String {
    let c = pool.config();
    format!("{}:{}/{}", c.host, c.port, c.db)
}

impl CommandlogAttest {
    pub fn new(
        signer: Arc<Ed25519Signer>,
        policy: ordo_exec::cadence::LogPolicy,
        pools: Arc<dyn route::PoolResolver>,
    ) -> CommandlogAttest {
        CommandlogAttest {
            signer,
            policy,
            pools,
            aside: Arc::new(SetAside::new("commandlog.attest")),
            prepared: Default::default(),
            wait: crate::attestdrain::DATABASE_WAIT.checked_duration(),
        }
    }

    /// Sign `space`'s head in `chain` if it is due. How many were signed, or
    /// why this log may not be.
    async fn sign(
        &self,
        chain: &ordo_exec::Pool,
        space: &LogSpace,
        now: u64,
    ) -> Result<Result<u64, String>, ordo_exec::PoolError> {
        let done = ordo_exec::cadence::attest_due(
            chain,
            space,
            &self.signer,
            &self.policy,
            Timestamp(now),
        );
        Ok(match done.await? {
            ordo_exec::cadence::Attested::Signed(_) => Ok(1),
            ordo_exec::cadence::Attested::Refused { why } => Err(why),
            _ => Ok(0),
        })
    }

    /// `space`'s log may not be signed. It is set aside and still owed, so it
    /// is signed when the log is put right, and the others go on.
    fn refuses(&self, space: &LogSpace, why: String, now: u64) {
        let why = ordo_exec::PoolError::db(why);
        self.aside.alone(&space.0, &why, now);
    }

    /// The tenant's database has the table its attestations go in. Asked of
    /// each database once, until its pass fails.
    async fn prepare(&self, chain: &ordo_exec::Pool) -> Result<(), ordo_exec::PoolError> {
        let db = database(chain);
        if !self.prepared().contains(&db) {
            ordo_exec::cadence::ensure_tables(chain).await?;
            self.prepared().insert(db);
        }
        Ok(())
    }

    fn prepared(&self) -> std::sync::MutexGuard<'_, std::collections::HashSet<String>> {
        self.prepared.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// One tenant: sign what is due, and put it in the outbox.
    async fn tenant(
        &self,
        ctx: &WorkerCtx,
        chain: &ordo_exec::Pool,
        space: &LogSpace,
        now: u64,
    ) -> Result<Result<u64, String>, ordo_exec::PoolError> {
        self.prepare(chain).await?;
        ordo_exec::webhook::settle_start(&ctx.pool, chain, space).await?;
        let signed = self.sign(chain, space, now).await?;
        ordo_exec::webhook::enqueue_due(&ctx.pool, chain, space, now).await?;
        Ok(signed)
    }

    /// Sign for the tenants of `owed` whose next try is due, and settle each
    /// one that is done. Answers how many were signed. A shutdown stops the
    /// walk between two tenants, and the rest stay owed.
    async fn tenants(
        &self,
        ctx: &WorkerCtx,
        owed: &[LogSpace],
        now: u64,
    ) -> Result<u64, ordo_exec::PoolError> {
        use ordo_exec::cadence::attest_settled;
        let sinks: std::collections::BTreeSet<LogSpace> =
            (ordo_exec::webhook::sink_spaces(&ctx.pool).await?)
                .into_iter()
                .collect();
        let own = ctx.space.0.as_str();
        self.aside
            .keep(sinks.iter().map(|s| s.0.as_str()).chain([own]));
        let mut signed = 0;
        let mut fault = None;
        for space in owed {
            if ctx.cancel.is_cancelled() {
                break;
            }
            // Its destination was removed, or it was erased.
            if !sinks.contains(space) {
                attest_settled(&ctx.pool, space).await?;
                continue;
            }
            if self.aside.rests(&space.0, now) {
                continue;
            }
            let id = ordo_crypto::SpaceId(space.0.clone());
            let visit = async {
                let chain = self.pools.resolve_to_sweep(&id).await?;
                let done = self.tenant(ctx, &chain, space, now).await;
                Ok::<_, ordo_exec::PoolError>((chain, done))
            };
            // The wait ends at a shutdown too, which has a deadline of its
            // own.
            let visited = tokio::select! {
                visited = visit => visited,
                _ = ctx.cancel.sleep(self.wait) => {
                    if ctx.cancel.is_cancelled() {
                        break;
                    }
                    Err(ordo_exec::PoolError::db(format!(
                        "not signed within {} s ({}). The entries since this log's last \
                         signature are read first, which a long log that was never signed can \
                         take longer over. Sign it once with `ordo checkpoint --direct --space \
                         {}`, which has no such limit, and the next try goes on from there. \
                         Writes to the log wait while that runs. Or set {} higher ({})",
                        self.wait.as_secs(),
                        crate::attestdrain::DATABASE_WAIT.name,
                        space.0,
                        crate::attestdrain::DATABASE_WAIT.name,
                        crate::attestdrain::DATABASE_WAIT.range().unwrap_or_default()
                    )))
                }
            };
            let (chain, done) = match visited {
                Ok(visited) => visited,
                // The control database says where a tenant is, so its fault
                // is no tenant's.
                Err(e) if !crate::set_aside::answers(&ctx.pool).await => {
                    fault.get_or_insert(e);
                    break;
                }
                Err(e) => {
                    self.aside.unreached(&space.0, e.to_string(), now);
                    continue;
                }
            };
            match done {
                Ok(Err(why)) => self.refuses(space, why, now),
                Ok(Ok(n)) => {
                    signed += n;
                    self.aside.works(&space.0);
                    if n > 0 {
                        self.aside.did();
                    }
                    attest_settled(&ctx.pool, space).await?;
                }
                Err(e) => {
                    // The database may have been replaced by one without it.
                    self.prepared().remove(&database(&chain));
                    let taken = self.aside.take(&ctx.pool, &chain, &space.0, e, now).await;
                    if let Err(e) = taken {
                        fault.get_or_insert(e);
                    }
                }
            }
        }
        // `SetAside::holds_all` is not asked: the deployment's own space is
        // served by this worker too, and a fault of its own is answered as
        // one.
        fault.map_or(Ok(signed), Err)
    }
}

impl Worker for CommandlogAttest {
    fn name(&self) -> &'static str {
        "commandlog.attest"
    }
    fn set_aside(&self) -> Option<Arc<SetAside>> {
        Some(self.aside.clone())
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(Duration::from_secs(5))
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let now = ctx.now();
            use ordo_exec::cadence;
            let space = LogSpace(ctx.space.0.clone());
            cadence::claim_attest_tick(&ctx.pool, &self.policy, &space, now as i64).await?;
            let mut owed = cadence::attest_owed(&ctx.pool).await?;
            if owed.is_empty() {
                return Ok(Progress::idle());
            }
            // The deployment's own is signed apart, and `attest.deliver` puts
            // it in the outbox. A fault of it stops no tenant's.
            let all = owed.len();
            owed.retain(|s| *s != space);
            let own = if owed.len() < all && !self.aside.rests(&space.0, now) {
                let signed = self.sign(&ctx.pool, &space, now).await;
                match signed {
                    Ok(Ok(n)) => {
                        self.aside.works(&space.0);
                        cadence::attest_settled(&ctx.pool, &space).await?;
                        Ok(n)
                    }
                    Ok(Err(why)) => {
                        self.refuses(&space, why, now);
                        Ok(0)
                    }
                    Err(e) => Err(e),
                }
            } else {
                Ok(0)
            };
            let tenants = self.tenants(ctx, &owed, now).await;
            match (own?, tenants?) {
                (0, 0) => Ok(Progress::idle()),
                (own, tenants) => Ok(Progress::did(own + tenants)),
            }
        })
    }
}

// ── secevent.checkpoint ──────────────────────────────────────────────────

/// Sign a marker at the head of every security stream, on the stream's own
/// checkpoint cadence.
///
/// # Why this is not part of `secevent.retain`
///
/// It was, and that is the defect. `retain_scope`'s step 1 signed the head,
/// so the marker that makes `audit_stream`'s fourth check — *nothing was
/// removed from the end of the stream* — reachable at all was signed on the
/// **retention** cadence (six hours, by default) and only when retention was
/// enabled. [`CommandlogAttest`] is the precedent and it sits right above
/// this one: the command chain separates its heavyweight monthly anchor from
/// its hourly attestation because *"wiring the two together leaves a month
/// of unattested history — a long time for a rewrite to sit undetected"*.
/// The security stream has no second artifact, so its one marker carries both
/// jobs and takes the tighter cadence, on its own row.
///
/// The enabling condition is the sharper half. `DrainConfig::retain = false`
/// is an ordinary storage choice — keep every denial forever — and it used
/// to switch off truncation detection as a side effect. A deployment that
/// keeps everything is more interested in whether anything was deleted, not
/// less.
///
/// A `Tick` for the reason [`CommandlogCheckpoint`] gives:
/// `claim_checkpoint_tick` **is** the claim of
/// `SECEVENT_CHECKPOINT_SCHEDULE`, advanced by the checkpoint period, so a
/// supervisor-side `Schedule` claim of the same row would be the
/// two-claims-two-periods bug. The tick decides how often this replica asks;
/// the schedule decides whether the answer is yes.
///
/// Leader-only as an optimisation, like `triggers.clock` and
/// `secevent.retain`: the claim is fires-once by `FOR UPDATE SKIP LOCKED`,
/// so **a fleet signs once per period rather than once per replica** whether
/// or not a leader exists, and leadership only keeps a hundred replicas from
/// all asking at the same instant.
pub struct SecEventCheckpoint {
    pub checkpointer: crate::secdrain::Checkpointer,
    pub tick: Duration,
}

impl Worker for SecEventCheckpoint {
    fn name(&self) -> &'static str {
        "secevent.checkpoint"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.tick)
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let stopped = ctx.cancel.sleep(Duration::MAX);
            let (signed, more) = self.checkpointer.pass_until(ctx.now(), stopped).await?;
            // No unit for a claimed tick on which every stream's head was
            // already signed: that is a quiet period, and a supervisor that
            // counted it as work would report a deployment with no security
            // traffic as busy.
            let units = signed.unwrap_or(0);
            Ok(Progress { units, more })
        })
    }
}

// ── secevent.retain ──────────────────────────────────────────────────────

/// Cut the security streams back to their floor, on the retention cadence.
///
/// It signs a marker too — `retain_scope` still checkpoints before it cuts,
/// because a checkpoint is the only lawful cut point and signing after
/// pruning would anchor a stream at a position the cut had already passed.
/// But that is no longer the *only* thing that signs one, and the difference
/// matters: this worker's job is to reclaim storage on a storage cadence, and
/// [`SecEventCheckpoint`] above owns the evidence cadence. See its doc for
/// why the two are not one worker.
///
/// A `Tick` for the reason [`CommandlogCheckpoint`] gives:
/// `claim_retention_tick` **is** the claim of `SECEVENT_RETENTION_SCHEDULE`,
/// advanced by the retention period, so a supervisor-side `Schedule` claim
/// of the same row would be the two-claims-two-periods bug. The tick only
/// decides how often this replica asks; the schedule decides whether the
/// answer is yes.
///
/// Leader-only as an optimisation, like `triggers.clock`: the claim is
/// fires-once by `FOR UPDATE SKIP LOCKED`, so a fleet without a leader
/// would still run one pass per period between them.
///
/// Enabled only when `ORDO_SECURITY_CHECKPOINT_KEY` is set, because a
/// retention cut is legal only at a signed checkpoint. The pass itself is
/// [`crate::secdrain::Retainer`], the same one the drain runs when it
/// retains by itself, so the drain's health counters stay true.
pub struct SecEventRetain {
    pub retainer: crate::secdrain::Retainer,
    pub tick: Duration,
}

impl Worker for SecEventRetain {
    fn name(&self) -> &'static str {
        "secevent.retain"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.tick)
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            Ok(match self.retainer.pass(ctx.now()).await? {
                Some(units) => Progress::did(units),
                None => Progress::idle(),
            })
        })
    }
}

// ── attest.deliver ───────────────────────────────────────────────────────

/// Fan new attestations into the outbox and deliver what is due.
///
/// `attestdrain::run_pass` was written with this shape in mind — *"this is
/// the shape `Worker::run(&self, ctx: &WorkerCtx)` will have when R3's
/// supervisor lands, so adopting the trait is a rename"* — and it is. The
/// standalone `AttestDelivery` loop is **not** started when this worker is
/// registered: two loops over one outbox would claim against each other.
///
/// The health counters it reports (`sent`, `refused`, `dead_lettered`,
/// `pending`) are incremented inside `run_pass` rather than by the loop,
/// which is what makes them true when the pass is driven from here. That
/// was a real defect once — a caller driving `run_pass` directly read zero
/// `sent` after a delivery that demonstrably landed — and the fix was to
/// move the counters to where the deliveries happen.
pub struct AttestDeliver {
    pub cfg: crate::attestdrain::DeliveryConfig,
    pub health: Arc<crate::attestdrain::DeliveryHealth>,
}

impl Worker for AttestDeliver {
    fn name(&self) -> &'static str {
        "attest.deliver"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.cfg.tick)
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let pass = crate::attestdrain::run_pass_until(
                &ctx.pool,
                &ctx.metrics,
                &self.cfg,
                &self.health,
                ctx.now(),
                &|| ctx.cancel.is_cancelled(),
            )
            .await?;
            Ok(Progress {
                units: pass.units(),
                more: false,
            })
        })
    }
}

// ── commandlog.prune ─────────────────────────────────────────────────────

/// Cut the chain back to its floor.
///
/// **Off by default, and it stays an operator act.** Pruning is the one
/// worker whose failure mode is destructive rather than delayed. It is
/// *safe* — `prune` refuses anything the floor does not permit and returns
/// a typed `PruneRefusal` — and it is heavyweight, taking the append lock.
/// So the slot exists, the cadence is a named schedule, and enabling it is
/// one deliberate variable. A deployment that never sets it loses nothing
/// except automation.
pub struct CommandlogPrune {
    pub verifier: ordo_commandlog::CheckpointVerifier,
    pub policy: ordo_exec::cadence::LogPolicy,
    pub period: Duration,
}

impl Worker for CommandlogPrune {
    fn name(&self) -> &'static str {
        "commandlog.prune"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Schedule {
            name: "commandlog.prune",
            period: self.period,
        }
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let space = LogSpace(ctx.space.0.clone());
            let pruned =
                ordo_exec::prune::prune(&ctx.pool, &space, &self.verifier, &self.policy, ctx.now())
                    .await;
            if let Ok(
                ordo_exec::prune::Pruned::Removed { floor, .. }
                | ordo_exec::prune::Pruned::NothingToPrune { floor, .. },
            ) = &pruned
            {
                let held = matches!(
                    floor.holder,
                    ordo_exec::prune::FloorHolder::NewerForm { .. }
                );
                ctx.newer_entry_waits(
                    self.name(),
                    held.into(),
                    &format!("nothing past it is pruned: {}", floor.holder),
                );
            }
            match pruned {
                Ok(ordo_exec::prune::Pruned::Removed { entries, .. }) => Ok(Progress::did(entries)),
                // Not a refusal: a space with no qualifying checkpoint is a
                // space whose anchor has not come round yet.
                Ok(ordo_exec::prune::Pruned::NothingToPrune { .. }) => Ok(Progress::idle()),
                Err(e) => Err(WorkerError::of(e)),
            }
        })
    }
}

// ── usage.flush ──────────────────────────────────────────────────────────

/// Drain this replica's in-process usage ledger into `$usage_replica`, once
/// a tick, on **every** replica.
///
/// **No leadership**, and for the reason `TriggersDrain` states above it:
/// a per-replica quantity (`Metrics::usage_take`) lives only in this
/// process's memory, and the leader cannot read a follower's. Every
/// replica flushes its own counts under its own id, so two replicas in one
/// period are two `$usage_replica` rows that `usage.rollup` sums rather
/// than one row a race could drop.
///
/// The period is this worker's own tick, not a `$schedules` claim — like
/// `CommandlogCheckpoint`, letting the supervisor claim a schedule on top
/// would be two claims of one cadence, obligation 2's bug.
///
/// # Counts that could not be written
///
/// They go back into the ledger and the next pass writes them, under the
/// period it writes in. Each pass is one transaction, in which a space whose
/// row is refused undoes its own row alone, and is a gap in `$usage_gaps`
/// until it is written: a server that is killed then leaves a record. When the
/// commit itself fails the rows may be there: the next pass asks the database
/// before it does anything else, because a second write would add to the
/// first. Each row carries the mark of the flush that wrote it, and that is
/// what is asked, so a failover that lost the commit is seen too.
pub struct UsageFlush {
    metrics: Arc<Metrics>,
    replica: String,
    /// Whose gaps these are: this process's. One that has the replica's name
    /// after it lost what this one held, and must not close the record of it.
    target: String,
    period: Duration,
    /// Told after this replica's rows are written ([`QuotasRefresh`]).
    written: Arc<Notify>,
    unsure: Mutex<Option<Unsure>>,
    /// The gap of each space whose counts wait: its period, and the start it
    /// is kept under.
    gaps: Mutex<BTreeMap<String, Gap>>,
    /// The spaces whose row was refused. Their counts wait in the ledger.
    aside: Arc<SetAside>,
}

/// What each space used.
type Counts = BTreeMap<String, UsageCounters>;

/// `((period start, period end), the start it is kept under)`.
type Gap = ((u64, u64), u64);

/// A flush whose commit failed: it may have been made.
#[derive(Clone)]
struct Unsure {
    /// The transaction.
    id: String,
    /// What its rows are marked with.
    flush: String,
    period_start: u64,
    counts: Counts,
}

/// What one flush did.
struct Flushed {
    /// The spaces written.
    units: u64,
    period_start: u64,
    period_end: u64,
    /// Why some counts wait in the ledger.
    refused: Option<ordo_exec::PoolError>,
    /// No row could be written, for a fault that is no one space's.
    failed: bool,
}

impl UsageFlush {
    pub fn new(metrics: Arc<Metrics>, replica: String, period: Duration) -> UsageFlush {
        let process = ordo_secevent::correlation::mint().0;
        UsageFlush {
            metrics,
            target: format!("replica {replica}, process {process}"),
            replica,
            period,
            written: Arc::default(),
            unsure: Mutex::default(),
            gaps: Mutex::default(),
            aside: Arc::new(SetAside::each_pass("usage.flush", period)),
        }
    }

    /// What this flush tells after each pass that wrote.
    pub fn written(&self) -> Arc<Notify> {
        self.written.clone()
    }

    fn unsure(&self) -> MutexGuard<'_, Option<Unsure>> {
        self.unsure.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn gaps(&self) -> MutexGuard<'_, BTreeMap<String, Gap>> {
        self.gaps.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record that `space`'s counts are not written, in the gap that is
    /// already open for it if one is.
    async fn gap(&self, ctx: &WorkerCtx, space: &str, now: (u64, u64), reason: &str) {
        let (period, from) = self.gaps().get(space).copied().unwrap_or((now, now.0));
        let kept = usage::record_gap(
            &ctx.pool,
            space,
            (from, period.1),
            &self.target,
            reason,
            ctx.now(),
        );
        match kept.await {
            Ok(Some(start)) => {
                self.gaps().insert(space.to_string(), (period, start));
            }
            _ => eprintln!("worker usage.flush: {reason}"),
        }
    }

    /// The counts of every space but `waiting` are written: their gaps end.
    async fn close_gaps(&self, pool: &ordo_exec::Pool, waiting: &Counts) {
        let written: Vec<(String, u64)> = self
            .gaps()
            .iter()
            .filter(|(space, _)| !waiting.contains_key(*space))
            .map(|(space, (_, start))| (space.clone(), *start))
            .collect();
        for (space, start) in written {
            // One that cannot be closed is tried at the next pass.
            if usage::close_gap(pool, &space, start, &self.target)
                .await
                .is_ok()
            {
                self.gaps().remove(&space);
            }
        }
    }

    /// Drain the ledger and write one `$usage_replica` row per space that
    /// had traffic, all under the current period, and set aside each space
    /// whose row was refused. The period's own bounds are answered so `run`
    /// and `on_shutdown` can each decide what to close.
    async fn flush(&self, ctx: &WorkerCtx) -> Result<Flushed, WorkerError> {
        self.settle(&ctx.pool).await?;
        let mut taken = self.metrics.usage_take();
        let mut units = taken.len() as u64;
        let (mut last, mut failed) = (None, false);
        let period = usage::period_of(ctx.now(), self.period.as_secs());
        if units > 0 {
            match self.write(&ctx.pool, &taken, period).await {
                Ok(refused) => {
                    units -= refused.len() as u64;
                    let is_refused = |space: &str| refused.iter().any(|(s, _)| s == space);
                    for space in taken.keys().filter(|s| !is_refused(s)) {
                        self.aside.works(space);
                    }
                    // One space that is refused where no other had traffic is
                    // told from a fault of them all by what refused it.
                    let own = |e| units > 0 || (refused.len() == 1 && is_the_rows(e));
                    for (space, e) in &refused {
                        match own(e) {
                            true => self.aside.alone(space, e, ctx.now()),
                            false => failed = true,
                        }
                    }
                    taken.retain(|space, _| is_refused(space));
                    for (space, e) in &refused {
                        let counts = said(&taken, space);
                        let reason = format!("not written yet: {counts}: {e}");
                        self.gap(ctx, space, period, &reason).await;
                    }
                    self.close_gaps(&ctx.pool, &taken).await;
                    self.metrics.usage_put_back(taken);
                    last = refused.into_iter().next_back().map(|(_, e)| e);
                }
                Err((None, e)) => {
                    self.metrics.usage_put_back(taken);
                    return Err(e.into());
                }
                Err((Some((id, flush)), e)) => {
                    *self.unsure() = Some(Unsure {
                        id,
                        flush,
                        period_start: period.0,
                        counts: taken,
                    });
                    // Now if the database answers, or else at the next pass.
                    let _ = self.settle(&ctx.pool).await;
                    return Err(e.into());
                }
            }
        } else {
            self.close_gaps(&ctx.pool, &taken).await;
        }
        Ok(Flushed {
            units,
            period_start: period.0,
            period_end: period.1,
            refused: last,
            failed,
        })
    }

    /// Write every row of `counts`, and answer the spaces whose row was
    /// refused. An error wrote nothing, unless it names the transaction and
    /// the mark of its rows: then its commit failed, and it may have been made.
    async fn write(
        &self,
        pool: &ordo_exec::Pool,
        counts: &Counts,
        (period_start, period_end): (u64, u64),
    ) -> Result<Vec<(String, ordo_exec::PoolError)>, (Option<(String, String)>, ordo_exec::PoolError)>
    {
        let unmade = |e| (None, e);
        let tx = pool.begin().await.map_err(unmade)?;
        let id = tx.id().await.map_err(unmade)?;
        let flush = ordo_secevent::correlation::mint().0;
        let mut refused = Vec::new();
        for (space, counters) in counts {
            let row = usage::ReplicaRow {
                space: LogSpace(space.clone()),
                period_start,
                period_end,
                replica: self.replica.clone(),
                requests: counters
                    .requests
                    .iter()
                    .map(|(k, v)| (k.to_string(), *v))
                    .collect(),
                rows_returned: counters.rows_returned,
                worker_runs: counters.worker_runs,
                state: usage::ReplicaState::Open,
                method_version: usage::METHOD_VERSION.to_string(),
            };
            let added = tx.attempt(usage::add_replica_in(&tx, &row, &flush)).await;
            if let Err(e) = added.map_err(unmade)? {
                refused.push((space.clone(), e));
            }
        }
        tx.commit().await.map_err(|e| (Some((id, flush)), e))?;
        Ok(refused)
    }

    /// Once the transaction whose commit failed has ended, ask which of its
    /// rows are there, and put back the counts of the others: all of them if
    /// it did not commit, and those that were refused if it did.
    async fn settle(&self, pool: &ordo_exec::Pool) -> Result<(), WorkerError> {
        let Some(last) = self.unsure().clone() else {
            return Ok(());
        };
        let outcome = pool.outcome(&last.id).await?;
        if outcome == ordo_exec::Outcome::InProgress {
            return Err(ordo_exec::PoolError::db(
                "the last flush's transaction has not ended, so its counts are neither \
                 written nor lost yet",
            )
            .into());
        }
        let there = usage::flushed(pool, &self.replica, last.period_start, &last.flush).await?;
        if let Some(mut left) = self.unsure().take() {
            left.counts.retain(|space, _| !there.contains(space));
            self.metrics.usage_put_back(left.counts);
        }
        Ok(())
    }

    /// The replica stops and holds counts it could not write: a gap for each
    /// space, or a log line when that cannot be written either.
    async fn give_up(&self, ctx: &WorkerCtx, why: &str) {
        let mut left = self.metrics.usage_take();
        let unsure = self.unsure().take();
        if let Some(unsure) = unsure {
            self.metrics.usage_put_back(std::mem::take(&mut left));
            self.metrics.usage_put_back(unsure.counts);
            left = self.metrics.usage_take();
        }
        let period = usage::period_of(ctx.now(), self.period.as_secs());
        for space in left.keys() {
            let counts = said(&left, space);
            let reason = format!("not known to be written at shutdown: {counts}: {why}");
            self.gap(ctx, space, period, &reason).await;
        }
    }
}

/// `space`'s `counts` for a person to read.
fn said(counts: &Counts, space: &str) -> String {
    let c = counts.get(space).cloned().unwrap_or_default();
    let requests: u64 = c.requests.values().sum();
    let (rows, runs) = (c.rows_returned, c.worker_runs);
    format!("{space} {requests} requests, {rows} rows, {runs} runs")
}

impl Worker for UsageFlush {
    fn name(&self) -> &'static str {
        "usage.flush"
    }
    fn set_aside(&self) -> Option<Arc<SetAside>> {
        Some(self.aside.clone())
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.period)
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let done = self.flush(ctx).await?;
            // Before anything else can fail: the ledger no longer holds
            // these counts, and the quotas do not have them until re-read.
            self.written.notify_one();
            // Every period this replica has moved past closes; the one it
            // just wrote stays `'open'` until a later tick moves past it
            // too, or `on_shutdown` closes it directly.
            usage::close_replica_periods(&ctx.pool, &self.replica, done.period_start).await?;
            match done.refused {
                Some(e) if done.failed => Err(e.into()),
                _ => Ok(Progress::did(done.units)),
            }
        })
    }
    fn on_shutdown<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<(), WorkerError>> {
        Box::pin(async move {
            let flushed = self.flush(ctx).await;
            let left = match &flushed {
                Ok(done) => done.refused.as_ref().map(|e| e.to_string()),
                Err(e) => Some(e.to_string()),
            };
            if let Some(why) = left {
                self.give_up(ctx, &why).await;
            }
            let done = flushed?;
            // Unlike `run`, also close the period just written: this
            // replica will never flush again, so nothing it wrote this
            // period can still arrive.
            usage::close_replica_periods(&ctx.pool, &self.replica, done.period_end).await?;
            Ok(())
        })
    }
}

// ── quotas.refresh ───────────────────────────────────────────────────────

pub const QUOTAS_REFRESH: &str = "quotas.refresh";

/// Reload the quota snapshot the door reads (17n M2).
///
/// It runs as soon as this replica's own rows are written, so a limit its
/// traffic just crossed holds on the next request, and at least once a period
/// besides. Apart from [`UsageFlush`]: a write that fails does not freeze the
/// quotas, and quotas that cannot be read do not stop usage being recorded.
pub struct QuotasRefresh {
    quotas: Arc<PgQuotas>,
    period: Duration,
    written: Arc<Notify>,
    /// The next pass does not wait: the first, and each after a failure,
    /// which the supervisor has already made wait.
    at_once: AtomicBool,
}

impl QuotasRefresh {
    /// `written` is [`UsageFlush::written`].
    pub fn new(quotas: Arc<PgQuotas>, period: Duration, written: Arc<Notify>) -> QuotasRefresh {
        QuotasRefresh {
            quotas,
            period,
            written,
            at_once: AtomicBool::new(true),
        }
    }
}

impl Worker for QuotasRefresh {
    fn name(&self) -> &'static str {
        QUOTAS_REFRESH
    }
    fn cadence(&self) -> Cadence {
        Cadence::Continuous
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            if !self.at_once.swap(true, Ordering::Relaxed) {
                tokio::select! {
                    () = self.written.notified() => {}
                    () = ctx.cancel.sleep(self.period) => {}
                }
            }
            self.quotas.refresh(&ctx.pool, ctx.now()).await?;
            self.at_once.store(false, Ordering::Relaxed);
            Ok(Progress::did(1))
        })
    }
}

// ── usage.rollup ─────────────────────────────────────────────────────────

/// One `run`'s cap on spaces touched, so a very large fleet does not hold
/// the leader on a single pass. `Progress::more` carries the rest — cheap
/// to re-enter, since a space this pass already rolled up finds nothing
/// new on the next one and costs one no-op read.
const ROLLUP_SPACE_BATCH: usize = 64;

/// Roll `$commandlog`, `$sealedpayload` and `$blobref` into one `$usage`
/// row per space per period. **Leader-only**, on its own named schedule
/// (obligation 2: the schedule carries its own name and period, so this
/// cadence can never inherit another worker's).
///
/// Walks every database [`crate::spaces::Spaces::pools`] can reach
/// (`ordo_exec::route::PoolResolver::targets`), not only the one this
/// process booted with — a space's rows can be in an attached database
/// since S4, and a rollup that only read the default pool would silently
/// stop counting an attached space's writes.
///
/// # `chain_from`/`chain_to` and why the lower bound has two shapes
///
/// A space's first-ever rollup has no prior `$usage` row to continue from,
/// so `scan_from` is its smallest stored `idx` — inclusive, because that
/// entry has never been counted. Every rollup after continues from the
/// previous row's `chain_to + 1` — the entry AT `chain_to` was already
/// counted by that row, so this window must not touch it again. Both
/// arrive at [`usage::chain_window`] as one inclusive `>=` lower bound;
/// which shape it took is decided here, not there.
///
/// # A tenant that cannot be measured
///
/// Its period is a gap ([`usage::record_gap`]) and the others are rolled up.
/// The next pass measures from its last row on, so nothing is lost.
pub struct UsageRollup {
    pub spaces: Arc<crate::spaces::Spaces>,
    pub period: Duration,
    /// `ORDO_USAGE_GAPS_RETENTION_DAYS`.
    pub keep_gaps_days: u64,
    aside: Arc<SetAside>,
}

impl UsageRollup {
    pub fn new(spaces: Arc<crate::spaces::Spaces>, period: Duration) -> UsageRollup {
        UsageRollup {
            spaces,
            period,
            keep_gaps_days: crate::settings_declared::USAGE_GAPS_RETENTION.checked(),
            aside: Arc::new(SetAside::new("usage.rollup")),
        }
    }
}

/// How many old gaps one statement deletes.
const GAPS_FORGET_BATCH: u64 = 1_000;

/// One space the rollup measures: where its log is, and what it holds.
struct Measured {
    space: String,
    /// `route::target_label`, or `default`.
    target: String,
    pool: ordo_exec::Pool,
    min_idx: u64,
    max_idx: u64,
}

impl Measured {
    /// Its row for the period, read from its own database. `None` when
    /// nothing is new since `prior`.
    async fn row(
        &self,
        prior: Option<&usage::SpaceRow>,
        entities: &[String],
        (period_start, period_end): (u64, u64),
    ) -> Result<Option<usage::SpaceRow>, ordo_exec::PoolError> {
        let (pool, space) = (&self.pool, &self.space);
        let (scan_from, chain_from) = match prior {
            Some(r) => (r.chain_to + 1, r.chain_to),
            None => (self.min_idx, self.min_idx),
        };
        if scan_from > self.max_idx {
            // Nothing new since the last rollup: no row to write, and
            // nothing to count a second time.
            return Ok(None);
        }
        let (writes, rows_written) =
            usage::chain_window(pool, space, scan_from, self.max_idx).await?;
        let bytes_sealed = usage::bytes_sealed(pool, space).await?;
        let bytes_chain = usage::bytes_chain(pool, space).await?;
        let bytes_blob = usage::bytes_blob(pool, space).await?;
        let mut bytes_rows_estimated = 0u64;
        for entity in entities {
            bytes_rows_estimated += usage::table_bytes_estimate(pool, entity, space).await?;
        }
        Ok(Some(usage::SpaceRow {
            space: LogSpace(space.clone()),
            period_start,
            period_end,
            chain_from,
            chain_to: self.max_idx,
            writes,
            rows_written,
            bytes_sealed,
            bytes_chain,
            bytes_blob,
            bytes_rows_estimated,
            method_version: usage::METHOD_VERSION.to_string(),
        }))
    }
}

impl Worker for UsageRollup {
    fn name(&self) -> &'static str {
        "usage.rollup"
    }
    fn set_aside(&self) -> Option<Arc<SetAside>> {
        Some(self.aside.clone())
    }
    fn cadence(&self) -> Cadence {
        Cadence::Schedule {
            name: "usage.rollup",
            period: self.period,
        }
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            // A target that is down makes a gap for each of its tenants in
            // each period, so all that are due go, and not one batch.
            let cutoff = ctx.now().saturating_sub(self.keep_gaps_days * 86_400);
            while usage::forget_gaps_before(&ctx.pool, cutoff, GAPS_FORGET_BATCH).await?
                == GAPS_FORGET_BATCH
                && !ctx.cancel.is_cancelled()
            {}

            let (period_start, period_end) = usage::period_of(ctx.now(), self.period.as_secs());
            let targets = self
                .spaces
                .pools()
                .targets()
                .await
                .map_err(|e| ordo_exec::store_fault_in("the target list", e))?;

            // Every space with chain entries anywhere, paired with the pool
            // that reaches it. **An unreachable target no longer aborts the
            // whole pass** (18d R-O5/D-G): the earlier shape returned here,
            // which meant one down cluster left every tenant unmeasured for
            // the period, including every tenant on a target that answered
            // fine — the metering ledger's own single point of failure,
            // and a stall rather than an explicit gap. What cannot be
            // measured is recorded as one instead, per space, and the rest
            // of the fleet is rolled up as if the down target were not
            // there, because for them it is not.
            let mut pending: Vec<Measured> = Vec::new();
            let mut unreachable: Vec<(&str, String)> = Vec::new();
            for t in &targets {
                match &t.pool {
                    Ok(p) => {
                        match usage::chain_heads(p).await {
                            Ok(heads) => pending.extend(heads.into_iter().map(
                                |(space, min_idx, max_idx)| Measured {
                                    space,
                                    target: t.label.clone(),
                                    pool: p.clone(),
                                    min_idx,
                                    max_idx,
                                },
                            )),
                            // The control database: no fault of a tenant's, and
                            // `$spacedb` names nobody who is in it.
                            Err(e) if t.label == "default" => return Err(e.into()),
                            // It went away after its pool was made.
                            Err(e) => unreachable.push((t.label.as_str(), e.to_string())),
                        }
                    }
                    Err(e) => unreachable.push((t.label.as_str(), e.clone())),
                }
            }
            if !unreachable.is_empty() {
                // Which tenants this target actually holds, read from the
                // control database rather than assumed: a target's own
                // pool being down says nothing about `$spacedb`, which
                // lives on the pool this worker is already running on.
                // `default` (the control database) can never land here —
                // if it were unreachable this worker would not be
                // running (R-F5) — so every gap below names a real
                // routed target.
                for (space, attachment) in spacedb::all(&ctx.pool).await? {
                    let label =
                        route::target_label(&attachment.host, attachment.port, &attachment.db);
                    if let Some((_, reason)) = unreachable.iter().find(|(l, _)| *l == label) {
                        usage::record_gap(
                            &ctx.pool,
                            &space.0,
                            (period_start, period_end),
                            &label,
                            reason,
                            ctx.now(),
                        )
                        .await?;
                    }
                }
            }

            let more = pending.len() > ROLLUP_SPACE_BATCH;
            pending.truncate(ROLLUP_SPACE_BATCH);

            let live = ctx.deployment.current();
            let entities: Vec<String> = live
                .fixture
                .schema
                .entities
                .iter()
                .map(|e| e.name.clone())
                .collect();
            drop(live);

            let mut touched = 0u64;
            let mut last = None;
            let mut fault = None;
            self.aside.keep(pending.iter().map(|m| m.space.as_str()));
            for m in &pending {
                let prior = usage::last_space_row(&ctx.pool, &m.space).await?;
                match m
                    .row(prior.as_ref(), &entities, (period_start, period_end))
                    .await
                {
                    Ok(row) => {
                        if let Some(row) = row {
                            usage::upsert_space(&ctx.pool, &row).await?;
                            touched += 1;
                        }
                        self.aside.works(&m.space);
                        self.aside.did();
                    }
                    Err(e) => {
                        last = Some(e.clone());
                        let why = e.to_string();
                        let taken = self.aside.take(&ctx.pool, &m.pool, &m.space, e, ctx.now());
                        if let Err(e) = taken.await {
                            fault.get_or_insert(e);
                        }
                        usage::record_gap(
                            &ctx.pool,
                            &m.space,
                            (period_start, period_end),
                            &m.target,
                            &why,
                            ctx.now(),
                        )
                        .await?;
                    }
                }
            }
            if let Some(e) = fault {
                return Err(e.into());
            }
            let measured = pending.iter().map(|m| m.space.as_str());
            if let (true, Some(e)) = (self.aside.holds_all(measured), last) {
                return Err(e.into());
            }
            Ok(Progress {
                units: touched,
                more,
            })
        })
    }
}

// ── keys.reseal ──────────────────────────────────────────────────────────

/// K1: move every ciphertext a space holds off a retired epoch, one chunk
/// per run. The spaces that wait for one take turns: this deployment's own,
/// the system space, and every tenant, whose rows are in a database of its own.
///
/// The pass itself is `ordo_exec::reseal`; this is the loop that calls it,
/// and these decisions live here rather than there:
///
/// - **A tenant whose own database is away is [set aside](SetAside)**, and so
///   is one whose database is at a version this deployment cannot load. What
///   Ordo keeps of it is moved, its pass stays open, and the others go on.
///
/// - **Leader-only.** Two replicas stepping one pass would both read a
///   chunk and both try the CAS; the second would count every row as
///   skipped and the pass would still terminate, so leadership is an
///   optimisation and not a correctness rule, exactly as it is for
///   `triggers.clock`.
/// - **The tick is the throttle.** A chunk is one `run`, `more` is never
///   set, and `pause` is the inter-chunk delay `implementation.md`
///   requires beside "resumable". `ORDO_RESEAL_CHUNK` and
///   `ORDO_RESEAL_PAUSE_MS` are the two knobs.
/// - **The gauges are set before the step, from the table.** A wedged pass
///   fails its step and backs off; if the gauges were set after, a wedged
///   pass would report nothing, which is the one state the stuck gauge
///   exists to make visible.
///
/// Completion is recorded as `CustodyAction { action: "reseal_completed" }`
/// in the space's own security stream, the exit-ops precedent: a re-seal
/// changes no row's value and appends no command group.
pub struct KeysReseal {
    pub chunk: usize,
    pub pause: Duration,
    pub stream: Option<Arc<ordo_secevent::Recorder>>,
    /// Where the space's objects are. `None` on a deployment with no blob
    /// tier: the object population is then counted, empty, and closed.
    pub stores: Option<Arc<dyn ordo_blob::StoreResolver>>,
    /// Which database a space's rows are in.
    pub pools: Arc<dyn route::PoolResolver>,
    pub turns: std::sync::Mutex<ResealTurns>,
    pub programs: reseal::Programs,
    pub aside: Arc<SetAside>,
}

/// Where a space's rows are, and the schema of the version they are at.
struct RowsOf {
    tenant: Option<ordo_exec::Pool>,
    schema: Arc<ordo_schema::Schema>,
    /// They are in a database of the space's own that cannot be used now.
    away: bool,
}

impl RowsOf {
    fn at<'a>(&'a self, ctx: &'a WorkerCtx) -> reseal::Databases<'a> {
        reseal::Databases {
            control: &ctx.pool,
            tenant: self.tenant.as_ref(),
        }
    }
}

/// Whose turn it was last at `keys.reseal`. The next space by name follows, so
/// one whose pass fails holds up none of the others.
#[derive(Debug, Default)]
pub struct ResealTurns {
    moved: Option<ordo_crypto::SpaceId>,
    /// The same among the spaces whose passes are all blocked: they are counted
    /// for the gauges, one each tick.
    counted: Option<ordo_crypto::SpaceId>,
    /// The spaces the gauges say something of, to say 0 once a pass is over.
    shown: std::collections::BTreeSet<ordo_crypto::SpaceId>,
}

/// The gauges of a space that has no open pass.
fn nothing_left(ctx: &WorkerCtx, space: &ordo_crypto::SpaceId) {
    let space = space.0.as_str();
    for p in reseal::Population::ALL {
        let of = [("space", space), ("population", p.as_str())];
        ctx.metrics.gauge(crate::metrics::RESEAL_REMAINING, &of, 0);
    }
    let of = [("space", space)];
    ctx.metrics.gauge(crate::metrics::RESEAL_STUCK, &of, 0);
}

/// `e` of a tenant's own database, of the same class and with none of what that
/// database said.
fn in_a_class(e: ordo_exec::PoolError) -> ordo_exec::PoolError {
    use ordo_exec::PoolError;
    use ordo_fault::FaultClass;
    let state = e.sqlstate().map(|s| format!(", SQLSTATE {s}"));
    let what = format!(
        "its own database could not be used ({}{}). `ordo keys status` with the space says why",
        e.word(),
        state.unwrap_or_default()
    );
    match e.class() {
        FaultClass::Busy => PoolError::SpaceSaturated,
        FaultClass::Retryable => PoolError::Serialization(what.into()),
        FaultClass::Refused => PoolError::InvalidInput(what.into()),
        _ => PoolError::db(what),
    }
}

/// The space after `last` in `spaces`, which are in order of name.
fn whose_turn(
    spaces: &[&ordo_crypto::SpaceId],
    last: &mut Option<ordo_crypto::SpaceId>,
) -> Option<ordo_crypto::SpaceId> {
    let after = |s: &&&ordo_crypto::SpaceId| last.as_ref().is_none_or(|l| s.0 > l.0);
    let next = spaces.iter().find(after).or(spaces.first());
    *last = next.map(|s| (**s).clone());
    last.clone()
}

impl KeysReseal {
    /// `ORDO_RESEAL_CHUNK` and `ORDO_RESEAL_PAUSE_MS`, checked at boot.
    pub fn from_env(
        stream: Option<Arc<ordo_secevent::Recorder>>,
        stores: Option<Arc<dyn ordo_blob::StoreResolver>>,
        pools: Arc<dyn route::PoolResolver>,
    ) -> KeysReseal {
        let chunk = settings_declared::RESEAL_CHUNK.checked() as usize;
        let pause = settings_declared::RESEAL_PAUSE.checked_duration();
        KeysReseal {
            stream,
            stores,
            ..KeysReseal::new(chunk, pause, pools)
        }
    }

    /// With no stream and no store.
    pub fn new(chunk: usize, pause: Duration, pools: Arc<dyn route::PoolResolver>) -> KeysReseal {
        KeysReseal {
            chunk,
            pause,
            stream: None,
            stores: None,
            pools,
            turns: std::sync::Mutex::default(),
            programs: reseal::Programs::default(),
            aside: Arc::new(SetAside::new("keys.reseal")),
        }
    }

    /// Reach the rows of `space`. A tenant's own database that does not answer,
    /// or whose version does not load, sets the tenant aside.
    async fn rows_of(
        &self,
        ctx: &WorkerCtx,
        space: &ordo_crypto::SpaceId,
    ) -> Result<RowsOf, WorkerError> {
        let mut rows = RowsOf {
            tenant: None,
            schema: Arc::new(ctx.deployment.current().fixture.schema.clone()),
            away: false,
        };
        if reseal::attached(&ctx.pool, space).await?.is_none() {
            return Ok(rows);
        }
        rows.away = true;
        let tenant = match self.pools.resolve_to_sweep(space).await {
            Ok(tenant) if tenant.same_database(&ctx.pool) => {
                let why = "this process reaches no tenant's own database".to_string();
                self.aside.unreached(&space.0, why, ctx.now());
                return Ok(rows);
            }
            Ok(tenant) => tenant,
            Err(e) => {
                let why = in_a_class(e).to_string();
                self.aside.unreached(&space.0, why, ctx.now());
                return Ok(rows);
            }
        };
        match self.programs.of(&ctx.pool, &tenant).await {
            Ok(schema) => {
                rows = RowsOf {
                    tenant: Some(tenant),
                    schema,
                    away: false,
                }
            }
            Err(e) => self.set_aside(ctx, &tenant, space, e).await?,
        }
        Ok(rows)
    }

    /// `space`'s work in its own database `tenant` failed with `e`: set it
    /// aside, or answer the fault that is not one tenant's. Either way what is
    /// kept says the class of the fault and not the database's words, which may
    /// quote a row: this record is shown on `/health/deep`, and a worker's own
    /// failure is stored in the control database (`$nodes`).
    async fn set_aside(
        &self,
        ctx: &WorkerCtx,
        tenant: &ordo_exec::Pool,
        space: &ordo_crypto::SpaceId,
        e: reseal::ResealError,
    ) -> Result<(), WorkerError> {
        match e {
            reseal::ResealError::Db(e) => {
                let e = in_a_class(e);
                let taken = self.aside.take(&ctx.pool, tenant, &space.0, e, ctx.now());
                Ok(taken.await?)
            }
            e @ (reseal::ResealError::ProgramUnknown { .. }
            | reseal::ResealError::RowsElsewhere { .. }) => {
                let why = ordo_exec::PoolError::db(e.to_string());
                self.aside.alone(&space.0, &why, ctx.now());
                Ok(())
            }
            e => Err(WorkerError::of(e)),
        }
    }

    /// The space whose chunk is next, and the blocked one whose turn it is to
    /// be counted for the gauges.
    async fn next(
        &self,
        ctx: &WorkerCtx,
    ) -> Result<(Option<ordo_crypto::SpaceId>, Option<ordo_crypto::SpaceId>), WorkerError> {
        let mut open = Vec::new();
        if reseal::any_unfinished(&ctx.pool).await? {
            for o in reseal::open_spaces(&ctx.pool).await? {
                match ctx.keys.current_epoch(&o.space) {
                    Err(ordo_crypto::KeyError::UnknownSpace) => {
                        reseal::close_erased(&ctx.pool, &o.space).await?
                    }
                    _ => open.push(o),
                }
            }
        }
        self.aside.keep(open.iter().map(|o| o.space.0.as_str()));
        let mut turns = self.turns.lock().unwrap_or_else(|p| p.into_inner());
        let mut over = std::mem::take(&mut turns.shown);
        // This deployment's own is on the gauges from the start.
        over.insert(ctx.space.clone());
        turns.shown = open.iter().map(|o| o.space.clone()).collect();
        for space in over.difference(&turns.shown) {
            nothing_left(ctx, space);
        }
        let of = |waiting: bool| {
            let mine = open.iter().filter(move |o| o.waiting == waiting);
            mine.map(|o| &o.space)
                .filter(|s| !self.aside.rests(&s.0, ctx.now()))
                .collect::<Vec<_>>()
        };
        Ok((
            whose_turn(&of(true), &mut turns.moved),
            whose_turn(&of(false), &mut turns.counted),
        ))
    }

    /// Publish the two K3 gauges for whatever pass of `space` is open. Rows
    /// that cannot be counted now keep their last number, and count as stuck.
    async fn report(
        &self,
        ctx: &WorkerCtx,
        rows: &RowsOf,
        space: &ordo_crypto::SpaceId,
    ) -> Result<(), reseal::ResealError> {
        let now = ctx.now();
        let open = reseal::unfinished(rows.at(ctx), space).await?;
        let Some(from) = open.iter().map(|r| r.from_epoch).min() else {
            nothing_left(ctx, space);
            return Ok(());
        };
        let left = reseal::left_to_move(rows.at(ctx), &rows.schema, ctx.keys.as_ref(), space, from)
            .await?;
        for (p, n) in &left {
            ctx.metrics.gauge(
                crate::metrics::RESEAL_REMAINING,
                &[("space", &space.0), ("population", p.as_str())],
                (*n).max(0) as u64,
            );
        }
        let advanced = open
            .iter()
            .filter(|r| r.from_epoch == from)
            .map(|r| r.advanced_at)
            .max()
            .unwrap_or(now);
        let stuck = if rows.away || left.iter().any(|(_, n)| *n > 0) {
            now.saturating_sub(advanced)
        } else {
            0
        };
        ctx.metrics
            .gauge(crate::metrics::RESEAL_STUCK, &[("space", &space.0)], stuck);
        Ok(())
    }

    /// One chunk of `space`, with its gauges.
    async fn chunk_of(
        &self,
        ctx: &WorkerCtx,
        rows: &RowsOf,
        space: &ordo_crypto::SpaceId,
    ) -> Result<Progress, reseal::ResealError> {
        self.report(ctx, rows, space).await?;
        let engine = reseal::Reseal {
            pool: &ctx.pool,
            tenant: rows.tenant.as_ref(),
            keys: ctx.keys.as_ref(),
            schema: &rows.schema,
            space,
            chunk: self.chunk,
            stores: self.stores.as_deref(),
        };
        match engine.step(ctx.now()).await? {
            reseal::Step::Idle | reseal::Step::Blocked { .. } => Ok(Progress::idle()),
            reseal::Step::Moved { done, .. } => Ok(Progress::did(done)),
            reseal::Step::Reopened { .. } => Ok(Progress::idle()),
            reseal::Step::Completed { from_epoch } => {
                self.record_completed(ctx, space, from_epoch);
                // The gauges say zero now rather than on the next tick.
                self.report(ctx, rows, space).await?;
                Ok(Progress::did(1))
            }
            // Not recorded as completed: the pass over its rows is not over.
            reseal::Step::OwnMoved { .. } => {
                self.report(ctx, rows, space).await?;
                Ok(Progress::did(1))
            }
        }
    }

    /// The turn of `space`: a chunk, or only its gauges. What fails in a
    /// tenant's own database is that tenant's.
    async fn turn_of(
        &self,
        ctx: &WorkerCtx,
        space: &ordo_crypto::SpaceId,
        moves: bool,
    ) -> Result<Progress, WorkerError> {
        let rows = self.rows_of(ctx, space).await?;
        let done = match moves {
            true => self.chunk_of(ctx, &rows, space).await,
            false => self
                .report(ctx, &rows, space)
                .await
                .map(|()| Progress::idle()),
        };
        match (done, &rows.tenant) {
            (Ok(done), Some(_)) => {
                self.aside.works(&space.0);
                Ok(done)
            }
            (Err(e), Some(tenant)) => {
                self.set_aside(ctx, tenant, space, e).await?;
                Ok(Progress::idle())
            }
            (done, None) => done.map_err(WorkerError::of),
        }
    }

    fn record_completed(
        &self,
        ctx: &WorkerCtx,
        space: &ordo_crypto::SpaceId,
        from: ordo_crypto::Epoch,
    ) {
        let Some(stream) = &self.stream else { return };
        stream.observe(
            ordo_secevent::Observation {
                space: Some(LogSpace(space.0.clone())),
                subject: ordo_secevent::Subject::platform("keys.reseal"),
                op: "keys.reseal".into(),
                kind: ordo_secevent::EventKind::CustodyAction {
                    action: format!("reseal_completed epoch={from}"),
                },
                at: Timestamp(ctx.now()),
                correlation: ordo_secevent::correlation::mint(),
            },
            ordo_secevent::Relationship::Custodian,
        );
    }
}

impl Worker for KeysReseal {
    fn name(&self) -> &'static str {
        "keys.reseal"
    }
    fn set_aside(&self) -> Option<Arc<SetAside>> {
        Some(self.aside.clone())
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.pause)
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let (moves, blocked) = self.next(ctx).await?;
            // The chunk first: a blocked space that cannot be counted holds up
            // no other's.
            let moved = match moves {
                Some(space) => self.turn_of(ctx, &space, true).await,
                None => Ok(Progress::idle()),
            };
            if let Some(blocked) = blocked {
                self.turn_of(ctx, &blocked, false).await?;
            }
            moved
        })
    }
}

/// The fault of a pass over every database that could sweep none of them:
/// why each was not, and `notes` in words.
fn none_swept(unswept: &[FaultClass], notes: &[String]) -> StoreFault {
    let class = if unswept.iter().all(|c| c.is_busy()) {
        FaultClass::Busy
    } else {
        FaultClass::Broken
    };
    let why = format!("no database could be swept: {}", notes.join("; "));
    StoreFault::of_class(class, why)
}

// ── answers.sweep ────────────────────────────────────────────────────────

/// How many stored answers one statement drops.
const ANSWERS_FORGET_BATCH: u64 = 1_000;

/// Drop the stored answers that are past the window
/// ([`ordo_exec::replay_cache::WINDOW`]), in every database. The key of an op
/// that creates stays bound, without its answer: an answer is kept
/// beside the rows of the tenant it was given in. Without it `$idempotency`
/// only grows, every key rotation moves all of it, and one old answer that no
/// key opens keeps an epoch.
///
/// Walks the databases as [`BlobGc`] does: one that cannot be reached is
/// written to the log and tried again on the next pass, and the others are
/// swept. The pass fails only when it could sweep none.
///
/// **Leader-only as an optimisation.** 2 servers at once delete different rows
/// ([`ordo_exec::replay_cache::forget_expired`]). A paused tenant's go too: a
/// pause is no reason to keep an answer nobody is given.
pub struct AnswersSweep {
    /// Every database that holds a tenant's rows.
    pub pools: Arc<dyn route::PoolResolver>,
    /// `ORDO_IDEMPOTENCY_WINDOW_SECS`: what the door answers by.
    pub window: Duration,
    /// `ORDO_IDEMPOTENCY_SWEEP_SECS`.
    pub period: Duration,
    /// `ORDO_IDEMPOTENCY_SWEEP_ROWS`: about how many of one database a pass
    /// takes, so that a busy tenant does not hold up the others.
    pub most: u64,
}

impl AnswersSweep {
    /// The settings, checked at boot.
    pub fn from_env(pools: Arc<dyn route::PoolResolver>) -> AnswersSweep {
        AnswersSweep {
            pools,
            window: ordo_exec::replay_cache::WINDOW.checked_duration(),
            period: settings_declared::IDEMPOTENCY_SWEEP.checked_duration(),
            most: settings_declared::IDEMPOTENCY_SWEEP_ROWS.checked(),
        }
    }
}

impl Worker for AnswersSweep {
    fn name(&self) -> &'static str {
        "answers.sweep"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Schedule {
            name: "answers.sweep",
            period: self.period,
        }
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let targets = self
                .pools
                .targets()
                .await
                .map_err(|e| ordo_exec::store_fault_in("the target list", e))?;
            let mut units = 0u64;
            let mut notes: Vec<String> = Vec::new();
            let mut unswept: Vec<FaultClass> = Vec::new();
            for t in &targets {
                let pool = match &t.pool {
                    Ok(pool) => pool,
                    Err(e) => {
                        unswept.push(FaultClass::Broken);
                        notes.push(format!("{}: not reached: {e}", t.label));
                        continue;
                    }
                };
                let mut left = self.most;
                while !ctx.cancel.is_cancelled() {
                    let batch = left.min(ANSWERS_FORGET_BATCH);
                    let gone = ordo_exec::replay_cache::forget_expired(pool, self.window, batch);
                    match gone.await {
                        Ok(gone) => {
                            units += gone;
                            left = left.saturating_sub(gone);
                            if gone < batch {
                                break;
                            }
                            if left == 0 {
                                notes.push(format!(
                                    "{}: about {} answers were dropped, and the rest wait for the next \
                                     pass. If this comes back, raise {} or lower {}",
                                    t.label,
                                    self.most,
                                    settings_declared::IDEMPOTENCY_SWEEP_ROWS.name,
                                    settings_declared::IDEMPOTENCY_SWEEP.name
                                ));
                                break;
                            }
                        }
                        Err(e) => {
                            unswept.push(e.class());
                            notes.push(format!("{}: {e}", t.label));
                            break;
                        }
                    }
                }
            }
            for n in &notes {
                eprintln!("worker answers.sweep: {n}");
            }
            if unswept.len() == targets.len() && !targets.is_empty() {
                return Err(none_swept(&unswept, &notes).into());
            }
            Ok(match units {
                0 => Progress::idle(),
                n => Progress::did(n),
            })
        })
    }
}

// ── blob.gc ──────────────────────────────────────────────────────────────

/// The storage sweep's runner (`plan-tenant-storage.md` U8): one pass over
/// every database and every store, on one cadence for the whole deployment.
///
/// `blobgc::sweep` was built and floored long before this ran it. What it
/// waited on was a cadence, and the owner ruled it one deployment-wide
/// setting (D-S3, 2026-09-21): a cadence per attachment would be many
/// schedules to reason about, and would let a tenant defer their own
/// deletions past whatever retention their own disclosure promised. What
/// varies per tenant is the cost of a sweep, and the floor and the sweep's
/// own bounds already carry that.
///
/// **Two dimensions, databases first** (§6 B-G3). `$blobref` lives in a
/// tenant's database and the objects live in a tenant's store, so the outer
/// loop is `PoolResolver::targets()` and the inner is each space's resolved
/// store, through the same `StoreResolver` the door writes through. The
/// database walk is outer because the reference set bounds the work; there
/// is no way to enumerate from the store side and there must not be one
/// (B-G5). Running this against a `SinglePool` would collect only the
/// default database's tenants while reporting a complete pass, which is why
/// U8 waited for T2's single resolver.
///
/// **An unreachable target or store is an outcome, not a fault** (B-G4).
/// A database that cannot be dialled, or a store that refuses a delete,
/// stops that tenant's sweep and stamps nothing: the tombstone stays open
/// and the next pass retries. The rest of the fleet is swept as if the down
/// one were not there, each miss is counted on
/// [`crate::metrics::BLOB_GC_UNCOLLECTED`] by cause and written to the
/// log, and the pass fails only when it could sweep nothing at all.
///
/// **Leader-only on a named schedule**, like `usage.rollup`: the sweep is
/// idempotent, so leadership is an optimisation rather than a correctness
/// rule, and the schedule row carries its own name and period (obligation
/// 2) so this cadence can never inherit another worker's.
///
/// The floor's tables are ensured on every database visited. The control
/// database gets them from `Supervisor::start`; a tenant's own database
/// gets them here, because nothing else reads the prune floor there and the
/// guard is `CREATE TABLE IF NOT EXISTS`.
///
/// **Deletions are recorded in the tenant's own security stream** (owner,
/// 2026-10-05, `audit-2026-10-04` ask 4): one entry per pass per space, not
/// one per object. It is a `CustodyAction` attributed to the platform
/// component `blob.gc`, routed as a custodian the way `keys.reseal` records
/// completion, so it lands in the space's stream. Its action line is
/// `blob_collected deleted=N not_deleted_store=N not_deleted_database=N
/// pass=<id>`, and every entry of one pass shares that pass's correlation. A
/// pass that stopped writes its entry even when it deleted nothing
/// (`deleted=0`, owner, 2026-10-05, `audit-2026-10-05` ask 2): storage that
/// refused every object is a fact the tenant's stream should hold. A space
/// with nothing due gets no entry.
pub struct BlobGc {
    pub spaces: Arc<crate::spaces::Spaces>,
    pub stores: Arc<dyn ordo_blob::StoreResolver>,
    /// The undo horizon the sweep is floored at: the same policy the log
    /// prune reads, which is the whole point of `blobgc`'s floor.
    pub policy: ordo_exec::cadence::LogPolicy,
    /// `ORDO_BLOB_GC_SECS`, default an hour.
    pub period: Duration,
    /// Where each pass's deletions are recorded. `None` records nothing,
    /// which only a test without a stream wants.
    pub stream: Option<Arc<ordo_secevent::Recorder>>,
}

impl BlobGc {
    /// The shipped cadence: an hour. The floor is ninety days by default,
    /// so a sweep that comes round hourly collects within an hour of an
    /// object becoming collectable, and a pass over a quiet tenant is a few
    /// indexed reads.
    pub const DEFAULT_SECS: u64 = settings_declared::BLOB_GC.default();

    /// `ORDO_BLOB_GC_SECS`, checked at boot.
    pub fn period_from_env() -> Duration {
        settings_declared::BLOB_GC.checked_duration()
    }

    /// One space's entry for this pass. Nothing when the pass deleted
    /// nothing and did not stop, which is a space with nothing due.
    fn record_pass(
        &self,
        ctx: &WorkerCtx,
        pass: &ordo_commandlog::CorrelationId,
        report: &ordo_exec::blobgc::SweepReport,
    ) {
        let Some(stream) = &self.stream else { return };
        if report.deleted == 0 && report.stopped.is_none() {
            return;
        }
        let not_deleted = |cause: ordo_exec::blobgc::Uncollected| {
            report
                .stopped
                .as_ref()
                .filter(|s| s.cause == cause)
                .map_or(0, |s| s.not_deleted)
        };
        stream.observe(
            ordo_secevent::Observation {
                space: Some(LogSpace(report.space.0.clone())),
                subject: ordo_secevent::Subject::platform("blob.gc"),
                op: "blob.gc".into(),
                kind: ordo_secevent::EventKind::CustodyAction {
                    action: format!(
                        "blob_collected deleted={} not_deleted_store={} \
                         not_deleted_database={} pass={}",
                        report.deleted,
                        not_deleted(ordo_exec::blobgc::Uncollected::Store),
                        not_deleted(ordo_exec::blobgc::Uncollected::Database),
                        pass.0,
                    ),
                },
                at: Timestamp(ctx.now()),
                correlation: pass.clone(),
            },
            ordo_secevent::Relationship::Custodian,
        );
    }
}

impl Worker for BlobGc {
    fn name(&self) -> &'static str {
        "blob.gc"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Schedule {
            name: "blob.gc",
            period: self.period,
        }
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let targets = self
                .spaces
                .pools()
                .targets()
                .await
                .map_err(|e| ordo_exec::store_fault_in("the target list", e))?;
            let loaded = ctx.deployment.current();
            let schema = &loaded.fixture.schema;
            // Tombstones are stamped in milliseconds; the supervisor's clock
            // is seconds. `blobgc::sweep` converts for the floor itself.
            let now_ms = ctx.now().saturating_mul(1_000);

            // One id for the whole pass: every space's entry carries it, so
            // a reader can gather what one pass did across the fleet.
            let pass = ordo_secevent::correlation::mint();
            let mut units = 0u64;
            let mut swept = 0usize;
            let mut notes: Vec<String> = Vec::new();
            // Why each database that was not swept was not.
            let mut unswept: Vec<FaultClass> = Vec::new();
            let mut miss = |cause: &str, note: String| {
                ctx.metrics
                    .incr(crate::metrics::BLOB_GC_UNCOLLECTED, &[("cause", cause)]);
                notes.push(note);
            };
            for t in &targets {
                let pool = match &t.pool {
                    Ok(p) => p,
                    Err(e) => {
                        unswept.push(FaultClass::Broken);
                        miss(
                            "target",
                            format!("{}: not reached, so not swept: {e}", t.label),
                        );
                        continue;
                    }
                };
                if let Err(e) = ordo_exec::prune::ensure_tables(pool).await {
                    unswept.push(e.class());
                    miss("database", format!("{}: the floor's tables: {e}", t.label));
                    continue;
                }
                if let Err(e) = ordo_exec::cadence::ensure_tables(pool).await {
                    unswept.push(e.class());
                    miss("database", format!("{}: the floor's tables: {e}", t.label));
                    continue;
                }
                let spaces = match ordo_exec::blobgc::spaces_with_objects(pool).await {
                    Ok(s) => s,
                    Err(e) => {
                        unswept.push(e.class());
                        miss("database", format!("{}: the reference set: {e}", t.label));
                        continue;
                    }
                };
                swept += 1;
                for space in &spaces {
                    // A paused tenant is not swept: nobody can write it, so
                    // a sweep is safe and pointless, and it waits for the
                    // resume (`plan-tenant-pause.md` §5).
                    if self.spaces.paused_record(&space.0).is_some() {
                        continue;
                    }
                    match ordo_exec::blobgc::sweep(
                        pool,
                        self.stores.as_ref(),
                        schema,
                        space,
                        &self.policy,
                        now_ms,
                    )
                    .await
                    {
                        Ok(r) => {
                            units += r.marked + r.cancelled + r.deleted;
                            if let Some(stop) = &r.stopped {
                                miss(
                                    stop.cause.as_str(),
                                    format!(
                                        "{}/{}: {} object(s) not collected: {}",
                                        t.label, space.0, stop.not_deleted, stop.error
                                    ),
                                );
                            }
                            self.record_pass(ctx, &pass, &r);
                        }
                        Err(ordo_exec::blobgc::SweepError::Blob(e)) => miss(
                            "store",
                            format!(
                                "{}/{}: store unreachable, objects not collected: {e}",
                                t.label, space.0
                            ),
                        ),
                        Err(e) => miss(
                            "database",
                            format!("{}/{}: not swept: {e}", t.label, space.0),
                        ),
                    }
                }
            }
            for n in &notes {
                eprintln!("worker blob.gc: {n}");
            }
            if swept == 0 && !targets.is_empty() {
                return Err(none_swept(&unswept, &notes).into());
            }
            Ok(if units == 0 {
                Progress::idle()
            } else {
                Progress::did(units)
            })
        })
    }
}

/// Time out a provision that stopped part way (`bootstrap.md` §4.1,
/// checklist 11-15).
///
/// > *"`provisioning` older than `bootstrapTimeout` (default 15 min) is a
/// > reconciler target. The reconciler is an ordinary job-queue worker."*
///
/// # What it does, and deliberately does not do
///
/// It moves a stale `provisioning` row to `failed`, and **nothing else**.
/// It does not release the tenant's resources, because releasing them is
/// `std.space.reap`, which is operator-only and step-up gated for a reason
/// §4.5 states plainly: a process that destroys databases without a human
/// asking is a process that will eventually destroy the wrong one. The
/// reconciler's whole job is to make a stuck provision **visible** —
/// `failed` is what puts it in `tenants::troubled`, which is §4.1's one
/// detection query and the operator surface's mandatory pane.
///
/// So the loop is: creation dies, the reconciler notices within the
/// timeout and says so, and a person decides whether to reap.
///
/// # Why the timeout is generous
///
/// Fifteen minutes is the plan's default and it is long on purpose. A
/// provision creates a database and applies a schema to it, which on a
/// slow or contended cluster is minutes rather than seconds, and a
/// reconciler that fired early would mark a *working* provision failed and
/// race the call that is still running. `activate` is guarded on
/// `provisioning`, so that race is caught rather than silently doubled —
/// the create would find its row no longer `provisioning` and say so — but
/// the right answer is not to have the race.
pub struct ProvisioningReconciler {
    /// How long a provision may stay `provisioning` before it is called
    /// failed. `ORDO_BOOTSTRAP_TIMEOUT_SECS`, default 15 minutes.
    pub timeout: Duration,
}

impl ProvisioningReconciler {
    /// The plan's default, and the environment override.
    pub fn from_env() -> ProvisioningReconciler {
        ProvisioningReconciler {
            timeout: settings_declared::BOOTSTRAP_TIMEOUT.checked_duration(),
        }
    }
}

impl Worker for ProvisioningReconciler {
    fn name(&self) -> &'static str {
        "provisioning.reconciler"
    }
    fn cadence(&self) -> Cadence {
        // A minute. The timeout it enforces is fifteen, so this decides
        // only how promptly a stuck provision surfaces within that window,
        // and the work is one indexed read of a small table.
        Cadence::Tick(Duration::from_secs(60))
    }
    fn requires_leadership(&self) -> bool {
        // One replica. Two would both read the same stale rows and both
        // write `failed`; the write is idempotent and guarded on
        // `provisioning`, so the result would be correct and the second
        // replica's work wasted. Leadership is the cheaper way to say it.
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let now = ctx.now();
            // The sweep itself lives on `tenants`, beside the table it is
            // about and testable without a supervisor. This worker is the
            // cadence and the leadership, nothing more.
            let timed_out =
                crate::tenants::time_out_stale(&ctx.pool, self.timeout.as_secs(), now).await?;
            Ok(if timed_out == 0 {
                Progress::idle()
            } else {
                Progress::did(timed_out)
            })
        })
    }
}

// ── access.refresh ───────────────────────────────────────────────────────

/// Re-read who the members are, on a timer, **without restarting
/// anything**.
///
/// The door answers from an in-memory engine built from the `members`
/// table. Until 2026-09-28 that engine was rebuilt in exactly two
/// situations, a deploy and the creation of a tenant, so a member who was
/// removed or suspended kept being served until the next deploy or restart
/// (`security-review-6.md` S6-004, S6-005). The owner's ruling on it was one
/// sentence and is the requirement: *"We shouldn't be restarting deployments
/// because someone got or lost access."*
///
/// **What a refresh is.** One read of `members`, a new engine built from
/// it, and an atomic swap of the pointer the door reads through
/// (`SwappableAccess::install`). A request already in flight finishes
/// against the engine it started with; the next one sees the new one. No
/// connection is dropped, no program is reloaded, and no other worker
/// notices.
///
/// **Why a timer and not only a notification.** `MEMBERS_CHANNEL` already
/// refreshes every replica at once when something announces on it, and an
/// op that changes membership should announce. The timer is the **ceiling**
/// for every case a notification cannot cover: a row changed by hand, a
/// notification dropped while a replica was reconnecting, and a tenant whose
/// rows live in a database of their own, where a `NOTIFY` fires in a
/// database nobody is listening on (`routing-notify`, still open). With the
/// timer the worst case is its period. Without it the worst case was the
/// next deploy.
///
/// **No leadership.** Each replica holds its own engine, so each one
/// refreshes its own. One leader refreshing would leave every other replica
/// exactly as stale as before.
pub struct AccessRefresh {
    pub access: Arc<crate::runtime::SwappableAccess>,
    pub token_secret: [u8; 32],
    pub delegations: Arc<crate::delegation::PgDelegationRegistry>,
    pub credentials: Arc<dyn ordo_exec::route::DbCredentials>,
    /// `ORDO_ACCESS_REFRESH_SECS`, default 30.
    pub every: Duration,
}

impl AccessRefresh {
    /// The default period, and the floor.
    ///
    /// Thirty seconds: long enough that the read is noise beside a
    /// deployment's ordinary traffic, short enough that "remove them and
    /// wait" is an answer an operator can give during an incident.
    pub const DEFAULT_SECS: u64 = settings_declared::ACCESS_REFRESH.default();

    /// `ORDO_ACCESS_REFRESH_SECS`, checked at boot.
    pub fn period_from_env() -> Duration {
        settings_declared::ACCESS_REFRESH.checked_duration()
    }
}

impl Worker for AccessRefresh {
    fn name(&self) -> &'static str {
        "access.refresh"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.every)
    }
    fn keeps_its_period(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            crate::runtime::refresh_access(
                &ctx.deployment,
                &ctx.pool,
                &self.token_secret,
                &ctx.metrics,
                &self.access,
                self.delegations.clone(),
                &self.credentials,
            )
            .await
            .map_err(|e| e.into_fault().within("the door could not be rebuilt"))?;
            Ok(Progress {
                units: 1,
                more: false,
            })
        })
    }
    fn on_shutdown<'a>(&'a self, _ctx: &'a WorkerCtx) -> BoxFut<'a, Result<(), WorkerError>> {
        Box::pin(async { Ok(()) })
    }
}

// ── live-updates.refresh ─────────────────────────────────────────────────

/// Refresh the invalidation bus, so that a tenant whose database this node
/// learned of without a notification (a missed one, or another node's
/// provisioning) is listened to within one period. Its `unheard` databases
/// are retried here too.
///
/// Apart from [`AccessRefresh`], whose period it has: a live update that
/// cannot be heard says nothing about who may reach what.
pub struct LiveUpdatesRefresh {
    pub bus: Arc<crate::invalidation::PgInvalidationBus>,
    pub every: Duration,
}

impl Worker for LiveUpdatesRefresh {
    fn name(&self) -> &'static str {
        "live-updates.refresh"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.every)
    }
    fn run<'a>(&'a self, _ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            self.bus
                .refresh()
                .await
                .map_err(|e| ordo_exec::store_fault_in("live updates could not be refreshed", e))?;
            Ok(Progress::did(1))
        })
    }
}

// ── tenant-origins.refresh ───────────────────────────────────────────────

/// Re-read the tenants' own CORS origins from `$spaceorigins`
/// (`crate::tenant_origins`). The node that took a change has it at once;
/// this is how the others learn.
pub struct TenantOriginsRefresh {
    pub origins: Arc<crate::tenant_origins::TenantOriginMap>,
    pub every: Duration,
}

impl Worker for TenantOriginsRefresh {
    fn name(&self) -> &'static str {
        "tenant-origins.refresh"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.every)
    }
    fn run<'a>(&'a self, _ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let n = self
                .origins
                .load()
                .await
                .map_err(|e| e.within("the tenants' origins could not be read"))?;
            Ok(Progress {
                units: n as u64,
                more: false,
            })
        })
    }
    fn on_shutdown<'a>(&'a self, _ctx: &'a WorkerCtx) -> BoxFut<'a, Result<(), WorkerError>> {
        Box::pin(async { Ok(()) })
    }
}

// ── second-step.levels.refresh ───────────────────────────────────────────

/// Re-read the tenants' second-step levels from `$admissionpolicy`.
///
/// The door answers a tenant's requirement from memory. An owner who sets a
/// level updates the replica that took the call at once; this is how the
/// others learn. Every replica runs it, for the reason `access.refresh` does.
pub struct SecondStepLevelsRefresh {
    pub levels: Arc<crate::second_factors::SecondStepLevels>,
    pub every: Duration,
}

impl Worker for SecondStepLevelsRefresh {
    fn name(&self) -> &'static str {
        "second-step.levels.refresh"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.every)
    }
    fn keeps_its_period(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let n = self.levels.load(&ctx.pool).await?;
            // The same row holds the connections a tenant accepts a two-step
            // claim from (`plan-auth-federated.md` §8.2), re-read on the
            // same tick for the same reason.
            if let Some(acceptance) = crate::presence::upstream() {
                crate::admission::load_presence_from(&ctx.pool, &acceptance).await?;
            }
            Ok(Progress {
                units: n as u64,
                more: false,
            })
        })
    }
    fn on_shutdown<'a>(&'a self, _ctx: &'a WorkerCtx) -> BoxFut<'a, Result<(), WorkerError>> {
        Box::pin(async { Ok(()) })
    }
}

// ── tenants.pause.refresh ────────────────────────────────────────────────

/// Re-read which tenants are paused (27ar).
///
/// The pause gate answers from memory. A pause or resume updates the replica
/// that took it at once and announces on `ordo.members`; this is the ceiling
/// for a replica that missed the announcement. Every replica runs it, for
/// the reason `access.refresh` does.
pub struct PauseRefresh {
    pub spaces: Arc<crate::spaces::Spaces>,
    pub every: Duration,
}

impl Worker for PauseRefresh {
    fn name(&self) -> &'static str {
        "tenants.pause.refresh"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.every)
    }
    fn keeps_its_period(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let n = crate::pause::reload(&self.spaces, &ctx.pool)
                .await
                .map_err(WorkerError::from)?;
            Ok(Progress {
                units: n as u64,
                more: false,
            })
        })
    }
    fn on_shutdown<'a>(&'a self, _ctx: &'a WorkerCtx) -> BoxFut<'a, Result<(), WorkerError>> {
        Box::pin(async { Ok(()) })
    }
}

// ── auth.ceremony.sweep ──────────────────────────────────────────────────

/// Delete the ceremonies that expired.
///
/// An expired row answers nothing whether or not it has been deleted
/// (`CeremonyStore::take` checks the expiry), so this is housekeeping and
/// not a security control: without it the table grows with every abandoned
/// page load. Every replica sweeps, and the delete is idempotent, so no
/// leadership is needed.
pub struct CeremonySweep {
    pub store: Arc<dyn ordo_identity::CeremonyStore>,
    /// The emailed-code counters and device markers (`$authrate`), when
    /// `email` is a method. Swept on the same tick.
    pub email: Option<Arc<dyn crate::email_code::EmailCodeStore>>,
    /// Expired tickets (`$ticket`), on the same tick.
    pub tickets: Option<Arc<crate::tickets::Tickets>>,
    pub every: Duration,
}

impl CeremonySweep {
    pub const DEFAULT_SECS: u64 = 60;
}

impl Worker for CeremonySweep {
    fn name(&self) -> &'static str {
        "auth.ceremony.sweep"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.every)
    }
    fn run<'a>(&'a self, _ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            // A synchronous store behind a blocking call: off the worker's
            // thread.
            let store = self.store.clone();
            let email = self.email.clone();
            let tickets = self.tickets.clone();
            let now = ordo_identity::Timestamp(crate::runtime::now_secs());
            let swept = tokio::task::spawn_blocking(move || {
                let mut n = store.sweep(now).map_err(|e| e.0)?;
                if let Some(email) = email {
                    n += email.sweep(now.0).map_err(|e| e.0)?;
                }
                if let Some(tickets) = tickets {
                    n += tickets.sweep()?;
                }
                Ok::<u64, StoreFault>(n)
            })
            .await
            .map_err(|e| stopped("the sweep task failed", e))??;
            Ok(Progress {
                units: swept,
                more: false,
            })
        })
    }
    fn on_shutdown<'a>(&'a self, _ctx: &'a WorkerCtx) -> BoxFut<'a, Result<(), WorkerError>> {
        Box::pin(async { Ok(()) })
    }
}

// ── auth.recovery.sweep ──────────────────────────────────────────────────

/// End the contest window of every recovery that has run its course.
///
/// A recovery keeps the passkeys it retired for the window so the real owner
/// can contest. When the window closes this removes them and their public
/// keys, and closes the case. An expired window already refuses a contest
/// (`Directory::contest` checks it), so the sweep is what frees the
/// credentials and the case, not what enforces the deadline. Every replica
/// sweeps: closing a case is one atomic update, and removing a link twice is
/// harmless.
pub struct RecoverySweep {
    pub auth: Arc<crate::auth::AuthState>,
    pub every: Duration,
}

impl RecoverySweep {
    pub const DEFAULT_SECS: u64 = 60;
}

impl Worker for RecoverySweep {
    fn name(&self) -> &'static str {
        "auth.recovery.sweep"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.every)
    }
    fn run<'a>(&'a self, _ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let auth = self.auth.clone();
            let swept =
                tokio::task::spawn_blocking(move || {
                    let (Some(recovery), Some(passkey)) = (auth.recovery(), auth.passkey.as_ref())
                    else {
                        return Ok(0u64);
                    };
                    let mut dir = auth.lock_directory();
                    let gone = recovery.sweep(&mut dir)?;
                    for (authenticator, _, _) in &gone {
                        if let Some(raw) = authenticator.0.strip_prefix("passkey:").and_then(|id| {
                            ordo_identity::passkey::credential_id_from_b64url(id).ok()
                        }) {
                            passkey.remove_credential(&raw).map_err(auth_fault)?;
                        }
                    }
                    Ok::<u64, StoreFault>(gone.len() as u64)
                })
                .await
                .map_err(|e| stopped("the sweep task failed", e))??;
            Ok(Progress {
                units: swept,
                more: false,
            })
        })
    }
    fn on_shutdown<'a>(&'a self, _ctx: &'a WorkerCtx) -> BoxFut<'a, Result<(), WorkerError>> {
        Box::pin(async { Ok(()) })
    }
}

// ── sessions.refresh ─────────────────────────────────────────────────────

/// Re-read the session deny list, so a logout and an ended set of sessions
/// reach every replica without a restart.
///
/// `PgSessionRevocations` answers `is_revoked` and `principal_ended` from
/// memory, on every request, with no I/O. That is what keeps the door cheap,
/// and it means a replica learns of a revocation written by another only when
/// something re-reads the table. Nothing did before this worker: a second
/// replica would have honoured a logged-out session until it restarted.
/// **The period is the longest a second replica keeps honouring an ended
/// session**, so it is a security setting like `ORDO_ACCESS_REFRESH_SECS`.
///
/// The refresh also deletes rows past their ceiling, which keeps the read
/// cheap. **No leadership**: each replica holds its own memory, so each one
/// refreshes its own.
pub struct SessionsRefresh {
    pub store: Arc<crate::sessions::PgSessionRevocations>,
    pub every: Duration,
}

impl SessionsRefresh {
    /// The default period. Short, because the alternative is a session that
    /// a person ended and another replica still serves.
    pub const DEFAULT_SECS: u64 = settings_declared::SESSION_REFRESH.default();

    /// `ORDO_SESSION_REFRESH_SECS`, checked at boot.
    pub fn period_from_env() -> Duration {
        settings_declared::SESSION_REFRESH.checked_duration()
    }
}

impl Worker for SessionsRefresh {
    fn name(&self) -> &'static str {
        "sessions.refresh"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.every)
    }
    fn keeps_its_period(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, _ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            self.store
                .refresh()
                .await
                .map_err(|e| e.0.within("the deny list could not be re-read"))?;
            Ok(Progress {
                units: 1,
                more: false,
            })
        })
    }
    fn on_shutdown<'a>(&'a self, _ctx: &'a WorkerCtx) -> BoxFut<'a, Result<(), WorkerError>> {
        Box::pin(async { Ok(()) })
    }
}

// ── sessions.sweep ───────────────────────────────────────────────────────

/// Drop what has ended: revocations past their session's own end, renewals
/// that idled out ([`crate::renewal`]), and which tenant each ended session
/// was for ([`crate::session_policy`]).
///
/// Apart from [`SessionsRefresh`], whose period it has: rows that could not
/// be deleted must not keep a replica from learning who was signed out.
pub struct SessionsSweep {
    pub store: Arc<crate::sessions::PgSessionRevocations>,
    /// `None` when there are none.
    pub renewals: Option<Arc<dyn crate::renewal::RenewalStore>>,
    pub policies: Option<Arc<crate::session_policy::SessionPolicies>>,
    pub every: Duration,
}

impl Worker for SessionsSweep {
    fn name(&self) -> &'static str {
        "sessions.sweep"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.every)
    }
    fn run<'a>(&'a self, _ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            self.store
                .sweep()
                .await
                .map_err(|e| e.0.within("ended revocations could not be dropped"))?;
            if let Some(renewals) = self.renewals.clone() {
                let now = crate::runtime::now_secs();
                tokio::task::spawn_blocking(move || renewals.sweep(now))
                    .await
                    .map_err(|e| stopped("the renewal sweep stopped", e))?
                    .map_err(|e| e.within("idle renewals could not be dropped"))?;
            }
            if let Some(policies) = &self.policies {
                policies
                    .sweep(crate::runtime::now_secs())
                    .await
                    .map_err(|e| e.within("ended sessions could not be dropped"))?;
            }
            Ok(Progress::did(1))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_looks_at_each_whole_tick_and_sooner_when_a_schedule_is_due() {
        let at = Instant::now();
        let ms = Duration::from_millis;
        let rests = |millis, due, tick, took| {
            let look = Look { millis, at, due };
            look.rests(ms(tick), ms(20), at + ms(took)).as_millis()
        };
        assert_eq!(rests(10_300, None, 1000, 0), 700);
        assert_eq!(rests(10_300, Some(11), 1000, 120), 580, "less the pass");
        assert_eq!(rests(10_300, Some(11), 1000, 900), 20, "a second went by");
        assert_eq!(rests(10_000, Some(60), 5000, 0), 5000);
        assert_eq!(rests(10_000, Some(12), 5000, 0), 2000, "due sooner");
        assert_eq!(rests(12_000, Some(12), 5000, 0), 3000, "it was not claimed");
    }
}
