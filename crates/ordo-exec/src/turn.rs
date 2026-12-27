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
//! ([`open`]).
//!
//! **What it does not do.** It is this process's own. With N replicas a
//! tenant has up to N runs writing. Nothing depends on it to be correct: the
//! database decides between overlapping writes, with a turn or without.
//!
//! **Why here** (AGENTS.md rule 12). This crate has the write protocol and
//! the retries around it, so it is the lowest that knows two writes of a
//! tenant race. `ordo-pool`, below, knows connections and not whose write is
//! on them. The host, above, has only some of the callers.

use crate::commandlog::space_lock_key;
use crate::{overlay, Pool, PoolError, TxConn};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::time::Instant;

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

/// The advisory-lock namespace of a tenant's gate. ASCII `ORGT`. The other
/// half of the key is [`space_lock_key`], and Postgres keeps advisory locks
/// apart by database.
pub const GATE_LOCK_NS: i32 = 0x4F52_4754;

/// Which other writes 1 try of a write holds up until it commits, so that
/// they cannot make it lose. See [`open`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Alone {
    /// None: it goes through its tenant's gate beside others.
    No,
    /// Those of its own tenant, if the gate is free within [`GIVES_WAY`].
    /// Otherwise none.
    InTenantSoon,
    /// Those of its own tenant. It waits for the gate.
    InTenant,
    /// Those of every tenant in the database (`overlay::take_turn`), if that
    /// comes within [`GIVES_WAY`]. Otherwise none.
    InDatabaseSoon,
}

impl Alone {
    /// For what a person waits for ([`ordo_pool::runs_alone`]): its own
    /// tenant from the third try, and the database on the last. The last is
    /// for what writes beside it and goes through no gate, such as a step of
    /// a seal.
    pub(crate) fn for_request(attempt: u32, attempts: u32) -> Alone {
        match ordo_pool::runs_alone(attempt, attempts) {
            true if attempt >= attempts => Alone::InDatabaseSoon,
            true => Alone::InTenantSoon,
            false => Alone::No,
        }
    }

    /// For a run: its last try, and then its own tenant only. Before that it
    /// gives way. So a run ends with that try, and the tenant's pages wait for
    /// it on 1 try of a round. The gate does not stop Postgres from
    /// cancelling it for a read/write dependency on another tenant's write,
    /// which is rare; the run is then put back and has another round. With
    /// `ORDO_WRITE_RETRIES=0` the only try is the last.
    pub(crate) fn for_run(attempt: u32, attempts: u32) -> Alone {
        match attempt >= attempts {
            true => Alone::InTenant,
            false => Alone::No,
        }
    }
}

/// How long a person's write waits to be alone before it goes on beside the
/// others. Not a setting: it is the most that 1 tenant's write can hold up
/// the writes of every other, and a slow run is what it would wait for.
const GIVES_WAY: Duration = Duration::from_millis(250);

/// The longest pause before a write looks at a taken gate again: the first,
/// and what it doubles up to. Not settings: about 1 short write, and then a
/// delay nobody notices beside the slow write that is in the way.
const LOOK_AGAIN_MS: u64 = 8;
const LOOK_AGAIN_MAX_MS: u64 = 64;

/// How long a write waits at a gate when statements have no bound.
const UNBOUNDED: Duration = Duration::from_secs(30);

/// Begin a write of `space`: a transaction that is through the tenant's
/// gate, and has read nothing yet that a write before it could change.
///
/// **The gate** is an advisory lock on the tenant, held until the commit.
/// Every write shares it. One that must not lose takes it for itself: the
/// writes in flight have ended by then, and new ones wait outside.
///
/// **The order of the locks**, for every write: `"$renames"`, the gate, rows,
/// the append lock. Nothing waits for the gate while it holds anything
/// another write could want: the write itself only ever looks whether it is
/// free, and one that finds it taken ends its transaction. So the gate is in
/// no deadlock, and whoever has it for itself is in none with another write
/// of the tenant, because there is no other.
///
/// A look and not a wait for a second reason. A `SELECT` that waited has its
/// snapshot from before the wait, and loses to the write it waited for.
/// `LOCK TABLE` takes no snapshot, but there is no table for each tenant.
///
/// **Who waits, and how.** One that shares the gate waits between 2 looks
/// with no connection, so a tenant whose writes all wait takes none from the
/// others. One that wants it for itself stands in the queue ([`queue`]):
/// with looks alone it would find the gate free only when nobody writes at
/// that instant, which in a busy tenant is never.
///
/// A replica of a version before the gate does not take it. Beside one, a
/// run's last try can lose as any other.
///
/// The inner result is the caller's to handle on the transaction it gets.
pub(crate) async fn open(
    pool: &Pool,
    alone: Alone,
    space: Option<&ordo_commandlog::SpaceId>,
) -> Result<(TxConn, Result<(), PoolError>), PoolError> {
    if alone == Alone::InDatabaseSoon {
        let tx = begin(pool).await?;
        match overlay::take_turn(&tx, GIVES_WAY).await {
            Err(e) if e.is_lock_timeout() => tx.rollback().await?,
            took => return Ok((tx, took)),
        }
    }
    let Some(space) = space else {
        return Ok((begin(pool).await?, Ok(())));
    };
    let key = format!("{GATE_LOCK_NS}, {}", space_lock_key(space));
    let bound = pool.statement_timeout().unwrap_or(UNBOUNDED);
    let wait = match alone {
        Alone::InTenant => Some(bound),
        Alone::InTenantSoon => Some(GIVES_WAY),
        Alone::No | Alone::InDatabaseSoon => None,
    };
    if alone == Alone::InTenant {
        // The runs of a line follow each other at once. Every write that
        // waited while the last one was alone looks again within this pause,
        // and goes first.
        tokio::time::sleep(Duration::from_millis(LOOK_AGAIN_MAX_MS)).await;
    }
    if let Some(wait) = wait {
        let take = format!("pg_try_advisory_xact_lock({key})");
        let give_up = Instant::now() + wait;
        loop {
            if let Some(there) = look(pool, &take).await? {
                return Ok(there);
            }
            let left = give_up.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            if !queue(pool, &key, left.min(GIVES_WAY)).await? {
                // Something slow is in flight. The others go on meanwhile.
                let left = give_up.saturating_duration_since(Instant::now());
                tokio::time::sleep(left.min(GIVES_WAY)).await;
            }
        }
        if alone == Alone::InTenant {
            return Err(PoolError::Serialization(
                format!(
                    "other writes of the tenant were in flight for all of {} s",
                    wait.as_secs()
                )
                .into(),
            ));
        }
    }
    let share = format!("pg_try_advisory_xact_lock_shared({key})");
    let give_up = Instant::now() + bound;
    let mut longest = LOOK_AGAIN_MS;
    loop {
        if let Some(there) = look(pool, &share).await? {
            return Ok(there);
        }
        if Instant::now() >= give_up {
            return Err(PoolError::LockTimeout(
                format!(
                    "another write of the tenant was alone for all of {} s",
                    bound.as_secs()
                )
                .into(),
            ));
        }
        let pause = 1 + ordo_pool::random_u64() % longest;
        tokio::time::sleep(Duration::from_millis(pause)).await;
        longest = (longest * 2).min(LOOK_AGAIN_MAX_MS);
    }
}

async fn begin(pool: &Pool) -> Result<TxConn, PoolError> {
    pool.begin_for(crate::OpClass::MultiStatementGroup).await
}

/// Begin, and see whether the gate is free. `None` when it is not, with
/// nothing held.
async fn look(
    pool: &Pool,
    take: &str,
) -> Result<Option<(TxConn, Result<(), PoolError>)>, PoolError> {
    let tx = begin(pool).await?;
    let took = tx
        .rows(&format!(
            "LOCK TABLE \"$renames\" IN ROW SHARE MODE; SELECT {take}"
        ))
        .await;
    match took {
        Ok(rows) if rows.first().and_then(|r| r.first()) == Some(&Some("t".into())) => {
            Ok(Some((tx, Ok(()))))
        }
        Ok(_) => tx.rollback().await.map(|()| None),
        Err(e) => Ok(Some((tx, Err(e)))),
    }
}

/// Stand in the queue for the gate, for at most `wait`, in a transaction that
/// holds nothing else. New writes find the gate taken from here on, and the
/// ones in flight end. Whether its turn came: the gate is then given back, and
/// the next look takes it, unless another write was quicker.
async fn queue(pool: &Pool, key: &str, wait: Duration) -> Result<bool, PoolError> {
    let tx = pool.begin().await?;
    let waited = tx
        .rows(&format!(
            "SET LOCAL lock_timeout = {}; SELECT pg_advisory_xact_lock({key})",
            wait.as_millis().max(1)
        ))
        .await;
    tx.rollback().await?;
    match waited {
        Ok(_) => Ok(true),
        Err(e) if e.is_lock_timeout() => Ok(false),
        Err(e) => Err(e),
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

    /// A person's write asks for the database on its last try only.
    #[test]
    fn a_request_holds_up_its_tenant_and_the_database_last() {
        use Alone::{InDatabaseSoon, InTenantSoon, No};
        let round =
            |tries| -> Vec<_> { (1..=tries).map(|n| Alone::for_request(n, tries)).collect() };
        assert_eq!(round(1), [No]);
        assert_eq!(round(2), [No, InDatabaseSoon]);
        assert_eq!(
            round(6),
            [
                No,
                No,
                InTenantSoon,
                InTenantSoon,
                InTenantSoon,
                InDatabaseSoon
            ]
        );
    }
}
