//! **Routines, switched on** (checklist 12a; board task `triggers`).
//!
//! The trigger loop has been built and tested since R3 and booted disabled,
//! because nothing supplied it listeners, clock routines or a body to run.
//! This module supplies all three from the program:
//!
//! - [`wiring`] turns the live program's `routine` declarations into the
//!   loop's values: a [`Listener`] per change routine, a [`ClockRoutine`]
//!   per scheduled one, and a [`RoutineRunner`] when there is any. A
//!   program that declares none gets the empty wiring, and every trigger
//!   worker stays `DISABLED` with the census line it always had.
//! - [`Tenants`] is the set a routine runs in: the space this process
//!   booted with and every tenant the registry holds active or paused. A
//!   schedule fires once for the deployment and enqueues one run per
//!   tenant; a change is drained from each tenant's own chain.
//! - [`RoutineRunner`] is the `RunHandler`: it runs the body through the
//!   write protocol in the run's tenant, as `routine:<name>@<version>`.
//! - **A triggered function** (`plan-backend-functions.md` increment 5) is
//!   wired and gated the same way: a listener or a schedule keyed by
//!   [`trigger_key`], the same deleted-tenant, undeclared and pause checks,
//!   then [`crate::functions::HostFunctions::run_triggered`] in place of a
//!   body, as `function:<name>@<version>`. An op it calls runs as a
//!   routine's body does ([`crate::woken::run_used_op`]), under the same [`RowBound`]. Its failure is the run's, so the
//!   engine's retries and dead letters are its own too.
//!
//! # A paused tenant's runs are skipped, and the skip is written down
//!
//! `tenant-pause` ask 5, ruled: *"Skip and record."* Audit 2026-10-05d
//! finding 4 put the gate here, at the handler seam, so a run claimed
//! before a pause and executed during it is caught too. A routine whose
//! `run` header says `nopause` runs anyway: the app developer's choice,
//! written where the routine is, default not run. A skip is a row in
//! `$routineskips` on the control database and a line in the log, and the
//! run is finished rather than retried, because waiting does not lift a
//! pause.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use ordo_commandlog::SpaceId as LogSpace;
use ordo_exec::triggers::{self, ClockRoutine, DrainFault, Listener, Run};
use ordo_exec::{sql_lit, Pool, PoolError};
use ordo_syntax::{RoutineDecl, RoutineTrigger};

use crate::set_aside::{answers, SetAside};
use crate::spaces::{SpaceRefusal, Spaces};
use crate::woken::{settle, woken_peers, RowBound, NOTHING_CHANGED};
use crate::worker::{BoxFut, RunHandler, Start, WorkerCtx, TRIGGER_REPEATS_REFUSED};

/// The skip record. One row per run that was not executed, keyed like the
/// run, so a redelivered run records once.
///
/// A row skipped because the peer's tenant refused the call is not a
/// skipped run, and it repeats every run. It is one entry per
/// (tenant, routine, peer), keyed `refused:<routine>:<peer>`, with the
/// `peer`, a `count` of the rows skipped so far, the latest `reason` (the
/// granter's sentence) and the latest `at`. **The bound:** such entries
/// cannot outnumber a tenant's declared routines times the peers they
/// read, whatever the number of runs, so no cap or retention setting is
/// needed. Run skips (`paused`, `undeclared`, `deleted`) stay one row per
/// run, as before.
pub const SKIPS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$routineskips\" ( \
  \"space\" text NOT NULL, \
  \"run_key\" text NOT NULL, \
  \"routine\" text NOT NULL, \
  \"reason\" text NOT NULL, \
  \"at\" bigint NOT NULL, \
  PRIMARY KEY (\"space\", \"run_key\") \
)";

/// Adds the peer and the count to a table made before them. Each is
/// idempotent, so a live table is upgraded in place at boot.
const SKIPS_UPGRADE: [&str; 2] = [
    "ALTER TABLE \"$routineskips\" ADD COLUMN IF NOT EXISTS \"peer\" text NOT NULL DEFAULT ''",
    "ALTER TABLE \"$routineskips\" ADD COLUMN IF NOT EXISTS \"count\" bigint NOT NULL DEFAULT 1",
];

/// Why a run was not executed.
pub const SKIP_PAUSED: &str = "paused";
/// The live version no longer declares the routine the run was for.
pub const SKIP_UNDECLARED: &str = "undeclared";
/// The reason recorded for a run whose tenant was deleted before it ran.
pub const SKIP_DELETED: &str = "deleted";

/// One recorded skip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skip {
    pub space: String,
    pub run_key: String,
    pub routine: String,
    pub reason: String,
    pub at: u64,
    /// The peer whose tenant refused; empty for a skipped run.
    pub peer: String,
    /// Rows skipped under this entry; 1 for a skipped run.
    pub count: u64,
}

pub async fn ensure_tables(pool: &Pool) -> Result<(), PoolError> {
    pool.rows(SKIPS_DDL).await?;
    for alter in SKIPS_UPGRADE {
        pool.rows(alter).await?;
    }
    Ok(())
}

/// Every recorded skip in `space`, oldest first.
pub async fn skips(pool: &Pool, space: &str) -> Result<Vec<Skip>, PoolError> {
    let rows = pool
        .rows(&format!(
            "SELECT \"space\", \"run_key\", \"routine\", \"reason\", \"at\", \"peer\", \"count\" \
             FROM \"$routineskips\" WHERE \"space\" = {} ORDER BY \"at\", \"run_key\"",
            sql_lit(space)
        ))
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let cell = |i: usize| r.get(i).cloned().flatten().unwrap_or_default();
            Skip {
                space: cell(0),
                run_key: cell(1),
                routine: cell(2),
                reason: cell(3),
                at: cell(4).parse().unwrap_or(0),
                peer: cell(5),
                count: cell(6).parse().unwrap_or(1),
            }
        })
        .collect())
}

async fn record_skip(
    pool: &Pool,
    run: &Run,
    routine: &str,
    reason: &str,
    at: u64,
) -> Result<(), PoolError> {
    pool.rows(&format!(
        "INSERT INTO \"$routineskips\" (\"space\", \"run_key\", \"routine\", \"reason\", \"at\") \
         VALUES ({}, {}, {}, {}, {at}) ON CONFLICT (\"space\", \"run_key\") DO NOTHING",
        sql_lit(&run.space.0),
        sql_lit(&run.run_key),
        sql_lit(routine),
        sql_lit(reason),
    ))
    .await
    .map(|_| ())
}

/// Rows skipped because the tenants they name at `peer` refused the call.
/// Folds into the one entry for this routine and peer: the count rises, and
/// the reason and time are the latest. Same table and same error as
/// [`record_skip`].
async fn record_refused(
    pool: &Pool,
    space: &str,
    routine: &str,
    peer: &str,
    rows: u64,
    reason: &str,
    at: u64,
) -> Result<(), PoolError> {
    pool.rows(&format!(
        "INSERT INTO \"$routineskips\" (\"space\", \"run_key\", \"routine\", \"reason\", \
         \"at\", \"peer\", \"count\") VALUES ({}, {}, {}, {}, {at}, {}, {rows}) \
         ON CONFLICT (\"space\", \"run_key\") DO UPDATE SET \
         \"count\" = \"$routineskips\".\"count\" + EXCLUDED.\"count\", \
         \"reason\" = EXCLUDED.\"reason\", \"at\" = EXCLUDED.\"at\"",
        sql_lit(space),
        sql_lit(&format!("refused:{routine}:{peer}")),
        sql_lit(routine),
        sql_lit(reason),
        sql_lit(peer),
    ))
    .await
    .map(|_| ())
}

/// The trigger surface a deployment registers.
///
/// Built from the program's `routine` declarations by
/// [`wiring`] (checklist 12a), or supplied by a test. A
/// program with no routines gets the empty wiring and every trigger worker
/// boots `DISABLED` with its reason.
#[derive(Default, Clone)]
pub struct TriggerWiring {
    pub listeners: Vec<ordo_exec::triggers::Listener>,
    pub clock: Vec<ordo_exec::triggers::ClockRoutine>,
    pub handler: Option<Arc<dyn RunHandler>>,
    /// The tenants the loop walks. `None` is the single space this process
    /// booted with, on the control database, which is what a test that
    /// supplies its own listeners gets.
    pub tenants: Option<Arc<Tenants>>,
}

// ── the tenants a routine runs in ────────────────────────────────────────

/// The spaces a routine runs in, read fresh on every pass so a tenant
/// created after boot is reached without a restart.
pub struct Tenants {
    pub spaces: Arc<Spaces>,
    /// `ORDO_SPACE`: the tenant this process booted with. Always included,
    /// because a single-tenant deployment has no registry row for it.
    pub boot: String,
    /// The program version whose routines this process serves.
    pub version: String,
    /// Spaces whose listener cursors this process has registered, with the
    /// version they were registered under. A tenant whose version changed
    /// since is registered again, which hands its cursors over
    /// ([`Tenants::register`]).
    registered: Mutex<HashMap<String, String>>,
    /// **Which routine keys each served version declares**
    /// (`plan-versions.md` §1.10): a listener is drained, and a schedule
    /// fires, only in the tenants whose version declares it. `None`: every
    /// listener and schedule is every tenant's, which is a wiring a test
    /// supplied by hand.
    declared: Option<Arc<Declared>>,
    /// When this value was made, in seconds: the fallback for when the
    /// version was activated, for a database with no registry.
    made_at: u64,
    /// When `version` was activated, read once.
    since: Mutex<Option<u64>>,
    /// The longest gap, in seconds, between two drain visits to a tenant
    /// whose chain has not moved. [`IDLE_MAX_ENV`].
    idle_max: u64,
    /// How the drain paces each tenant.
    pace: Mutex<HashMap<String, Pace>>,
    /// Per tenant, the cursors a routine left under an earlier trigger,
    /// waiting for the new cursor to pass them.
    stale: Mutex<HashMap<String, Vec<Stale>>>,
    /// The tenants the drain set aside.
    aside: Mutex<Arc<SetAside>>,
}

/// Version name to the listener and clock keys that version declares.
pub type Declared = HashMap<String, HashSet<String>>;

/// The setting for [`Tenants`]' idle ceiling: the longest gap, in seconds,
/// between two drain visits to a tenant whose chain has not moved.
pub const IDLE_MAX_ENV: &str = crate::settings_declared::TRIGGERS_IDLE_MAX.name;
/// Its default.
pub const DEFAULT_IDLE_MAX_SECS: u64 = crate::settings_declared::TRIGGERS_IDLE_MAX.default();

/// [`IDLE_MAX_ENV`], checked at boot.
pub fn idle_max_from_env() -> u64 {
    crate::settings_declared::TRIGGERS_IDLE_MAX.checked()
}

/// The op name on the record of a cursor the drain retired.
pub const RETIRE_OP: &str = "ordo.triggers.drain";

/// How the drain paces one tenant (audit 2026-10-08 finding 7).
///
/// A visit first reads the head of the tenant's chain, one indexed row.
/// When every listener had caught up at the last visit and the head is the
/// same, nothing is drained and the gap to the next visit doubles, up to
/// the ceiling. When the head has moved, the listeners are drained and the
/// tenant is visited every second again.
#[derive(Debug, Clone, Default)]
struct Pace {
    head: Option<ordo_commandlog::ChainHash>,
    caught_up: bool,
    interval: u64,
    next_at: u64,
    /// The listeners that wait at an entry a newer Ordo wrote, with why.
    /// Kept between visits: the tenant is not visited while its head stays.
    waiting: Vec<String>,
}

/// A routine's cursor under its previous trigger, and the listener that now
/// serves the routine.
#[derive(Debug, Clone)]
struct Stale {
    old: String,
    new: String,
    actor: String,
}

/// What one drain pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DrainPass {
    /// The tenants visited, in order. A tenant whose next visit is not due
    /// is left out.
    pub visited: Vec<String>,
    /// Log entries read.
    pub units: u64,
    /// A listener stopped at the limit, with more to read.
    pub more: bool,
    /// `(tenant, cursor)` for each cursor retired.
    pub retired: Vec<(String, String)>,
    /// Every listener that waits at an entry a newer Ordo wrote, in every
    /// tenant served, visited on this pass or not.
    pub waiting: Vec<String>,
    /// Paused tenants, not visited: their cursors hold where they are
    /// (`plan-tenant-pause.md` §5).
    pub held: Vec<String>,
}

/// One tenant a routine runs in, with when it was created. `None` is the
/// boot space with no registry row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tenant {
    pub id: String,
    pub created_at: Option<u64>,
}

/// Where a cursor first registered by the drain starts (audit 2026-10-08
/// finding 8). At the head, so a tenant that was unreachable at boot does
/// not replay its history. At 0 only for a tenant created after the version
/// was activated, since all of its chain was written while the routine
/// existed. The boot space with no registry row starts at the head.
pub fn drain_starts_at_head(created_at: Option<u64>, activated_at: u64) -> bool {
    match created_at {
        None => true,
        Some(created) => created <= activated_at,
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Tenants {
    pub fn new(spaces: Arc<Spaces>, boot: String, version: String) -> Tenants {
        Tenants {
            spaces,
            boot,
            version,
            registered: Mutex::new(HashMap::new()),
            declared: None,
            made_at: now_secs(),
            since: Mutex::new(None),
            idle_max: DEFAULT_IDLE_MAX_SECS,
            pace: Mutex::new(HashMap::new()),
            stale: Mutex::new(HashMap::new()),
            aside: Mutex::new(Arc::new(SetAside::new("triggers.drain"))),
        }
    }

    /// Drain and fire per tenant version: each tenant gets only the
    /// listeners and schedules its own version declares.
    pub fn with_declared(mut self, declared: Declared) -> Tenants {
        self.declared = Some(Arc::new(declared));
        self
    }

    /// The version `space` is served, as this node holds its pin. `None`
    /// when this value checks no versions.
    fn version_of(&self, space: &str) -> Option<String> {
        use ordo_api::OpRegistry;
        self.declared.as_ref()?;
        self.spaces.deployment().version_in(space)
    }

    /// Is `space` served a version this node has loaded and wired? Always
    /// yes with no declared map.
    fn wired(&self, space: &str) -> bool {
        let Some(declared) = &self.declared else {
            return true;
        };
        self.version_of(space)
            .is_some_and(|v| declared.contains_key(&v))
    }

    /// Does `space`'s version declare the routine `key`? Always yes with no
    /// declared map. No for a tenant pinned to a version this node has not
    /// loaded: nothing of it runs here until it loads.
    pub fn declares(&self, space: &str, key: &str) -> bool {
        let Some(declared) = &self.declared else {
            return true;
        };
        self.version_of(space)
            .and_then(|v| declared.get(&v))
            .is_some_and(|keys| keys.contains(key))
    }

    /// The listeners `space`'s version declares, out of `all`.
    pub fn listeners_for(&self, space: &str, all: &[Listener]) -> Vec<Listener> {
        all.iter()
            .filter(|l| self.declares(space, &l.key()))
            .cloned()
            .collect()
    }

    /// Take over what `prev` knew of each tenant: the version its cursors
    /// were registered under, its pace, and its stale cursors.
    pub fn adopt(&self, prev: &Tenants) {
        let registered = prev
            .registered
            .lock()
            .expect("registered set is not poisoned")
            .clone();
        *self
            .registered
            .lock()
            .expect("registered set is not poisoned") = registered;
        let mut pace = prev.pace.lock().expect("pace is not poisoned").clone();
        // Which listeners wait is found again for this version's own.
        for p in pace.values_mut().filter(|p| !p.waiting.is_empty()) {
            p.caught_up = false;
        }
        *self.pace.lock().expect("pace is not poisoned") = pace;
        let stale = prev.stale.lock().expect("stale is not poisoned").clone();
        *self.stale.lock().expect("stale is not poisoned") = stale;
        *self.aside.lock().expect("aside is not poisoned") = prev.aside();
    }

    /// The tenants the drain set aside because their own work fails.
    pub fn aside(&self) -> Arc<SetAside> {
        self.aside.lock().expect("aside is not poisoned").clone()
    }

    /// Set the idle ceiling, in seconds. Zero is taken as 1.
    pub fn with_idle_max(mut self, secs: u64) -> Tenants {
        self.idle_max = secs.max(1);
        self
    }

    /// One drain pass over every tenant whose visit is due (audit
    /// 2026-10-08 finding 7).
    ///
    /// Each due tenant is registered on first reach, its head is read, and
    /// its listeners are drained only when the head moved or a listener had
    /// not caught up. When `live_version` is the version this value serves,
    /// a routine's cursor under an earlier trigger is retired once the
    /// routine's new cursor has passed it. A replica still on the earlier
    /// version retires nothing, because its listeners are the old ones.
    ///
    /// A tenant whose own work fails is set aside ([`Tenants::aside`]) and
    /// the pass goes on. The pass fails for a fault of the deployment's
    /// database, after the tenants it did not touch, or when no tenant can be
    /// drained.
    pub async fn drain_pass(
        &self,
        control: &Pool,
        listeners: &[Listener],
        live_version: &str,
        limit: usize,
        now: u64,
    ) -> Result<DrainPass, PoolError> {
        let mut pass = DrainPass::default();
        let tenants = self.list_created(control).await?;
        let aside = self.aside();
        aside.keep(tenants.iter().map(|t| t.id.as_str()));
        let mut last = None;
        let mut fault = None;
        for tenant in &tenants {
            let space = &tenant.id;
            // A paused tenant is not drained: its listeners hold their
            // position, and nothing is accumulated that the runner would
            // then have to skip. The first pass after the resume reads on
            // from where each cursor stopped (`plan-tenant-pause.md` §5).
            if self.spaces.paused_record(space).is_some() {
                pass.held.push(space.clone());
                continue;
            }
            if !self.due(space, now) || aside.rests(space, now) {
                continue;
            }
            pass.visited.push(space.clone());
            // Each tenant's chain is in its own database; the batches and
            // runs are on the control database, where they are claimed.
            // One unreachable tenant does not stop the rest.
            let pool = match self.spaces.pool_of(space).await {
                Ok(p) => p,
                Err(e) => {
                    aside.unreached(space, e.to_string(), now);
                    continue;
                }
            };
            let retire = live_version == self.version;
            let drained = self
                .drain_tenant(
                    control, &pool, tenant, listeners, retire, limit, now, &mut pass,
                )
                .await;
            match drained {
                Ok(()) => aside.works(space),
                Err(failed) => {
                    let (at, e) = match failed {
                        DrainFault::Log(e) => (&pool, e),
                        DrainFault::Runs(e) => (control, e),
                    };
                    last = Some(e.clone());
                    if let Err(e) = aside.take(control, at, space, e, now).await {
                        if !answers(control).await {
                            return Err(e);
                        }
                        fault.get_or_insert(e);
                    }
                }
            }
        }
        if let Some(e) = fault {
            return Err(e);
        }
        let served = tenants.iter().map(|t| t.id.as_str());
        let served = served.filter(|s| !pass.held.iter().any(|h| h == s));
        if let (true, Some(e)) = (aside.holds_all(served), last) {
            return Err(e);
        }
        let pace = self.pace.lock().expect("pace is not poisoned");
        pass.waiting = tenants
            .iter()
            .filter_map(|t| pace.get(&t.id))
            .flat_map(|p| p.waiting.iter().cloned())
            .collect();
        drop(pace);
        Ok(pass)
    }

    /// One visit of [`Tenants::drain_pass`]. An error says which database it
    /// came from.
    #[allow(clippy::too_many_arguments)]
    async fn drain_tenant(
        &self,
        control: &Pool,
        pool: &Pool,
        tenant: &Tenant,
        listeners: &[Listener],
        retire: bool,
        limit: usize,
        now: u64,
        pass: &mut DrainPass,
    ) -> Result<(), DrainFault> {
        use DrainFault::Log;
        let space = &tenant.id;
        // Only the listeners the tenant's own version declares (§1.10). A
        // tenant whose version is not loaded here keeps its cursors where
        // they are until it is.
        if !self.wired(space) {
            return Ok(());
        }
        let listeners = &self.listeners_for(space, listeners)[..];
        self.register_on_reach(control, pool, tenant, listeners, now)
            .await
            .map_err(Log)?;
        let id = LogSpace(space.clone());
        let store =
            ordo_exec::commandlog::PgStore::new(pool.clone(), tokio::runtime::Handle::current());
        let head = store.try_head(&id).await.map_err(Log)?;
        if self.unmoved(space, head) {
            self.back_off(space, now);
            return Ok(());
        }
        let mut more = false;
        let mut waiting = Vec::new();
        for l in listeners {
            let drained =
                triggers::drain_listener_to(pool, &store, control, &id, l, limit, now).await;
            let read = match drained {
                Ok(read) => read,
                // This listener waits at an entry a newer Ordo wrote. The
                // other listeners and tenants go on.
                Err(Log(e @ PoolError::NewerForm(_))) => {
                    waiting.push(format!("{space}: listener `{}`: {e}", l.key()));
                    continue;
                }
                Err(e) => return Err(e),
            };
            pass.units += read as u64;
            more |= read == limit;
        }
        pass.more |= more;
        if retire {
            for old in self.retire_caught_up(pool, &id, now).await.map_err(Log)? {
                pass.retired.push((space.clone(), old));
            }
        }
        self.moved(space, head, !more, waiting, now);
        Ok(())
    }

    fn due(&self, space: &str, now: u64) -> bool {
        self.pace
            .lock()
            .expect("pace is not poisoned")
            .get(space)
            .is_none_or(|p| p.next_at <= now)
    }

    fn unmoved(&self, space: &str, head: Option<ordo_commandlog::ChainHash>) -> bool {
        self.pace
            .lock()
            .expect("pace is not poisoned")
            .get(space)
            .is_some_and(|p| p.caught_up && p.head == head)
    }

    fn back_off(&self, space: &str, now: u64) {
        let mut all = self.pace.lock().expect("pace is not poisoned");
        let p = all.entry(space.to_string()).or_default();
        p.interval = (p.interval.max(1) * 2).min(self.idle_max);
        p.next_at = now + p.interval;
    }

    fn moved(
        &self,
        space: &str,
        head: Option<ordo_commandlog::ChainHash>,
        caught_up: bool,
        waiting: Vec<String>,
        now: u64,
    ) {
        let mut all = self.pace.lock().expect("pace is not poisoned");
        let p = all.entry(space.to_string()).or_default();
        p.head = head;
        p.caught_up = caught_up;
        p.waiting = waiting;
        p.interval = 1;
        // A listener with more to read is visited again on the next pass,
        // which the supervisor runs at once.
        p.next_at = if caught_up { now + 1 } else { now };
    }

    /// Retire each of `space`'s stale cursors that the routine's new cursor
    /// has reached, through the one deregister path, and return their names.
    /// A stale cursor ahead of the new one stays: the events between them
    /// have not been handed to the new cursor yet.
    async fn retire_caught_up(
        &self,
        pool: &Pool,
        id: &LogSpace,
        now: u64,
    ) -> Result<Vec<String>, PoolError> {
        let pending = self
            .stale
            .lock()
            .expect("stale is not poisoned")
            .get(&id.0)
            .cloned()
            .unwrap_or_default();
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        let held = ordo_exec::prune::consumers(pool, id).await?;
        let at = |name: &str| held.iter().find(|c| c.name == name).map(|c| c.position);
        let mut keep = Vec::new();
        let mut retired = Vec::new();
        for s in pending {
            match (at(&s.old), at(&s.new)) {
                (None, _) => {}
                (Some(old), Some(new)) if new >= old => {
                    triggers::retire_listener(pool, id, &s.old, &s.actor, RETIRE_OP, false, now)
                        .await
                        .map_err(PoolError::db)?;
                    retired.push(s.old);
                }
                _ => keep.push(s),
            }
        }
        self.stale
            .lock()
            .expect("stale is not poisoned")
            .insert(id.0.clone(), keep);
        Ok(retired)
    }

    /// The boot space, then every registry tenant that is `active` or
    /// `paused`, never the system space. A paused tenant is listed: its
    /// runs reach the handler, which skips and records them.
    ///
    /// An error is the registry's: a caller that took it for "no other
    /// tenant" would leave them all out and say nothing.
    pub async fn list(&self, control: &Pool) -> Result<Vec<String>, PoolError> {
        let all = self.list_created(control).await?;
        Ok(all.into_iter().map(|t| t.id).collect())
    }

    /// [`Tenants::list`], with each tenant's creation time.
    pub async fn list_created(&self, control: &Pool) -> Result<Vec<Tenant>, PoolError> {
        let mut out = vec![Tenant {
            id: self.boot.clone(),
            created_at: None,
        }];
        // No registry table is a deployment that has created no tenant
        // through the platform, which is the single-tenant case.
        let all = match crate::tenants::all(control).await {
            Err(e) if e.is_missing_table() => Vec::new(),
            all => all?,
        };
        for t in all {
            if !matches!(
                t.state,
                crate::tenants::State::Active | crate::tenants::State::Paused
            ) {
                continue;
            }
            match out.iter_mut().find(|o| o.id == t.id) {
                Some(o) => o.created_at = Some(t.created_at),
                None => out.push(Tenant {
                    id: t.id,
                    created_at: Some(t.created_at),
                }),
            }
        }
        out.retain(|s| s.id != crate::provision::SYSTEM_SPACE);
        // A deleted tenant runs nothing (PR 59 finding). Its registry row
        // outlives the erasure; its keys do not, and every replica forgets
        // them when the deletion is announced.
        let keys = self.spaces.deployment().current().exec.keys.clone();
        out.retain(|s| !crate::custody_gone(keys.as_ref(), &s.id));
        Ok(out)
    }

    /// When the served version was activated, in seconds. Read from the
    /// registry once; with no registry row, the time this value was made.
    pub async fn activated_at(&self, control: &Pool) -> u64 {
        if let Some(at) = *self.since.lock().expect("since is not poisoned") {
            return at;
        }
        let at = match crate::versions::Versions::on(control)
            .activated_at(&self.version)
            .await
        {
            Ok(Some(at)) => at,
            _ => self.made_at,
        };
        *self.since.lock().expect("since is not poisoned") = Some(at);
        at
    }

    /// Has this process registered `space`'s cursors, under the version it
    /// is served now?
    pub fn is_registered(&self, space: &str) -> bool {
        let held = self
            .registered
            .lock()
            .expect("registered set is not poisoned")
            .get(space)
            .cloned();
        match held {
            None => false,
            Some(v) => self.version_of(space).is_none_or(|now| now == v),
        }
    }

    /// The version `space`'s cursors were registered under, when this
    /// process registered them under one the tenant is no longer served.
    fn moved_from(&self, space: &str) -> Option<String> {
        let held = self
            .registered
            .lock()
            .expect("registered set is not poisoned")
            .get(space)
            .cloned()?;
        let now = self.version_of(space)?;
        (now != held).then_some(held)
    }

    /// Register `space`'s cursors on the drain's first reach of it, where
    /// [`drain_starts_at_head`] says (audit 2026-10-08 finding 8). Boot
    /// registers every tenant it reaches at the head; a tenant first
    /// reached here may be one that was unreachable at boot, with history
    /// the routine must not replay.
    pub async fn register_on_reach(
        &self,
        control: &Pool,
        pool: &Pool,
        tenant: &Tenant,
        listeners: &[Listener],
        now: u64,
    ) -> Result<(), PoolError> {
        if self.is_registered(&tenant.id) {
            return Ok(());
        }
        // A tenant whose version changed under this process: a routine the
        // new version adds reacts from the switch on, never to the past.
        let since = self.activated_at(control).await;
        let at_head =
            self.moved_from(&tenant.id).is_some() || drain_starts_at_head(tenant.created_at, since);
        self.register(pool, &tenant.id, listeners, at_head, now)
            .await
    }

    /// Register `listeners`' cursors in `space`'s database, once per
    /// process. `at_head` places a new cursor at the end of the chain, so a
    /// routine deployed into a tenant with history reacts to changes from
    /// now on rather than replaying the past. Without it the cursor starts
    /// at 0, which is right only for a tenant created after the version was
    /// activated ([`drain_starts_at_head`]).
    pub async fn register(
        &self,
        pool: &Pool,
        space: &str,
        listeners: &[Listener],
        at_head: bool,
        now: u64,
    ) -> Result<(), PoolError> {
        if self.is_registered(space) {
            return Ok(());
        }
        let moved_from = self.moved_from(space);
        ordo_exec::prune::ensure_tables(pool).await?;
        let id = LogSpace(space.to_string());
        let position = if at_head {
            ordo_exec::commandlog::PgStore::new(pool.clone(), tokio::runtime::Handle::current())
                .try_end(&id)
                .await?
        } else {
            0
        };
        // A routine whose trigger changed has a cursor under its earlier
        // key, `<routine>:<old pattern>`. The new cursor starts no later
        // than the old one, so the events the old one had not read are
        // handed to the new one, and the old one is retired once the new
        // one passes it (audit 2026-10-08 finding 7).
        let held = ordo_exec::prune::consumers(pool, &id).await?;
        let mut stale = Vec::new();
        for l in listeners {
            let key = l.key();
            let prefix = format!("{}:", l.routine);
            let olds: Vec<&ordo_exec::prune::Consumer> = held
                .iter()
                .filter(|c| {
                    c.kind == ordo_exec::prune::ConsumerKind::Listener
                        && c.name.starts_with(&prefix)
                        && c.name != key
                })
                .collect();
            let start = olds
                .iter()
                .map(|c| c.position)
                .min()
                .map_or(position, |p| p.min(position));
            triggers::register_listener(pool, &id, l, start, now).await?;
            for c in olds {
                stale.push(Stale {
                    old: c.name.clone(),
                    new: key.clone(),
                    actor: format!("routine:{}@{}", l.routine, l.version),
                });
            }
        }
        // **The hand-over at a pin switch** (§1.10). A routine both
        // versions declare keeps its cursor: the key carries no version, so
        // the new version's listener reads on from where the old one
        // stopped, and a changed trigger is handed over as above. A routine
        // the new version does not declare is no longer drained in this
        // tenant, so its cursor is retired rather than left holding the
        // log against pruning. Only on a switch this process saw: after a
        // restart nothing is retired, because the pins may not be read yet.
        if let Some(was) = &moved_from {
            let kept: HashSet<&str> = listeners.iter().map(|l| l.routine.as_str()).collect();
            for c in &held {
                if c.kind != ordo_exec::prune::ConsumerKind::Listener {
                    continue;
                }
                let routine = c.name.split(':').next().unwrap_or_default();
                if kept.contains(routine) {
                    continue;
                }
                triggers::retire_listener(
                    pool,
                    &id,
                    &c.name,
                    &format!("routine:{routine}@{was}"),
                    RETIRE_OP,
                    false,
                    now,
                )
                .await
                .map_err(PoolError::db)?;
                eprintln!(
                    "routines: retired listener cursor `{}` in {space}: its version moved from \
                     {was} to one that does not declare `{routine}`",
                    c.name
                );
            }
        }
        if !stale.is_empty() {
            self.stale
                .lock()
                .expect("stale is not poisoned")
                .insert(space.to_string(), stale);
        }
        let version = self.version_of(space).unwrap_or_default();
        self.registered
            .lock()
            .expect("registered set is not poisoned")
            .insert(space.to_string(), version);
        Ok(())
    }
}

// ── from the program to the loop ─────────────────────────────────────────

/// The listener key and the clock key a routine's runs carry, so the
/// handler can find the routine a run is for.
pub fn run_keys(r: &RoutineDecl, domain: &str, version: &str) -> String {
    trigger_key(&r.name.name, &r.trigger, domain, version)
}

/// The key the runs of whatever `trigger` wakes carry: a routine, or a
/// triggered function (increment 5). Names are unique across both
/// (`invalid_function`), so one key finds one of them.
pub fn trigger_key(name: &str, trigger: &RoutineTrigger, domain: &str, version: &str) -> String {
    match trigger {
        RoutineTrigger::Clock(schedule) => ClockRoutine {
            routine: name.to_string(),
            version: version.to_string(),
            schedule: *schedule,
        }
        .key(),
        RoutineTrigger::Change { pattern, modifiers } => Listener {
            domain: domain.to_string(),
            pattern: pattern.clone(),
            routine: name.to_string(),
            version: version.to_string(),
            modifiers: *modifiers,
        }
        .key(),
    }
}

/// Everything a trigger wakes in `schema`, by name: its routines, then its
/// triggered functions (increment 5).
fn triggered(schema: &ordo_schema::Schema) -> impl Iterator<Item = (&str, &RoutineTrigger)> {
    schema
        .routines
        .iter()
        .map(|r| (r.name.name.as_str(), &r.trigger))
        .chain(
            schema
                .functions
                .iter()
                .filter_map(|f| f.trigger.as_ref().map(|(t, _)| (f.name.name.as_str(), t))),
        )
}

/// The function runner a triggered function's run goes to. Set once the
/// runtime has built it, after the trigger wiring: a run taken before then
/// fails and is retried.
pub type FunctionSlot = Arc<std::sync::OnceLock<Arc<crate::functions::HostFunctions>>>;

/// The cursor names of the listeners `schema` declares: its routines' and
/// its triggered functions'. One missing here reads as orphaned, and
/// `std.deployment.retireListener` would retire it unforced.
pub fn listener_keys(schema: &ordo_schema::Schema, version: &str) -> HashSet<String> {
    let domain = schema.domain.as_deref().unwrap_or_default();
    triggered(schema)
        .filter(|(_, trigger)| matches!(trigger, RoutineTrigger::Change { .. }))
        .map(|(name, trigger)| trigger_key(name, trigger, domain, version))
        .collect()
}

/// The trigger wiring the live program declares.
///
/// Empty for a program with no routines, so the census keeps saying the
/// trigger workers are off and why.
pub fn wiring(
    schema: &ordo_schema::Schema,
    version: &str,
    spaces: Arc<Spaces>,
    boot: &str,
    mail: bool,
    functions: &FunctionSlot,
) -> TriggerWiring {
    wiring_served(&[(version, schema)], spaces, boot, mail, functions)
}

/// **The union over served versions** (`plan-versions.md` §1.10): every
/// listener and schedule some served version declares, the active version
/// first. A routine two versions declare is one listener and one schedule;
/// where their schedules differ, the first version's is the one the clock
/// keeps (the key carries no version). Each tenant is then drained and
/// fired only what its own version declares ([`Tenants::declares`]), and
/// each run executes under its tenant's version.
pub fn wiring_served(
    versions: &[(&str, &ordo_schema::Schema)],
    spaces: Arc<Spaces>,
    boot: &str,
    mail: bool,
    functions: &FunctionSlot,
) -> TriggerWiring {
    if versions.iter().all(|(_, s)| triggered(s).next().is_none()) {
        return TriggerWiring::default();
    }
    let mut listeners: Vec<Listener> = Vec::new();
    let mut clock: Vec<ClockRoutine> = Vec::new();
    let mut declared = Declared::new();
    for (version, schema) in versions {
        let domain = schema.domain.clone().unwrap_or_default();
        let keys = declared.entry(version.to_string()).or_default();
        for (name, trigger) in triggered(schema) {
            match trigger {
                RoutineTrigger::Clock(schedule) => {
                    let c = ClockRoutine {
                        routine: name.to_string(),
                        version: version.to_string(),
                        schedule: *schedule,
                    };
                    keys.insert(c.key());
                    if !clock.iter().any(|h| h.key() == c.key()) {
                        clock.push(c);
                    }
                }
                RoutineTrigger::Change { pattern, modifiers } => {
                    let l = Listener {
                        domain: domain.clone(),
                        pattern: pattern.clone(),
                        routine: name.to_string(),
                        version: version.to_string(),
                        modifiers: *modifiers,
                    };
                    keys.insert(l.key());
                    if !listeners.iter().any(|h| h.key() == l.key()) {
                        listeners.push(l);
                    }
                }
            }
        }
    }
    let active = versions[0].0;
    let tenants = Arc::new(
        Tenants::new(spaces.clone(), boot.to_string(), active.to_string())
            .with_idle_max(idle_max_from_env())
            .with_declared(declared),
    );
    TriggerWiring {
        listeners,
        clock,
        handler: Some(Arc::new(RoutineRunner {
            spaces,
            each_max: crate::settings_declared::ROUTINE_EACH_MAX_ROWS.checked() as usize,
            mail,
            functions: functions.clone(),
        })),
        tenants: Some(tenants),
    }
}

/// The routines this node runs **now**, switched with the program.
///
/// The `triggers.*` workers read it on every pass. When the door swaps to
/// a new version, [`LiveRoutines::switch`] builds that version's wiring and
/// puts it in place, so a routine added, retimed or removed by `ordo apply`
/// takes effect with no restart (notes v2 gap 26, 2026-10-22). Listener
/// cursors are registered as each tenant is next reached
/// ([`Tenants::register_on_reach`]), the way a tenant created after boot
/// gets them.
///
/// A wiring a test set by hand ([`crate::runtime::Runtime::with_triggers`])
/// does not follow the program: the switch leaves it alone.
pub struct LiveRoutines {
    current: std::sync::RwLock<Arc<TriggerWiring>>,
    follows_program: bool,
    spaces: Arc<Spaces>,
    boot: String,
    mail: bool,
    /// Where each wiring's triggered functions run.
    functions: FunctionSlot,
}

impl LiveRoutines {
    /// Routines that follow the program, starting from `boot_wiring`.
    pub fn following(
        boot_wiring: TriggerWiring,
        spaces: Arc<Spaces>,
        boot: String,
        mail: bool,
        functions: FunctionSlot,
    ) -> LiveRoutines {
        LiveRoutines {
            current: std::sync::RwLock::new(Arc::new(boot_wiring)),
            follows_program: true,
            spaces,
            boot,
            mail,
            functions,
        }
    }

    /// A fixed wiring that no swap changes.
    pub fn fixed(wiring: TriggerWiring, spaces: Arc<Spaces>) -> LiveRoutines {
        LiveRoutines {
            current: std::sync::RwLock::new(Arc::new(wiring)),
            follows_program: false,
            spaces,
            boot: String::new(),
            mail: false,
            functions: FunctionSlot::default(),
        }
    }

    pub fn follows_program(&self) -> bool {
        self.follows_program
    }

    /// Whether `space` is held paused on this replica: the one pause
    /// register the workers read (`plan-tenant-pause.md` §5).
    pub fn paused(&self, space: &str) -> bool {
        self.spaces.paused_record(space).is_some()
    }

    /// Every tenant held paused on this replica, by id.
    pub fn paused_spaces(&self) -> Vec<String> {
        self.spaces.paused_spaces()
    }

    /// Whether `space` is served through `pool`'s own connections, and not
    /// by a database of its own. A tenant that cannot be asked about is not.
    pub async fn shares(&self, pool: &Pool, space: &str) -> bool {
        match self.spaces.pool_of(space).await {
            Ok(own) => own.same_connections(pool),
            Err(_) => false,
        }
    }

    /// The wiring in force now.
    pub fn current(&self) -> Arc<TriggerWiring> {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Put `version`'s routines in place. Its clock schedules are written
    /// before the workers see them, so the clock never reads a routine with
    /// no schedule. Returns the line the log prints.
    pub async fn switch(
        &self,
        control: &Pool,
        schema: &ordo_schema::Schema,
        version: &str,
    ) -> Result<String, PoolError> {
        if !self.follows_program {
            return Ok("routines: fixed by the embedding; not switched".into());
        }
        let next = wiring(
            schema,
            version,
            self.spaces.clone(),
            &self.boot,
            self.mail,
            &self.functions,
        );
        self.put(control, next).await?;
        Ok(format!(
            "routines: {} (version {version})",
            describe(schema)
        ))
    }

    /// **Every served version's routines** (§1.10), the union, put in
    /// place when the versions this node serves change: at an active swap
    /// and when a pin loads or drops a version beside it.
    pub async fn switch_served(
        &self,
        control: &Pool,
        deployment: &crate::deploy::Deployment,
    ) -> Result<String, PoolError> {
        if !self.follows_program {
            return Ok("routines: fixed by the embedding; not switched".into());
        }
        let active = deployment.current();
        let others = deployment.others();
        let mut all: Vec<(&str, &ordo_schema::Schema)> =
            vec![(active.version.as_str(), &active.fixture.schema)];
        for l in &others {
            all.push((l.version.as_str(), &l.fixture.schema));
        }
        let next = wiring_served(
            &all,
            self.spaces.clone(),
            &self.boot,
            self.mail,
            &self.functions,
        );
        let lines: Vec<String> = all
            .iter()
            .map(|(v, s)| format!("{} (version {v})", describe(s)))
            .collect();
        self.put(control, next).await?;
        Ok(format!("routines: {}", lines.join("; ")))
    }

    async fn put(&self, control: &Pool, next: TriggerWiring) -> Result<(), PoolError> {
        if next.handler.is_some() {
            ensure_tables(control).await?;
        }
        if !next.clock.is_empty() {
            triggers::register_clock(control, &next.clock, now_secs()).await?;
        }
        // What the drain knows of each tenant carries over: which version
        // its cursors were registered under (so a tenant whose version
        // changed is handed over, §1.10), its pace, and its stale cursors.
        if let (Some(prev), Some(new)) = (&self.current().tenants, &next.tenants) {
            new.adopt(prev);
        }
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(next);
        Ok(())
    }
}

/// One line for the startup log and a switch: the routines, then the
/// triggered functions the same engine wakes.
pub fn describe(schema: &ordo_schema::Schema) -> String {
    let functions = schema.functions.iter().filter_map(|f| {
        let (trigger, _) = f.trigger.as_ref()?;
        let mut notes = vec![trigger.render()];
        if !f.uses.is_empty() {
            let ops: Vec<&str> = f.uses.iter().map(|u| u.name.as_str()).collect();
            notes.push(format!("uses {}", ops.join(" ")));
            if ordo_schema::function::bounded(f) {
                notes.push("bounded to the changed rows".into());
            }
        }
        if f.unguarded {
            notes.push("unguarded".into());
        }
        if f.nopause {
            notes.push("runs while paused".into());
        }
        Some(format!("function {} ({})", f.name.name, notes.join(", ")))
    });
    let each: Vec<String> = schema
        .routines
        .iter()
        .map(describe_one)
        .chain(functions)
        .collect();
    if each.is_empty() {
        return "none declared".into();
    }
    format!("{} declared: {}", each.len(), each.join("; "))
}

/// `sweep (every 15m)`, `stamp (when notes.tasks.created, bounded)`,
/// `expire (every day 08:00Z, each row of leases, at most 500 a run)`.
pub fn describe_one(r: &RoutineDecl) -> String {
    let mut notes: Vec<String> = Vec::new();
    match &r.trigger {
        RoutineTrigger::Change { .. } if !r.flags.unguarded => {
            notes.push(r.trigger.render());
            notes.push("bounded to the changed rows".into());
        }
        t => notes.push(t.render()),
    }
    if let Some(pl) = &r.each {
        let sources: Vec<&str> = pl.sources.iter().map(|s| s.name.name.as_str()).collect();
        notes.push(format!(
            "each row of {}, at most {} a run",
            sources.join(" "),
            crate::settings_declared::ROUTINE_EACH_MAX_ROWS.checked() as usize
        ));
    }
    if r.flags.unguarded {
        notes.push("unguarded".into());
    }
    if r.flags.nopause {
        notes.push("runs while paused".into());
    }
    if let Some(n) = &r.notify {
        notes.push(format!("emails the holders of `{}`", n.level.name));
    }
    format!("{} ({})", r.name.name, notes.join(", "))
}

// ── telling people: `notify` ─────────────────────────────────────────────

// The notice's kind and its composer live in a leaf, so the mail wiring
// registers them without naming this file.
mod notice;
pub use notice::{RoutineNotice, NOTICE_FOOTER, NOTICE_KIND};

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn id_list(ids: &[String]) -> String {
    ids.iter()
        .map(|i| sql_lit(i))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The principals who hold `level` on the rows of `entity` with these ids.
///
/// Each row is followed to the row its acl lives on, then to the access
/// rows that name an active member with that level. It reads inside the
/// run's own transaction, so it sees what the run wrote.
fn holders(
    db: &dyn ordo_write::write::WriteDb,
    schema: &ordo_schema::Schema,
    entity: &str,
    ids: &[String],
    level: &str,
) -> Result<Vec<String>, ordo_write::write::WriteFail> {
    let Some(home) = ordo_schema::routine::acl_home(schema, entity) else {
        return Ok(Vec::new());
    };
    let mut ids: Vec<String> = ids.to_vec();
    let mut at = entity.to_string();
    for field in &home.path {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = db.rows(&format!(
            "SELECT DISTINCT {} FROM {} WHERE \"id\" IN ({})",
            quoted(field),
            quoted(&at),
            id_list(&ids)
        ))?;
        ids = rows
            .into_iter()
            .filter_map(|r| r.into_iter().next().flatten())
            .collect();
        at = schema
            .entity(&at)
            .and_then(|e| e.field(field))
            .and_then(|f| match &f.ty {
                ordo_schema::FieldTy::Ref { target, .. } => Some(target.clone()),
                _ => None,
            })
            .ok_or_else(|| format!("`{at}.{field}` is not a ref"))?;
    }
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = db.rows(&format!(
        "SELECT DISTINCT m.\"principal\" FROM {} a JOIN \"members\" m ON m.\"id\" = a.\"member\" \
         WHERE a.{} IN ({}) AND a.\"level\" = {} AND m.\"status\" = 'active'",
        quoted(&home.link),
        quoted(&home.back),
        id_list(&ids),
        sql_lit(level)
    ))?;
    Ok(rows
        .into_iter()
        .filter_map(|r| r.into_iter().next().flatten())
        .collect())
}

/// Queue one notice for each principal Ordo knows a verified address of.
///
/// The address is the one the person added and confirmed
/// ([`crate::contact_email`]), else the email sign-in linked first. A
/// principal with neither, or whose account was deleted, is told in the app
/// only. Answers how many were queued.
pub async fn queue_notices(
    control: &Pool,
    principals: &[String],
    text: &str,
    now: u64,
) -> Result<usize, String> {
    if principals.is_empty() {
        return Ok(0);
    }
    let ids = id_list(principals);
    let rows = control
        .rows(&format!(
            "SELECT DISTINCT ON (x.\"principal\") 'email:' || x.\"address\" FROM ( \
               SELECT c.\"principal\", c.\"address\", 0 AS \"k\", 0::bigint AS \"t\" \
               FROM \"$contactemail\" c WHERE c.\"principal\" IN ({ids}) \
               UNION ALL \
               SELECT a.\"principal\", substr(a.\"authenticator\", 7), 1, a.\"linked_at\" \
               FROM \"$authenticator\" a WHERE a.\"principal\" IN ({ids}) \
                 AND a.\"authenticator\" LIKE 'email:%' AND a.\"retired_case\" = '' \
             ) x JOIN \"$principal\" p ON p.\"id\" = x.\"principal\" \
             WHERE p.\"deleted_at\" = 0 \
             ORDER BY x.\"principal\", x.\"k\", x.\"t\""
        ))
        .await
        .map_err(|e| format!("reading who has a verified address: {e}"))?;
    let mut queued = 0;
    for row in rows {
        let Some(Some(auth)) = row.into_iter().next() else {
            continue;
        };
        let Some(address) = auth.strip_prefix("email:") else {
            continue;
        };
        let Ok(to) = crate::mail::MailAddress::parse(address) else {
            continue;
        };
        let job = crate::mail::MailJob::new(NOTICE_KIND, to, text).map_err(|e| e.to_string())?;
        crate::mail::enqueue(control, &job, now)
            .await
            .map_err(|e| format!("queueing a notice: {e}"))?;
        queued += 1;
    }
    Ok(queued)
}

/// A clone's notices, one sink entry per person who would have been
/// mailed, with the subject and body [`RoutineNotice`] would have written. Answers how many were recorded.
pub async fn sink_notices(
    control: &Pool,
    space: &str,
    principals: &[String],
    text: &str,
    now: u64,
) -> usize {
    let mut k = 0;
    for p in principals {
        match crate::sinks::record(
            control,
            space,
            crate::sinks::SinkKind::Mail,
            p,
            text.trim(),
            format!("{}\n\n{NOTICE_FOOTER}\n", text.trim()).as_bytes(),
            now,
        )
        .await
        {
            Ok(()) => k += 1,
            Err(e) => eprintln!("a notice in tenant {space} was not recorded in its sink: {e}"),
        }
    }
    k
}

// ── the run handler ──────────────────────────────────────────────────────

/// How an execution of a run ended, when it did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ran {
    /// It wrote, found nothing to change, or was skipped and recorded.
    Ended,
    /// An earlier execution of the same run had committed. This one wrote
    /// nothing and told nobody.
    AlreadyCommitted,
}

/// Whose write of a run is in the chain, asked of an execution that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Logged {
    /// Nobody's, or the read failed. The failure stands.
    No,
    /// This execution's own: its commit landed and the answer was lost.
    ByThis,
    /// Another execution's.
    ByAnother,
}

/// Whose group of the run is in the chain. `wrote` is the id of the first
/// command this execution built.
///
/// The append says so by type. An execution that overlapped the other one,
/// or came after it, can also fail before its append: it loses a row to it
/// (a serialization conflict), or a row it would create exists by now. So
/// any other failure asks the chain. A read that fails answers no, and the
/// failure stands. So does one of a run whose key may be another run's too
/// ([`Run::correlation`] is `None`).
async fn logged_by(
    exec: &ordo_exec::Executor,
    e: &ordo_exec::ExecFail,
    correlation: Option<&ordo_commandlog::CorrelationId>,
    wrote: Option<&ordo_commandlog::CommandId>,
) -> Logged {
    let Some(correlation) = correlation else {
        return Logged::No;
    };
    if matches!(e, ordo_exec::ExecFail::AlreadyLogged(_)) {
        return Logged::ByAnother;
    }
    match entry_of(&exec.pool, &exec.space.0, correlation).await {
        Ok(Some(entry)) if wrote.is_some() && entry.first.as_ref() == wrote => Logged::ByThis,
        Ok(Some(_)) => Logged::ByAnother,
        Ok(None) | Err(_) => Logged::No,
    }
}

/// The entry of `correlation` in `space`'s chain, on `pool`, the tenant's
/// own database.
async fn entry_of(
    pool: &Pool,
    space: &str,
    correlation: &ordo_commandlog::CorrelationId,
) -> Result<Option<ordo_exec::commandlog::EntryPlace>, PoolError> {
    ordo_exec::commandlog::PgStore::new(pool.clone(), tokio::runtime::Handle::current())
        .try_place_of(&LogSpace(space.to_string()), correlation)
        .await
}

/// Runs a routine's body in the run's tenant.
pub struct RoutineRunner {
    pub spaces: Arc<Spaces>,
    /// The most rows an `each` body handles in one run: the deployment
    /// setting `ORDO_ROUTINE_EACH_MAX_ROWS`, 500 by default
    /// (`ordo_plan::each`).
    pub each_max: usize,
    /// Whether the deployment can send mail (`ORDO_MAIL_KIND` is set). A
    /// routine that says `notify` queues nothing without it, and says so.
    pub mail: bool,
    /// Where a triggered function's run goes (increment 5). Its runs pass
    /// the same gate as a routine's first: a deleted tenant, a version
    /// that no longer declares it, a pause.
    pub functions: FunctionSlot,
}

/// **Tell the people a committed run names**: queue each a notice, or, in a
/// staging clone, record each in the sink (`crate::sinks`, D17) and send
/// nothing. `mail` is whether the deployment sends mail. A failure here is
/// logged and not retried: the run's writes stand, and a second run would
/// tell twice. Answers how many were queued or sunk.
pub async fn tell(
    control: &Pool,
    mail: bool,
    name: &str,
    space: &str,
    who: &[String],
    text: &str,
    now: u64,
) -> usize {
    // A read that fails sends nothing.
    match crate::sinks::applies(control, space).await {
        Ok(false) => {}
        Ok(true) => {
            let k = sink_notices(control, space, who, text, now).await;
            eprintln!(
                "routine {name}: {k} notices for tenant {space}, in staging, went to the sink. \
                 Read them: `ordo clones sink {space}`"
            );
            return k;
        }
        Err(e) => {
            eprintln!("routine {name}: in tenant {space}, no notice was queued: {e}");
            return 0;
        }
    }
    if !mail {
        eprintln!(
            "routine {name}: {} people to tell in tenant {space}, and the deployment sends no \
             mail. Set {} to send it",
            who.len(),
            crate::mail::KIND_ENV
        );
        return 0;
    }
    match queue_notices(control, who, text, now).await {
        Ok(k) => {
            eprintln!(
                "routine {name}: queued {k} notices for {} people in tenant {space}",
                who.len()
            );
            k
        }
        Err(e) => {
            eprintln!("routine {name}: in tenant {space}, no notice was queued: {e}");
            0
        }
    }
}

impl RoutineRunner {
    /// Whether an execution of `run` has committed, read from its tenant's
    /// chain. No for a run whose key may be another run's too, and for one
    /// whose tenant was deleted, which has no chain.
    async fn has_committed(&self, run: &Run) -> Result<bool, ordo_fault::Fail> {
        let Some(correlation) = run.correlation() else {
            return Ok(false);
        };
        let keys = self.spaces.deployment().current().exec.keys.clone();
        if crate::custody_gone(keys.as_ref(), &run.space.0) {
            return Ok(false);
        }
        let pool = self
            .spaces
            .pool_of(&run.space.0)
            .await
            .map_err(|e| format!("tenant {}: {e}", run.space.0))?;
        let entry = entry_of(&pool, &run.space.0, &correlation)
            .await
            .map_err(|e| ordo_exec::store_fault_in(&format!("tenant {}", run.space.0), e))?;
        Ok(entry.is_some())
    }

    /// Record that `run` was not executed, unless an earlier execution of
    /// it committed: its settle was lost, and it did its work.
    async fn skip(
        &self,
        run: &Run,
        pool: &Pool,
        routine: &str,
        reason: &str,
        now: u64,
    ) -> Result<Ran, ordo_fault::Fail> {
        if self.has_committed(run).await? {
            eprintln!(
                "routine {routine}: run {} in {} is finished and not skipped: an earlier \
                 execution of it had committed",
                run.run_key, run.space.0
            );
            return Ok(Ran::AlreadyCommitted);
        }
        record_skip(pool, run, routine, reason, now)
            .await
            .map_err(ordo_exec::store_fault)?;
        Ok(Ran::Ended)
    }

    /// **The pause gate** every run passes, a routine's or a function's: in
    /// a paused tenant the run is recorded in `$routineskips` and not run,
    /// unless `nopause`. Answers how it ended when it was skipped.
    async fn skip_paused(
        &self,
        run: &Run,
        pool: &Pool,
        name: &str,
        nopause: bool,
        now: u64,
    ) -> Result<Option<Ran>, ordo_fault::Fail> {
        if nopause || self.spaces.paused_record(&run.space.0).is_none() {
            return Ok(None);
        }
        eprintln!(
            "routine {name}: skipped in tenant {}: the tenant is paused (run {})",
            run.space.0, run.run_key
        );
        self.skip(run, pool, name, SKIP_PAUSED, now).await.map(Some)
    }

    /// One run of a routine in its tenant: what the supervisor's worker
    /// does with each run it takes ([`RunHandler::handle`]). `active` is
    /// the version the door serves; `pool` is the deployment's database,
    /// where skips are recorded and notices queued. `start` is told when the
    /// write has its connection and the body is next: a run still waiting for
    /// one has not begun.
    pub async fn run(
        &self,
        run: &Run,
        pool: &Pool,
        active: &str,
        clock: &(dyn Fn() -> u64 + Send + Sync),
        start: Option<&Start>,
    ) -> Result<Ran, ordo_fault::Fail> {
        // **The tenant's own version** (`plan-versions.md` §1.10): the
        // run executes under the version its tenant is pinned to, and
        // runs a routine only that version declares the same way. The
        // listener key was made with the active version's name, so the
        // pinned version's routines are keyed with it too.
        // A run queued before its tenant was deleted is dropped, not
        // retried: there is nothing left for it to run in (PR 59
        // finding).
        let keys = self.spaces.deployment().current().exec.keys.clone();
        if crate::custody_gone(keys.as_ref(), &run.space.0) {
            eprintln!(
                "routine run {} in {}: the tenant was deleted; recorded and not run",
                run.run_key, run.space.0
            );
            record_skip(pool, run, &run.listener, SKIP_DELETED, clock())
                .await
                .map_err(ordo_exec::store_fault)?;
            return Ok(Ran::Ended);
        }
        let bound = self.spaces.resolve(&run.space.0).await.map_err(|e| {
            let why = format!("tenant {}: {e}", run.space.0);
            // Its database could not be reached, or was busy. That keeps its
            // class, so the run waits and is not failed for it.
            if matches!(
                e,
                SpaceRefusal::Unroutable { .. }
                    | SpaceRefusal::Unserved { .. }
                    | SpaceRefusal::Waking { .. }
            ) {
                ordo_fault::Fail::Store(ordo_fault::StoreFault::caused_by(e.class(), why, e))
            } else {
                why.into()
            }
        })?;
        let live = bound.live.clone();
        let schema = &live.fixture.schema;
        let domain = schema.domain.clone().unwrap_or_default();
        let found = schema
            .routines
            .iter()
            .find(|r| {
                run_keys(r, &domain, active) == run.listener
                    || run_keys(r, &domain, &live.version) == run.listener
            })
            .cloned();
        let now = clock();
        // A triggered function (increment 5): the same gate, then its run.
        let function = match &found {
            Some(_) => None,
            None => schema.functions.iter().find(|f| {
                f.trigger.as_ref().is_some_and(|(t, _)| {
                    trigger_key(&f.name.name, t, &domain, active) == run.listener
                        || trigger_key(&f.name.name, t, &domain, &live.version) == run.listener
                })
            }),
        };
        if let Some(f) = function {
            let name = f.name.name.clone();
            if let Some(ran) = self.skip_paused(run, pool, &name, f.nopause, now).await? {
                return Ok(ran);
            }
            // Not yet, and not the run's failure: it waits and is spared.
            let Some(functions) = self.functions.get() else {
                return Err(ordo_fault::StoreFault::unavailable(format!(
                    "function {name} in {}: this node runs no functions yet",
                    run.space.0
                ))
                .into());
            };
            functions
                .run_triggered(&run.space.0, &name, run, now, start)
                .await?;
            return Ok(Ran::Ended);
        }
        let Some(routine) = found else {
            eprintln!(
                "routine run {} in {}: the tenant's version {} declares no routine for \
                 `{}`; not run",
                run.run_key, run.space.0, live.version, run.listener
            );
            return self
                .skip(run, pool, &run.listener, SKIP_UNDECLARED, now)
                .await;
        };
        let name = routine.name.name.clone();
        if let Some(ran) = self
            .skip_paused(run, pool, &name, routine.flags.nopause, now)
            .await?
        {
            return Ok(ran);
        }
        let fixture = bound.view.fixture.clone();
        let actor = format!("{name}@{}", live.version);
        let bound_by = RowBound::of(&routine.trigger, routine.flags.unguarded, &run.ids);
        let each_max = self.each_max;
        let more = Arc::new(Mutex::new(None::<u64>));
        let seen = more.clone();
        // Rows skipped at a peer they read per row: how many named no
        // tenant, and how many named one that refused, by peer.
        let skipped = Arc::new(Mutex::new((0u64, Vec::<serde_json::Value>::new())));
        let skipping = skipped.clone();
        let peer_at = routine.peer_at.clone();
        // `notify`: who holds the level on the rows this run wrote. Read
        // in the run's own transaction, mailed once it commits.
        let notify = routine.notify.clone();
        let told = Arc::new(Mutex::new(Vec::<String>::new()));
        let telling = told.clone();
        // Not needed by the runs above, which write nothing in the tenant.
        // What the body only reads (an `each` list, a peer's rows) is in the
        // same transaction as what it writes, so it is inside the turn too.
        let turn = match start {
            Some(start) => Some(start.write_turn(&bound.view.exec).await?),
            None => None,
        };
        // One group for the run, under the run's own correlation: the chain
        // refuses it a second time. A key that may name 2 runs has none, and
        // its group gets a minted one.
        let correlation = run.correlation();
        let once = correlation.clone();
        // The first command this execution builds, which tells its own entry
        // from another execution's.
        let wrote = Arc::new(Mutex::new(None::<ordo_commandlog::CommandId>));
        let writing = wrote.clone();
        let start = start.cloned();
        let work = move |db: &dyn ordo_write::write::WriteDb, log: &mut ordo_write::WriteLog| {
            // The transaction is open: this run has what it waited for.
            if let Some(start) = &start {
                start.begin_blocking()?;
            }
            // Each try has a log of its own.
            if let Some(once) = &once {
                log.open_batch(once.0.clone());
            }
            let rows = bound_by.rows(
                db,
                &fixture.schema,
                &ordo_schema::routine::touched_entities(&fixture.schema, &routine),
            )?;
            let out = fixture.run_routine_on(db, log, &routine, &actor, &rows, now, each_max)?;
            *writing.lock().expect("wrote is not poisoned") = log
                .pending()
                .and_then(|g| g.commands.first())
                .map(|c| c.id.clone());
            // Rows that named no tenant at a peer they read per row
            // (`peer <name> at <field>`), or one that refused the call
            // (owner, 2026-12-24), were skipped; the log says so.
            *skipping.lock().expect("skipped is not poisoned") = (
                out.get("skipped").and_then(|n| n.as_u64()).unwrap_or(0),
                out.get("refused")
                    .and_then(|r| r.as_array())
                    .cloned()
                    .unwrap_or_default(),
            );
            // An `each` run that stopped at the limit says so, once it
            // has committed.
            let more = out.get("more").and_then(|m| m.as_bool()) == Some(true);
            *seen.lock().expect("more is not poisoned") =
                out.get("rows").and_then(|n| n.as_u64()).filter(|_| more);
            let Some(group) = log.pending() else {
                return Err(ordo_write::write::WriteFail::from(NOTHING_CHANGED));
            };
            if let Some(n) = &routine.notify {
                let mut written: Vec<(String, Vec<String>)> = Vec::new();
                for c in &group.commands {
                    if c.kind == ordo_commandlog::CommandKind::Delete {
                        continue;
                    }
                    match written.iter_mut().find(|(e, _)| *e == c.entity) {
                        Some((_, ids)) => ids.push(c.row_id.clone()),
                        None => written.push((c.entity.clone(), vec![c.row_id.clone()])),
                    }
                }
                let mut who: Vec<String> = Vec::new();
                for (entity, ids) in &written {
                    for p in holders(db, &fixture.schema, entity, ids, &n.level.name)? {
                        if !who.contains(&p) {
                            who.push(p);
                        }
                    }
                }
                // An attempt that is tried again starts from nothing.
                *telling.lock().expect("told is not poisoned") = who;
            }
            Ok(out)
        };
        let mut ran = bound
            .view
            .exec
            .platform_write_served(bound.log.clone(), woken_peers(&self.spaces), turn, work)
            .await;
        let logged = match &ran {
            Ok(_) => Logged::No,
            Err(ordo_exec::ExecFail::Compile(m)) if m == NOTHING_CHANGED => Logged::No,
            Err(e) => {
                let wrote = wrote.lock().expect("wrote is not poisoned").clone();
                logged_by(&bound.view.exec, e, correlation.as_ref(), wrote.as_ref()).await
            }
        };
        if logged == Logged::ByThis {
            if let Err(e) = &ran {
                eprintln!(
                    "routine {name}: run {} in {} committed, and the answer to its commit was \
                     lost: {e}",
                    run.run_key, run.space.0
                );
            }
            ran = Ok(serde_json::Value::Null);
        }
        match settle(&self.spaces, &run.space.0, ran).await {
            Ok(true) => {
                // After the commit, so a run that rolled back tells
                // nobody. A committed run is not run again (its run is
                // finished, and a body that marks its rows no longer
                // matches them), so a notice is queued at most once. A
                // crash between the commit and the queue loses it.
                let who = std::mem::take(&mut *told.lock().expect("told is not poisoned"));
                if let Some(n) = notify.as_ref().filter(|_| !who.is_empty()) {
                    tell(pool, self.mail, &name, &run.space.0, &who, &n.text, clock()).await;
                }
            }
            Ok(false) => {}
            Err(_) if logged == Logged::ByAnother => {
                eprintln!(
                    "routine {name}: a second execution of run {} in {} (attempt {}) was refused: \
                     its write is already in the command log as {}. The run is finished",
                    run.run_key,
                    run.space.0,
                    run.attempts,
                    correlation.map(|c| c.0).unwrap_or_default()
                );
                return Ok(Ran::AlreadyCommitted);
            }
            Err(e) => {
                let context = format!("routine {name} in {}", run.space.0);
                return Err(match e {
                    ordo_exec::ExecFail::Pool(p) => ordo_exec::store_fault_in(&context, p).into(),
                    other => format!("{context}: {other}").into(),
                });
            }
        }
        if let Some(n) = *more.lock().expect("more is not poisoned") {
            eprintln!(
                "routine {name}: handled {n} rows in tenant {} and more matched; the \
                 limit is {each_max} a run ({}). The next run reads again",
                run.space.0,
                crate::settings_declared::ROUTINE_EACH_MAX_ROWS.name
            );
        }
        let (n, refused) = std::mem::take(&mut *skipped.lock().expect("skipped is not poisoned"));
        if n > 0 {
            let fields: Vec<String> = peer_at
                .iter()
                .map(|a| format!("`{}` (peer `{}`)", a.field.name, a.peer.name))
                .collect();
            eprintln!(
                "routine {name}: skipped {n} rows in tenant {}: their {} is null, so they name \
                 no tenant to call. A row that names none is skipped, never read in the \
                 peer's default space",
                run.space.0,
                fields.join(", ")
            );
        }
        for r in &refused {
            eprintln!(
                "routine {name}: skipped {} rows in tenant {}: the {} tenants they name at peer \
                 `{}` refused the call. A row whose tenant refuses is skipped; the other rows \
                 are served. {}",
                r["rows"].as_u64().unwrap_or(0),
                run.space.0,
                r["tenants"].as_u64().unwrap_or(0),
                r["peer"].as_str().unwrap_or_default(),
                r["why"].as_str().unwrap_or_default()
            );
            // The run has committed, so a failed record is logged, not
            // returned: a retry would count the same rows twice.
            if let Err(e) = record_refused(
                pool,
                &run.space.0,
                &name,
                r["peer"].as_str().unwrap_or_default(),
                r["rows"].as_u64().unwrap_or(0),
                r["why"].as_str().unwrap_or_default(),
                now,
            )
            .await
            {
                eprintln!("routine {name}: the refused rows were not recorded: {e}");
            }
        }
        Ok(Ran::Ended)
    }
}

/// Count an execution that was refused as a repeat.
fn ended(run: &Run, ctx: &WorkerCtx, ran: Ran) -> Result<(), ordo_fault::Fail> {
    if ran == Ran::AlreadyCommitted {
        ctx.metrics
            .incr(TRIGGER_REPEATS_REFUSED, &[("listener", &run.listener)]);
    }
    Ok(())
}

impl RunHandler for RoutineRunner {
    fn handle<'a>(
        &'a self,
        run: &'a Run,
        ctx: &'a WorkerCtx,
    ) -> BoxFut<'a, Result<(), ordo_fault::Fail>> {
        Box::pin(async move {
            let active = ctx.deployment.current().version.clone();
            let ran = self
                .run(run, &ctx.pool, &active, &|| ctx.now(), None)
                .await?;
            ended(run, ctx, ran)
        })
    }

    /// The attempt is counted once the run's write has its connection.
    fn carry_out<'a>(
        &'a self,
        run: &'a Run,
        ctx: &'a WorkerCtx,
        start: &'a Start,
    ) -> BoxFut<'a, Result<(), ordo_fault::Fail>> {
        Box::pin(async move {
            let active = ctx.deployment.current().version.clone();
            let ran = self
                .run(run, &ctx.pool, &active, &|| ctx.now(), Some(start))
                .await?;
            ended(run, ctx, ran)
        })
    }

    fn committed<'a>(&'a self, run: &'a Run) -> BoxFut<'a, Result<bool, ordo_fault::Fail>> {
        Box::pin(self.has_committed(run))
    }
}
