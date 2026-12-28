//! When the database stays busy for the workers of this replica, say so once.
//!
//! A busy database is never a worker's fault, so the supervisor does not
//! count it toward quarantine (owner, 2026-12-25). It can be a sign of
//! something larger, so past `ORDO_WORKER_BUSY_RAISE_SECS` it is raised
//! (owner, 2026-12-27): 1 line in the service log when it starts, 1 when it
//! clears, and `database.busy` on `/health/deep` between the two.
//!
//! The service log is where the pool's own account of a busy moment goes
//! (`ordo_exec::holders`, `ordo_exec::incident`), so the two read together.
//! Nothing here writes to the database: it is the busy one.
//!
//! Whether a failure is busy is not decided here. That is
//! [`ordo_exec::PoolError::class`], carried up by
//! [`crate::worker::WorkerError`].

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::settings_declared::WORKER_BUSY_RAISE;

/// Which workers the database is turning away now, and whether that has
/// been raised. One per replica, for all its workers: 20 workers on 1 busy
/// database are 1 thing to say.
pub struct BusyDatabase {
    raise_after: Duration,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    workers: BTreeMap<&'static str, Stretch>,
    raised: Option<Raised>,
}

/// One worker's passes turned away in a row.
struct Stretch {
    since: Instant,
    in_a_row: u64,
}

struct Raised {
    since: Instant,
    since_secs: u64,
}

/// What [`BusyDatabase::turned_away`] answers.
pub struct Turn {
    /// How many passes of this worker in a row, this one included.
    pub in_a_row: u64,
    /// The line to log, when this pass is the one that raises it.
    pub raise: Option<String>,
    /// How long until this worker's stretch is to be raised; `None` once it
    /// is.
    pub raise_in: Option<Duration>,
}

impl BusyDatabase {
    pub fn new(raise_after: Duration) -> BusyDatabase {
        BusyDatabase {
            raise_after,
            state: Mutex::default(),
        }
    }

    /// Nothing that reports a fault may stop working because of one.
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A pass of `worker` was turned away as busy, `why` in the pool's
    /// words, at `now_secs`.
    pub fn turned_away(&self, worker: &'static str, why: &str, now_secs: u64) -> Turn {
        let mut state = self.state();
        let stretch = state.workers.entry(worker).or_insert(Stretch {
            since: Instant::now(),
            in_a_row: 0,
        });
        stretch.in_a_row += 1;
        let (since, in_a_row) = (stretch.since, stretch.in_a_row);
        let lasted = since.elapsed();
        let mut raise = None;
        if state.raised.is_none() && lasted >= self.raise_after {
            state.raised = Some(Raised {
                since,
                since_secs: now_secs.saturating_sub(lasted.as_secs()),
            });
            raise = Some(format!(
                "database busy: it has turned worker {worker} away for {} s, {in_a_row} times in \
                 a row: {why}. The workers keep trying and none is quarantined for this. If it \
                 lasts, look for what holds the connections, or raise ORDO_PG_POOL_SIZE. {} ({} \
                 s) sets how long this may go on before it is said",
                lasted.as_secs(),
                WORKER_BUSY_RAISE.name,
                self.raise_after.as_secs(),
            ));
        }
        let left = self.raise_after.saturating_sub(lasted);
        Turn {
            in_a_row,
            raise,
            raise_in: (!left.is_zero()).then_some(left),
        }
    }

    /// `worker` is not turned away as busy any more. Answers the line to log
    /// when it was the last one, and it had been raised.
    pub fn answered(&self, worker: &'static str) -> Option<String> {
        let mut state = self.state();
        state.workers.remove(worker)?;
        if !state.workers.is_empty() {
            return None;
        }
        let raised = state.raised.take()?;
        Some(format!(
            "database busy: over after {} s, no worker is turned away any more",
            raised.since.elapsed().as_secs()
        ))
    }

    /// What `/health/deep` shows under `database.busy`: `None` until it is
    /// raised, and again once it clears.
    pub fn raised(&self) -> Option<serde_json::Value> {
        let state = self.state();
        let raised = state.raised.as_ref()?;
        Some(serde_json::json!({
            "since_secs": raised.since_secs,
            "for_secs": raised.since.elapsed().as_secs(),
            "workers": state.workers.keys().collect::<Vec<_>>(),
            "raised_after_secs": self.raise_after.as_secs(),
            "setting": WORKER_BUSY_RAISE.name,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_database_busy_past_the_setting_is_raised_once_for_all_workers_and_cleared_once() {
        let busy = BusyDatabase::new(Duration::ZERO);
        let first = busy.turned_away("a", "full", 100);
        let line = first.raise.expect("the first past the setting raises it");
        assert!(line.contains("ORDO_WORKER_BUSY_RAISE_SECS"), "{line}");
        assert!(busy.turned_away("a", "full", 101).raise.is_none());
        assert!(busy.turned_away("b", "full", 102).raise.is_none());
        let shown = busy.raised().expect("shown while it lasts");
        assert_eq!(shown["workers"], serde_json::json!(["a", "b"]));

        assert!(busy.answered("a").is_none(), "b is still turned away");
        assert!(busy.raised().is_some());
        assert!(busy.answered("b").is_some(), "the last one clears it");
        assert!(busy.answered("b").is_none(), "and only once");
        assert!(busy.raised().is_none());
    }

    #[test]
    fn a_database_busy_for_less_than_the_setting_is_not_raised_and_not_cleared() {
        let busy = BusyDatabase::new(Duration::from_secs(60));
        for n in 1..=50 {
            let turn = busy.turned_away("a", "full", 100);
            assert_eq!(turn.in_a_row, n);
            assert!(turn.raise.is_none());
            assert!(turn.raise_in.is_some_and(|d| d <= Duration::from_secs(60)));
        }
        assert!(busy.raised().is_none());
        assert!(busy.answered("a").is_none());
        assert_eq!(busy.turned_away("a", "full", 100).in_a_row, 1);
    }
}
