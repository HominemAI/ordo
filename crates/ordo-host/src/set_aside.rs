//! The tenants a worker leaves aside while the others are served
//! (`docs/plan-host-jobs.md`, C3).
//!
//! A worker that walks tenants meets faults that are one tenant's: an entry
//! of its log that does not decode, a database of its own that went away.
//! Such a tenant is set aside, tried again more and more slowly up to
//! [`WORKER_TENANT_RETRY_MAX`], and named on `/health/deep` under the worker.
//! The pass goes on with the others. The worker itself fails only for what is
//! not one tenant's: a fault of the deployment's own database
//! ([`SetAside::take`]), or no tenant's work can be done
//! ([`SetAside::holds_all`]).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use ordo_exec::{triggers, Pool, PoolError};
use ordo_fault::FaultClass;

use crate::settings_declared::WORKER_TENANT_RETRY_MAX;

/// Whether `pool`'s database answers now, and takes writes. One that is
/// read-only after a failover fails every worker that writes, and comes back
/// as one that was away does.
pub(crate) async fn answers(pool: &Pool) -> bool {
    let writes = "SELECT 1 WHERE current_setting('transaction_read_only') = 'off'";
    tokio::time::timeout(Duration::from_secs(2), pool.rows(writes))
        .await
        .is_ok_and(|r| r.is_ok_and(|rows| !rows.is_empty()))
}

/// Whether the deployment's database refused what one tenant asked of it, and
/// not the work of every tenant: the tenant's own data, or a wait for itself.
/// Anything else it answers (a table that is gone, no more room, no
/// permission) it would answer to them all.
pub(crate) fn is_the_rows(e: &PoolError) -> bool {
    match e {
        PoolError::Arithmetic(_)
        | PoolError::CheckViolation(_)
        | PoolError::InvalidInput(_)
        | PoolError::Serialization(_)
        | PoolError::RetryExhausted { .. }
        | PoolError::SpaceSaturated
        // More work than a statement may take. Of them all, it is told by
        // others meeting the same ([`SetAside::take`]).
        | PoolError::StatementTimeout(_)
        | PoolError::NewerForm(_) => true,
        PoolError::Db(d) => match d.sqlstate() {
            // A constraint, a trigger that raised, or a statement past one
            // of the database's limits.
            Some(code) => code.starts_with("23") || code.starts_with("54") || code == "P0001",
            // With no driver error under it, it is this platform's own word
            // on what it read.
            None => d.cause().is_none(),
        },
        _ => false,
    }
}

/// What `e` is a case of, where 2 tenants that meet it at once share a fault.
/// `None`: it passes by itself, or waits for an upgrade.
fn kind(e: &PoolError) -> Option<String> {
    if e.class().may_retry() || matches!(e, PoolError::NewerForm(_)) {
        return None;
    }
    Some(format!("{} {}", e.word(), e.sqlstate().unwrap_or_default()))
}

/// Why a tenant's work was not done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    /// Its share of the pool, or its pool, was full. Tried again next second.
    Busy,
    /// Its own database does not answer: its outage, and no fault of the
    /// work's.
    Away,
    Broken,
}

#[derive(Debug, Clone)]
struct Aside {
    since: u64,
    tries: i32,
    next_at: u64,
    reason: String,
    why: Why,
    /// It was logged, so its return is too.
    said: bool,
    /// The [`kind`] of refusal the deployment's own database gave, until any
    /// tenant's work is done there.
    kind: Option<String>,
    /// Given up on, but for a slow try: health is no longer `degraded` for it.
    given_up: bool,
}

/// Do 2 tenants meet one refusal in the deployment's database, with no
/// tenant's work done there since? Then it is not about either.
fn shared(all: &BTreeMap<String, Aside>) -> bool {
    let mut seen = std::collections::BTreeSet::new();
    all.values()
        .filter_map(|a| a.kind.as_ref())
        .any(|k| !seen.insert(k))
}

/// The tenants one worker set aside, in memory. An entry goes with the
/// tenant's next pass that works, or with the tenant.
pub struct SetAside {
    worker: &'static str,
    /// [`WORKER_TENANT_RETRY_MAX`], or the worker's own period where it tries
    /// every tenant on each pass.
    longest: u64,
    each_pass: bool,
    all: Mutex<BTreeMap<String, Aside>>,
    /// Every tenant was set aside at the last look, so the fault is the
    /// worker's. Its own slower tries are then the pace, and each visits
    /// them all.
    everyone: AtomicBool,
}

impl SetAside {
    pub fn new(worker: &'static str) -> SetAside {
        SetAside {
            worker,
            longest: WORKER_TENANT_RETRY_MAX.checked(),
            each_pass: false,
            all: Mutex::default(),
            everyone: AtomicBool::new(false),
        }
    }

    /// For a worker that tries every tenant each `period`, whatever failed.
    pub fn each_pass(worker: &'static str, period: Duration) -> SetAside {
        SetAside {
            longest: period.as_secs().max(1),
            each_pass: true,
            ..SetAside::new(worker)
        }
    }

    pub fn worker(&self) -> &'static str {
        self.worker
    }

    fn all(&self) -> MutexGuard<'_, BTreeMap<String, Aside>> {
        self.all.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Is `space` set aside, and its next try not due?
    pub fn rests(&self, space: &str, now: u64) -> bool {
        let all = self.all();
        !self.everyone.load(Ordering::Relaxed)
            && !shared(&all)
            && all.get(space).is_some_and(|a| a.next_at > now)
    }

    /// The tenants set aside: those that [rest](SetAside::rests) at `now`,
    /// and those whose next try is this pass.
    pub fn split(&self, now: u64) -> (Vec<String>, Vec<String>) {
        let all: Vec<String> = self.all().keys().cloned().collect();
        all.into_iter().partition(|s| self.rests(s, now))
    }

    /// `space`'s work failed with `e` in the database `at`. Set it aside, or
    /// answer `e` back: `at` is the deployment's own database, and the fault
    /// is not one tenant's. It is not where the refusal is not about a row
    /// ([`is_the_rows`]), or where another tenant met the same one and nobody's
    /// work was [done](SetAside::did) since. An idle tenant would not have met
    /// it, so that others were served says nothing about it.
    pub async fn take(
        &self,
        control: &Pool,
        at: &Pool,
        space: &str,
        e: PoolError,
        now: u64,
    ) -> Result<(), PoolError> {
        let own = !at.same_database(control);
        if (!own && !is_the_rows(&e)) || !answers(control).await {
            return Err(e);
        }
        let why = match e.class() {
            FaultClass::Busy => Why::Busy,
            _ if own && !answers(at).await => Why::Away,
            _ => Why::Broken,
        };
        self.put(space, e.to_string(), why, now);
        if !own && why != Why::Busy {
            let mut all = self.all();
            if let Some(a) = all.get_mut(space) {
                a.kind = kind(&e);
            }
            if shared(&all) {
                return Err(e);
            }
        }
        Ok(())
    }

    /// Some tenant's work was done in the deployment's database, and not
    /// merely found to be none. So no refusal before it was of them all.
    pub fn did(&self) {
        for a in self.all().values_mut() {
            a.kind = None;
        }
    }

    /// The pass failed for a fault 2 tenants share. They may both have it by
    /// chance, so the worker's slow tries are no slower than a tenant's: this
    /// long at most.
    pub(crate) fn shares_a_fault(&self) -> Option<Duration> {
        shared(&self.all()).then(|| Duration::from_secs(self.longest))
    }

    /// Tenants whose work failed again when it was tried again, but for those
    /// given up on.
    pub fn failing(&self) -> usize {
        let all = self.all();
        all.values().filter(|a| a.tries > 1 && !a.given_up).count()
    }

    /// Of those [`SetAside::failing`] counts, the tenant whose work has failed
    /// the longest, and its error.
    pub fn worst(&self) -> Option<(String, String)> {
        let all = self.all();
        let failing = all.iter().filter(|(_, a)| a.tries > 1 && !a.given_up);
        let (space, a) = failing.min_by_key(|(_, a)| a.since)?;
        Some((space.clone(), a.reason.clone()))
    }

    /// `space` is tried next at `next_at`, for a worker that paces its own
    /// tries. `given_up`: it wrote that down, and goes on trying slowly.
    pub(crate) fn paced(&self, space: &str, next_at: u64, given_up: bool) {
        if let Some(a) = self.all().get_mut(space) {
            (a.next_at, a.given_up) = (next_at, given_up);
        }
    }

    /// `space`'s work failed with `e`, where the same work was done for
    /// others in the same pass: the fault is its own.
    pub fn alone(&self, space: &str, e: &PoolError, now: u64) {
        self.put(space, e.to_string(), Why::Broken, now);
    }

    /// `space`'s own database could not be reached at all.
    pub fn unreached(&self, space: &str, reason: String, now: u64) {
        self.put(space, reason, Why::Away, now);
    }

    fn put(&self, space: &str, reason: String, why: Why, now: u64) {
        let mut all = self.all();
        let a = all.entry(space.to_string()).or_insert(Aside {
            since: now,
            tries: 0,
            next_at: now,
            reason: String::new(),
            why,
            said: false,
            kind: None,
            given_up: false,
        });
        a.why = why;
        if why == Why::Busy {
            a.next_at = now + 1;
        } else {
            a.tries = a.tries.saturating_add(1);
            a.next_at = now
                + match self.each_pass {
                    true => self.longest,
                    false => triggers::backoff_secs(a.tries, self.longest),
                };
            // Once, and not at each try: `/health/deep` has the rest.
            if !a.said {
                a.said = true;
                let paced = match self.each_pass {
                    true => String::new(),
                    false => format!(" ({})", WORKER_TENANT_RETRY_MAX.name),
                };
                eprintln!(
                    "worker {}: {space} is set aside and tried again at least every {} s{paced}. \
                     The other tenants go on — {reason}",
                    self.worker, self.longest
                );
            }
        }
        a.reason = reason;
    }

    /// Is `space` set aside?
    pub fn holds(&self, space: &str) -> bool {
        self.all().contains_key(space)
    }

    /// `space`'s work was done.
    pub fn works(&self, space: &str) {
        if self.all().remove(space).is_some_and(|a| a.said) {
            eprintln!("worker {}: {space} is served again", self.worker);
        }
    }

    /// Forget every tenant that is not one of `spaces`.
    pub fn keep<'a>(&self, spaces: impl IntoIterator<Item = &'a str>) {
        let spaces: std::collections::BTreeSet<&str> = spaces.into_iter().collect();
        self.all().retain(|s, _| spaces.contains(s.as_str()));
    }

    /// Is every one of `spaces` set aside, for a fault that is not its own
    /// database being away? Then the fault is no one tenant's.
    pub fn holds_all<'a>(&self, spaces: impl IntoIterator<Item = &'a str>) -> bool {
        let all = self.all();
        let mut spaces = spaces.into_iter().peekable();
        let everyone = spaces.peek().is_some()
            && spaces.all(|s| all.get(s).is_some_and(|a| a.why != Why::Away));
        self.everyone.store(everyone, Ordering::Relaxed);
        everyone
    }

    pub fn len(&self) -> usize {
        self.all().len()
    }

    pub fn is_empty(&self) -> bool {
        self.all().is_empty()
    }

    /// `/health/deep`'s `not_done` under the worker.
    pub fn json(&self) -> serde_json::Value {
        let all = self.all();
        let entry = |(space, a): (&String, &Aside)| {
            serde_json::json!({
                "space": space,
                "since_secs": a.since,
                "next_try_secs": a.next_at,
                "reason": a.reason,
                "given_up": a.given_up,
            })
        };
        all.iter().map(entry).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tenant_set_aside_is_tried_more_and_more_slowly_and_forgotten_once_it_works() {
        let a = SetAside::new("test.walks");
        let mut now = 100;
        let mut waits = Vec::new();
        for _ in 0..8 {
            a.put("t1", "broken".into(), Why::Broken, now);
            let due = (now..).find(|&at| !a.rests("t1", at)).unwrap();
            waits.push(due - now);
            now = due;
        }
        assert_eq!(waits, [2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(a.worst(), Some(("t1".into(), "broken".into())));
        assert_eq!(a.json()[0]["since_secs"], 100);
        assert!(!a.rests("t2", now), "another tenant is not held up");
        a.works("t1");
        assert!(a.is_empty());
    }

    /// Review of PR 302. A trigger that refuses every write of a table was
    /// each active tenant's fault, and health said `ok`.
    #[test]
    fn a_refusal_2_tenants_share_is_the_workers_until_somebodys_work_is_done() {
        let a = SetAside::new("test.walks");
        let refused = |space: &str, kind: &str| {
            a.put(space, "refused".into(), Why::Broken, 100);
            a.all().get_mut(space).unwrap().kind = Some(kind.into());
        };
        refused("t1", "P0001");
        assert_eq!(a.failing(), 0, "1 failure is not a failing tenant");
        refused("t2", "23505");
        assert!(a.shares_a_fault().is_none() && a.rests("t1", 101));
        refused("t2", "P0001");
        assert_eq!(a.shares_a_fault(), Some(Duration::from_secs(60)));
        assert!(!a.rests("t1", 101), "each pass visits them all");
        assert_eq!(a.failing(), 1);
        a.did();
        assert!(a.shares_a_fault().is_none() && a.rests("t1", 101));
    }

    #[test]
    fn a_fault_of_every_tenant_is_the_workers_and_an_outage_of_theirs_is_not() {
        let a = SetAside::new("test.walks");
        assert!(!a.holds_all([]), "no tenant is no fault");
        a.put("t1", "broken".into(), Why::Broken, 100);
        assert!(!a.holds_all(["t1", "t2"]));
        assert!(a.rests("t1", 101));
        a.put("t2", "full".into(), Why::Busy, 100);
        assert!(a.holds_all(["t1", "t2"]));
        assert!(!a.rests("t1", 101), "the worker's own pace holds now");
        a.unreached("t2", "gone".into(), 100);
        assert!(!a.holds_all(["t1", "t2"]));
        a.keep(["t2"]);
        assert_eq!(a.len(), 1);
    }
}
