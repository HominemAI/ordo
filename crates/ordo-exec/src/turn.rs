//! A tenant's turn to write, for work nobody waits for.
//!
//! **Why.** Two writes of one tenant that overlap cannot both commit: each
//! reads the head of the tenant's chain. The one that loses starts again. A
//! hundred runs writing at once therefore take as long as one after another,
//! each does its work many times over, and the write a person makes among
//! them loses to all of them. In a line, the runs take the same time, do the
//! work once, and a person's write meets the 1 that is writing.
//!
//! **What takes it.** A triggered run, before it takes a connection and so
//! before its snapshot, and until it has committed. A request never takes it
//! and never waits on it.
//!
//! **What still wins against a run.** A page's write is short and a run's may
//! be slow, so in a tenant whose pages are written all the time a run loses
//! on every try. Its last try therefore holds up the tenant's other writes
//! ([`Alone::InTenant`]).
//!
//! **What it does not do.** It is this process's own. With N replicas a
//! tenant has up to N runs writing. Nothing depends on it to be correct: the
//! database decides between overlapping writes, with a turn or without.
//!
//! **Why here** (AGENTS.md rule 12). This crate has the write protocol and
//! the retries around it, so it is the lowest that knows two writes of a
//! tenant race. `ordo-pool`, below, knows connections and not whose write is
//! on them. The host, above, has only some of the callers.

use crate::commandlog::{space_lock_key, APPEND_LOCK_NS};
use crate::{Pool, PoolError, TxConn};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

/// The database, by host, port, name and schema, and the tenant in it.
type Line = (String, u16, String, String, String);

/// Held while its owner writes. Dropping it lets the next one write.
pub struct WriteTurn {
    _turn: tokio::sync::OwnedMutexGuard<()>,
}

/// Every line someone stands in.
static LINES: Mutex<Option<HashMap<Line, Weak<tokio::sync::Mutex<()>>>>> = Mutex::new(None);

/// Wait for `space`'s turn in `pool`'s database, first come first served, for
/// at most `wait`. `None` when it did not come in that time. A tenant in
/// another database, or another tenant in this one, has a line of its own.
pub async fn write_turn(pool: &Pool, space: &str, wait: Duration) -> Option<WriteTurn> {
    let cfg = pool.config();
    let key = (cfg.host, cfg.port, cfg.db, cfg.schema, space.to_string());
    let line = {
        let mut lines = LINES.lock().unwrap_or_else(|p| p.into_inner());
        let lines = lines.get_or_insert_with(HashMap::new);
        match lines.get(&key).and_then(Weak::upgrade) {
            Some(line) => line,
            None => {
                // Only here, so a line that is in use costs no sweep.
                lines.retain(|_, l| l.strong_count() > 0);
                let line = Arc::default();
                lines.insert(key, Arc::downgrade(&line));
                line
            }
        }
    };
    let turn = tokio::time::timeout(wait, line.lock_owned()).await.ok()?;
    Some(WriteTurn { _turn: turn })
}

/// Which other writes 1 try of a write holds up until it commits, so that
/// they cannot make it lose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Alone {
    No,
    /// Those of its own tenant ([`hold_tenant`]).
    InTenant,
    /// Those of every tenant in the database (`overlay::take_turn`).
    InDatabase,
}

impl Alone {
    /// For what a person waits for: [`ordo_pool::runs_alone`].
    pub(crate) fn for_request(attempt: u32, attempts: u32) -> Alone {
        match ordo_pool::runs_alone(attempt, attempts) {
            true => Alone::InDatabase,
            false => Alone::No,
        }
    }

    /// For a run: its last try, and then its own tenant only. Before that it
    /// gives way. So a run ends with that try, and the tenant's pages wait for
    /// it on 1 try of a round. The lock does not stop Postgres from
    /// cancelling it for a read/write dependency, which is rare; the run is
    /// then put back and has another round. With `ORDO_WRITE_RETRIES=0`
    /// the only try is the last.
    pub(crate) fn for_run(attempt: u32, attempts: u32) -> Alone {
        match attempt >= attempts {
            true => Alone::InTenant,
            false => Alone::No,
        }
    }
}

/// The pause before the next look for a free append lock, in milliseconds.
const HOLD_LOOK_MS: u64 = 5;

/// Take `space`'s append lock at the start of `tx`, or of a transaction after
/// it. Until that commits, every other write of the tenant waits at its
/// append, and then runs again. Reads and other tenants go on.
///
/// The lock is only ever taken while it is free. A `SELECT` that waited for
/// it would have its snapshot from before the wait, and lose to the write it
/// waited for. So a try that finds it taken starts a new transaction, for at
/// most the time a checkout may wait. The share lock on `"$renames"` is taken
/// first, for the same reason (`overlay::renames_in`).
///
/// The inner result is the caller's to handle on the transaction it gets.
pub(crate) async fn hold_tenant(
    pool: &Pool,
    mut tx: TxConn,
    space: &ordo_commandlog::SpaceId,
) -> Result<(TxConn, Result<(), PoolError>), PoolError> {
    let take = format!(
        "SELECT pg_try_advisory_xact_lock({APPEND_LOCK_NS}, {})",
        space_lock_key(space)
    );
    let give_up = tokio::time::Instant::now() + pool.config().acquire_timeout;
    loop {
        if let Err(e) = tx.rows("LOCK TABLE \"$renames\" IN ROW SHARE MODE").await {
            return Ok((tx, Err(e)));
        }
        match tx.rows(&take).await {
            Ok(rows) if rows.first().and_then(|r| r.first()) == Some(&Some("t".into())) => {
                return Ok((tx, Ok(())))
            }
            Ok(_) if tokio::time::Instant::now() < give_up => {}
            Ok(_) => {
                let why = "another write of the tenant had the append lock all along";
                return Ok((tx, Err(PoolError::Serialization(why.to_string().into()))));
            }
            Err(e) => return Ok((tx, Err(e))),
        }
        tx.rollback().await?;
        let pause = 1 + ordo_pool::random_u64() % (2 * HOLD_LOOK_MS);
        tokio::time::sleep(Duration::from_millis(pause)).await;
        tx = pool.begin_for(crate::OpClass::MultiStatementGroup).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::Alone;

    /// A run gives way on every try but its last, and never holds up another
    /// tenant.
    #[test]
    fn a_run_holds_up_its_tenant_on_its_last_try_only() {
        let round = |tries| (1..=tries).map(move |n| Alone::for_run(n, tries));
        for tries in 1..=21 {
            let mut round: Vec<_> = round(tries).collect();
            assert_eq!(round.pop(), Some(Alone::InTenant), "of {tries}");
            assert!(round.iter().all(|a| *a == Alone::No), "of {tries}");
        }
    }
}
