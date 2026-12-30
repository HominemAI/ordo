//! `$routineskips`: the routine runs that were not executed, and why.
//!
//! The host's runner writes a run it refused (a paused tenant), and the
//! clock ([`crate::triggers::fire_clock_in`]) the ones nobody could start.

use ordo_commandlog::SpaceId;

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
/// read, whatever the number of runs, so no cap or retention setting is
/// needed. Run skips (`paused`, `undeclared`, `deleted`) stay one row per
/// run, as before.
///
/// Scheduled runs that were `missed` are one row for each tenant, routine
/// and outage, with a `count` of the runs, keyed
/// `missed-<first>-<last>:<routine>@<version>` by the times they were due.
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

/// The run was due while no replica could start it. It is not run late
/// (owner, 2026-12-30: "yes - just document it").
pub const SKIP_MISSED: &str = "missed";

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

/// The runs of `routine` that were due from `first` to `last` were not
/// started in any of `spaces`: one row for each, in the transaction that
/// moves the schedule past them.
pub(crate) async fn record_missed(
    tx: &TxConn,
    spaces: impl Iterator<Item = &SpaceId>,
    (routine, version): (&str, &str),
    (first, last): (u64, u64),
    count: u64,
    at: u64,
) -> Result<(), PoolError> {
    let key = sql_lit(&format!("missed-{first}-{last}:{routine}@{version}"));
    let (routine, reason) = (sql_lit(routine), sql_lit(SKIP_MISSED));
    let rows: Vec<String> = spaces
        .map(|s| {
            format!(
                "({}, {key}, {routine}, {reason}, {at}, {count})",
                sql_lit(&s.0)
            )
        })
        .collect();
    if rows.is_empty() {
        return Ok(());
    }
    tx.rows(&format!(
        "INSERT INTO \"$routineskips\" \
           (\"space\", \"run_key\", \"routine\", \"reason\", \"at\", \"count\") \
         VALUES {} ON CONFLICT (\"space\", \"run_key\") DO NOTHING",
        rows.join(", ")
    ))
    .await
    .map(|_| ())
}
