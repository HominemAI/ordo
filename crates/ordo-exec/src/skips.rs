//! `$routineskips`: the routine runs that were not executed, and why.
//!
//! The host's runner writes a run it refused (a paused tenant), and the
//! clock ([`crate::triggers::fire_clock_in`]) the ones nobody could start.

use ordo_commandlog::SpaceId;
use ordo_env::{Number, Unit};

use crate::triggers::Run;
use crate::{sql_lit, Pool, PoolError, TxConn};

/// The skip record. One row per run that was not executed, keyed like the
/// run, so a redelivered run records once.
///
/// A row skipped because the peer's tenant refused the call is not a
/// skipped run, and it repeats every run. It is one entry per
/// (tenant, routine, peer), keyed `refused:<routine>:<peer>`, with the
/// `peer`, a `count` of the rows skipped so far, the latest `reason` (the
/// granter's sentence) and the latest `at`. **The bound:** such entries
/// cannot outnumber a tenant's declared routines times the peers they
/// read, whatever the number of runs. Run skips (`paused`, `undeclared`, `deleted`) stay one row per
/// run, as before.
///
/// Scheduled runs that were `missed` are one row for each tenant, routine
/// and outage, with a `count` of the runs, keyed
/// `missed-<first>-<last>:<routine>@<version>` by the times they were due.
/// Those that were `late` are the same for each late look, keyed `late-`. A
/// tenant whose run could not be queued has one row for each routine and
/// version, `unqueued:<routine>@<version>`, however often that happens.
///
/// Every entry goes once its time is [`SKIPS_RETENTION`] old.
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

/// How long an entry is kept after it was last written.
pub const SKIPS_RETENTION: Number =
    Number::new("ORDO_ROUTINE_SKIPS_RETENTION_DAYS", Unit::Days, 90)
        .at_least(1)
        .at_most(3_650);

/// Why a run was not executed.
pub const SKIP_PAUSED: &str = "paused";
/// The live version no longer declares the routine the run was for.
pub const SKIP_UNDECLARED: &str = "undeclared";
/// The reason recorded for a run whose tenant was deleted before it ran.
pub const SKIP_DELETED: &str = "deleted";

/// The run was due while no replica could start it. It is not run late
/// (owner, 2026-12-30: "yes - just document it").
pub const SKIP_MISSED: &str = "missed";

/// The run was due between 2 looks of a clock that was running all along: the
/// second look came too late for it. It is not run late either.
pub const SKIP_LATE: &str = "late";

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
    /// Rows skipped, or runs missed, under this entry; 1 for a skipped run.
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

/// Write down that `run` was not executed. Once, however often it is
/// delivered.
pub async fn record_skip(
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
pub async fn record_refused(
    pool: &Pool,
    space: &str,
    routine: &str,
    peer: &str,
    rows: u64,
    reason: &str,
    at: u64,
) -> Result<(), PoolError> {
    let key = format!("refused:{routine}:{peer}");
    let entry = [(space, rows)];
    match folded(entry.into_iter(), &key, routine, reason, peer, at) {
        Some(sql) => pool.rows(&sql).await.map(drop),
        None => Ok(()),
    }
}

/// Scheduled runs of `routine` that were not started: for each tenant, how
/// many, and why ([`SKIP_MISSED`], [`SKIP_LATE`]). In the transaction that
/// moves the schedule past them. `key` names the entry ([`missed_key`],
/// [`unqueued_key`]).
pub(crate) async fn record_missed<'a>(
    tx: &TxConn,
    spaces: impl Iterator<Item = &'a SpaceId>,
    key: &str,
    (routine, reason): (&str, &str),
    count: u64,
    at: u64,
) -> Result<(), PoolError> {
    let rows = spaces.map(|s| (s.0.as_str(), count));
    match folded(rows, key, routine, reason, "", at) {
        Some(sql) => tx.rows(&sql).await.map(drop),
        None => Ok(()),
    }
}

/// One outage, or one late look: the first and last time it passed over.
pub(crate) fn missed_key(
    reason: &str,
    (routine, version): (&str, &str),
    (first, last): (u64, u64),
) -> String {
    format!("{reason}-{first}-{last}:{routine}@{version}")
}

/// A tenant whose run could not be queued. One entry however often.
pub(crate) fn unqueued_key((routine, version): (&str, &str)) -> String {
    format!("unqueued:{routine}@{version}")
}

/// One entry under `key` for each space. Where there is one, its count rises
/// and its reason and time are the latest. `None` for no space.
fn folded<'a>(
    spaces: impl Iterator<Item = (&'a str, u64)>,
    key: &str,
    routine: &str,
    reason: &str,
    peer: &str,
    at: u64,
) -> Option<String> {
    let all = [key, routine, reason, peer].map(sql_lit);
    let [key, routine, reason, peer] = all;
    let row = |(space, count): (&str, u64)| {
        let space = sql_lit(space);
        format!("({space}, {key}, {routine}, {reason}, {at}, {peer}, {count})")
    };
    let rows: Vec<String> = spaces.map(row).collect();
    (!rows.is_empty()).then(|| {
        format!(
            "INSERT INTO \"$routineskips\" (\"space\", \"run_key\", \"routine\", \"reason\", \
             \"at\", \"peer\", \"count\") VALUES {} \
             ON CONFLICT (\"space\", \"run_key\") DO UPDATE SET \
             \"count\" = \"$routineskips\".\"count\" + EXCLUDED.\"count\", \
             \"reason\" = EXCLUDED.\"reason\", \"at\" = EXCLUDED.\"at\"",
            rows.join(", ")
        )
    })
}

/// Delete up to `limit` entries whose time is before `cutoff`, the oldest
/// first. Answers how many went.
pub async fn forget_before(pool: &Pool, cutoff: u64, limit: u64) -> Result<u64, PoolError> {
    if !pool.table_exists("$routineskips").await? {
        return Ok(0);
    }
    let rows = pool
        .rows(&format!(
            "DELETE FROM \"$routineskips\" WHERE (\"space\", \"run_key\") IN ( \
               SELECT \"space\", \"run_key\" FROM \"$routineskips\" WHERE \"at\" < {cutoff} \
               ORDER BY \"at\" LIMIT {limit}) \
             RETURNING \"run_key\""
        ))
        .await?;
    Ok(rows.len() as u64)
}
