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

/// What the ones in a line wait for.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum For {
    /// To write, of the tenant's runs.
    TheTurn,
    /// To hold up the tenant's other writes ([`open`]).
    TheGate,
    /// To hold up the tenant's other requests ([`ahead_within`]).
    ToGoAhead,
}

/// The database, by host, port, name and schema, and the tenant in it.
type Line = (For, String, u16, String, String, String);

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
    in_line(For::TheTurn, pool, space, wait).await
}

async fn in_line(what: For, pool: &Pool, space: &str, wait: Duration) -> Option<WriteTurn> {
    let cfg = pool.config();
    let space = space.to_string();
    let key = (what, cfg.host, cfg.port, cfg.db, cfg.schema, space);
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

/// The advisory-lock namespace of what a tenant's requests share and its runs
/// do not. ASCII `ORRQ`, with the same other half as [`GATE_LOCK_NS`].
pub const REQUESTS_LOCK_NS: i32 = 0x4F52_5251;

/// Which other writes 1 try of a write holds up until it commits, so that
/// they cannot make it lose. See [`open`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Alone {
    /// None: a request that goes through its tenant's gate beside others. It
    /// is in the way of one that wants the requests held up
    /// ([`ahead_within`]), so it waits for a row for
    /// `ORDO_WRITE_ALONE_WAIT_MS` at most and is then made again as
    /// [`Alone::GivesWay`].
    No,
    /// None, and it is not in the way of a request that does hold them up, so
    /// it may wait for a row for as long as that takes: a run, a request made
    /// again ([`made_again`]), and a write that has only 1 try.
    GivesWay,
    /// Those of its own tenant, if its turn at the gate comes within
    /// `ORDO_WRITE_ALONE_WAIT_MS`. Otherwise the tenant's other requests
    /// ([`ahead_within`]), if that comes within as long again.
    InTenantSoon,
    /// Those of its own tenant. It waits for the gate.
    InTenant,
    /// Those of every tenant in the database (`overlay::take_turn`), if that
    /// comes within `ORDO_WRITE_ALONE_WAIT_MS`, and for as long at most.
    /// Otherwise the tenant's other requests, as [`Alone::InTenantSoon`]. One
    /// that was over it is made again as that ([`made_again`]).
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
            false => Alone::GivesWay,
        }
    }
}

/// How long the gate's queue is stood in at once behind something slow. New
/// writes wait outside for as long, and then go on for as long. Not a
/// setting: how long that repeats is the caller's bound.
const STAND: Duration = Duration::from_millis(250);

/// The longest pause before a write looks at a taken gate again: the first,
/// and what it doubles up to. Not settings: about 1 short write, and then a
/// delay nobody notices beside the slow write that is in the way.
const LOOK_AGAIN_MS: u64 = 8;
const LOOK_AGAIN_MAX_MS: u64 = 64;

/// How long a run leaves an open gate to the others before it asks for it.
/// Over [`LOOK_AGAIN_MAX_MS`], so every write that waited has looked again,
/// with time left for the look itself.
const LET_IN: Duration = Duration::from_millis(LOOK_AGAIN_MAX_MS + 36);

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
/// **On a request's last try the lock is `"$renames"`, for every tenant.**
/// The gate cannot stop a write of another tenant from making it lose: they
/// share `$commandlog` and index pages, and Postgres cancels 1 of 2 writes
/// that each read what the other wrote there. Every tenant waits meanwhile, so
/// it has `ORDO_WRITE_ALONE_WAIT_MS` up to its commit. A slower one is made
/// again with its own tenant held up, and can lose there. It held up every
/// tenant for as long as it took.
///
/// **Beside a slow run the gate does not come in time.** The run shares it
/// for as long as it takes. A request that keeps losing then holds up the
/// tenant's other requests only ([`ahead_within`]). It went on beside them,
/// lost to them on its last try too, and was refused.
///
/// **Who waits, and how.** One that shares the gate waits between 2 looks
/// with no connection, so a tenant whose writes all wait takes none from the
/// others. One that wants it for itself stands in the queue ([`queue`]):
/// with looks alone it would find the gate free only when nobody writes at
/// that instant, which in a busy tenant is never.
///
/// **Only 1 of each replica stands there.** The queue's lock ends with its
/// transaction, and the look that follows fails while anyone else is queued,
/// so many at once would keep each other out. They line up in this process
/// first, and the first has its place until it has committed ([`Opened`]). A
/// session lock would keep the place in the database, and the write path takes
/// none: behind a transaction pooler, or after a write dropped halfway, it
/// would stay with the connection and the tenant could write no more
/// (`implementation.md`).
///
/// **Between 2 that nobody waits for, the others get in.** Each replica has a
/// run that wants the gate for itself. One that found it shut waits until it
/// is open and then for [`LET_IN`], before it asks again. So a page waits for
/// 1 of them, however many replicas there are.
///
/// A replica of a version before the gate does not take it. Beside one, a
/// run's last try can lose as any other.
pub(crate) async fn open(
    pool: &Pool,
    alone: Alone,
    space: Option<&ordo_commandlog::SpaceId>,
) -> Result<Opened, PoolError> {
    let bound = pool.statement_timeout().unwrap_or(UNBOUNDED);
    open_within(pool, alone, space, bound).await
}

/// [`open`], waiting at the gate for at most `bound`.
pub(crate) async fn open_within(
    pool: &Pool,
    alone: Alone,
    space: Option<&ordo_commandlog::SpaceId>,
    bound: Duration,
) -> Result<Opened, PoolError> {
    let soon = pool.limits().write_alone_wait;
    if alone == Alone::InDatabaseSoon {
        let tx = begin(pool).await?;
        match overlay::take_turn(&tx, soon).await {
            Err(e) if e.is_lock_timeout() => tx.rollback().await?,
            took => {
                return Ok(Opened {
                    in_the_way: Some(InTheWay::OfTheDatabase),
                    ..Opened::beside(tx, took)
                })
            }
        }
    }
    let Some(space) = space else {
        return Ok(Opened::beside(begin(pool).await?, Ok(())));
    };
    let key = format!("{GATE_LOCK_NS}, {}", space_lock_key(space));
    let wait = match alone {
        Alone::InTenant => Some(bound),
        Alone::InTenantSoon => Some(soon),
        Alone::No | Alone::GivesWay | Alone::InDatabaseSoon => None,
    };
    if let Some(wait) = wait {
        if let Some(opened) =
            alone_within(pool, space, &key, wait, alone == Alone::InTenant).await?
        {
            return Ok(opened);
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
    let gate = format!("pg_try_advisory_xact_lock_shared({key})");
    let requests = format!("{REQUESTS_LOCK_NS}, {}", space_lock_key(space));
    let share = match alone {
        Alone::GivesWay => gate.clone(),
        _ => both(
            &gate,
            &format!("pg_try_advisory_xact_lock_shared({requests})"),
        ),
    };
    // One in the way of a request that wants the others held up must not stay
    // there behind a run's row.
    let rows = (alone != Alone::GivesWay).then_some(soon);
    let mut ahead = matches!(alone, Alone::InTenantSoon | Alone::InDatabaseSoon);
    let give_up = Instant::now() + bound;
    let mut longest = LOOK_AGAIN_MS;
    loop {
        if ahead {
            match ahead_within(pool, space, &gate, &requests, soon).await? {
                Ahead::Got(opened) => return Ok(*opened),
                Ahead::Late => {
                    ahead = false;
                    continue;
                }
                Ahead::Shut => {}
            }
        } else if let Look::Through(tx, read) = look(pool, &share, "false", rows).await? {
            return Ok(Opened {
                in_the_way: rows.map(|_| InTheWay::OfTheTenant),
                ..Opened::beside(*tx, read)
            });
        }
        if Instant::now() >= give_up {
            return Err(PoolError::LockTimeout(
                format!(
                    "another write of this tenant held up the others for all of {} s. \
                     Nothing was written, and the same request can be sent again",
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

/// Take `first`, and `then` if that was free.
fn both(first: &str, then: &str) -> String {
    format!("CASE WHEN {first} THEN {then} ELSE false END")
}

/// What came of asking to go ahead of the tenant's other requests.
enum Ahead {
    Got(Box<Opened>),
    /// Not within the wait: a request in flight is slow, or many ask.
    Late,
    /// A run has the gate for itself.
    Shut,
}

/// [`open`], for a request that wants the tenant's other requests held up.
/// It shares the `gate` with runs and has `requests` for itself, the lock
/// every request shares.
///
/// The others must not wait behind it for a row that a run in flight has
/// changed, so it waits for a row for `soon` at most, and it holds them up for
/// `ORDO_WRITE_ALONE_MAX_SECS` at most, as a run does. Past either the try is
/// made again and gives way ([`made_again`]).
async fn ahead_within(
    pool: &Pool,
    space: &ordo_commandlog::SpaceId,
    gate: &str,
    requests: &str,
    soon: Duration,
) -> Result<Ahead, PoolError> {
    let give_up = Instant::now() + soon;
    let left = || give_up.saturating_duration_since(Instant::now());
    let Some(place) = in_line(For::ToGoAhead, pool, &space.0, soon).await else {
        return Ok(Ahead::Late);
    };
    let take = both(gate, &format!("pg_try_advisory_xact_lock({requests})"));
    loop {
        match look(pool, &take, gate, Some(soon)).await? {
            Look::Through(tx, read) => {
                return Ok(Ahead::Got(Box::new(Opened {
                    tx: *tx,
                    read,
                    in_the_way: Some(InTheWay::OfTheTenant),
                    alone: Some(Held { _place: place }),
                })));
            }
            Look::Shut => return Ok(Ahead::Shut),
            Look::Open if left().is_zero() => return Ok(Ahead::Late),
            Look::Open => {
                if !queue(pool, requests, left().min(STAND)).await? {
                    tokio::time::sleep(left().min(STAND)).await;
                }
            }
        }
    }
}

/// The statement that bounds how long the ones after it in the transaction
/// wait for a lock.
fn lock_timeout(wait: Duration) -> String {
    format!("SET LOCAL lock_timeout = {}", wait.as_millis().max(1))
}

/// How the same try of a request is made again, when it was in the way of
/// others for too long: it waited for a row, or its body was slow
/// ([`Opened::in_the_way`]). One that was in every tenant's way goes on in its
/// own tenant's, and one that was in its tenant's gives way. `None` for any
/// other error. A wait at the gate itself, which the caller is told of, has no
/// cause under it.
pub(crate) fn made_again(e: &PoolError) -> Option<Alone> {
    let PoolError::LockTimeout(d) = e else {
        return None;
    };
    match d.cause()?.downcast_ref() {
        Some(HeldTooLong(InTheWay::OfTheDatabase)) => Some(Alone::InTenantSoon),
        _ => Some(Alone::GivesWay),
    }
}

/// The answer of a request that was in the way of `whom` for all of `most`.
/// See [`made_again`].
pub(crate) fn held_too_long(whom: InTheWay, most: Duration) -> PoolError {
    let others = match whom {
        InTheWay::OfTheTenant => "its tenant's other requests",
        InTheWay::OfTheDatabase => "every tenant's writes",
    };
    PoolError::LockTimeout(crate::DbDetail::caused_by(
        format!("it was in the way of {others} for {most:?}"),
        HeldTooLong(whom),
    ))
}

/// Whose writes cannot do what they want until a write ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InTheWay {
    /// Its tenant's: they wait for it, or it shares what one of them wants for
    /// itself ([`Alone::No`]).
    OfTheTenant,
    /// Every tenant's: it has `"$renames"` for itself.
    OfTheDatabase,
}

impl InTheWay {
    /// How long a write may be in the way: its body in its tenant's, and all of
    /// it up to the commit in every tenant's. Every tenant waits no longer
    /// for a write that has the database than for one that asks for it.
    pub(crate) fn most(self, limits: &crate::PoolLimits) -> Duration {
        match self {
            InTheWay::OfTheTenant => limits.write_alone_max,
            InTheWay::OfTheDatabase => limits.write_alone_wait,
        }
    }
}

#[derive(Debug)]
struct HeldTooLong(InTheWay);

impl std::fmt::Display for HeldTooLong {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let setting = match self.0 {
            InTheWay::OfTheTenant => crate::WRITE_ALONE_MAX_ENV,
            InTheWay::OfTheDatabase => crate::WRITE_ALONE_WAIT_ENV,
        };
        write!(f, "past {setting}")
    }
}

impl std::error::Error for HeldTooLong {}

/// [`open`], for one that wants the gate for itself. `None` when it did not
/// get it within `wait`. One that `lets_in` leaves it to the others for a
/// while after it was shut, and before it asks at all: the run before it on
/// this replica has just had it.
async fn alone_within(
    pool: &Pool,
    space: &ordo_commandlog::SpaceId,
    key: &str,
    wait: Duration,
    lets_in: bool,
) -> Result<Option<Opened>, PoolError> {
    let give_up = Instant::now() + wait;
    let left = || give_up.saturating_duration_since(Instant::now());
    let Some(place) = in_line(For::TheGate, pool, &space.0, wait).await else {
        return Ok(None);
    };
    let take = format!("pg_try_advisory_xact_lock({key})");
    let share = format!("pg_try_advisory_xact_lock_shared({key})");
    let mut was_shut = lets_in;
    loop {
        if was_shut {
            match look(pool, &share, "false", None).await? {
                // Open. An error is met again below, and handled by the caller.
                Look::Through(tx, read) => {
                    if read.is_ok() {
                        tx.rollback().await?;
                    }
                    tokio::time::sleep(left().min(LET_IN)).await;
                }
                _ if left().is_zero() => return Ok(None),
                _ => {
                    let pause = Duration::from_millis(LOOK_AGAIN_MAX_MS);
                    tokio::time::sleep(left().min(pause)).await;
                    continue;
                }
            }
        }
        match look(pool, &take, &share, None).await? {
            Look::Through(tx, read) => {
                return Ok(Some(Opened {
                    tx: *tx,
                    read,
                    in_the_way: Some(InTheWay::OfTheTenant),
                    alone: Some(Held { _place: place }),
                }))
            }
            Look::Shut => was_shut = lets_in,
            Look::Open => was_shut = false,
        }
        if left().is_zero() {
            return Ok(None);
        }
        if !was_shut && !queue(pool, key, left().min(STAND)).await? {
            // Something slow is in flight. The others go on meanwhile.
            tokio::time::sleep(left().min(STAND)).await;
        }
    }
}

/// A write's transaction, begun.
pub(crate) struct Opened {
    pub(crate) tx: TxConn,
    /// What its first statement said, for the caller to handle on `tx`.
    pub(crate) read: Result<(), PoolError>,
    /// Whose way it is in until it ends, if anyone's. It then has a limit
    /// ([`InTheWay::most`]).
    pub(crate) in_the_way: Option<InTheWay>,
    /// Set when it holds up others of the tenant. To be kept until `tx` has
    /// ended.
    pub(crate) alone: Option<Held>,
}

impl Opened {
    fn beside(tx: TxConn, read: Result<(), PoolError>) -> Opened {
        Opened {
            tx,
            read,
            in_the_way: None,
            alone: None,
        }
    }
}

/// This process's place in front of what a write has for itself.
pub(crate) struct Held {
    _place: WriteTurn,
}

async fn begin(pool: &Pool) -> Result<TxConn, PoolError> {
    pool.begin_for(crate::OpClass::MultiStatementGroup).await
}

/// What a look at the gate found.
enum Look {
    /// It is through: the transaction, and what its first statement said.
    Through(Box<TxConn>, Result<(), PoolError>),
    /// Others are through and more can follow, and it cannot have it alone.
    Open,
    /// Someone has it alone, or stands in its queue.
    Shut,
}

/// Begin, and `take` the gate if that can be done now. If not, `open` says
/// whether others could share it, and nothing is held. A statement after it
/// waits for a lock for `rows` at most, until the append ends that.
async fn look(
    pool: &Pool,
    take: &str,
    open: &str,
    rows: Option<Duration>,
) -> Result<Look, PoolError> {
    let tx = begin(pool).await?;
    let bound = rows.map_or_else(String::new, |r| format!("{}; ", lock_timeout(r)));
    let took = tx
        .rows(&format!(
            "LOCK TABLE \"$renames\" IN ROW SHARE MODE; {bound}SELECT {take}, {open}"
        ))
        .await;
    let is = |rows: &[Vec<Option<String>>], n: usize| {
        rows.first().and_then(|r| r.get(n)?.as_deref()) == Some("t")
    };
    match took {
        Ok(rows) if is(&rows, 0) => Ok(Look::Through(Box::new(tx), Ok(()))),
        Ok(rows) => {
            tx.rollback().await?;
            Ok(if is(&rows, 1) { Look::Open } else { Look::Shut })
        }
        Err(e) => Ok(Look::Through(Box::new(tx), Err(e))),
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
            "{}; SELECT pg_advisory_xact_lock({key})",
            lock_timeout(wait)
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
    use super::{held_too_long, made_again, Alone, InTheWay};
    use std::time::Duration;

    /// A slow last try of a request leaves every tenant's way first, then its
    /// own tenant's, and has the setting that ended each hold in its error.
    #[test]
    fn a_slow_request_goes_out_of_the_way_step_by_step() {
        let over = |whom| held_too_long(whom, Duration::from_millis(250));
        let database = over(InTheWay::OfTheDatabase);
        assert_eq!(made_again(&database), Some(Alone::InTenantSoon));
        let cause = std::error::Error::source(&database).expect("a cause");
        assert!(cause.to_string().contains("ORDO_WRITE_ALONE_WAIT_MS"));
        let tenant = over(InTheWay::OfTheTenant);
        assert_eq!(made_again(&tenant), Some(Alone::GivesWay));
        let at_the_gate = crate::PoolError::LockTimeout("told to the caller".into());
        assert_eq!(made_again(&at_the_gate), None);
    }

    /// A run gives way on every try but its last, and never holds up another
    /// tenant.
    #[test]
    fn a_run_holds_up_its_tenant_on_its_last_try_only() {
        let round = |tries| (1..=tries).map(move |n| Alone::for_run(n, tries));
        for tries in 1..=21 {
            let mut round: Vec<_> = round(tries).collect();
            assert_eq!(round.pop(), Some(Alone::InTenant), "of {tries}");
            assert!(round.iter().all(|a| *a == Alone::GivesWay), "of {tries}");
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
