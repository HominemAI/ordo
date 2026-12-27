//! The workers that carry out queued runs: claim them, renew the claims,
//! settle them, and take over the ones an older version left behind
//! (`docs/plan-run-claims.md`).
//!
//! A claim is a lease (`ordo_pool::lease`). A replica that stops renews
//! nothing, so its runs come due again within one lease and any replica
//! runs them.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ordo_exec::lease::{self, Gone, Lease, Leases, Settle, Settled};
use ordo_exec::triggers::{self, Run};
use ordo_exec::Pool;
use tokio::task::JoinSet;

use crate::metrics::Metrics;
use crate::worker::{
    BoxFut, Cadence, Progress, RunHandler, Worker, WorkerCtx, WorkerError, TRIGGER_DEADLETTERS,
    TRIGGER_LOST_CLAIMS,
};

/// How many runs one `triggers.runner` pass claims: the one it runs now.
/// A claim counts the attempt, so a run claimed to wait behind another would
/// lose one each time that other stopped the replica, and could be
/// dead-lettered having never run.
const CLAIM_ROWS: i64 = 1;

/// How often a replica looks for runs an older version claimed.
const ADOPT_EVERY: Duration = Duration::from_secs(30);

/// How long shutdown waits for a run it has cut to stop, and then for
/// settles still being tried.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

/// The three workers' names.
pub const RUNNER: &str = "triggers.runner";
pub const RENEW: &str = "triggers.renew";
pub const ADOPT: &str = "triggers.adopt";

// ── settings ─────────────────────────────────────────────────────────────

pub const LEASE_ENV: &str = "ORDO_TRIGGERS_LEASE_SECS";
pub const ADOPT_GRACE_ENV: &str = "ORDO_TRIGGERS_ADOPT_GRACE_SECS";

/// How long claims last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimSettings {
    /// `ORDO_TRIGGERS_LEASE_SECS`: how long a claimed run stays hidden
    /// without a renewal.
    pub lease_secs: u64,
    /// `ORDO_TRIGGERS_ADOPT_GRACE_SECS`: how long a run an older version
    /// claimed is left before it is due again. Unset, 1800 or the longest a
    /// function may run plus 61, whichever is more.
    pub adopt_grace_secs: u64,
}

impl Default for ClaimSettings {
    fn default() -> Self {
        ClaimSettings {
            lease_secs: 60,
            adopt_grace_secs: 1800,
        }
    }
}

impl ClaimSettings {
    /// Reads both through `get`. A value out of range refuses the boot,
    /// naming the setting and its default. So does a grace a function on an
    /// older replica could outlast: `fn_wall_ceiling_secs` is
    /// `ORDO_FN_WALL_CEILING_SECS`.
    pub fn from_vars(
        get: &dyn Fn(&str) -> Option<String>,
        fn_wall_ceiling_secs: u64,
    ) -> Result<ClaimSettings, (&'static str, String)> {
        let d = ClaimSettings::default();
        let whole = |var: &'static str, default: u64, min: u64, max: u64| match get(var)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
        {
            None => Ok(default),
            Some(v) => match v.parse::<u64>() {
                Ok(n) if (min..=max).contains(&n) => Ok(n),
                _ => Err((
                    var,
                    format!(
                        "`{v}` is not a whole number of seconds from {min} to {max}; \
                         the default is {default}"
                    ),
                )),
            },
        };
        let lease_secs = whole(LEASE_ENV, d.lease_secs, 15, 3600)?;
        let longest = fn_wall_ceiling_secs + 60;
        // Unset, it follows the ceiling, so a deployment that raised the
        // ceiling before this setting existed still boots.
        let follows = d.adopt_grace_secs.max(longest + 1);
        let adopt_grace_secs = whole(ADOPT_GRACE_ENV, follows, 60, 90_000)?;
        if adopt_grace_secs <= longest {
            return Err((
                ADOPT_GRACE_ENV,
                format!(
                    "{adopt_grace_secs} s is not over {longest} s, which is {} \
                     ({fn_wall_ceiling_secs}) plus 60: a function an older replica is still \
                     running would be run again. Set {ADOPT_GRACE_ENV} to {} or more, unset it, or \
                     lower {}",
                    crate::functions::WALL_CEILING_ENV,
                    longest + 1,
                    crate::functions::WALL_CEILING_ENV,
                ),
            ));
        }
        Ok(ClaimSettings {
            lease_secs,
            adopt_grace_secs,
        })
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
/// force.
pub fn workers(
    live: Arc<crate::routines::LiveRoutines>,
    settings: ClaimSettings,
) -> [Arc<dyn Worker>; 3] {
    let leases = Leases::new(
        triggers::RUNS,
        lease::BootId::mint(),
        Duration::from_secs(settings.lease_secs),
    );
    [
        Arc::new(TriggersRunner::new(live, leases.clone())),
        Arc::new(TriggersRenew::new(leases)),
        Arc::new(TriggersAdopt {
            grace_secs: settings.adopt_grace_secs,
            every: ADOPT_EVERY,
        }),
    ]
}

// ── triggers.runner ──────────────────────────────────────────────────────

/// Claim, handle, settle.
///
/// Enabled **only when a `RunHandler` is registered**. A runner that
/// started, claimed runs and dead-lettered every one of them would look
/// like a working trigger system destroying work.
///
/// Success is `Settle::Finish`. Failure is [`triggers::settle_failed`],
/// which retries with `backoff_secs` until `MAX_ATTEMPTS` and then
/// dead-letters. A settle the database did not take is tried again on its
/// own while the pass goes on: it is one run's trouble, never the worker's.
pub struct TriggersRunner {
    /// The handler in force now. None while the active version declares no
    /// routine, and then the runner claims nothing.
    live: Arc<crate::routines::LiveRoutines>,
    leases: Arc<Leases>,
    /// Settles being tried again.
    settling: Mutex<JoinSet<()>>,
}

impl TriggersRunner {
    pub fn new(live: Arc<crate::routines::LiveRoutines>, leases: Arc<Leases>) -> TriggersRunner {
        TriggersRunner {
            live,
            leases,
            settling: Mutex::new(JoinSet::new()),
        }
    }

    fn settling(&self) -> std::sync::MutexGuard<'_, JoinSet<()>> {
        self.settling.lock().unwrap_or_else(|p| p.into_inner())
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
        (Settled::Done, Settle::Retry { .. }) => false,
        (Settled::Done, Settle::Take { .. }) => {
            metrics.incr(TRIGGER_DEADLETTERS, &[("listener", &run.listener)]);
            false
        }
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

/// Try a settle again until it lands or its lease ends.
async fn settle_again(pool: Pool, metrics: Arc<Metrics>, run: Run, lease: Lease, how: Settle) {
    match lease.settle_until_gone(&pool, &how).await {
        Ok(landed) => {
            settled(&metrics, &run, &how, landed);
        }
        Err(e) => eprintln!(
            "worker {RUNNER}: run {} in {} could not be settled before its lease ended, \
             and runs again: {e}",
            run.run_key, run.space.0
        ),
    }
}

impl Worker for TriggersRunner {
    fn name(&self) -> &'static str {
        RUNNER
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(Duration::from_millis(250))
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            while self.settling().try_join_next().is_some() {}
            let Some(handler) = self.live.current().handler.clone() else {
                return Ok(Progress::idle());
            };
            let mut runs = triggers::claim_runs(&self.leases, &ctx.pool, CLAIM_ROWS).await?;
            let Some((run, lease)) = runs.pop() else {
                return Ok(Progress::idle());
            };
            // One was due, so another may be.
            let ended = |units| Ok(Progress { units, more: true });
            if ctx.cancel.is_cancelled() {
                // Not started, and this process is stopping: another replica
                // takes it now. If this fails, the lease ends.
                let _ = lease.release(&ctx.pool).await;
                return ended(0);
            }
            let how = if let Some(why) = triggers::past_last_attempt(lease.claim()) {
                eprintln!(
                    "worker {RUNNER}: run {} in {} does not run again: {why}",
                    run.run_key, run.space.0
                );
                triggers::settle_failed(lease.claim(), &why)
            } else {
                // Losing the claim drops the handler, and a routine's open
                // transaction never commits.
                let outcome = tokio::select! {
                    biased;
                    out = handler.handle(&run, ctx) => Ok(out),
                    why = lease.lost() => Err(why),
                };
                // 17n M1a: an attempt executed a body whichever way it
                // ended, so it is counted on every arm.
                ctx.metrics.usage_worker_run(&run.space.0);
                match outcome {
                    Ok(Ok(())) => Settle::Finish,
                    Ok(Err(why)) => {
                        // A failing body is the run's failure, not this
                        // worker's. The reason is logged so the deployment
                        // owner sees it before the dead letter does, with
                        // its store's class when the store is what failed.
                        let class = why
                            .store_class()
                            .map(|c| format!(", store {c}"))
                            .unwrap_or_default();
                        eprintln!(
                            "worker {RUNNER}: run {} in {} failed (attempt {}{class}): {why}",
                            run.run_key, run.space.0, run.attempts
                        );
                        triggers::settle_failed(lease.claim(), &why.to_string())
                    }
                    Err(Gone::Released) => {
                        eprintln!(
                            "worker {RUNNER}: run {} in {} was cut by the shutdown and given back",
                            run.run_key, run.space.0
                        );
                        return ended(0);
                    }
                    Err(why) => {
                        lost(&ctx.metrics, &run, &why.to_string());
                        return ended(0);
                    }
                }
            };
            let how = match before_a_dead_letter(handler.as_ref(), &run, how).await {
                Some(how) => how,
                None => return ended(0),
            };
            match lease.settle(&ctx.pool, &how).await {
                Ok(landed) => ended(u64::from(settled(&ctx.metrics, &run, &how, landed))),
                Err(e) => {
                    eprintln!(
                        "worker {RUNNER}: run {} in {} was not settled, trying again: {e}",
                        run.run_key, run.space.0
                    );
                    let (pool, metrics) = (ctx.pool.clone(), ctx.metrics.clone());
                    self.settling()
                        .spawn(settle_again(pool, metrics, run, lease, how));
                    ended(0)
                }
            }
        })
    }
    /// Runs that did not end within the shutdown's grace are given back,
    /// due at once on another replica, with no attempt counted.
    fn on_shutdown<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<(), WorkerError>> {
        Box::pin(async move {
            let released = self.leases.release_all(&ctx.pool, SHUTDOWN_WAIT).await;
            let mut settling = std::mem::take(&mut *self.settling());
            let _ = tokio::time::timeout(SHUTDOWN_WAIT, async {
                while settling.join_next().await.is_some() {}
            })
            .await;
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
    /// The last renewal failed.
    failed: AtomicBool,
}

impl TriggersRenew {
    pub fn new(leases: Arc<Leases>) -> TriggersRenew {
        TriggersRenew {
            leases,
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
            let renewed = self.leases.renew(&ctx.pool).await;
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
/// Goes one release after the lease does, with `$triggerruns_old_claims`.
pub struct TriggersAdopt {
    pub grace_secs: u64,
    pub every: Duration,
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
            let n = lease::adopt(&ctx.pool, &triggers::RUNS, self.grace_secs).await?;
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
                why.contains(bad) && why.contains("the default is 60"),
                "{why}"
            );
        }
        for bad in ["59", "90001"] {
            let (var, why) = read(&[(ADOPT_GRACE_ENV, bad)], 1).unwrap_err();
            assert_eq!(var, ADOPT_GRACE_ENV);
            assert!(why.contains("the default is 1800"), "{why}");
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
