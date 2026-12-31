//! **The backfill worker** (`plan-versions.md` increment 10b;
//! `plan-backfill-dual-writes.md` steps B1, B3, B6).
//!
//! A step that fills a new required field (B2), or makes an optional field
//! required (B5), runs in three parts on one database:
//!
//! 1. **Expand.** The column lands nullable, with the step's other
//!    statements (`schema_apply::triage_counted`).
//! 2. **Backfill.** This worker fills it in chunks, each chunk and its
//!    cursor in one transaction, so a kill between them is impossible.
//! 3. **Contract.** After verify, `SET NOT NULL` (`Triaged::after`).
//!
//! # The cursor: `$backfills`
//!
//! One row per `(step, entity, field, space)` in the database the rows are
//! in: the last `($space, id)` done, rows done and total, attempts and the last
//! error, the state (`running`, `done`, `dead`). `$backfill_spaces` holds
//! each space's row count and running content hash, so verify does not
//! start over. Both travel with the tenant's database: a restore, an
//! export, a move.
//!
//! `space` is `''` for a walk of the whole table. A function fill on the
//! deployment's own database walks one space's rows instead
//! ([`Backfill::space`]): each tenant there moves on its own, and one may
//! be on one version while another is on the next.
//!
//! # A chunk
//!
//! In one transaction, under `backfill.chunk_timeout` as both the
//! statement and the lock timeout:
//!
//! 1. the database's backfill lock, tried and never waited for (a second
//!    worker answers [`BackfillRefusal::Busy`]);
//! 2. the next `backfill.chunk_rows` rows after the cursor, in
//!    `($space, id)` order;
//! 3. `UPDATE` each whose column is null to the mapping over its own
//!    columns (an Ordo expression lowered by `ordo_schema::check`, never SQL
//!    from a person), or to what the backfill function answered;
//! 4. each row's new value folded into its space's content hash
//!    ([`ordo_commandlog::backfill_row_hash`]);
//! 5. the cursor advanced; commit.
//!
//! A chunk that fails is retried with half the rows. `backfill.max_attempts`
//! (5) failures in a row mark the cursor `dead`, naming the last error. An
//! explicit run again retries a dead cursor from where it stopped.
//!
//! # Verify and the audit record (B3)
//!
//! Verify reads the whole table once: no row is left null, a mapping over a
//! new column (B2) equals the column on every row, and each space's count
//! and content hash recompute to what the chunks recorded. A mismatch names
//! the first row.
//!
//! Then the audit record, by the kind the plan states (ruled 2026-09-08 and
//! 2026-09-20):
//!
//! - **summarised** (the default): one group per space, no commands, trailer
//!   `0x04` with the step, the mapping, the row count and the content hash.
//!   Old values come back only from a backup.
//! - **images**: written with each chunk instead, one group per space per
//!   chunk, each converge carrying the row's full before and after images.
//!
//! Both are attributed `system:backfill`, and `done` is written in the same
//! transaction as the summaries, so a run again never writes them twice.
//!
//! # Backfill functions (B6, D16)
//!
//! A step may fill a field with a backend function of the version it goes
//! to. The worker calls it once per chunk: rows in (each row's fields), one
//! value per row out. It runs with the limits of any function. **Ruled
//! 2026-11-23 (Q14):** it may use secrets and call out only as the plan
//! declares, and the plan shows both ([`BackfillFunctions`] is handed the
//! declared lists and nothing else).
//!
//! A value is written only where the row's `rev` is still the one the
//! chunk read, so a row written while the function ran waits for the next
//! walk. A reverse function (`schema_apply::REVERSE_FILL_CODE`) fills an
//! old column over the rows whose `rev` moved since
//! [`Backfill::mark_revisions`] recorded them (build 2).
//!
//! # Live writes (increment 11a)
//!
//! A tenant that moves keeps writing while the worker runs. The move
//! overlay (`ordo_exec::overlay`) sets each written row's new column by the
//! same mapping in the write's own transaction, so the worker and a write
//! agree whichever runs second. A rename (B4) copies every row, since its
//! new column may hold its default. Verify under live writes
//! ([`Backfill::verify_live_and_close`]) checks the mapping on every row and
//! records the count and hash it reads, rather than comparing them with the
//! chunks', which live writes change by design.

use ordo_exec::CommandLogTx;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use ordo_commandlog::{
    backfill_row_hash, Actor, BackfillAudit, BackfillRecord, Command, CommandGroup, CommandId,
    CommandKind, SpaceId, Timestamp, BACKFILL_COMPONENT,
};
use ordo_exec::chain_agreement::Db;
use ordo_exec::creators::{Creators, LogUnread};
use ordo_exec::{sql_lit, OpClass, Pool, PoolError};
use ordo_schema::ddl::q;
use serde_json::{json, Value};

use crate::creator_grants::{self, CreatorGrants, OwnersOnly};
use crate::schema_apply::{BackfillStep, FillMapping};

/// `$backfills`, `$backfill_spaces` and `$backfill_failures`, in the
/// database the rows are in.
///
/// `$backfill_failures` is **the list** (owner ruling 2026-11-30, ask 2):
/// one row per row a backfill function failed on, by tenant (`space`) and
/// row id, with the failure's class and a reason that never holds a value.
/// `outcome` is `listed` (the row is still empty, and the step does not
/// finish while it is) or `fallback` (the row took the plan's `else`
/// value, kept as the record of it).
pub const BACKFILLS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$backfills\" ( \
  \"step\" text NOT NULL, \
  \"entity\" text NOT NULL, \
  \"field\" text NOT NULL, \
  \"mapping\" text NOT NULL, \
  \"audit\" text NOT NULL, \
  \"cursor_space\" text, \
  \"cursor_id\" text, \
  \"rows_done\" bigint NOT NULL DEFAULT 0, \
  \"rows_total\" bigint NOT NULL DEFAULT 0, \
  \"attempts\" integer NOT NULL DEFAULT 0, \
  \"last_error\" text, \
  \"state\" text NOT NULL DEFAULT 'running', \
  \"started_at\" bigint NOT NULL, \
  \"updated_at\" bigint NOT NULL, \
  \"space\" text NOT NULL DEFAULT '' \
); \
CREATE TABLE IF NOT EXISTS \"$backfill_spaces\" ( \
  \"step\" text NOT NULL, \
  \"entity\" text NOT NULL, \
  \"field\" text NOT NULL, \
  \"space\" text NOT NULL, \
  \"rows\" bigint NOT NULL DEFAULT 0, \
  \"hash\" text NOT NULL, \
  PRIMARY KEY (\"step\", \"entity\", \"field\", \"space\") \
); \
CREATE TABLE IF NOT EXISTS \"$backfill_failures\" ( \
  \"step\" text NOT NULL, \
  \"entity\" text NOT NULL, \
  \"field\" text NOT NULL, \
  \"space\" text NOT NULL, \
  \"row_id\" text NOT NULL, \
  \"outcome\" text NOT NULL, \
  \"class\" text NOT NULL, \
  \"reason\" text NOT NULL, \
  \"attempts\" integer NOT NULL DEFAULT 1, \
  \"at\" bigint NOT NULL, \
  PRIMARY KEY (\"step\", \"entity\", \"field\", \"space\", \"row_id\") \
); \
CREATE TABLE IF NOT EXISTS \"$move_revs\" ( \
  \"step\" text NOT NULL, \
  \"entity\" text NOT NULL, \
  \"field\" text NOT NULL, \
  \"space\" text NOT NULL, \
  \"id\" text NOT NULL, \
  \"rev\" bigint NOT NULL, \
  PRIMARY KEY (\"step\", \"entity\", \"field\", \"space\", \"id\") \
)";

/// **`$backfills` by space** (board task
/// `evolution-3-refusals-still-in-place`, ask 2): a function fill on the
/// deployment's own database walks one space's rows, so its cursor is kept
/// per `(step, entity, field, space)`. `space` is `''` for a walk of the
/// whole table, as every row made before the column was.
///
/// A table made before it had its key on `(step, entity, field)`. These
/// statements change it in place, each idempotent as the platform tables'
/// are (`ordo_pool::platform_ddl`): the column, with `''` for the rows
/// already there; the old key dropped; the new key. Run by
/// [`ensure_tables`] only while the new key is missing.
pub const BACKFILLS_SPACE_DDL: &str = "\
ALTER TABLE \"$backfills\" ADD COLUMN IF NOT EXISTS \"space\" text NOT NULL DEFAULT ''; \
ALTER TABLE \"$backfills\" DROP CONSTRAINT IF EXISTS \"$backfills_pkey\"; \
CREATE UNIQUE INDEX IF NOT EXISTS \"$backfills_key\" \
  ON \"$backfills\" (\"step\", \"entity\", \"field\", \"space\")";

/// Make the backfill tables, and bring a `$backfills` made before
/// [`BACKFILLS_SPACE_DDL`] up to it. Its rows are kept: each is the walk of
/// a whole table, as before.
pub async fn ensure_tables(pool: &Pool) -> Result<(), PoolError> {
    pool.rows(BACKFILLS_DDL).await?;
    let keyed = pool
        .rows("SELECT to_regclass('\"$backfills_key\"') IS NOT NULL")
        .await?
        .first()
        .and_then(|r| r.first().cloned().flatten())
        .as_deref()
        == Some("t");
    if !keyed {
        pool.rows(BACKFILLS_SPACE_DDL).await?;
    }
    Ok(())
}

/// Why a caller with no keys fills no sealed column. Every server has them, so
/// it is a command that opened the database itself.
const NO_CUSTODY: &str = "there is no key custody here. A command run with `--direct` opens the \
     database itself and holds no key to seal with: run the same command through a server, with \
     `--host <h>` in place of `--direct`";

/// The advisory-lock namespace of a database's backfill lock: `"BKFL"`.
pub const BACKFILL_LOCK_NS: i32 = 0x424B_464C;

// ── settings ─────────────────────────────────────────────────────────────

/// The backfill settings (`plan-versions.md` §7), stored in
/// `$version_settings` beside the version and rollout settings (ruled
/// 2026-11-23, Q15) and set with `ordo versions set backfill.<name> <value>
/// --reason "..."` (`std.deployment.setVersionSetting`).
pub const CHUNK_ROWS_SETTING: &str = "backfill.chunk_rows";
pub const CHUNK_TIMEOUT_SETTING: &str = "backfill.chunk_timeout";
pub const MAX_ATTEMPTS_SETTING: &str = "backfill.max_attempts";
pub const BUDGET_SETTING: &str = "backfill.budget";
/// How many tenants' moves a rollout's turn runs at once (increment 11b
/// part 2; `plan-versions.md` §7, default 8).
pub const CONCURRENCY_SETTING: &str = "backfill.concurrency";
/// How many of those share one database at most (proposed in
/// `plan-backfill-dual-writes.md` §2, default 2), so the tenants of one
/// database do not take its whole pool.
pub const PER_DATABASE_SETTING: &str = "backfill.per_database";
/// **The rows a backfill function may fail on before the fill stops**
/// (owner ruling 2026-11-30, ask 3; default 20). Each is listed in
/// `$backfill_failures`, and the step does not finish while one is.
pub const MAX_FAILED_ROWS_SETTING: &str = "backfill.max_failed_rows";
/// How many times a backfill function's call is asked again after a
/// timeout, a failed outside call or a busy engine (ask 2; default 3).
pub const FUNCTION_RETRIES_SETTING: &str = "backfill.function_retries";
/// The wait before the first of those, doubled before each next (default
/// 1 second).
pub const FUNCTION_BACKOFF_SETTING: &str = "backfill.function_backoff";
/// **The longest a move with a backfill function holds the tenant's
/// writes at its switch** (owner ruling 2026-12-02, board task
/// `backfill-functions-the-10-choices-left` ask 5; default 10 seconds).
/// The hold lets a last catch-up fill the rows written since the one
/// before, so the new version never serves an empty required field. Past
/// it the switch is abandoned, the writes are released and the tenant
/// stays on the version before (`switch_hold_exceeded`).
pub const SWITCH_HOLD_MAX_SETTING: &str = "backfill.switch_hold_max";

pub const SETTINGS: [&str; 10] = [
    CHUNK_ROWS_SETTING,
    CHUNK_TIMEOUT_SETTING,
    MAX_ATTEMPTS_SETTING,
    BUDGET_SETTING,
    CONCURRENCY_SETTING,
    PER_DATABASE_SETTING,
    MAX_FAILED_ROWS_SETTING,
    FUNCTION_RETRIES_SETTING,
    FUNCTION_BACKOFF_SETTING,
    SWITCH_HOLD_MAX_SETTING,
];

/// The most rows one run may list before it stops.
pub const MAX_FAILED_ROWS: u32 = 10_000;
/// The most retries of one function call.
pub const MAX_FUNCTION_RETRIES: u32 = 20;
/// The longest first wait before a retry, in seconds.
pub const MAX_FUNCTION_BACKOFF: i64 = 600;
/// The longest hold at a switch `backfill.switch_hold_max` takes, in
/// seconds.
pub const MAX_SWITCH_HOLD: i64 = 600;

/// The most moves a turn runs at once, and the most in one database.
pub const MAX_CONCURRENCY: u32 = 64;

/// The most rows one chunk may take. A chunk is one transaction.
pub const MAX_CHUNK_ROWS: u32 = 100_000;

/// The full name of a backfill setting from what a person typed:
/// `backfill.chunk_rows`, `chunk_rows` or `chunk-rows`.
pub fn setting_name(text: &str) -> Option<&'static str> {
    let t = text.trim();
    let t = t.strip_prefix("backfill.").unwrap_or(t).replace('-', "_");
    SETTINGS
        .into_iter()
        .find(|s| s.strip_prefix("backfill.") == Some(t.as_str()))
}

/// Check a value for `setting` and answer it as stored. `None` clears it.
pub fn check_setting(
    setting: &str,
    value: Option<&str>,
) -> Result<Option<String>, BackfillRefusal> {
    let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let bad = |why: &str| BackfillRefusal::Setting {
        setting: setting.to_string(),
        value: v.chars().take(40).collect(),
        why: why.to_string(),
    };
    let count = |lo: u32, hi: u32| match v.parse::<u32>() {
        Ok(n) if (lo..=hi).contains(&n) => Some(n.to_string()),
        _ => None,
    };
    match setting {
        CHUNK_ROWS_SETTING => count(1, MAX_CHUNK_ROWS).map(Some).ok_or_else(|| {
            bad(&format!(
                "it is a whole number of rows, 1 to {MAX_CHUNK_ROWS}"
            ))
        }),
        MAX_ATTEMPTS_SETTING => count(1, 100)
            .map(Some)
            .ok_or_else(|| bad("it is a whole number of chunks, 1 to 100")),
        CONCURRENCY_SETTING | PER_DATABASE_SETTING => {
            count(1, MAX_CONCURRENCY).map(Some).ok_or_else(|| {
                bad(&format!(
                    "it is a whole number of moves at once, 1 to {MAX_CONCURRENCY}"
                ))
            })
        }
        BUDGET_SETTING if v == "none" => Ok(None),
        BUDGET_SETTING => count(1, u32::MAX)
            .map(Some)
            .ok_or_else(|| bad("it is a whole number of chunks, 1 or more, or `none`")),
        CHUNK_TIMEOUT_SETTING => match crate::windows::parse_length(v) {
            Ok(n) if (1..=3_600).contains(&n) => Ok(Some(n.to_string())),
            _ => Err(bad(
                "it is a length from 1 second to 1 hour, like `20s` or `2m`",
            )),
        },
        MAX_FAILED_ROWS_SETTING => count(1, MAX_FAILED_ROWS).map(Some).ok_or_else(|| {
            bad(&format!(
                "it is a whole number of rows, 1 to {MAX_FAILED_ROWS}"
            ))
        }),
        FUNCTION_RETRIES_SETTING => count(0, MAX_FUNCTION_RETRIES).map(Some).ok_or_else(|| {
            bad(&format!(
                "it is a whole number of retries, 0 to {MAX_FUNCTION_RETRIES}"
            ))
        }),
        FUNCTION_BACKOFF_SETTING => match crate::windows::parse_length(v) {
            Ok(n) if (0..=MAX_FUNCTION_BACKOFF).contains(&n) => Ok(Some(n.to_string())),
            _ => Err(bad(&format!(
                "it is a length from 0 seconds to {} minutes, like `1s` or `30s`",
                MAX_FUNCTION_BACKOFF / 60
            ))),
        },
        SWITCH_HOLD_MAX_SETTING => match crate::windows::parse_length(v) {
            Ok(n) if (1..=MAX_SWITCH_HOLD).contains(&n) => Ok(Some(n.to_string())),
            _ => Err(bad(&format!(
                "it is a length from 1 second to {} minutes, like `10s` or `1m`",
                MAX_SWITCH_HOLD / 60
            ))),
        },
        _ => Err(bad(&format!(
            "there is no such backfill setting; there are {}",
            SETTINGS.join(", ")
        ))),
    }
}

/// The database statement timeout's setting: every pooled connection's
/// bound, which a held write waits under.
pub const STATEMENT_TIMEOUT_SETTING: &str = "ORDO_PG_STATEMENT_TIMEOUT_MS";

/// **A hold at the switch must end before a held write times out**: a
/// write waits at the hold under the database statement timeout
/// (`timeout`, `None` when it is off), so `backfill.switch_hold_max` at or
/// above it is refused, naming both settings.
pub fn check_hold_under_timeout(
    hold: Duration,
    timeout: Option<Duration>,
) -> Result<(), BackfillRefusal> {
    match timeout {
        Some(t) if hold >= t => Err(BackfillRefusal::Setting {
            setting: SWITCH_HOLD_MAX_SETTING.to_string(),
            value: format!("{}s", hold.as_secs()),
            why: format!(
                "it must be under the database statement timeout, {} ms \
                 (`{STATEMENT_TIMEOUT_SETTING}`), or a held write times out instead \
                 of waiting. Lower it, or raise `{STATEMENT_TIMEOUT_SETTING}`",
                t.as_millis()
            ),
        }),
        _ => Ok(()),
    }
}

/// The worker's settings (`plan-versions.md` §7). A stored step reads them
/// from `$version_settings` ([`stored_settings`]); unset ones are
/// [`BackfillSettings::default`], the plan's defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfillSettings {
    /// `backfill.chunk_rows`: rows per chunk.
    pub chunk_rows: u32,
    /// `backfill.chunk_timeout`: one chunk's statement and lock timeout.
    pub chunk_timeout: Duration,
    /// Failures in a row before the cursor is `dead`.
    pub max_attempts: u32,
    /// `backfill.budget`: chunks one run may take before it pauses. `None`
    /// runs to the end. A paused backfill resumes from its cursor.
    pub budget: Option<u32>,
    /// `backfill.concurrency`: tenants a rollout's turn moves at once.
    pub concurrency: u32,
    /// `backfill.per_database`: of those, the most in one database.
    pub per_database: u32,
    /// `backfill.max_failed_rows`: rows a function fill lists in one run
    /// before it stops.
    pub max_failed_rows: u32,
    /// `backfill.function_retries`: asks again of a call that timed out,
    /// whose outside call failed, or that found the engine busy.
    pub function_retries: u32,
    /// `backfill.function_backoff`: the wait before the first retry,
    /// doubled before each next.
    pub function_backoff: Duration,
    /// `backfill.switch_hold_max`: the longest a function move holds the
    /// tenant's writes at its switch.
    pub switch_hold_max: Duration,
}

impl Default for BackfillSettings {
    fn default() -> Self {
        BackfillSettings {
            chunk_rows: 1000,
            chunk_timeout: Duration::from_secs(20),
            max_attempts: 5,
            budget: None,
            concurrency: 8,
            per_database: 2,
            max_failed_rows: 20,
            function_retries: 3,
            function_backoff: Duration::from_secs(1),
            switch_hold_max: Duration::from_secs(10),
        }
    }
}

impl BackfillSettings {
    /// As the settings op answers them.
    pub fn to_json(&self) -> Value {
        json!({
            "chunkRows": self.chunk_rows,
            "chunkTimeout": self.chunk_timeout.as_secs(),
            "maxAttempts": self.max_attempts,
            "budget": self.budget,
            "concurrency": self.concurrency,
            "perDatabase": self.per_database,
            "maxFailedRows": self.max_failed_rows,
            "functionRetries": self.function_retries,
            "functionBackoff": self.function_backoff.as_secs(),
            "switchHoldMax": self.switch_hold_max.as_secs(),
        })
    }

    /// One stored value over the default. A value the checks would refuse
    /// (written by hand) reads as the default.
    fn with(&mut self, setting: &str, value: Option<&str>) {
        let d = BackfillSettings::default();
        let n = |v: Option<&str>| {
            v.and_then(|v| v.trim().parse::<u32>().ok())
                .filter(|n| *n >= 1)
        };
        match setting {
            CHUNK_ROWS_SETTING => {
                self.chunk_rows = n(value)
                    .map(|n| n.min(MAX_CHUNK_ROWS))
                    .unwrap_or(d.chunk_rows)
            }
            CHUNK_TIMEOUT_SETTING => {
                self.chunk_timeout = n(value)
                    .map(|s| Duration::from_secs(u64::from(s)))
                    .unwrap_or(d.chunk_timeout)
            }
            MAX_ATTEMPTS_SETTING => self.max_attempts = n(value).unwrap_or(d.max_attempts),
            BUDGET_SETTING => self.budget = n(value),
            CONCURRENCY_SETTING => {
                self.concurrency = n(value)
                    .map(|n| n.min(MAX_CONCURRENCY))
                    .unwrap_or(d.concurrency)
            }
            PER_DATABASE_SETTING => {
                self.per_database = n(value)
                    .map(|n| n.min(MAX_CONCURRENCY))
                    .unwrap_or(d.per_database)
            }
            MAX_FAILED_ROWS_SETTING => {
                self.max_failed_rows = n(value)
                    .map(|n| n.min(MAX_FAILED_ROWS))
                    .unwrap_or(d.max_failed_rows)
            }
            // These two take 0.
            FUNCTION_RETRIES_SETTING => {
                self.function_retries = value
                    .and_then(|v| v.trim().parse::<u32>().ok())
                    .map(|n| n.min(MAX_FUNCTION_RETRIES))
                    .unwrap_or(d.function_retries)
            }
            FUNCTION_BACKOFF_SETTING => {
                self.function_backoff = value
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .map(|s| Duration::from_secs(s.min(MAX_FUNCTION_BACKOFF as u64)))
                    .unwrap_or(d.function_backoff)
            }
            SWITCH_HOLD_MAX_SETTING => {
                self.switch_hold_max = n(value)
                    .map(|s| Duration::from_secs(u64::from(s).min(MAX_SWITCH_HOLD as u64)))
                    .unwrap_or(d.switch_hold_max)
            }
            _ => {}
        }
    }
}

/// The backfill settings as stored in `$version_settings`. Unset ones read
/// as their defaults; so does a database with no settings table yet.
pub async fn stored_settings(pool: &Pool) -> Result<BackfillSettings, BackfillRefusal> {
    let rows = match pool
        .rows(
            "SELECT DISTINCT ON (\"setting\") \"setting\", \"value\" \
             FROM \"$version_settings\" WHERE \"setting\" LIKE 'backfill.%' \
             ORDER BY \"setting\", \"seq\" DESC",
        )
        .await
    {
        Ok(r) => r,
        Err(e) if e.is_missing_table() => return Ok(BackfillSettings::default()),
        Err(e) => return Err(e.into()),
    };
    let mut out = BackfillSettings::default();
    for r in rows {
        let (Some(Some(name)), value) = (r.first().cloned(), r.get(1).cloned().flatten()) else {
            continue;
        };
        out.with(&name, value.as_deref());
    }
    Ok(out)
}

/// **Change one backfill setting**, or clear it with `None`, with who and
/// why (Q15). Checked first ([`check_setting`]); written beside the version
/// settings under the pin lock. `true` when it changed.
pub async fn set_setting(
    pool: &Pool,
    setting: &str,
    value: Option<&str>,
    actor: &str,
    reason: &str,
    at: u64,
) -> Result<(bool, BackfillSettings), BackfillRefusal> {
    let reason = crate::versions::check_reason(reason)
        .map_err(|e| BackfillRefusal::Reason(e.to_string()))?;
    let Some(name) = setting_name(setting) else {
        return Err(BackfillRefusal::Setting {
            setting: setting.chars().take(60).collect(),
            value: value.unwrap_or_default().chars().take(40).collect(),
            why: format!(
                "there is no such backfill setting; there are {}",
                SETTINGS.join(", ")
            ),
        });
    };
    let value = check_setting(name, value)?;
    if let (SWITCH_HOLD_MAX_SETTING, Some(v)) = (name, value.as_deref()) {
        let secs = v.parse::<u64>().unwrap_or(0);
        check_hold_under_timeout(Duration::from_secs(secs), pool.limits().statement_timeout)?;
    }
    pool.rows(crate::versions::SETTINGS_DDL).await?;
    let tx = pool.begin().await?;
    tx.rows(&format!(
        "SELECT pg_advisory_xact_lock({}, 0)",
        crate::versions::PIN_LOCK_NS
    ))
    .await?;
    let now = tx
        .rows(&format!(
            "SELECT \"value\" FROM \"$version_settings\" WHERE \"setting\" = {} \
             ORDER BY \"seq\" DESC LIMIT 1",
            sql_lit(name)
        ))
        .await?;
    let current = now.first().and_then(|r| r.first().cloned().flatten());
    // Unchanged: the same value, or clearing what was never set.
    if current == value {
        tx.rollback().await?;
        return Ok((false, stored_settings(pool).await?));
    }
    tx.rows(&format!(
        "INSERT INTO \"$version_settings\" (\"setting\", \"value\", \"actor\", \"reason\", \"at\") \
         VALUES ({}, {}, {}, {}, {at})",
        sql_lit(name),
        value.as_deref().map(sql_lit).unwrap_or_else(|| "NULL".into()),
        sql_lit(actor),
        sql_lit(&reason),
    ))
    .await?;
    tx.commit().await?;
    Ok((true, stored_settings(pool).await?))
}

// ── the typed error ──────────────────────────────────────────────────────

/// Why a backfill did not finish. One typed error (rule 9);
/// `crate::evolve` turns it into the step's refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackfillRefusal {
    /// Another worker holds this database's backfill lock. Try again.
    Busy,
    /// `max_attempts` chunks failed in a row. The cursor is `dead` and
    /// stays where the last good chunk left it.
    Dead {
        entity: String,
        field: String,
        attempts: u32,
        last_error: String,
    },
    /// Verify found a row that is not what the backfill wrote.
    Verify {
        entity: String,
        field: String,
        /// `space/id` of the first such row, when there is one.
        row: Option<String>,
        why: String,
    },
    /// The backfill function could not be called at all: no runner on
    /// this node, no such function, the engine. Nothing was listed.
    Function { name: String, why: String },
    /// **The function failed on rows, and they are listed** (owner ruling
    /// 2026-11-30, asks 2 and 3). The step does not finish while the list
    /// holds a row. `capped` when the run stopped at
    /// `backfill.max_failed_rows`.
    Listed {
        entity: String,
        field: String,
        function: String,
        rows: i64,
        capped: Option<u32>,
    },
    /// **Rows that reach no root** (B9, `forward-gaps` ask 5): written
    /// since the pre-check. Each line names a row and what is wrong.
    TreeBroken {
        entity: String,
        lines: Vec<String>,
        fix: String,
    },
    /// A sealed backfill (increment 13) could not take a key lease, seal
    /// or open a value. Names the space, never a value.
    Seal { space: String, why: String },
    /// The step gives each row to who made it (A6), and a tenant's command
    /// log could not be read for that: it does not verify, or a newer Ordo
    /// wrote an entry. Names the space and the entry, never what it holds.
    LogUnread { entity: String, why: String },
    /// A database fault outside a chunk.
    Store(String),
    /// A backfill setting's value is not one it takes.
    Setting {
        setting: String,
        value: String,
        why: String,
    },
    /// A setting change without a usable reason.
    Reason(String),
}

impl BackfillRefusal {
    pub fn class(&self) -> &'static str {
        match self {
            BackfillRefusal::Busy => "backfill_busy",
            BackfillRefusal::Dead { .. } => "backfill_dead",
            BackfillRefusal::Verify { .. } => "backfill_verify_failed",
            BackfillRefusal::Function { .. } => "backfill_function_failed",
            BackfillRefusal::Listed { .. } => "backfill_rows_listed",
            BackfillRefusal::TreeBroken { .. } => "tree_rows_broken",
            BackfillRefusal::Seal { .. } => "backfill_seal_failed",
            BackfillRefusal::LogUnread { .. } => "creator_log_unread",
            BackfillRefusal::Store(_) => "store_failed",
            BackfillRefusal::Setting { .. } | BackfillRefusal::Reason(_) => "invalid_param",
        }
    }

    /// As the door answers it, `what` saying what did not happen.
    pub fn to_exec_error(&self, what: &str) -> ordo_api::ExecError {
        use ordo_api::ErrorCode;
        let message = format!("{what}: {self}");
        match self {
            BackfillRefusal::Setting { .. } | BackfillRefusal::Reason(_) => {
                ordo_api::ExecError::new(ErrorCode::InvalidParam, message)
            }
            _ => ordo_api::ExecError::new(ErrorCode::SpaceUnavailable, message),
        }
    }

    /// Asking again unchanged may succeed.
    pub fn transient(&self) -> bool {
        matches!(self, BackfillRefusal::Busy | BackfillRefusal::Store(_))
    }
}

impl From<PoolError> for BackfillRefusal {
    fn from(e: PoolError) -> Self {
        BackfillRefusal::Store(e.to_string())
    }
}

impl std::fmt::Display for BackfillRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BackfillRefusal::Busy => write!(
                f,
                "backfill_busy: another worker is running a backfill on this database. Run \
                 the step again when it ends; it resumes from its cursor"
            ),
            BackfillRefusal::Dead {
                entity,
                field,
                attempts,
                last_error,
            } => write!(
                f,
                "backfill_dead: the backfill of `{entity}.{field}` failed {attempts} chunks in \
                 a row and stopped at its cursor. The last error: {last_error}. Fix the cause \
                 (a database that refuses the write, a chunk too slow for \
                 `backfill.chunk_timeout`, which `ordo versions set backfill.chunk_timeout \
                 <length> --reason \"...\"` raises), then run the step again: `ordo evolve \
                 --from <version> --to <version> --run`, or `ordo evolve --tenant <id>` for a \
                 tenant. It retries from the cursor"
            ),
            BackfillRefusal::Verify {
                entity,
                field,
                row,
                why,
            } => write!(
                f,
                "backfill_verify_failed: `{entity}.{field}` {why}{}. The column was not made \
                 required and the database still serves the version before the step. Run the \
                 step again to fill it again from the start",
                row.as_deref()
                    .map(|r| format!(" (first row: {r})"))
                    .unwrap_or_default()
            ),
            BackfillRefusal::TreeBroken { entity, lines, fix } => write!(
                f,
                "tree_rows_broken: rows of `{entity}` reach no root, so it is not a tree: {}. \
                 The version before the step still serves. To go on, {fix}. Then run the step \
                 again: `ordo evolve --from <version> --to <version> --run`, or `ordo evolve \
                 --tenant <id>` for a tenant",
                lines.join("; ")
            ),
            BackfillRefusal::Function { name, why } => write!(
                f,
                "backfill_function_failed: backfill function `{name}` could not be called: \
                 {why}. No row was filled or listed. Fix it, then run the step again: `ordo \
                 evolve --from <version> --to <version> --run`, or `ordo evolve --tenant <id>` \
                 for a tenant"
            ),
            BackfillRefusal::Listed {
                entity,
                field,
                function,
                rows,
                capped,
            } => write!(
                f,
                "backfill_rows_listed: backfill function `{function}` failed on {rows} row(s) \
                 of `{entity}.{field}`, each listed with its reason{}. The step does not finish \
                 while a row is listed, so `{entity}.{field}` is not made required. Read the \
                 list with `ordo evolve --failures` (add `--tenant <id>` for a tenant). Fix \
                 those rows or the function, then run the step again (`ordo evolve --from \
                 <version> --to <version> --run`, or `ordo evolve --tenant <id>`): it retries \
                 only the listed rows and any still empty. Or declare a value for such rows in \
                 the plan: `--fill {entity}.{field}=fn {function} else <expression>`",
                match capped {
                    Some(n) => format!(
                        ". The fill stopped early at `backfill.max_failed_rows` ({n}); `ordo \
                         versions set backfill.max_failed_rows <n> --reason \"...\"` changes it"
                    ),
                    None => String::new(),
                }
            ),
            BackfillRefusal::Seal { space, why } => write!(
                f,
                "backfill_seal_failed: space `{space}`: {why}. Nothing in the chunk was \
                 sealed, and the plaintext column is kept. Run the step again on a node with \
                 the deployment's key custody; it resumes from its cursor"
            ),
            BackfillRefusal::LogUnread { entity, why } => write!(
                f,
                "creator_log_unread: `{entity}` gains `acl`, and who made each row is read from \
                 the tenant's command log, which cannot be trusted: {why}. No row of the chunk \
                 was given to anyone, and the version before the step still serves. `ordo verify` \
                 checks the log. Run the step again on the newest Ordo once the log verifies, or \
                 leave this tenant on the version it serves"
            ),
            BackfillRefusal::Store(e) => write!(f, "store_failed: {e}"),
            BackfillRefusal::Setting {
                setting,
                value,
                why,
            } => write!(
                f,
                "{setting} `{value}` is not one: {why}. `ordo versions set {setting} <value> \
                 --reason \"...\"` sets it"
            ),
            BackfillRefusal::Reason(why) => write!(f, "{why}"),
        }
    }
}

// ── backfill functions (B6) ──────────────────────────────────────────────

/// What a backfill function is handed, once per call.
#[derive(Debug, Clone)]
pub struct FunctionChunk {
    /// The version the step goes to: the function is its.
    pub version: String,
    pub name: String,
    /// The space the call's rows are in. A chunk spanning spaces is called
    /// once per space.
    pub space: String,
    /// `{"rows": [{"id": ..., <field>: ...}, ...]}`. A sealed field holds
    /// `{"$sealed": n}`: a handle, never the value (owner ruling
    /// 2026-11-30, ask 4).
    pub input: Value,
    /// What the plan declares it may use (Q14). Nothing else.
    pub secrets: Vec<String>,
    pub hosts: Vec<String>,
    /// The values the handles name, by `n`. They stay in the host: the
    /// code reaches one only through `ctx.sealed`, as a header to a
    /// declared host, as it does a sealed field an op answered.
    pub held: Vec<Vec<u8>>,
    /// The entity's sealed fields: where in each row a handle is.
    pub sealed_fields: Vec<String>,
}

/// **Why a backfill function's call failed**, as the fill reads it (owner
/// ruling 2026-11-30, ask 2). One typed error for the one service (rule 9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FunctionFailure {
    /// The call could not be made: no such function, no stored code, the
    /// engine. Not the rows' fault; the fill stops, naming it.
    Unavailable(String),
    /// May pass if asked again: a timeout (`timeout`), a failed outside
    /// call (`outside_call`), a busy engine (`busy`). Asked again with
    /// backoff, `backfill.function_retries` times.
    Transient { class: String, message: String },
    /// The function failed on what it was given: it threw (`threw`), its
    /// answer was not JSON (`bad_output`), it ran out of memory
    /// (`out_of_memory`), its input was too large (`bad_input`).
    Failed { class: String, message: String },
}

/// Runs a backfill function. The host's is
/// `crate::functions::HostFunctions`; a test may give its own.
#[async_trait::async_trait]
pub trait BackfillFunctions: Send + Sync {
    /// The function's answer: `{"values": [v0, v1, ...]}`, one per row, in
    /// the order given.
    async fn call(&self, chunk: FunctionChunk) -> Result<Value, FunctionFailure>;
}

/// **One entry of the list**: a row a backfill function failed on, or one
/// that took the plan's fallback. Never the row's value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedRow {
    pub step: String,
    pub entity: String,
    pub field: String,
    /// The tenant the row is in.
    pub space: String,
    pub row: String,
    /// `listed`, or `fallback`.
    pub outcome: String,
    /// `threw`, `timeout`, `outside_call`, `busy`, `out_of_memory`,
    /// `bad_output`, `bad_input`, `wrong_count`, `null`, `wrong_type`.
    pub class: String,
    pub reason: String,
    /// Runs that failed on it.
    pub attempts: i64,
    pub at: i64,
}

impl ListedRow {
    pub fn to_json(&self) -> Value {
        json!({
            "step": self.step, "entity": self.entity, "field": self.field,
            "space": self.space, "row": self.row, "outcome": self.outcome,
            "class": self.class, "reason": self.reason, "attempts": self.attempts,
            "at": self.at,
        })
    }
}

/// **The list of a database** (`ordo evolve --failures`): every row a
/// backfill function failed on, then every row that took a fallback. With
/// `space`, one tenant's. A database no backfill ran on answers none.
pub async fn failures(
    pool: &Pool,
    space: Option<&str>,
    limit: i64,
) -> Result<Vec<ListedRow>, BackfillRefusal> {
    let rows = match pool
        .rows(&format!(
            "SELECT \"step\", \"entity\", \"field\", \"space\", \"row_id\", \"outcome\", \
             \"class\", \"reason\", \"attempts\", \"at\" FROM \"$backfill_failures\" {} \
             ORDER BY \"outcome\" DESC, \"entity\", \"field\", \"space\", \"row_id\" LIMIT {}",
            space
                .map(|s| format!("WHERE \"space\" = {}", sql_lit(s)))
                .unwrap_or_default(),
            limit.max(1)
        ))
        .await
    {
        Ok(r) => r,
        Err(e) if e.is_missing_table() => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    Ok(rows.iter().map(|r| listed_row(r)).collect())
}

fn listed_row(r: &[Option<String>]) -> ListedRow {
    let g = |i: usize| r.get(i).cloned().flatten().unwrap_or_default();
    ListedRow {
        step: g(0),
        entity: g(1),
        field: g(2),
        space: g(3),
        row: g(4),
        outcome: g(5),
        class: g(6),
        reason: g(7),
        attempts: g(8).parse().unwrap_or(0),
        at: g(9).parse().unwrap_or(0),
    }
}

/// One row a function fill reads: its space, id and image, by the version
/// the step goes to. A sealed field's image value is
/// `SealedRef(slot)`, `slot` indexing the chunk's opened values.
struct FnRow {
    space: String,
    id: String,
    /// The row's `rev` when it was read: the write lands only on that
    /// revision, so a row written while the function ran is left for the
    /// next walk, never filled from what it held before.
    rev: Option<String>,
    img: ordo_commandlog::Image,
}

/// What became of one row of a function chunk.
#[derive(Debug, Clone)]
enum RowOutcome {
    /// Write this SQL value.
    Fill(String),
    /// Write the plan's fallback value, and list the row as `fallback`.
    Fallback {
        value: String,
        class: String,
        reason: String,
    },
    /// Leave it empty and list it.
    Failed { class: String, reason: String },
}

/// A sealed value's slot, written into the 16 bytes of a `SealedRef`.
fn slot_ref(n: usize) -> ordo_commandlog::Value {
    let mut h = [0u8; 16];
    h[..8].copy_from_slice(&(n as u64).to_le_bytes());
    ordo_commandlog::Value::SealedRef(h)
}

fn ref_slot(h: &[u8; 16]) -> usize {
    let mut b = [0u8; 8];
    b.copy_from_slice(&h[..8]);
    u64::from_le_bytes(b) as usize
}

/// Opens each sealed value a function fill reads, under its space's
/// migration lease, and keeps it in `plain`: the image holds its slot.
struct HoldSink<'a> {
    keys: &'a dyn ordo_crypto::KeyProvider,
    lease: &'a ordo_crypto::KeyLease,
    id: &'a str,
    plain: &'a mut Vec<Vec<u8>>,
}

impl ordo_schema::image::SealSink for HoldSink<'_> {
    fn seal_ref(
        &mut self,
        entity: &str,
        field: &str,
        _anchor: &str,
        envelope: &[u8],
    ) -> Result<ordo_commandlog::Value, ordo_schema::image::ImageError> {
        let open = self
            .keys
            .open_at(
                self.lease,
                entity,
                field,
                ordo_crypto::Anchor::Row(self.id),
                envelope,
            )
            .map_err(|e| {
                ordo_schema::image::ImageError::Sink(format!(
                    "`{entity}.{field}` of row `{}` does not open: {e}",
                    self.id
                ))
            })?;
        self.plain.push(open);
        Ok(slot_ref(self.plain.len() - 1))
    }
}

// ── the worker ───────────────────────────────────────────────────────────

/// The actor of the group that records the grants an entity split copied
/// to its part (owner, 2026-11-29): the backfill worker, and the move's
/// step by its digest, `system:backfill:<step>`.
pub fn grant_copy_actor(step: &str) -> Actor {
    Actor::System(format!("{BACKFILL_COMPONENT}:{step}"))
}

/// One backfill to run on one database.
pub struct Backfill<'a> {
    pub pool: &'a Pool,
    /// The stored plan's digest: the step this backfill belongs to.
    pub step: &'a str,
    /// The version the step goes to.
    pub version: &'a str,
    pub fill: &'a BackfillStep,
    /// The entity as the version the step goes to declares it. Images and
    /// function inputs are read by it.
    pub entity: &'a ordo_schema::Entity,
    pub settings: &'a BackfillSettings,
    pub functions: Option<Arc<dyn BackfillFunctions>>,
    /// Key custody, for a sealed backfill (increment 13): one lease per
    /// space, `Purpose::Migration`. `None` refuses a seal.
    pub keys: Option<Arc<dyn ordo_crypto::KeyProvider>>,
    /// **The one space whose rows this walk fills**, or `None` for the
    /// whole table. A function fill on the deployment's own database is
    /// walked per tenant (board task `evolution-3-refusals-still-in-place`,
    /// ask 2): its cursor, its list, its hashes and its verify read that
    /// space's rows alone, and another space's rows are never touched.
    pub space: Option<&'a str>,
}

/// Where a backfill stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub state: String,
    pub rows_done: i64,
    pub rows_total: i64,
    /// Rows this run filled.
    pub rows_this_run: i64,
    /// Chunks this run committed.
    pub chunks: u32,
    pub cursor: Option<(String, String)>,
    pub attempts: u32,
    pub last_error: Option<String>,
    /// No row is left after the cursor: the backfill is ready to verify.
    /// `false` when a run stopped at its budget.
    pub ended: bool,
    /// A function fill: rows on the list, still empty.
    pub listed: i64,
    /// A function fill: rows that took the plan's fallback (`else`), as
    /// the list records them.
    pub fallbacks: Vec<ListedRow>,
    /// An entity that gains `acl`: what its rows were given
    /// ([`Backfill::access_report`]).
    pub access: Option<Value>,
}

impl Progress {
    pub fn finished(&self) -> bool {
        self.state == "done"
    }

    pub fn to_json(&self) -> Value {
        let mut j = json!({
            "state": self.state, "rowsDone": self.rows_done, "rowsTotal": self.rows_total,
            "rowsThisRun": self.rows_this_run, "chunks": self.chunks,
            "attempts": self.attempts, "lastError": self.last_error,
        });
        // Present only for a function fill that listed or fell back.
        if self.listed > 0 {
            j["listed"] = json!(self.listed);
        }
        if !self.fallbacks.is_empty() {
            j["fallbackRows"] = Value::Array(
                self.fallbacks
                    .iter()
                    .map(|r| json!({ "space": r.space, "row": r.row, "class": r.class }))
                    .collect(),
            );
        }
        if let Some(a) = &self.access {
            j["access"] = a.clone();
        }
        j
    }
}

/// Each tenant's command log as an `acl` step has read it, by the entity
/// and the space. Kept through a move, so the walk with writes held reads
/// only what was written since the walk before it.
pub type CreatorLogs = Arc<tokio::sync::Mutex<BTreeMap<(String, String), Creators>>>;

/// The list's outcome for a row only the tenant's owners reach.
const OWNERS_ONLY: &str = "owners_only";

/// What one chunk did.
enum Chunk {
    /// Rows after the cursor were filled; it moved.
    Advanced { rows: i64 },
    /// No row is left after the cursor.
    End,
    /// A function fill listed `backfill.max_failed_rows` rows this run and
    /// stopped. What it filled is kept; the cursor did not move.
    Capped { rows: i64 },
}

fn now() -> u64 {
    ordo_exec::clock::now_secs()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .filter_map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

fn unhex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

const SPACE: &str = ordo_schema::ddl::SPACE_COLUMN;

impl<'a> Backfill<'a> {
    /// This walk's row of `$backfills`.
    fn key(&self) -> String {
        format!(
            "\"step\" = {} AND \"entity\" = {} AND \"field\" = {} AND \"space\" = {}",
            sql_lit(self.step),
            sql_lit(&self.fill.entity),
            sql_lit(&self.fill.field),
            sql_lit(self.space.unwrap_or_default()),
        )
    }

    /// This walk's rows of `$backfill_spaces`, `$backfill_failures` and
    /// `$move_revs`, whose `space` is the row's: every space's, or the one
    /// it walks.
    fn rows_key(&self) -> String {
        self.key_of_rows(None)
    }

    /// [`Self::rows_key`] over alias `a`.
    fn key_of_rows(&self, a: Option<&str>) -> String {
        let a = a.map(|a| format!("{a}.")).unwrap_or_default();
        let mut k = format!(
            "{a}\"step\" = {} AND {a}\"entity\" = {} AND {a}\"field\" = {}",
            sql_lit(self.step),
            sql_lit(&self.fill.entity),
            sql_lit(&self.fill.field)
        );
        if let Some(s) = self.space {
            k.push_str(&format!(" AND {a}\"space\" = {}", sql_lit(s)));
        }
        k
    }

    /// What this walk's backfill lock is taken on: the field, and the space
    /// it walks, so two tenants of one database fill at once.
    fn lock_name(&self) -> String {
        match self.space {
            Some(s) => format!("{}/{}/{s}", self.fill.entity, self.fill.field),
            None => format!("{}/{}", self.fill.entity, self.fill.field),
        }
    }

    /// The rows this walk reads: those of its space, or every row.
    fn in_space(&self) -> String {
        match self.space {
            Some(s) => format!("{} = {}", q(SPACE), sql_lit(s)),
            None => "TRUE".into(),
        }
    }

    fn table(&self) -> String {
        q(&self.fill.entity)
    }

    fn col(&self) -> String {
        q(&self.fill.column)
    }

    /// The table the cursor walks: the old table of an entity rename's
    /// copy, or the table filled.
    fn source(&self) -> String {
        // A move through a link that is not unique walks the one side: each
        // chunk is a set of groups.
        if let Some(p) = self.fill.pick() {
            return q(&p.one);
        }
        if let Some((from, ..)) = self.fill.merge_from() {
            return q(from);
        }
        match (self.fill.copy_from(), self.fill.part_of()) {
            (Some(from), _) | (None, Some((from, _, _))) => q(from),
            (None, None) => self.table(),
        }
    }

    /// An entity split's moved columns: the part's physical columns but
    /// its key, its revision and its link.
    fn moved_columns(&self, link: &str) -> Vec<String> {
        ordo_schema::ddl::physical_columns(self.entity)
            .into_iter()
            .map(|c| c.name)
            .filter(|c| c != SPACE && c != "id" && c != "rev" && c != link)
            .collect()
    }

    /// What one row's content hash reads: the column filled, or a copied
    /// row whole.
    fn value(&self) -> String {
        if let Some(g) = self.fill.creator() {
            return g.granted_sql();
        }
        if let Some((_, _, columns, _)) = self.fill.merge_from() {
            return format!(
                "json_build_array({})::text",
                columns.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ")
            );
        }
        match (self.fill.copy_from(), self.fill.part_of()) {
            (Some(_), _) | (None, Some(_)) => format!("row_to_json({})::text", self.table()),
            (None, None) => format!("{}::text", self.col()),
        }
    }

    /// The copied columns of an entity rename: every physical column.
    fn copied_columns(&self) -> String {
        self.copied_pairs()
            .iter()
            .map(|(c, _)| q(c))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Each copied column of an entity rename, `(new table's, old
    /// table's)`: one name, but for an `acl` link renamed with its root,
    /// whose back-ref is named after it
    /// (`ordo_schema::acl_link_renamed_column`).
    fn copied_pairs(&self) -> Vec<(String, String)> {
        let renamed = self
            .fill
            .copy_from()
            .and_then(|from| ordo_schema::acl_link_renamed_column(self.entity, from));
        ordo_schema::ddl::physical_columns(self.entity)
            .into_iter()
            .map(|c| match &renamed {
                Some((new, old)) if *new == c.name => (c.name, old.clone()),
                _ => (c.name.clone(), c.name),
            })
            .collect()
    }

    /// The old table's columns of an entity rename's copy, in the order of
    /// [`Self::copied_columns`].
    fn copied_from_columns(&self) -> String {
        self.copied_pairs()
            .iter()
            .map(|(_, c)| q(c))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// `("$space", "id") > (cursor)` within this walk's space, or its
    /// space alone with no cursor.
    fn after(&self, cursor: &Option<(String, String)>) -> String {
        let past = match cursor {
            None => return self.in_space(),
            Some((s, i)) => format!("({}, \"id\") > ({}, {})", q(SPACE), sql_lit(s), sql_lit(i)),
        };
        match self.space {
            Some(_) => format!("{} AND {past}", self.in_space()),
            None => past,
        }
    }

    /// Make the tables and this backfill's row. Answers where it stands.
    pub async fn ensure(&self) -> Result<Progress, BackfillRefusal> {
        ensure_tables(self.pool).await?;
        // The chain the audit record goes to. A database that serves
        // writes has it already; this is idempotent.
        self.pool
            .rows(ordo_exec::commandlog::COMMANDLOG_DDL)
            .await?;
        let total = self
            .pool
            .rows(&format!(
                "SELECT count(*) FROM {} WHERE {}",
                self.source(),
                self.in_space()
            ))
            .await?
            .first()
            .and_then(|r| r.first().cloned().flatten())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let t = now();
        self.pool
            .rows(&format!(
                "INSERT INTO \"$backfills\" (\"step\", \"entity\", \"field\", \"mapping\", \
                 \"audit\", \"rows_total\", \"started_at\", \"updated_at\", \"space\") \
                 VALUES ({}, {}, {}, {}, {}, {total}, {t}, {t}, {}) \
                 ON CONFLICT (\"step\", \"entity\", \"field\", \"space\") DO NOTHING",
                sql_lit(self.step),
                sql_lit(&self.fill.entity),
                sql_lit(&self.fill.field),
                sql_lit(&self.fill.mapping.text()),
                sql_lit(self.fill.audit.as_str()),
                sql_lit(self.space.unwrap_or_default()),
            ))
            .await?;
        self.progress().await
    }

    /// Where this backfill stands, read from `$backfills`.
    pub async fn progress(&self) -> Result<Progress, BackfillRefusal> {
        let rows = self
            .pool
            .rows(&format!(
                "SELECT \"state\", \"rows_done\", \"rows_total\", \"cursor_space\", \
                 \"cursor_id\", \"attempts\", \"last_error\" FROM \"$backfills\" WHERE {}",
                self.key()
            ))
            .await?;
        let r = rows
            .first()
            .ok_or_else(|| BackfillRefusal::Store("the backfill has no `$backfills` row".into()))?;
        let g = |i: usize| r.get(i).cloned().flatten();
        Ok(Progress {
            state: g(0).unwrap_or_default(),
            rows_done: g(1).and_then(|s| s.parse().ok()).unwrap_or(0),
            rows_total: g(2).and_then(|s| s.parse().ok()).unwrap_or(0),
            rows_this_run: 0,
            chunks: 0,
            cursor: match (g(3), g(4)) {
                (Some(s), Some(i)) => Some((s, i)),
                _ => None,
            },
            attempts: g(5).and_then(|s| s.parse().ok()).unwrap_or(0),
            last_error: g(6),
            ended: g(0).as_deref() == Some("done"),
            listed: 0,
            fallbacks: Vec::new(),
            access: None,
        })
    }

    /// Start the walk over from the first row: the cursor, the count and
    /// each space's hash. The values filled stay, and a fill writes only
    /// what is empty, so a walk again fills only what is left: the rows a
    /// function failed on, and any a write added behind the cursor.
    pub async fn restart(&self) -> Result<(), BackfillRefusal> {
        let tx = self.pool.begin_for(OpClass::AddressedWrite).await?;
        tx.rows(&format!(
            "DELETE FROM \"$backfill_spaces\" WHERE {}",
            self.rows_key()
        ))
        .await?;
        tx.rows(&format!(
            "UPDATE \"$backfills\" SET \"cursor_space\" = NULL, \"cursor_id\" = NULL, \
             \"rows_done\" = 0, \"attempts\" = 0, \"state\" = 'running', \"updated_at\" = {} \
             WHERE {}",
            now(),
            self.key()
        ))
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// A reverse function's fill ([`crate::schema_apply::REVERSE_FILL_CODE`]):
    /// it overwrites an old column on the rows the new version wrote.
    fn is_reverse(&self) -> bool {
        self.fill.code == crate::schema_apply::REVERSE_FILL_CODE
    }

    /// Whether row `a` still waits for this fill: its column is empty, or,
    /// for a reverse function, the new version wrote it since the switch
    /// (its `rev` is not the one [`Backfill::mark_revisions`] recorded or the
    /// reverse last filled).
    fn pending(&self, a: &str) -> String {
        if !self.is_reverse() {
            return format!("{a}.{} IS NULL", self.col());
        }
        format!(
            "NOT EXISTS (SELECT 1 FROM \"$move_revs\" m WHERE m.\"step\" = {} AND \
             m.\"entity\" = {} AND m.\"field\" = {} AND m.\"space\" = {a}.{} AND \
             m.\"id\" = {a}.\"id\" AND m.\"rev\" = {a}.\"rev\")",
            sql_lit(self.step),
            sql_lit(&self.fill.entity),
            sql_lit(&self.fill.field),
            q(SPACE),
        )
    }

    /// **Each row's revision, recorded at a switch** for a reverse function:
    /// a row whose `rev` differs at a revert, or that is not recorded, was
    /// written by the new version, and the reverse fills its old column.
    /// Taken before the pin moves, so a row the version before writes in
    /// between is counted as written, never missed.
    pub async fn mark_revisions(&self) -> Result<(), BackfillRefusal> {
        ensure_tables(self.pool).await?;
        let tx = self.pool.begin_for(OpClass::AddressedWrite).await?;
        tx.rows(&format!(
            "DELETE FROM \"$move_revs\" WHERE {}",
            self.rows_key()
        ))
        .await?;
        tx.rows(&format!(
            "INSERT INTO \"$move_revs\" (\"step\", \"entity\", \"field\", \"space\", \"id\", \
             \"rev\") SELECT {}, {}, {}, {sp}, \"id\", \"rev\" FROM {t} WHERE {mine}",
            sql_lit(self.step),
            sql_lit(&self.fill.entity),
            sql_lit(&self.fill.field),
            sp = q(SPACE),
            t = self.table(),
            mine = self.in_space(),
        ))
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Forget the revisions [`Backfill::mark_revisions`] recorded: the move closed.
    pub async fn forget_revisions(&self) -> Result<(), BackfillRefusal> {
        match self
            .pool
            .rows(&format!(
                "DELETE FROM \"$move_revs\" WHERE {}",
                self.rows_key()
            ))
            .await
        {
            Ok(_) => Ok(()),
            Err(e) if e.is_missing_table() => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    fn function_name(&self) -> Option<&str> {
        match &self.fill.mapping {
            FillMapping::Function { name, .. } => Some(name),
            _ => None,
        }
    }

    /// **Run the chunk loop** to the end of the table, or to the budget.
    /// A dead cursor is retried from where it stopped: a run is asked for.
    /// A backfill already `done` does nothing.
    ///
    /// A function fill whose list holds rows (state `listed`) walks again
    /// from the first row: only what is still empty is called again.
    pub async fn run(&self) -> Result<Progress, BackfillRefusal> {
        self.run_with(&CreatorLogs::default()).await
    }

    /// [`Self::run`], with the command logs an `acl` step has read already.
    pub async fn run_with(&self, logs: &CreatorLogs) -> Result<Progress, BackfillRefusal> {
        let start = self.ensure().await?;
        if start.finished() {
            return Ok(start);
        }
        if start.state == "listed" {
            self.restart().await?;
        }
        if start.state == "dead" {
            self.pool
                .rows(&format!(
                    "UPDATE \"$backfills\" SET \"state\" = 'running', \"attempts\" = 0, \
                     \"updated_at\" = {} WHERE {}",
                    now(),
                    self.key()
                ))
                .await?;
        }
        let function = self.function_name().map(str::to_string);
        let mut n = self.settings.chunk_rows.max(1);
        let mut chunks = 0u32;
        let mut rows_this_run = 0i64;
        let mut failures = 0u32;
        let mut ended = false;
        let mut capped = false;
        // Rows listed by this run, for `backfill.max_failed_rows`.
        let mut listed_now = 0u32;
        loop {
            if self.settings.budget.is_some_and(|b| chunks >= b) {
                break;
            }
            let step = if function.is_some() {
                self.function_chunk(n, &mut listed_now).await
            } else {
                self.chunk(n, logs).await
            };
            match step {
                Ok(Chunk::Advanced { rows }) => {
                    chunks += 1;
                    rows_this_run += rows;
                    failures = 0;
                }
                Ok(Chunk::End) => {
                    ended = true;
                    break;
                }
                Ok(Chunk::Capped { rows }) => {
                    chunks += 1;
                    rows_this_run += rows;
                    capped = true;
                    break;
                }
                Err(BackfillRefusal::Busy) => return Err(BackfillRefusal::Busy),
                // Not the database's: retrying the chunk calls nothing
                // better. Named as they are.
                Err(
                    e @ (BackfillRefusal::Function { .. }
                    | BackfillRefusal::Seal { .. }
                    | BackfillRefusal::TreeBroken { .. }
                    | BackfillRefusal::LogUnread { .. }
                    | BackfillRefusal::Dead { .. }),
                ) => {
                    self.pool
                        .rows(&format!(
                            "UPDATE \"$backfills\" SET \"last_error\" = {}, \"updated_at\" = {} \
                             WHERE {}",
                            sql_lit(&e.to_string()),
                            now(),
                            self.key()
                        ))
                        .await?;
                    return Err(e);
                }
                Err(e) => {
                    failures += 1;
                    let why = e.to_string();
                    let dead = failures >= self.settings.max_attempts.max(1);
                    self.pool
                        .rows(&format!(
                            "UPDATE \"$backfills\" SET \"attempts\" = {failures}, \
                             \"last_error\" = {}, \"state\" = {}, \"updated_at\" = {} WHERE {}",
                            sql_lit(&why),
                            sql_lit(if dead { "dead" } else { "running" }),
                            now(),
                            self.key()
                        ))
                        .await?;
                    if dead {
                        return Err(BackfillRefusal::Dead {
                            entity: self.fill.entity.clone(),
                            field: self.fill.field.clone(),
                            attempts: failures,
                            last_error: why,
                        });
                    }
                    // Retried with half the rows (§2). A function chunk
                    // fails here only before it calls: a write that fails
                    // after is retried alone (`function_chunk`).
                    n = (n / 2).max(1);
                }
            }
        }
        let mut listed = 0;
        let mut fallbacks = Vec::new();
        if let Some(name) = &function {
            if ended {
                // A row listed before and since filled, or removed, is off
                // the list.
                self.pool
                    .rows(&format!(
                        "DELETE FROM \"$backfill_failures\" f WHERE {} AND f.\"outcome\" = \
                         'listed' AND NOT EXISTS (SELECT 1 FROM {t} t WHERE t.{sp} = f.\"space\" \
                         AND t.\"id\" = f.\"row_id\" AND {pending})",
                        self.key_of("f"),
                        t = self.table(),
                        sp = q(SPACE),
                        pending = self.pending("t"),
                    ))
                    .await?;
            }
            let rows = self.list().await?;
            listed = rows.iter().filter(|r| r.outcome == "listed").count() as i64;
            fallbacks = rows
                .into_iter()
                .filter(|r| r.outcome == "fallback")
                .collect();
            if listed > 0 && (ended || capped) {
                let refusal = BackfillRefusal::Listed {
                    entity: self.fill.entity.clone(),
                    field: self.fill.field.clone(),
                    function: name.clone(),
                    rows: listed,
                    capped: capped.then_some(self.settings.max_failed_rows),
                };
                self.pool
                    .rows(&format!(
                        "UPDATE \"$backfills\" SET \"state\" = 'listed', \"last_error\" = {}, \
                         \"updated_at\" = {} WHERE {}",
                        sql_lit(&refusal.to_string()),
                        now(),
                        self.key()
                    ))
                    .await?;
                return Err(refusal);
            }
        }
        let mut p = self.progress().await?;
        p.rows_this_run = rows_this_run;
        p.chunks = chunks;
        p.ended = ended;
        p.listed = listed;
        p.fallbacks = fallbacks;
        if ended {
            self.forget_gone_rows().await?;
        }
        p.access = self.access_report().await?;
        Ok(p)
    }

    /// `$backfill_failures`'s key for this backfill, over alias `a`.
    fn key_of(&self, a: &str) -> String {
        self.key_of_rows(Some(a))
    }

    /// **This backfill's list**: the rows its function failed on, and those
    /// that took the fallback.
    pub async fn list(&self) -> Result<Vec<ListedRow>, BackfillRefusal> {
        let rows = self
            .pool
            .rows(&format!(
                "SELECT \"step\", \"entity\", \"field\", \"space\", \"row_id\", \"outcome\", \
                 \"class\", \"reason\", \"attempts\", \"at\" FROM \"$backfill_failures\" \
                 WHERE {} ORDER BY \"space\", \"row_id\"",
                self.rows_key()
            ))
            .await?;
        Ok(rows.iter().map(|r| listed_row(r)).collect())
    }

    /// One chunk, in one transaction with its cursor.
    async fn chunk(&self, n: u32, logs: &CreatorLogs) -> Result<Chunk, BackfillRefusal> {
        if let Some(g) = self.fill.creator() {
            self.read_logs(g, n, logs).await?;
        }
        let tx = self.pool.begin_for(OpClass::AddressedWrite).await?;
        let ms = self.settings.chunk_timeout.as_millis().max(1);
        tx.rows(&format!("SET LOCAL statement_timeout = {ms}"))
            .await?;
        tx.rows(&format!("SET LOCAL lock_timeout = {ms}")).await?;
        let got = tx
            .rows(&format!(
                "SELECT pg_try_advisory_xact_lock({BACKFILL_LOCK_NS}, hashtext({}))",
                sql_lit(&self.lock_name())
            ))
            .await?;
        if got
            .first()
            .and_then(|r| r.first().cloned().flatten())
            .as_deref()
            != Some("t")
        {
            let _ = tx.rollback().await;
            return Err(BackfillRefusal::Busy);
        }
        // The cursor, read under the lock: a worker before this one may
        // have moved it.
        let cur = tx
            .rows(&format!(
                "SELECT \"cursor_space\", \"cursor_id\" FROM \"$backfills\" WHERE {} FOR UPDATE",
                self.key()
            ))
            .await?;
        let cursor = match cur.first() {
            Some(r) => match (r.first().cloned().flatten(), r.get(1).cloned().flatten()) {
                (Some(s), Some(i)) => Some((s, i)),
                _ => None,
            },
            None => {
                return Err(BackfillRefusal::Store(
                    "the `$backfills` row is gone".into(),
                ))
            }
        };
        let after = self.after(&cursor);
        // The chunk's last row: the upper bound of `(cursor, upper]`.
        let last = tx
            .rows(&format!(
                "SELECT {sp}, \"id\" FROM (SELECT {sp}, \"id\" FROM {t} WHERE {after} \
                 ORDER BY {sp}, \"id\" LIMIT {n}) c ORDER BY {sp} DESC, \"id\" DESC LIMIT 1",
                sp = q(SPACE),
                t = self.source(),
            ))
            .await?;
        let Some((us, ui)) = last
            .first()
            .and_then(|r| Some((r.first().cloned().flatten()?, r.get(1).cloned().flatten()?)))
        else {
            let _ = tx.rollback().await;
            return Ok(Chunk::End);
        };
        let range = format!(
            "{after} AND ({}, \"id\") <= ({}, {})",
            q(SPACE),
            sql_lit(&us),
            sql_lit(&ui)
        );
        // Images (B3's option): the rows before, read under the chunk's
        // own row locks.
        let images = self.fill.audit == BackfillAudit::Images;
        let before = if images {
            self.image_rows(&tx, &range).await?
        } else {
            Vec::new()
        };
        match (&self.fill.mapping, &self.fill.sql) {
            (FillMapping::Expr(_), Some(sql)) => {
                // A rename (B4) copies every row: its new column may hold
                // the default it was added with. A new or newly required
                // field fills only what is empty.
                let only_empty = if matches!(self.fill.code, "B4" | "B12") {
                    String::new()
                } else {
                    format!(" AND {} IS NULL", self.col())
                };
                tx.rows(&format!(
                    "UPDATE {t} SET {c} = ({sql}) WHERE {range}{only_empty}",
                    t = self.table(),
                    c = self.col(),
                ))
                .await?;
            }
            // A function is called outside any transaction
            // (`function_chunk`), never under this chunk's row locks.
            (FillMapping::Function { .. }, _) => {
                let _ = tx.rollback().await;
                return Err(BackfillRefusal::Store(
                    "a function fill runs through `function_chunk`".into(),
                ));
            }
            // An entity that becomes a tree: a row that reaches no root
            // stops the walk by name; the rest take their places.
            (FillMapping::Tree { .. }, _) => {
                let tree = self.tree()?;
                if !tx.rows(&tree.broken_sql(&range)).await?.is_empty() {
                    // Every such row is listed, not only this chunk's.
                    let all = tx.rows(&tree.broken_sql(&self.in_space())).await?;
                    self.refuse_broken_tree(&all)?;
                }
                tx.rows(&format!(
                    "UPDATE {t} t SET \"$path\" = u.\"path\", \"depth\" = u.\"n\" \
                     FROM ({places}) u WHERE t.{sp} = u.{sp} AND t.\"id\" = u.\"id\" \
                     AND (t.\"$path\" IS DISTINCT FROM u.\"path\" \
                     OR t.\"depth\" IS DISTINCT FROM u.\"n\")",
                    t = self.table(),
                    places = tree.places_sql(&range),
                    sp = q(SPACE),
                ))
                .await?;
            }
            // An entity that gains `acl`: each row's creator, from the log.
            (FillMapping::Creator(g), _) => {
                self.grant_chunk(&tx, g, &range, logs).await?;
            }
            (FillMapping::Seal, _) => {
                self.seal_chunk(&tx, &range).await?;
            }
            (FillMapping::BlindIndex, _) => {
                self.index_chunk(&tx, &range).await?;
            }
            // An entity rename: the chunk's rows of the old table, copied
            // whole, each locked while it is read so a write to it waits
            // and its dual write lands after. A row a write already put in
            // the new table is newer, and kept.
            (FillMapping::Copy(from), _) => {
                let (cols, from_cols) = (self.copied_columns(), self.copied_from_columns());
                tx.rows(&format!(
                    "INSERT INTO {t} ({cols}) SELECT {from_cols} FROM {o} WHERE {range} \
                     ORDER BY {sp}, \"id\" FOR SHARE ON CONFLICT ({sp}, \"id\") DO NOTHING",
                    t = self.table(),
                    o = q(from),
                    sp = q(SPACE),
                ))
                .await?;
            }
            // An entity split: one part row per whole row in the chunk, each
            // whole row locked while it is read, so a write to it waits and
            // its dual write lands after. A part row a write already made
            // for it is newer, and kept.
            (
                FillMapping::Part {
                    whole,
                    link,
                    key,
                    access,
                },
                _,
            ) => {
                let cols = self
                    .moved_columns(link)
                    .iter()
                    .map(|c| q(c))
                    .collect::<Vec<_>>()
                    .join(", ");
                tx.rows(&format!(
                    "INSERT INTO {t} ({sp}, \"id\", \"rev\", {cols}, {l}) \
                     SELECT {sp}, {pid}, 1, {cols}, \"id\" FROM {w} WHERE {range} \
                     ORDER BY {sp}, \"id\" FOR SHARE ON CONFLICT ({sp}, {l}) DO NOTHING",
                    t = self.table(),
                    w = q(whole),
                    l = q(link),
                    sp = q(SPACE),
                    pid = ordo_exec::overlay::part_id_sql(key, "\"id\""),
                ))
                .await?;
                // A part with `acl` of its own (owner, 2026-11-29): each
                // whole row's grants, copied to its part row, in the same
                // transaction, each recorded on the log as a grant is.
                if let Some(a) = access {
                    let at = format!(
                        "(a.{sp}, a.{fl}) IN (SELECT {sp}, \"id\" FROM {w} WHERE {range})",
                        sp = q(SPACE),
                        fl = q(&a.from_link),
                        w = q(whole),
                    );
                    let copied = tx
                        .rows(&format!(
                            "INSERT INTO {pa} ({cols}) {select} ORDER BY a.{sp}, a.\"id\" \
                             ON CONFLICT DO NOTHING \
                             RETURNING {sp}, \"id\", \"rev\", {tl}, \"member\", \"level\"",
                            pa = q(&a.to),
                            cols = a.columns(),
                            select = a.select_sql(&self.fill.entity, link, &at),
                            sp = q(SPACE),
                            tl = q(&a.to_link),
                        ))
                        .await?;
                    self.grant_groups(&tx, a, &copied).await?;
                }
            }
            // A move through a link that is not unique: the chunk's rows of
            // the one side are locked, then each group's receiving rows take
            // what the rule gives them, in a new statement, so a write that
            // waited on a lock is seen. The dual writes run the same
            // statement.
            (FillMapping::Merge { pick: Some(_), .. }, _) => {
                let p = self.fill.pick().ok_or_else(|| {
                    BackfillRefusal::Store("the move's rule does not read back".into())
                })?;
                let groups = format!(
                    "(g.{sp}, g.\"id\") IN (SELECT {sp}, \"id\" FROM {one} WHERE {range})",
                    sp = q(SPACE),
                    one = q(&p.one),
                );
                tx.rows(&p.lock_sql(&groups)).await?;
                tx.rows(&p.update_sql(&groups, false)).await?;
            }
            // A move or a merge: the row each row of the chunk names takes
            // its moved columns. The chunk's rows are locked while they are
            // read, so a write to one waits and its dual write lands after.
            (
                FillMapping::Merge {
                    from,
                    link,
                    columns,
                    ..
                },
                _,
            ) => {
                let cols = |prefix: &str| {
                    columns
                        .iter()
                        .map(|c| format!("{prefix}{}", q(c)))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                tx.rows(&format!(
                    "UPDATE {t} t SET ({c}) = ROW({sc}) FROM (SELECT {sp}, {l}, {c} FROM {s} \
                     WHERE {range} ORDER BY {sp}, \"id\" FOR SHARE) s \
                     WHERE t.{sp} = s.{sp} AND t.\"id\" = s.{l}",
                    t = self.table(),
                    c = cols(""),
                    sc = cols("s."),
                    s = q(from),
                    l = q(link),
                    sp = q(SPACE),
                ))
                .await?;
            }
            (FillMapping::Expr(src), None) => {
                return Err(BackfillRefusal::Store(format!(
                    "the mapping `{src}` was stored without its SQL; render the plan again"
                )))
            }
        }
        // Each row's new value, folded into its space's content hash. A
        // split's part rows are the chunk's by their link.
        let at = match (self.fill.part_of(), self.fill.merge_from()) {
            // A move through a link that is not unique: the receiving rows
            // of the chunk's groups.
            (None, Some(_)) if self.fill.pick().is_some_and(|p| p.into_many) => {
                let p = self.fill.pick().expect("matched just above");
                format!(
                    "({sp}, {l}) IN (SELECT {sp}, \"id\" FROM {one} WHERE {range})",
                    sp = q(SPACE),
                    l = q(&p.link),
                    one = q(&p.one)
                )
            }
            (None, Some(_)) if self.fill.pick().is_some() => range.clone(),
            (Some((whole, link, _)), _) => format!(
                "({sp}, {l}) IN (SELECT {sp}, \"id\" FROM {w} WHERE {range})",
                sp = q(SPACE),
                l = q(link),
                w = q(whole)
            ),
            // A move's rows are the ones the chunk's rows name.
            (None, Some((from, link, _, _))) => format!(
                "({sp}, \"id\") IN (SELECT {sp}, {l} FROM {f} WHERE {range})",
                sp = q(SPACE),
                l = q(link),
                f = q(from)
            ),
            (None, None) => range.clone(),
        };
        let done = self.fold(&tx, &at).await?;
        if images {
            let after_rows = self.image_rows(&tx, &range).await?;
            self.image_groups(&tx, &before, &after_rows).await?;
        }
        tx.rows(&format!(
            "UPDATE \"$backfills\" SET \"cursor_space\" = {}, \"cursor_id\" = {}, \
             \"rows_done\" = \"rows_done\" + {done}, \"attempts\" = 0, \"last_error\" = NULL, \
             \"updated_at\" = {} WHERE {}",
            sql_lit(&us),
            sql_lit(&ui),
            now(),
            self.key()
        ))
        .await?;
        tx.commit().await?;
        Ok(Chunk::Advanced { rows: done })
    }

    /// Where this backfill's rows sit, for one that makes a tree.
    fn tree(&self) -> Result<crate::schema_apply::TreePlaces<'_>, BackfillRefusal> {
        self.fill
            .tree()
            .ok_or_else(|| BackfillRefusal::Store("the backfill makes no tree".into()))
    }

    /// The refusal for the rows `broken_sql` found, when it found any.
    fn refuse_broken_tree(&self, rows: &[ordo_exec::TextRow]) -> Result<(), BackfillRefusal> {
        if rows.is_empty() {
            return Ok(());
        }
        let tree = self.tree()?;
        Err(BackfillRefusal::TreeBroken {
            entity: self.fill.entity.clone(),
            lines: tree.broken_lines(rows).1,
            fix: tree.fix(),
        })
    }

    /// Each row of `at`, its new value folded into its space's content
    /// hash, in `($space, id)` order, and the hashes stored. Answers the
    /// rows folded.
    async fn fold(&self, tx: &ordo_exec::TxConn, at: &str) -> Result<i64, BackfillRefusal> {
        let filled = tx
            .rows(&format!(
                "SELECT {sp}, \"id\", {v} FROM {t} WHERE {at} ORDER BY {sp}, \"id\"",
                sp = q(SPACE),
                v = self.value(),
                t = self.table(),
            ))
            .await?;
        let mut spaces: BTreeMap<String, (i64, [u8; 32])> = BTreeMap::new();
        for s in filled
            .iter()
            .filter_map(|r| r.first().cloned().flatten())
            .collect::<std::collections::BTreeSet<_>>()
        {
            let held = tx
                    .rows(&format!(
                        "SELECT \"rows\", \"hash\" FROM \"$backfill_spaces\" WHERE {} AND \"space\" = {}",
                        self.rows_key(),
                        sql_lit(&s)
                    ))
                    .await?;
            let (rows, hash) = held
                .first()
                .and_then(|r| {
                    Some((
                        r.first().cloned().flatten()?.parse::<i64>().ok()?,
                        unhex32(&r.get(1).cloned().flatten()?)?,
                    ))
                })
                .unwrap_or((0, [0u8; 32]));
            spaces.insert(s, (rows, hash));
        }
        for r in &filled {
            let (Some(s), Some(id)) = (r.first().cloned().flatten(), r.get(1).cloned().flatten())
            else {
                continue;
            };
            let v = r.get(2).cloned().flatten();
            let e = spaces.entry(s.clone()).or_insert((0, [0u8; 32]));
            e.0 += 1;
            e.1 = backfill_row_hash(&e.1, &s, &id, v.as_deref());
        }
        for (s, (rows, hash)) in &spaces {
            tx.rows(&format!(
                "INSERT INTO \"$backfill_spaces\" (\"step\", \"entity\", \"field\", \"space\", \
                     \"rows\", \"hash\") VALUES ({}, {}, {}, {}, {rows}, {}) \
                     ON CONFLICT (\"step\", \"entity\", \"field\", \"space\") DO UPDATE \
                     SET \"rows\" = EXCLUDED.\"rows\", \"hash\" = EXCLUDED.\"hash\"",
                sql_lit(self.step),
                sql_lit(&self.fill.entity),
                sql_lit(&self.fill.field),
                sql_lit(s),
                sql_lit(&hex(hash)),
            ))
            .await?;
        }
        Ok(filled.len() as i64)
    }

    /// The rows of `range`, each `(space, id, image)`, by the version the
    /// step goes to.
    async fn image_rows(
        &self,
        tx: &ordo_exec::TxConn,
        range: &str,
    ) -> Result<Vec<(String, String, ordo_commandlog::Image)>, BackfillRefusal> {
        let cols = ordo_schema::image::image_columns(self.entity);
        let col_sql = cols
            .iter()
            .map(|f| q(&f.column()))
            .collect::<Vec<_>>()
            .join(", ");
        let rows = tx
            .rows(&format!(
                "SELECT {sp}, {col_sql} FROM {t} WHERE {range} ORDER BY {sp}, \"id\" FOR UPDATE",
                sp = q(SPACE),
                t = self.table(),
            ))
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let space = r.first().cloned().flatten().unwrap_or_default();
            let cells = &r[1..];
            let img =
                ordo_schema::image::image_of_row(self.entity, cells, &BTreeMap::new(), &mut NoSeal)
                    .map_err(|e| BackfillRefusal::Store(e.to_string()))?;
            let id = match img.get("id") {
                Some(ordo_commandlog::Value::Id(s) | ordo_commandlog::Value::Text(s)) => s.clone(),
                _ => String::new(),
            };
            out.push((space, id, img));
        }
        Ok(out)
    }

    /// B3's option: one group per space for this chunk, a converge per row
    /// with its full before and after images.
    async fn image_groups(
        &self,
        tx: &ordo_exec::TxConn,
        before: &[(String, String, ordo_commandlog::Image)],
        after: &[(String, String, ordo_commandlog::Image)],
    ) -> Result<(), BackfillRefusal> {
        let at = Timestamp(now());
        let befores: BTreeMap<(&str, &str), &ordo_commandlog::Image> = before
            .iter()
            .map(|(s, i, img)| ((s.as_str(), i.as_str()), img))
            .collect();
        let mut by_space: BTreeMap<
            &str,
            Vec<(&str, &ordo_commandlog::Image, &ordo_commandlog::Image)>,
        > = BTreeMap::new();
        for (s, id, img) in after {
            if let Some(b) = befores.get(&(s.as_str(), id.as_str())) {
                by_space
                    .entry(s.as_str())
                    .or_default()
                    .push((id.as_str(), b, img));
            }
        }
        for (space, rows) in by_space {
            let correlation = ordo_secevent::correlation::mint();
            let mut content = [0u8; 32];
            let commands: Vec<Command> = rows
                .iter()
                .enumerate()
                .map(|(i, (id, b, a))| {
                    let v = a.get(&self.fill.field).map(value_text);
                    content = backfill_row_hash(&content, space, id, v.flatten().as_deref());
                    Command {
                        id: CommandId(format!("{}-{i}", correlation.0)),
                        space: SpaceId(space.to_string()),
                        entity: self.fill.entity.clone(),
                        row_id: id.to_string(),
                        kind: CommandKind::Converge,
                        before: Some((*b).clone()),
                        after: Some((*a).clone()),
                        at,
                    }
                })
                .collect();
            let group = CommandGroup {
                correlation,
                actor: Actor::System(BACKFILL_COMPONENT.into()),
                owner_administration: false,
                restored_unverified: false,
                restore: None,
                backfill: Some(BackfillRecord {
                    space: SpaceId(space.to_string()),
                    kind: BackfillAudit::Images,
                    step: self.step.to_string(),
                    entity: self.fill.entity.clone(),
                    field: self.fill.field.clone(),
                    mapping: self.fill.mapping.text(),
                    rows: commands.len() as u64,
                    content,
                }),
                commands,
            };
            tx.append_group(&group)
                .await
                .map_err(|e| BackfillRefusal::Store(format!("the image group: {e}")))?;
        }
        Ok(())
    }

    /// **The grants a split copied, on the log** (owner, 2026-11-29: *"the
    /// same permissions granted and recorded on the log"*): one group per
    /// space per chunk, a create per access row with its full image, as a
    /// grant op's own write records it. Its actor names the move's step,
    /// `system:backfill:<step digest>` ([`grant_copy_actor`]).
    async fn grant_groups(
        &self,
        tx: &ordo_exec::TxConn,
        a: &ordo_exec::overlay::PartAccess,
        rows: &[Vec<Option<String>>],
    ) -> Result<(), BackfillRefusal> {
        let mut by_space: BTreeMap<String, Vec<ordo_commandlog::Image>> = BTreeMap::new();
        for r in rows {
            let cell = |i: usize| r.get(i).cloned().flatten();
            let (Some(space), Some(id)) = (cell(0), cell(1)) else {
                continue;
            };
            let text = |i: usize, f: fn(String) -> ordo_commandlog::Value| {
                cell(i).map_or(ordo_commandlog::Value::Null, f)
            };
            let img: ordo_commandlog::Image = [
                ("id".to_string(), ordo_commandlog::Value::Id(id)),
                (
                    "rev".to_string(),
                    ordo_commandlog::Value::Int(cell(2).and_then(|v| v.parse().ok()).unwrap_or(1)),
                ),
                (a.to_link.clone(), text(3, ordo_commandlog::Value::Id)),
                ("member".to_string(), text(4, ordo_commandlog::Value::Id)),
                ("level".to_string(), text(5, ordo_commandlog::Value::Text)),
            ]
            .into_iter()
            .collect();
            by_space.entry(space).or_default().push(img);
        }
        self.log_grants(tx, &a.to, by_space, CommandKind::Create)
            .await
    }

    /// One group per space, a command per access row of `link`: made, or
    /// taken back, by the move's step ([`grant_copy_actor`]).
    async fn log_grants(
        &self,
        tx: &ordo_exec::TxConn,
        link: &str,
        by_space: BTreeMap<String, Vec<ordo_commandlog::Image>>,
        kind: CommandKind,
    ) -> Result<(), BackfillRefusal> {
        let at = Timestamp(now());
        for (space, images) in by_space {
            let correlation = ordo_secevent::correlation::mint();
            let commands = images
                .into_iter()
                .enumerate()
                .map(|(i, img)| {
                    let made = kind == CommandKind::Create;
                    Command {
                        id: CommandId(format!("{}-{i}", correlation.0)),
                        space: SpaceId(space.clone()),
                        entity: link.to_string(),
                        row_id: match img.get("id") {
                            Some(ordo_commandlog::Value::Id(s)) => s.clone(),
                            _ => String::new(),
                        },
                        kind,
                        before: (!made).then(|| img.clone()),
                        after: made.then_some(img),
                        at,
                    }
                })
                .collect();
            let group = CommandGroup {
                correlation,
                actor: grant_copy_actor(self.step),
                owner_administration: false,
                restored_unverified: false,
                restore: None,
                backfill: None,
                commands,
            };
            tx.append_group(&group)
                .await
                .map_err(|e| BackfillRefusal::Store(format!("the step's grants: {e}")))?;
        }
        Ok(())
    }

    /// Read the command log of each space the next chunk walks, before the
    /// chunk locks a row: the first read may be the whole log.
    async fn read_logs(
        &self,
        g: &CreatorGrants,
        n: u32,
        logs: &CreatorLogs,
    ) -> Result<(), BackfillRefusal> {
        let after = self.after(&self.progress().await?.cursor);
        let spaces = self
            .pool
            .rows(&format!(
                "SELECT DISTINCT {sp} FROM (SELECT {sp} FROM {t} WHERE {after} \
                 ORDER BY {sp}, \"id\" LIMIT {n}) c",
                sp = q(SPACE),
                t = self.table(),
            ))
            .await?;
        let mut logs = logs.lock().await;
        for space in creator_grants::ids(&spaces) {
            self.read_on(Db::Pool(self.pool), g, &space, &mut logs)
                .await?;
        }
        Ok(())
    }

    /// `space`'s log, read on to its end now. A chunk reads it on the
    /// connection it holds: with a small pool there may be no other.
    async fn read_on<'l>(
        &self,
        db: Db<'_>,
        g: &CreatorGrants,
        space: &str,
        logs: &'l mut BTreeMap<(String, String), Creators>,
    ) -> Result<&'l Creators, BackfillRefusal> {
        let log = logs
            .entry((g.entity.clone(), space.to_string()))
            .or_insert_with(|| g.creators(space));
        match log.read_on(db).await {
            Ok(()) => Ok(log),
            Err(LogUnread::Store(e)) => Err(e.into()),
            Err(LogUnread::Broken(why)) => Err(BackfillRefusal::LogUnread {
                entity: g.entity.clone(),
                why,
            }),
        }
    }

    /// **One chunk of an entity that gains `acl`** (A6): the person who made
    /// each row holds the access a create grants. A row with nobody to give
    /// it to is listed, and loses what an earlier walk of this step gave
    /// (its maker has left since). Each grant is on the log.
    async fn grant_chunk(
        &self,
        tx: &ordo_exec::TxConn,
        g: &CreatorGrants,
        range: &str,
        logs: &CreatorLogs,
    ) -> Result<(), BackfillRefusal> {
        // A row read here has committed with its entry, so the log read
        // after it holds that entry.
        let rows = tx
            .rows(&format!(
                "SELECT {sp}, \"id\" FROM {t} WHERE {range} ORDER BY {sp}, \"id\" FOR KEY SHARE",
                sp = q(SPACE),
                t = self.table(),
            ))
            .await?;
        let mut by_space: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for r in rows {
            if let [Some(s), Some(id)] = &r[..] {
                by_space.entry(s.clone()).or_default().push(id.clone());
            }
        }
        let mut logs = logs.lock().await;
        let mut made = BTreeMap::new();
        for (space, ids) in &by_space {
            let log = self.read_on(Db::Tx(tx), g, space, &mut logs).await?;
            // Held to the commit: a person who leaves meanwhile waits.
            let members = match creator_grants::makers_sql(log, space, ids) {
                Some(sql) => creator_grants::ids(&tx.rows(&format!("{sql} FOR SHARE")).await?),
                None => Default::default(),
            };
            let mut give = Vec::new();
            let mut left = Vec::new();
            for id in ids {
                match creator_grants::decide(log, &members, id) {
                    Ok(person) => give.push((g.id_of(id), id.as_str(), person)),
                    Err(why) => left.push((id.as_str(), why)),
                }
            }
            if !give.is_empty() {
                let given: Vec<_> = give.iter().map(|(a, r, m)| (a.as_str(), *r, *m)).collect();
                let new = creator_grants::ids(
                    &tx.rows(&format!(
                        "{} ON CONFLICT DO NOTHING RETURNING \"id\"",
                        g.access.insert_sql(space, &given)
                    ))
                    .await?,
                );
                let images: Vec<_> = given
                    .iter()
                    .filter(|(a, ..)| new.contains(*a))
                    .map(|(a, r, m)| g.access.image(a, r, m))
                    .collect();
                if !images.is_empty() {
                    made.insert(space.clone(), images);
                }
            }
            if !left.is_empty() {
                let list = left
                    .iter()
                    .map(|(id, _)| sql_lit(id))
                    .collect::<Vec<_>>()
                    .join(", ");
                self.take_back_at(
                    tx,
                    g,
                    &format!(
                        "a.{} = {} AND a.{} IN ({list})",
                        q(SPACE),
                        sql_lit(space),
                        q(&g.access.back)
                    ),
                )
                .await?;
            }
            self.list_owners_only(tx, space, ids, &left).await?;
        }
        self.log_grants(tx, &g.access.link, made, CommandKind::Create)
            .await
    }

    /// The list for `ids` of `space`: each row of `left` with why, and no
    /// other. Names no person.
    async fn list_owners_only(
        &self,
        tx: &ordo_exec::TxConn,
        space: &str,
        ids: &[String],
        left: &[(&str, OwnersOnly)],
    ) -> Result<(), BackfillRefusal> {
        let all = ids
            .iter()
            .map(|i| sql_lit(i))
            .collect::<Vec<_>>()
            .join(", ");
        tx.rows(&format!(
            "DELETE FROM \"$backfill_failures\" WHERE {} AND \"space\" = {} \
             AND \"row_id\" IN ({all})",
            self.rows_key(),
            sql_lit(space),
        ))
        .await?;
        if left.is_empty() {
            return Ok(());
        }
        let at = now();
        let values = left
            .iter()
            .map(|(id, why)| {
                format!(
                    "({}, {}, {}, {}, {}, {}, {}, {}, 1, {at})",
                    sql_lit(self.step),
                    sql_lit(&self.fill.entity),
                    sql_lit(&self.fill.field),
                    sql_lit(space),
                    sql_lit(id),
                    sql_lit(OWNERS_ONLY),
                    sql_lit(why.class()),
                    sql_lit(&format!(
                        "only the tenant's owners reach it: {}",
                        why.words()
                    )),
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        tx.rows(&format!(
            "INSERT INTO \"$backfill_failures\" (\"step\", \"entity\", \"field\", \"space\", \
             \"row_id\", \"outcome\", \"class\", \"reason\", \"attempts\", \"at\") VALUES {values}"
        ))
        .await?;
        Ok(())
    }

    /// Delete what this step granted at `at` and nobody wrote since
    /// ([`CreatorGrants::take_back_sql`]), each on the log.
    async fn take_back_at(
        &self,
        tx: &ordo_exec::TxConn,
        g: &CreatorGrants,
        at: &str,
    ) -> Result<(), BackfillRefusal> {
        let mut gone: BTreeMap<String, Vec<ordo_commandlog::Image>> = BTreeMap::new();
        for r in tx.rows(&g.take_back_sql(at)).await? {
            if let [Some(space), Some(id), Some(row), Some(member)] = &r[..] {
                gone.entry(space.clone())
                    .or_default()
                    .push(g.access.image(id, row, member));
            }
        }
        self.log_grants(tx, &g.access.link, gone, CommandKind::Delete)
            .await
    }

    /// **A revert takes back what the step granted** in the space it walks,
    /// and its list: the version before has no `acl`, and the next move
    /// decides again. What a person granted or changed stays. Does nothing
    /// for any other fill.
    pub async fn take_back(&self) -> Result<(), BackfillRefusal> {
        let Some(g) = self.fill.creator() else {
            return Ok(());
        };
        let mine = match self.space {
            Some(s) => format!("a.{} = {}", q(SPACE), sql_lit(s)),
            None => "TRUE".into(),
        };
        let tx = self.pool.begin_for(OpClass::AddressedWrite).await?;
        self.take_back_at(&tx, g, &mine).await?;
        tx.rows(&format!(
            "DELETE FROM \"$backfill_failures\" WHERE {}",
            self.rows_key()
        ))
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// A row listed for the owners and deleted since is off the list.
    async fn forget_gone_rows(&self) -> Result<(), BackfillRefusal> {
        if self.fill.creator().is_none() {
            return Ok(());
        }
        self.pool
            .rows(&format!(
                "DELETE FROM \"$backfill_failures\" f WHERE {} AND NOT EXISTS (SELECT 1 FROM {t} \
                 t WHERE t.{sp} = f.\"space\" AND t.\"id\" = f.\"row_id\")",
                self.key_of("f"),
                t = self.table(),
                sp = q(SPACE),
            ))
            .await?;
        Ok(())
    }

    /// **What the rows of an entity that gains `acl` were given**: how many
    /// the step granted, how many only the tenant's owners reach, by why,
    /// and up to `backfill.max_failed_rows` of those rows. `ordo evolve
    /// --failures` lists them too. No person is named. `None` for any other
    /// fill.
    pub async fn access_report(&self) -> Result<Option<Value>, BackfillRefusal> {
        let Some(g) = self.fill.creator() else {
            return Ok(None);
        };
        let number = |r: &ordo_exec::TextRow, i: usize| {
            r.get(i)
                .cloned()
                .flatten()
                .and_then(|n| n.parse::<i64>().ok())
                .unwrap_or(0)
        };
        let granted = self.pool.rows(&g.count_sql(self.space)).await?;
        let reasons = self
            .pool
            .rows(&format!(
                "SELECT \"class\", count(*) FROM \"$backfill_failures\" WHERE {} \
                 GROUP BY \"class\" ORDER BY \"class\"",
                self.rows_key()
            ))
            .await?;
        let rows = self
            .pool
            .rows(&format!(
                "SELECT \"space\", \"row_id\", \"class\" FROM \"$backfill_failures\" WHERE {} \
                 ORDER BY \"space\", \"row_id\" LIMIT {}",
                self.rows_key(),
                self.settings.max_failed_rows
            ))
            .await?;
        let by_reason: serde_json::Map<String, Value> = reasons
            .iter()
            .filter_map(|r| Some((r.first().cloned().flatten()?, json!(number(r, 1)))))
            .collect();
        Ok(Some(json!({
            "granted": granted.first().map_or(0, |r| number(r, 0)),
            "ownersOnly": reasons.iter().map(|r| number(r, 1)).sum::<i64>(),
            "byReason": by_reason,
            "rows": rows.iter().map(|r| json!({
                "space": r.first().cloned().flatten(),
                "row": r.get(1).cloned().flatten(),
                "class": r.get(2).cloned().flatten(),
            })).collect::<Vec<_>>(),
        })))
    }

    /// The plaintext column a sealed backfill reads.
    fn plain_col(&self) -> Option<String> {
        self.fill.sealing_from.as_deref().map(q)
    }

    /// One key lease for `space`, for this step (increment 13).
    fn lease(&self, space: &str) -> Result<ordo_crypto::KeyLease, BackfillRefusal> {
        let Some(keys) = &self.keys else {
            return Err(BackfillRefusal::Seal {
                space: space.to_string(),
                why: NO_CUSTODY.into(),
            });
        };
        keys.release(
            &ordo_crypto::SpaceId(space.to_string()),
            ordo_crypto::Purpose::Migration,
            &format!("seal:{}", self.step),
        )
        .map_err(|e| BackfillRefusal::Seal {
            space: space.to_string(),
            why: format!("key release: {e}"),
        })
    }

    /// Increment 13: each row's plaintext sealed under its space's key, at
    /// its row, into the column beside it. One lease per space per chunk.
    /// The plaintext column is never written: no plaintext dual write (D9).
    async fn seal_chunk(&self, tx: &ordo_exec::TxConn, range: &str) -> Result<(), BackfillRefusal> {
        let Some(plain) = self.plain_col() else {
            return Err(BackfillRefusal::Store(
                "a sealed backfill was stored without its plaintext column; render the plan again"
                    .into(),
            ));
        };
        let rows = tx
            .rows(&format!(
                "SELECT {sp}, \"id\", {plain} FROM {t} WHERE {range} AND {c} IS NULL \
                 AND {plain} IS NOT NULL ORDER BY {sp}, \"id\" FOR UPDATE",
                sp = q(SPACE),
                t = self.table(),
                c = self.col(),
            ))
            .await?;
        let mut lease: Option<(String, ordo_crypto::KeyLease)> = None;
        let mut under = std::collections::BTreeSet::new();
        for r in rows {
            let (Some(space), Some(id), Some(text)) = (
                r.first().cloned().flatten(),
                r.get(1).cloned().flatten(),
                r.get(2).cloned().flatten(),
            ) else {
                continue;
            };
            if lease.as_ref().is_none_or(|(s, _)| *s != space) {
                lease = Some((space.clone(), self.lease(&space)?));
            }
            let (_, l) = lease.as_ref().expect("taken just above");
            let keys = self.keys.as_ref().expect("a lease was taken");
            let sealed: Vec<u8> = keys
                .seal_at(
                    l,
                    &self.fill.entity,
                    &self.fill.field,
                    ordo_crypto::Anchor::Row(&id),
                    text.as_bytes(),
                )
                .map_err(|e| BackfillRefusal::Seal {
                    space: space.clone(),
                    why: format!("seal: {e}"),
                })?;
            under.extend(ordo_crypto::envelope_epoch(&sealed).map(|e| (space.clone(), e)));
            tx.rows(&format!(
                "UPDATE {t} SET {c} = '\\x{}'::bytea WHERE {sp} = {} AND \"id\" = {} AND {c} IS NULL",
                hex(&sealed),
                sql_lit(&space),
                sql_lit(&id),
                t = self.table(),
                c = self.col(),
                sp = q(SPACE),
            ))
            .await?;
        }
        self.keys_stand(tx, under).await
    }

    /// Hold every key this chunk sealed under until it commits, or refuse the
    /// chunk. This process may be one no server knows of (`ordo apply
    /// --direct`), so `ordo keys destroy` does not wait for it to read the
    /// keys. A refused chunk is tried again, under the keys as they are then.
    async fn keys_stand(
        &self,
        tx: &ordo_exec::TxConn,
        under: std::collections::BTreeSet<(String, ordo_crypto::Epoch)>,
    ) -> Result<(), BackfillRefusal> {
        for (space, epoch) in &under {
            let id = ordo_crypto::SpaceId(space.clone());
            if let Err(e) = ordo_exec::keystore::key_stands(tx, &id, *epoch).await {
                for (space, _) in &under {
                    if let Some(keys) = &self.keys {
                        keys.forget(&ordo_crypto::SpaceId(space.clone()));
                    }
                }
                return Err(e.into());
            }
        }
        Ok(())
    }

    /// The sealed column a blind-index backfill (B8) reads.
    fn sealed_col(&self) -> Option<String> {
        self.fill.indexing_from.as_deref().map(q)
    }

    /// B8: one row's blind index, from its sealed value as stored, under
    /// `lease` for its space. A null value indexes the null sentinel, as
    /// the write path does.
    fn index_of(
        &self,
        lease: &ordo_crypto::KeyLease,
        space: &str,
        id: &str,
        sealed: Option<&str>,
    ) -> Result<[u8; 32], BackfillRefusal> {
        let keys = self.keys.as_ref().ok_or_else(|| BackfillRefusal::Seal {
            space: space.to_string(),
            why: NO_CUSTODY.into(),
        })?;
        let plain = match sealed {
            None => None,
            Some(hexed) => {
                let bytes = unhex(hexed.strip_prefix("\\x").unwrap_or(hexed));
                let open = keys
                    .open_at(
                        lease,
                        &self.fill.entity,
                        &self.fill.field,
                        ordo_crypto::Anchor::Row(id),
                        &bytes,
                    )
                    .map_err(|e| BackfillRefusal::Seal {
                        space: space.to_string(),
                        why: format!("row `{id}` does not open: {e}"),
                    })?;
                Some(String::from_utf8_lossy(&open).into_owned())
            }
        };
        let normalize = self
            .entity
            .field(&self.fill.field)
            .and_then(|f| f.normalize.clone());
        let normalized = plain.map(|v| match normalize.as_deref() {
            Some("lower") => v.to_lowercase(),
            _ => v,
        });
        keys.blind_index(
            &ordo_crypto::SpaceId(space.to_string()),
            &self.fill.entity,
            &self.fill.field,
            normalized.as_deref().into(),
        )
        .map_err(|e| BackfillRefusal::Seal {
            space: space.to_string(),
            why: format!("blind index: {e}"),
        })
    }

    /// Increment 13, B8: each row's sealed value opened under its space's
    /// key and its blind index written. One lease per space per chunk.
    async fn index_chunk(
        &self,
        tx: &ordo_exec::TxConn,
        range: &str,
    ) -> Result<(), BackfillRefusal> {
        let Some(sealed) = self.sealed_col() else {
            return Err(BackfillRefusal::Store(
                "a blind-index backfill was stored without its sealed column; render the plan \
                 again"
                    .into(),
            ));
        };
        let rows = tx
            .rows(&format!(
                "SELECT {sp}, \"id\", {sealed}::text FROM {t} WHERE {range} AND {c} IS NULL \
                 ORDER BY {sp}, \"id\" FOR UPDATE",
                sp = q(SPACE),
                t = self.table(),
                c = self.col(),
            ))
            .await?;
        let mut lease: Option<(String, ordo_crypto::KeyLease)> = None;
        for r in rows {
            let (Some(space), Some(id)) =
                (r.first().cloned().flatten(), r.get(1).cloned().flatten())
            else {
                continue;
            };
            let value = r.get(2).cloned().flatten();
            if lease.as_ref().is_none_or(|(s, _)| *s != space) {
                lease = Some((space.clone(), self.lease(&space)?));
            }
            let (_, l) = lease.as_ref().expect("taken just above");
            let digest = self.index_of(l, &space, &id, value.as_deref())?;
            tx.rows(&format!(
                "UPDATE {t} SET {c} = '\\x{}'::bytea WHERE {sp} = {} AND \"id\" = {} AND {c} IS NULL",
                hex(&digest),
                sql_lit(&space),
                sql_lit(&id),
                t = self.table(),
                c = self.col(),
                sp = q(SPACE),
            ))
            .await?;
        }
        Ok(())
    }

    /// The entity's sealed fields.
    fn sealed_fields(&self) -> Vec<String> {
        self.entity
            .fields
            .iter()
            .filter(|f| f.sealed)
            .map(|f| f.name.clone())
            .collect()
    }

    /// The filled field, as the version the step goes to declares it.
    fn field_decl(&self) -> Result<&ordo_schema::Field, BackfillRefusal> {
        self.entity.field(&self.fill.field).ok_or_else(|| {
            BackfillRefusal::Store(format!(
                "`{}.{}` is not declared by the version the step goes to",
                self.fill.entity, self.fill.field
            ))
        })
    }

    /// **B6: one chunk of a function fill** (owner ruling 2026-11-30, asks 2
    /// to 4).
    ///
    /// 1. Read, in a short transaction under the backfill lock: the cursor,
    ///    the chunk's last row and its rows still empty. A sealed field is
    ///    opened in the host; the function gets a handle.
    /// 2. Call the function outside any transaction, once per space. A
    ///    timeout, a failed outside call or a busy engine is asked again
    ///    with backoff (`backfill.function_retries`,
    ///    `backfill.function_backoff`). A throw, a timeout or a wrong count
    ///    narrows the call to halves, down to the row.
    /// 3. Each answer is checked per row before any write: one value per
    ///    row, not null, of the field's type. A failed row takes the plan's
    ///    fallback (`else`), or is listed. Once this run has listed
    ///    `backfill.max_failed_rows` rows, nothing more is called.
    /// 4. Write, in a short transaction: each value where the row is still
    ///    empty, the list, each space's hash and the cursor. A write that
    ///    fails is retried alone: the function is never called again for
    ///    it.
    async fn function_chunk(&self, n: u32, listed_now: &mut u32) -> Result<Chunk, BackfillRefusal> {
        let FillMapping::Function {
            name,
            secrets,
            hosts,
            ..
        } = &self.fill.mapping
        else {
            return Err(BackfillRefusal::Store("not a function fill".into()));
        };
        let Some(functions) = self.functions.clone() else {
            return Err(BackfillRefusal::Function {
                name: name.clone(),
                why: "this node runs no backend functions; run the step where the host does".into(),
            });
        };
        let Some((cursor, (us, ui), rows, plain)) = self.read_function_chunk(n).await? else {
            return Ok(Chunk::End);
        };
        let range = format!(
            "{} AND ({}, \"id\") <= ({}, {})",
            self.after(&cursor),
            q(SPACE),
            sql_lit(&us),
            sql_lit(&ui)
        );
        let cap = self.settings.max_failed_rows.max(1);
        let mut answers: Vec<Option<Answer>> = vec![None; rows.len()];
        let call = FnCallSpec {
            functions: &*functions,
            name,
            secrets,
            hosts,
        };
        let mut i = 0;
        while i < rows.len() {
            let mut j = i;
            while j < rows.len() && rows[j].space == rows[i].space {
                j += 1;
            }
            self.call_space(&call, &rows, &plain, (i, j), &mut answers, listed_now, cap)
                .await?;
            i = j;
        }
        let outcomes = self.settle(&rows, answers, listed_now, cap).await?;
        let capped = outcomes.iter().any(Option::is_none);
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            match self
                .write_function_chunk(&cursor, &range, (&us, &ui), &rows, &outcomes, capped)
                .await
            {
                Ok(c) => return Ok(c),
                Err(BackfillRefusal::Busy) => return Err(BackfillRefusal::Busy),
                Err(e) => {
                    let why = e.to_string();
                    let dead = attempt >= self.settings.max_attempts.max(1);
                    self.pool
                        .rows(&format!(
                            "UPDATE \"$backfills\" SET \"attempts\" = {attempt}, \
                             \"last_error\" = {}, \"state\" = {}, \"updated_at\" = {} WHERE {}",
                            sql_lit(&why),
                            sql_lit(if dead { "dead" } else { "running" }),
                            now(),
                            self.key()
                        ))
                        .await?;
                    if dead {
                        return Err(BackfillRefusal::Dead {
                            entity: self.fill.entity.clone(),
                            field: self.fill.field.clone(),
                            attempts: attempt,
                            last_error: why,
                        });
                    }
                }
            }
        }
    }

    /// Step 1 of a function chunk. `None` when no row is left after the
    /// cursor.
    #[allow(clippy::type_complexity)]
    async fn read_function_chunk(
        &self,
        n: u32,
    ) -> Result<
        Option<(
            Option<(String, String)>,
            (String, String),
            Vec<FnRow>,
            Vec<Vec<u8>>,
        )>,
        BackfillRefusal,
    > {
        let tx = self.pool.begin_for(OpClass::AddressedWrite).await?;
        let ms = self.settings.chunk_timeout.as_millis().max(1);
        tx.rows(&format!("SET LOCAL statement_timeout = {ms}"))
            .await?;
        if !self.try_lock(&tx).await? {
            let _ = tx.rollback().await;
            return Err(BackfillRefusal::Busy);
        }
        let cursor = self.cursor_of(&tx, false).await?;
        let after = self.after(&cursor);
        let last = tx
            .rows(&format!(
                "SELECT {sp}, \"id\" FROM (SELECT {sp}, \"id\" FROM {t} WHERE {after} \
                 ORDER BY {sp}, \"id\" LIMIT {n}) c ORDER BY {sp} DESC, \"id\" DESC LIMIT 1",
                sp = q(SPACE),
                t = self.table(),
            ))
            .await?;
        let Some((us, ui)) = last
            .first()
            .and_then(|r| Some((r.first().cloned().flatten()?, r.get(1).cloned().flatten()?)))
        else {
            let _ = tx.rollback().await;
            return Ok(None);
        };
        let cols = ordo_schema::image::image_columns(self.entity);
        let col_sql = cols
            .iter()
            .map(|f| q(&f.column()))
            .collect::<Vec<_>>()
            .join(", ");
        let found = tx
            .rows(&format!(
                "SELECT {sp}, {col_sql} FROM {t} t WHERE {after} AND ({sp}, \"id\") <= ({}, {}) \
                 AND {pending} ORDER BY {sp}, \"id\"",
                sql_lit(&us),
                sql_lit(&ui),
                sp = q(SPACE),
                t = self.table(),
                pending = self.pending("t"),
            ))
            .await?;
        let _ = tx.rollback().await;
        let mut rows = Vec::with_capacity(found.len());
        let mut plain: Vec<Vec<u8>> = Vec::new();
        let mut lease: Option<(String, ordo_crypto::KeyLease)> = None;
        let sealed = self.entity.fields.iter().any(|f| f.sealed);
        for r in found {
            let space = r.first().cloned().flatten().unwrap_or_default();
            let cells = &r[1..];
            let cell = |name: &str| {
                cols.iter()
                    .zip(cells)
                    .find(|(f, _)| f.name == name)
                    .and_then(|(_, c)| c.clone())
            };
            let id = cell("id").unwrap_or_default();
            let rev = cell("rev");
            let img = if sealed {
                if lease.as_ref().is_none_or(|(s, _)| *s != space) {
                    lease = Some((space.clone(), self.lease(&space)?));
                }
                let (_, l) = lease.as_ref().expect("taken just above");
                let keys = self.keys.as_ref().expect("a lease was taken");
                let mut sink = HoldSink {
                    keys: &**keys,
                    lease: l,
                    id: &id,
                    plain: &mut plain,
                };
                ordo_schema::image::image_of_row(self.entity, cells, &BTreeMap::new(), &mut sink)
                    .map_err(|e| BackfillRefusal::Seal {
                        space: space.clone(),
                        why: e.to_string(),
                    })?
            } else {
                ordo_schema::image::image_of_row(self.entity, cells, &BTreeMap::new(), &mut NoSeal)
                    .map_err(|e| BackfillRefusal::Store(e.to_string()))?
            };
            rows.push(FnRow {
                space,
                id,
                rev,
                img,
            });
        }
        Ok(Some((cursor, (us, ui), rows, plain)))
    }

    /// This database's backfill lock for this field, tried and never
    /// waited for.
    async fn try_lock(&self, tx: &ordo_exec::TxConn) -> Result<bool, BackfillRefusal> {
        let got = tx
            .rows(&format!(
                "SELECT pg_try_advisory_xact_lock({BACKFILL_LOCK_NS}, hashtext({}))",
                sql_lit(&self.lock_name())
            ))
            .await?;
        Ok(got
            .first()
            .and_then(|r| r.first().cloned().flatten())
            .as_deref()
            == Some("t"))
    }

    /// The cursor, read in `tx`; `lock` holds its row until commit.
    async fn cursor_of(
        &self,
        tx: &ordo_exec::TxConn,
        lock: bool,
    ) -> Result<Option<(String, String)>, BackfillRefusal> {
        let cur = tx
            .rows(&format!(
                "SELECT \"cursor_space\", \"cursor_id\" FROM \"$backfills\" WHERE {}{}",
                self.key(),
                if lock { " FOR UPDATE" } else { "" }
            ))
            .await?;
        match cur.first() {
            Some(r) => Ok(
                match (r.first().cloned().flatten(), r.get(1).cloned().flatten()) {
                    (Some(s), Some(i)) => Some((s, i)),
                    _ => None,
                },
            ),
            None => Err(BackfillRefusal::Store(
                "the `$backfills` row is gone".into(),
            )),
        }
    }

    /// The input of one call over `rows`: each row's fields, a sealed one
    /// as `{"$sealed": n}`, and the values the handles name.
    fn function_input(&self, rows: &[FnRow], plain: &[Vec<u8>]) -> (Value, Vec<Vec<u8>>) {
        let mut held: Vec<Vec<u8>> = Vec::new();
        let input = json!({
            "rows": rows
                .iter()
                .map(|r| {
                    image_json(&r.img, &mut |h| {
                        held.push(plain.get(ref_slot(h)).cloned().unwrap_or_default());
                        json!({ "$sealed": held.len() - 1 })
                    })
                })
                .collect::<Vec<_>>(),
        });
        (input, held)
    }

    /// One call over `rows`, asked again with backoff on a transient
    /// failure. `Ok(Err((class, reason, narrow)))` is the rows' failure;
    /// `narrow` asks for halves.
    async fn call_with_retries(
        &self,
        call: &FnCallSpec<'_>,
        rows: &[FnRow],
        plain: &[Vec<u8>],
    ) -> Result<Result<Vec<Value>, (String, String, bool)>, BackfillRefusal> {
        let (input, held) = self.function_input(rows, plain);
        let tries = self.settings.function_retries.saturating_add(1);
        let mut wait = self.settings.function_backoff;
        let mut t = 0u32;
        loop {
            t += 1;
            let answer = call
                .functions
                .call(FunctionChunk {
                    version: self.version.to_string(),
                    name: call.name.to_string(),
                    space: rows.first().map(|r| r.space.clone()).unwrap_or_default(),
                    input: input.clone(),
                    secrets: call.secrets.to_vec(),
                    hosts: call.hosts.to_vec(),
                    held: held.clone(),
                    sealed_fields: self.sealed_fields(),
                })
                .await;
            return match answer {
                Ok(v) => match v.get("values").and_then(Value::as_array) {
                    Some(values) => Ok(Ok(values.clone())),
                    None => Ok(Err((
                        "bad_output".into(),
                        "it answered no `values` array: answer `{\"values\": [...]}`, one per \
                         row in the order given"
                            .into(),
                        false,
                    ))),
                },
                Err(FunctionFailure::Unavailable(why)) => Err(BackfillRefusal::Function {
                    name: call.name.to_string(),
                    why,
                }),
                Err(FunctionFailure::Transient { .. }) if t < tries => {
                    tokio::time::sleep(wait).await;
                    wait = wait.saturating_mul(2);
                    continue;
                }
                Err(FunctionFailure::Transient { class, .. }) => {
                    let narrow = class == "timeout";
                    let reason = failure_reason(&class, call.name, t);
                    Ok(Err((class, reason, narrow)))
                }
                Err(FunctionFailure::Failed { class, .. }) => {
                    let reason = failure_reason(&class, call.name, t);
                    Ok(Err((class, reason, true)))
                }
            };
        }
    }

    /// The calls for one space's rows `lo..hi`, narrowed to halves on a
    /// failure that may be one row's, down to the row.
    #[allow(clippy::too_many_arguments)]
    async fn call_space(
        &self,
        call: &FnCallSpec<'_>,
        rows: &[FnRow],
        plain: &[Vec<u8>],
        (lo, hi): (usize, usize),
        answers: &mut [Option<Answer>],
        listed_now: &mut u32,
        cap: u32,
    ) -> Result<(), BackfillRefusal> {
        let fallback = self.fill.fallback_sql.is_some();
        let mut stack = vec![(lo, hi)];
        while let Some((a, b)) = stack.pop() {
            if !fallback && *listed_now >= cap {
                break;
            }
            let (class, reason, narrow) =
                match self.call_with_retries(call, &rows[a..b], plain).await? {
                    Ok(values) if values.len() == b - a => {
                        for (k, v) in values.into_iter().enumerate() {
                            answers[a + k] = Some(Ok(v));
                        }
                        continue;
                    }
                    Ok(values) => (
                        "wrong_count".to_string(),
                        format!(
                            "it answered {} value(s) for {} row(s); answer `{{\"values\": \
                             [...]}}`, one per row in the order given",
                            values.len(),
                            b - a
                        ),
                        true,
                    ),
                    Err(f) => f,
                };
            if narrow && b - a > 1 {
                let mid = a + (b - a) / 2;
                stack.push((mid, b));
                stack.push((a, mid));
                continue;
            }
            for answer in answers.iter_mut().take(b).skip(a) {
                if !fallback && *listed_now >= cap {
                    break;
                }
                *answer = Some(Err((class.clone(), reason.clone())));
                if !fallback {
                    *listed_now += 1;
                }
            }
        }
        Ok(())
    }

    /// Step 3: each answer checked against the field, then made the value
    /// to write, the fallback, or a listed failure. `None` is a row this
    /// run did not reach.
    async fn settle(
        &self,
        rows: &[FnRow],
        answers: Vec<Option<Answer>>,
        listed_now: &mut u32,
        cap: u32,
    ) -> Result<Vec<Option<RowOutcome>>, BackfillRefusal> {
        let f = self.field_decl()?;
        let mut logical = f.clone();
        logical.sealed = false;
        let ty = ordo_schema::ddl::column_ty(&logical);
        let mut texts: Vec<(usize, String)> = Vec::new();
        let mut failed: Vec<(usize, String, String, bool)> = Vec::new();
        for (i, a) in answers.into_iter().enumerate() {
            match a {
                None => {}
                // Counted toward the cap where it was found.
                Some(Err((class, reason))) => failed.push((i, class, reason, true)),
                Some(Ok(v)) => match answer_text(&self.fill.entity, f, &v) {
                    Ok(t) => texts.push((i, t)),
                    Err((class, reason)) => failed.push((i, class, reason, false)),
                },
            }
        }
        // The database's own check of each value against the column's
        // type, all at once and before any write: a value it refuses never
        // reaches an `UPDATE`.
        if !texts.is_empty() {
            let values = texts
                .iter()
                .map(|(i, t)| format!("({i}, {})", sql_lit(t)))
                .collect::<Vec<_>>()
                .join(", ");
            let bad: std::collections::BTreeSet<usize> = self
                .pool
                .rows(&format!(
                    "SELECT i FROM (VALUES {values}) v(i, t) WHERE NOT pg_input_is_valid(t, {})",
                    sql_lit(&ty)
                ))
                .await?
                .iter()
                .filter_map(|r| r.first().cloned().flatten()?.parse().ok())
                .collect();
            texts.retain(|(i, _)| {
                if bad.contains(i) {
                    failed.push((
                        *i,
                        "wrong_type".into(),
                        format!(
                            "it answered a value `{ty}` does not take, for `{}.{}`",
                            self.fill.entity, self.fill.field
                        ),
                        false,
                    ));
                    false
                } else {
                    true
                }
            });
        }
        failed.sort_by_key(|x| x.0);
        let mut out: Vec<Option<RowOutcome>> = vec![None; rows.len()];
        for (i, t) in texts {
            out[i] = Some(RowOutcome::Fill(self.value_sql(&rows[i], &t, &ty)?));
        }
        // The plan's fallback, read for the failed rows in one statement.
        let fallbacks: BTreeMap<usize, Option<String>> = match &self.fill.fallback_sql {
            Some(sql) if !failed.is_empty() => {
                let keys = failed
                    .iter()
                    .map(|(i, ..)| {
                        format!("({}, {})", sql_lit(&rows[*i].space), sql_lit(&rows[*i].id))
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let got: BTreeMap<(String, String), Option<String>> = self
                    .pool
                    .rows(&format!(
                        "SELECT {sp}, \"id\", ({sql})::text FROM {t} WHERE ({sp}, \"id\") IN ({keys})",
                        sp = q(SPACE),
                        t = self.table(),
                    ))
                    .await?
                    .into_iter()
                    .filter_map(|r| {
                        Some((
                            (r.first().cloned().flatten()?, r.get(1).cloned().flatten()?),
                            r.get(2).cloned().flatten(),
                        ))
                    })
                    .collect();
                failed
                    .iter()
                    .map(|(i, ..)| {
                        (
                            *i,
                            got.get(&(rows[*i].space.clone(), rows[*i].id.clone()))
                                .cloned()
                                .flatten(),
                        )
                    })
                    .collect()
            }
            _ => BTreeMap::new(),
        };
        for (i, class, reason, counted) in failed {
            match fallbacks.get(&i).cloned().flatten() {
                Some(t) => {
                    out[i] = Some(RowOutcome::Fallback {
                        value: format!("{}::{}", sql_lit(&t), self.fill.column_ty),
                        class,
                        reason,
                    });
                }
                None => {
                    let fell = self.fill.fallback_sql.is_some();
                    // A row past the cap is left as not reached.
                    if !counted || fell {
                        if *listed_now >= cap {
                            continue;
                        }
                        *listed_now += 1;
                    }
                    let reason = if fell {
                        format!("{reason}; the plan's `else` gives null for it")
                    } else {
                        reason
                    };
                    out[i] = Some(RowOutcome::Failed { class, reason });
                }
            }
        }
        Ok(out)
    }

    /// One checked answer as the SQL value written: cast to the column's
    /// type, or for a sealed field sealed here under the row's space key
    /// at its row, as `seal_chunk` seals (ask 4).
    fn value_sql(&self, row: &FnRow, text: &str, ty: &str) -> Result<String, BackfillRefusal> {
        if self.fill.column_ty != "bytea" || !self.field_decl()?.sealed {
            return Ok(format!("{}::{ty}", sql_lit(text)));
        }
        let lease = self.lease(&row.space)?;
        let keys = self.keys.as_ref().expect("a lease was taken");
        let sealed = keys
            .seal_at(
                &lease,
                &self.fill.entity,
                &self.fill.field,
                ordo_crypto::Anchor::Row(&row.id),
                text.as_bytes(),
            )
            .map_err(|e| BackfillRefusal::Seal {
                space: row.space.clone(),
                why: format!("seal: {e}"),
            })?;
        Ok(format!("'\\x{}'::bytea", hex(&sealed)))
    }

    /// Step 4: the chunk's values, its list, its hashes and its cursor, in
    /// one short transaction.
    async fn write_function_chunk(
        &self,
        cursor: &Option<(String, String)>,
        range: &str,
        (us, ui): (&str, &str),
        rows: &[FnRow],
        outcomes: &[Option<RowOutcome>],
        capped: bool,
    ) -> Result<Chunk, BackfillRefusal> {
        let tx = self.pool.begin_for(OpClass::AddressedWrite).await?;
        let ms = self.settings.chunk_timeout.as_millis().max(1);
        tx.rows(&format!("SET LOCAL statement_timeout = {ms}"))
            .await?;
        tx.rows(&format!("SET LOCAL lock_timeout = {ms}")).await?;
        if !self.try_lock(&tx).await? {
            let _ = tx.rollback().await;
            return Err(BackfillRefusal::Busy);
        }
        // Another worker moved the cursor while the function ran.
        if self.cursor_of(&tx, true).await? != *cursor {
            let _ = tx.rollback().await;
            return Err(BackfillRefusal::Busy);
        }
        let images = self.fill.audit == BackfillAudit::Images;
        let before = if images {
            self.image_rows(&tx, range).await?
        } else {
            Vec::new()
        };
        let at = now();
        let mut filled: Vec<(&str, &str)> = Vec::new();
        for (r, o) in rows.iter().zip(outcomes) {
            let value = match o {
                Some(RowOutcome::Fill(v)) | Some(RowOutcome::Fallback { value: v, .. }) => v,
                _ => continue,
            };
            let landed = tx
                .rows(&format!(
                    "UPDATE {t} t SET {c} = {value} WHERE t.{sp} = {} AND t.\"id\" = {} \
                     AND {pending}{rev} RETURNING 1",
                    sql_lit(&r.space),
                    sql_lit(&r.id),
                    t = self.table(),
                    c = self.col(),
                    sp = q(SPACE),
                    pending = self.pending("t"),
                    rev = r
                        .rev
                        .as_deref()
                        .map(|v| format!(" AND t.\"rev\" = {}", sql_lit(v)))
                        .unwrap_or_default(),
                ))
                .await?;
            if landed.is_empty() {
                // Written while the function ran: left for the next walk.
                continue;
            }
            if self.is_reverse() {
                // The row now holds what the reverse gives its revision.
                tx.rows(&format!(
                    "INSERT INTO \"$move_revs\" (\"step\", \"entity\", \"field\", \"space\", \
                     \"id\", \"rev\") VALUES ({}, {}, {}, {}, {}, {}) ON CONFLICT (\"step\", \
                     \"entity\", \"field\", \"space\", \"id\") DO UPDATE SET \"rev\" = \
                     EXCLUDED.\"rev\"",
                    sql_lit(self.step),
                    sql_lit(&self.fill.entity),
                    sql_lit(&self.fill.field),
                    sql_lit(&r.space),
                    sql_lit(&r.id),
                    r.rev.as_deref().map(sql_lit).unwrap_or_else(|| "0".into()),
                ))
                .await?;
            }
            filled.push((&r.space, &r.id));
        }
        if !filled.is_empty() && self.fill.column_ty == "bytea" && self.field_decl()?.sealed {
            let sealed = tx
                .rows(&format!(
                    "SELECT DISTINCT {sp}, get_byte({c}, 0) FROM {t} \
                     WHERE length({c}) > 0 AND ({sp}, \"id\") IN ({})",
                    filled
                        .iter()
                        .map(|(s, i)| format!("({}, {})", sql_lit(s), sql_lit(i)))
                        .collect::<Vec<_>>()
                        .join(", "),
                    sp = q(SPACE),
                    c = self.col(),
                    t = self.table(),
                ))
                .await?;
            let under = sealed.into_iter().filter_map(|r| {
                let mut r = r.into_iter();
                Some((r.next()??, r.next()??.parse().ok()?))
            });
            self.keys_stand(&tx, under.collect()).await?;
        }
        // The list: a row filled is off it; a failed row is on it, or
        // counted again; a fallback is recorded.
        if !filled.is_empty() {
            tx.rows(&format!(
                "DELETE FROM \"$backfill_failures\" WHERE {} AND \"outcome\" = 'listed' \
                 AND (\"space\", \"row_id\") IN ({})",
                self.rows_key(),
                filled
                    .iter()
                    .map(|(s, i)| format!("({}, {})", sql_lit(s), sql_lit(i)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
            .await?;
        }
        for (r, o) in rows.iter().zip(outcomes) {
            let (outcome, class, reason) = match o {
                Some(RowOutcome::Failed { class, reason }) => ("listed", class, reason),
                Some(RowOutcome::Fallback { class, reason, .. }) => ("fallback", class, reason),
                _ => continue,
            };
            tx.rows(&format!(
                "INSERT INTO \"$backfill_failures\" (\"step\", \"entity\", \"field\", \"space\", \
                 \"row_id\", \"outcome\", \"class\", \"reason\", \"attempts\", \"at\") \
                 VALUES ({}, {}, {}, {}, {}, {}, {}, {}, 1, {at}) \
                 ON CONFLICT (\"step\", \"entity\", \"field\", \"space\", \"row_id\") DO UPDATE \
                 SET \"outcome\" = EXCLUDED.\"outcome\", \"class\" = EXCLUDED.\"class\", \
                 \"reason\" = EXCLUDED.\"reason\", \"at\" = EXCLUDED.\"at\", \
                 \"attempts\" = \"$backfill_failures\".\"attempts\" + 1",
                sql_lit(self.step),
                sql_lit(&self.fill.entity),
                sql_lit(&self.fill.field),
                sql_lit(&r.space),
                sql_lit(&r.id),
                sql_lit(outcome),
                sql_lit(class),
                sql_lit(reason),
            ))
            .await?;
        }
        if images {
            // Only the rows this chunk filled.
            let mine: std::collections::BTreeSet<(&str, &str)> = filled.iter().copied().collect();
            let before: Vec<_> = before
                .into_iter()
                .filter(|(s, i, _)| mine.contains(&(s.as_str(), i.as_str())))
                .collect();
            let after_rows = self.image_rows(&tx, range).await?;
            self.image_groups(&tx, &before, &after_rows).await?;
        }
        if capped {
            // Stopped at the cap: what was filled is kept, and the cursor
            // stays. A run again walks from the first row.
            tx.commit().await?;
            return Ok(Chunk::Capped {
                rows: filled.len() as i64,
            });
        }
        let done = self.fold(&tx, range).await?;
        tx.rows(&format!(
            "UPDATE \"$backfills\" SET \"cursor_space\" = {}, \"cursor_id\" = {}, \
             \"rows_done\" = \"rows_done\" + {done}, \"attempts\" = 0, \"last_error\" = NULL, \
             \"updated_at\" = {} WHERE {}",
            sql_lit(us),
            sql_lit(ui),
            now(),
            self.key()
        ))
        .await?;
        tx.commit().await?;
        Ok(Chunk::Advanced { rows: done })
    }

    /// **Verify** (B3): the whole table, read once. Then the summarised
    /// record, and `done`, in one transaction.
    ///
    /// A backfill that fails verify starts over: the cursor and the space
    /// hashes are cleared, so a run again walks every row and fills what is
    /// empty. A sealed one also clears every sealed value beside the
    /// plaintext, so a run again seals each row's plaintext as it is then.
    pub async fn verify_and_close(&self) -> Result<Verified, BackfillRefusal> {
        self.verify(false).await
    }

    /// **Verify under live writes** (increment 11a): the tenant kept
    /// writing while the worker ran, and the move overlay kept each row's
    /// new column at the mapping. So a row added, or a value changed behind
    /// the cursor, is expected, and the per-chunk counts and hashes are not
    /// compared. What must hold is the plan's verify (§5): no row left null,
    /// and every row's new column equal to the mapping over its own
    /// columns. The record then carries the count and hash read now.
    pub async fn verify_live_and_close(&self) -> Result<Verified, BackfillRefusal> {
        self.verify(true).await
    }

    async fn verify(&self, live: bool) -> Result<Verified, BackfillRefusal> {
        let out = self.verify_inner(live).await;
        if let Err(BackfillRefusal::Verify { .. }) = &out {
            // A sealed backfill clears what it sealed, so a run again seals
            // each row's plaintext as it is then.
            if self.fill.sealing_from.is_some() || self.fill.indexing_from.is_some() {
                self.pool
                    .rows(&format!(
                        "UPDATE {t} SET {c} = NULL WHERE {c} IS NOT NULL AND {mine}",
                        t = self.table(),
                        c = self.col(),
                        mine = self.in_space(),
                    ))
                    .await?;
            }
            // Any other keeps its values. Either way the walk starts over,
            // as the refusal says: a row a write added behind the cursor,
            // or a value changed after its chunk, is read again, and only
            // an empty row is filled.
            self.restart().await?;
        }
        out
    }

    async fn verify_inner(&self, live: bool) -> Result<Verified, BackfillRefusal> {
        let p = self.progress().await?;
        if p.finished() {
            return Ok(Verified {
                rows: p.rows_done,
                spaces: Vec::new(),
                already: true,
            });
        }
        self.verify_copies().await?;
        // No row left null. A sealed backfill leaves a null plaintext null.
        let plain = self.plain_col();
        let sealed_src = self.sealed_col();
        self.verify_filled(&plain).await?;
        let got = self.verify_hashes(&plain, &sealed_src).await?;
        self.verify_recorded(&got, live).await?;
        self.record_verified(&p, &got).await
    }

    /// A verify refusal of this backfill, at `row` when one is named.
    fn verify_fail(&self, row: Option<String>, why: String) -> BackfillRefusal {
        BackfillRefusal::Verify {
            entity: self.fill.entity.clone(),
            field: self.fill.field.clone(),
            row,
            why,
        }
    }

    /// The copies of an entity rename, split, move or merge: each row
    /// holds what the other shape holds.
    async fn verify_copies(&self) -> Result<(), BackfillRefusal> {
        let fail = |row: Option<String>, why: String| self.verify_fail(row, why);
        let first = first_row;
        // An entity rename's copy: both tables hold the same rows, each
        // with the same columns. Writes during the copy kept both current.
        if let Some(from) = self.fill.copy_from() {
            let on = self
                .copied_pairs()
                .iter()
                .map(|(n, o)| format!("o.{} IS NOT DISTINCT FROM n.{}", q(o), q(n)))
                .collect::<Vec<_>>()
                .join(" AND ");
            let off = self
                .pool
                .rows(&format!(
                    "SELECT coalesce(o.{sp}, n.{sp}), coalesce(o.\"id\", n.\"id\") \
                     FROM {o} o FULL JOIN {t} n ON o.{sp} = n.{sp} AND o.\"id\" = n.\"id\" \
                     WHERE o.\"id\" IS NULL OR n.\"id\" IS NULL OR NOT ({on}) LIMIT 1",
                    sp = q(SPACE),
                    o = q(from),
                    t = self.table(),
                ))
                .await?;
            if let Some(row) = first(off) {
                return Err(fail(
                    Some(row),
                    format!("is not the same in `{from}` and `{}`", self.fill.entity),
                ));
            }
        }
        // An entity split's copy: one part row per whole row, holding the
        // whole row's moved columns. Writes during the copy kept both
        // shapes current.
        if let Some((whole, link, _)) = self.fill.part_of() {
            let on = self
                .moved_columns(link)
                .iter()
                .map(|c| format!("w.{c} IS NOT DISTINCT FROM p.{c}", c = q(c)))
                .chain(std::iter::once("TRUE".to_string()))
                .collect::<Vec<_>>()
                .join(" AND ");
            let off = self
                .pool
                .rows(&format!(
                    "SELECT w.{sp}, w.\"id\" FROM {w} w LEFT JOIN {t} p \
                     ON p.{sp} = w.{sp} AND p.{l} = w.\"id\" \
                     WHERE p.\"id\" IS NULL OR NOT ({on}) LIMIT 1",
                    sp = q(SPACE),
                    w = q(whole),
                    l = q(link),
                    t = self.table(),
                ))
                .await?;
            if let Some(row) = first(off) {
                return Err(fail(
                    Some(row),
                    format!("has no row in `{}` that holds its values", self.fill.entity),
                ));
            }
        }
        // A move's or a merge's copy: each row of the entity the fields come
        // from, and the row its link names, hold the same values. Writes
        // during the copy kept both current.
        // A move through a link that is not unique: each receiving row
        // holds what the rule gives it now.
        if let Some(p) = self.fill.pick() {
            let off = self.pool.rows(&p.mismatch_sql()).await?;
            if let Some(row) = first(off) {
                return Err(fail(
                    Some(row),
                    "holds other values than its rule gives it".to_string(),
                ));
            }
        }
        if let (Some((from, link, columns, _)), None) = (self.fill.merge_from(), self.fill.pick()) {
            let on = columns
                .iter()
                .map(|c| format!("t.{c} IS NOT DISTINCT FROM s.{c}", c = q(c)))
                .chain(std::iter::once("TRUE".to_string()))
                .collect::<Vec<_>>()
                .join(" AND ");
            let off = self
                .pool
                .rows(&format!(
                    "SELECT s.{sp}, s.\"id\" FROM {f} s LEFT JOIN {t} t \
                     ON t.{sp} = s.{sp} AND t.\"id\" = s.{l} \
                     WHERE t.\"id\" IS NULL OR NOT ({on}) LIMIT 1",
                    sp = q(SPACE),
                    f = q(from),
                    l = q(link),
                    t = self.table(),
                ))
                .await?;
            if let Some(row) = first(off) {
                return Err(fail(
                    Some(row),
                    format!("has values its `{}` row does not hold", self.fill.entity),
                ));
            }
        }
        Ok(())
    }

    /// No row left null, and a new column filled by an expression holds
    /// the mapping on every row.
    async fn verify_filled(&self, plain: &Option<String>) -> Result<(), BackfillRefusal> {
        let fail = |row: Option<String>, why: String| self.verify_fail(row, why);
        let first = first_row;
        let unfilled = match (plain, self.fill.code, &self.fill.sql) {
            (Some(p), _, _) => format!("{} IS NULL AND {p} IS NOT NULL", self.col()),
            // A split's or a merge's new field (B12) may be optional, and a
            // row its mapping does not parse stays null: only a row the
            // mapping gives a value to must hold one. A required one's
            // unparsed rows are refused before the step (the pre-check).
            (None, "B12", Some(sql)) => format!("{} IS NULL AND ({sql}) IS NOT NULL", self.col()),
            (None, _, _) => format!("{} IS NULL", self.col()),
        };
        let nulls = if self.fill.copy_from().is_some()
            || self.fill.part_of().is_some()
            || self.fill.merge_from().is_some()
        {
            Vec::new()
        } else {
            self.pool
                .rows(&format!(
                    "SELECT {sp}, \"id\" FROM {t} WHERE {unfilled} AND {mine} ORDER BY {sp}, \"id\" \
                     LIMIT 1",
                    sp = q(SPACE),
                    t = self.table(),
                    mine = self.in_space(),
                ))
                .await?
        };
        if let Some(row) = first(nulls) {
            return Err(fail(Some(row), "has a row the backfill left null".into()));
        }
        // A tree's every row holds the path and depth its parents give it.
        if let Some(tree) = self.fill.tree() {
            let mine = self.in_space();
            self.refuse_broken_tree(&self.pool.rows(&tree.broken_sql(&mine)).await?)?;
            let off = self.pool.rows(&tree.misplaced_sql(&mine)).await?;
            if let Some(row) = first(off) {
                return Err(fail(
                    Some(row),
                    format!("holds another place than its `{}` gives it", tree.parent),
                ));
            }
        }
        // A new column (B1, B2) filled by an expression holds the mapping on
        // every row. A B5 field kept what its rows already held, and a value
        // the migration makes is another each time.
        if let (FillMapping::Expr(_), Some(sql), "B1" | "B2" | "B4" | "B12", false) = (
            &self.fill.mapping,
            &self.fill.sql,
            self.fill.code,
            self.fill.is_migration_value(),
        ) {
            let off = self
                .pool
                .rows(&format!(
                    "SELECT {sp}, \"id\" FROM {t} WHERE {c} IS DISTINCT FROM ({sql}) AND {mine} \
                     ORDER BY {sp}, \"id\" LIMIT 1",
                    sp = q(SPACE),
                    t = self.table(),
                    c = self.col(),
                    mine = self.in_space()
                ))
                .await?;
            if let Some(row) = first(off) {
                return Err(fail(
                    Some(row),
                    format!(
                        "holds a value other than the mapping `{}`",
                        self.fill.mapping.text()
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Each space's count and content hash, recomputed over the table
    /// in `($space, id)` pages.
    /// A sealed backfill also opens every value, in memory, and compares
    /// it with the row's plaintext: a value written after its chunk, or a
    /// seal at the wrong row, fails here.
    async fn verify_hashes(
        &self,
        plain: &Option<String>,
        sealed_src: &Option<String>,
    ) -> Result<BTreeMap<String, (i64, [u8; 32])>, BackfillRefusal> {
        let mut got: BTreeMap<String, (i64, [u8; 32])> = BTreeMap::new();
        let mut cursor: Option<(String, String)> = None;
        let mut lease: Option<(String, ordo_crypto::KeyLease)> = None;
        loop {
            let page = self
                .pool
                .rows(&format!(
                    "SELECT {sp}, \"id\", {v}{p} FROM {t} WHERE {a} ORDER BY {sp}, \"id\" \
                     LIMIT 5000",
                    sp = q(SPACE),
                    v = self.value(),
                    p = plain
                        .as_deref()
                        .map(|p| format!(", {p}"))
                        .or_else(|| sealed_src.as_deref().map(|p| format!(", {p}::text")))
                        .unwrap_or_default(),
                    t = self.table(),
                    a = self.after(&cursor),
                ))
                .await?;
            if plain.is_some() {
                self.verify_seals(&page, &mut lease)?;
            }
            // A blind-index backfill (B8) computes every row's index again
            // from its sealed value and compares.
            if sealed_src.is_some() {
                self.verify_indexes(&page, &mut lease)?;
            }
            if page.is_empty() {
                break;
            }
            for r in &page {
                let (Some(s), Some(id)) =
                    (r.first().cloned().flatten(), r.get(1).cloned().flatten())
                else {
                    continue;
                };
                let v = r.get(2).cloned().flatten();
                let e = got.entry(s.clone()).or_insert((0, [0u8; 32]));
                e.0 += 1;
                e.1 = backfill_row_hash(&e.1, &s, &id, v.as_deref());
                cursor = Some((s, id));
            }
        }
        Ok(got)
    }

    /// A page of a sealed backfill: every sealed value opens to its row's
    /// plaintext.
    fn verify_seals(
        &self,
        page: &[ordo_exec::TextRow],
        lease: &mut Option<(String, ordo_crypto::KeyLease)>,
    ) -> Result<(), BackfillRefusal> {
        let fail = |row: Option<String>, why: String| self.verify_fail(row, why);
        for r in page {
            let (Some(s), Some(id)) = (r.first().cloned().flatten(), r.get(1).cloned().flatten())
            else {
                continue;
            };
            let sealed = r.get(2).cloned().flatten();
            let text = r.get(3).cloned().flatten();
            let opened = match &sealed {
                None => None,
                Some(hexed) => {
                    if lease.as_ref().is_none_or(|(x, _)| *x != s) {
                        *lease = Some((s.clone(), self.lease(&s)?));
                    }
                    let (_, l) = lease.as_ref().expect("taken just above");
                    let bytes = unhex(hexed.strip_prefix("\\x").unwrap_or(hexed));
                    let keys = self.keys.as_ref().expect("a lease was taken");
                    let open = keys
                        .open_at(
                            l,
                            &self.fill.entity,
                            &self.fill.field,
                            ordo_crypto::Anchor::Row(&id),
                            &bytes,
                        )
                        .map_err(|e| {
                            fail(Some(format!("{s}/{id}")), format!("does not open: {e}"))
                        })?;
                    Some(String::from_utf8_lossy(&open).into_owned())
                }
            };
            if opened != text {
                return Err(fail(
                    Some(format!("{s}/{id}")),
                    "holds a sealed value other than the row's plaintext: it changed \
                     after its chunk"
                        .into(),
                ));
            }
        }
        Ok(())
    }

    /// A page of a blind-index backfill: every row's index is computed
    /// again from its sealed value and compared.
    fn verify_indexes(
        &self,
        page: &[ordo_exec::TextRow],
        lease: &mut Option<(String, ordo_crypto::KeyLease)>,
    ) -> Result<(), BackfillRefusal> {
        let fail = |row: Option<String>, why: String| self.verify_fail(row, why);
        for r in page {
            let (Some(s), Some(id)) = (r.first().cloned().flatten(), r.get(1).cloned().flatten())
            else {
                continue;
            };
            if lease.as_ref().is_none_or(|(x, _)| *x != s) {
                *lease = Some((s.clone(), self.lease(&s)?));
            }
            let (_, l) = lease.as_ref().expect("taken just above");
            let want = self.index_of(l, &s, &id, r.get(3).cloned().flatten().as_deref())?;
            let held = r.get(2).cloned().flatten().unwrap_or_default();
            if held.strip_prefix("\\x").unwrap_or(&held) != hex(&want) {
                return Err(fail(
                    Some(format!("{s}/{id}")),
                    "holds a blind index other than its sealed value's: the value \
                     changed after its chunk"
                        .into(),
                ));
            }
        }
        Ok(())
    }

    /// Each space's count and hash against what the backfill recorded,
    /// unless the tenant kept writing (`live`).
    async fn verify_recorded(
        &self,
        got: &BTreeMap<String, (i64, [u8; 32])>,
        live: bool,
    ) -> Result<(), BackfillRefusal> {
        let fail = |row: Option<String>, why: String| self.verify_fail(row, why);
        let held = self
            .pool
            .rows(&format!(
                "SELECT \"space\", \"rows\", \"hash\" FROM \"$backfill_spaces\" WHERE {} \
                 ORDER BY \"space\"",
                self.rows_key()
            ))
            .await?;
        let mut recorded: BTreeMap<String, (i64, [u8; 32])> = BTreeMap::new();
        for r in held {
            if let (Some(s), Some(n), Some(h)) = (
                r.first().cloned().flatten(),
                r.get(1).cloned().flatten().and_then(|n| n.parse().ok()),
                r.get(2).cloned().flatten().and_then(|h| unhex32(&h)),
            ) {
                recorded.insert(s, (n, h));
            }
        }
        for (s, (n, h)) in got.iter().filter(|_| !live) {
            match recorded.get(s) {
                Some((rn, rh)) if rn == n && rh == h => {}
                Some((rn, _)) if rn != n => {
                    return Err(fail(
                        None,
                        format!(
                            "in space `{s}` holds {n} row(s), and the backfill filled {rn}. \
                             A row was added or removed while it ran"
                        ),
                    ))
                }
                Some(_) => {
                    return Err(fail(
                        None,
                        format!(
                            "in space `{s}` does not hash to what the backfill wrote: a value \
                             changed after its chunk"
                        ),
                    ))
                }
                None => {
                    return Err(fail(
                        None,
                        format!("in space `{s}` has rows the backfill never reached"),
                    ))
                }
            }
        }
        if let Some(s) = recorded.keys().find(|s| !live && !got.contains_key(*s)) {
            return Err(fail(
                None,
                format!("in space `{s}` lost every row the backfill filled"),
            ));
        }
        Ok(())
    }

    /// The record, and `done`, in one transaction: begun, committed or
    /// rolled back here.
    async fn record_verified(
        &self,
        p: &Progress,
        got: &BTreeMap<String, (i64, [u8; 32])>,
    ) -> Result<Verified, BackfillRefusal> {
        // The record, and `done`, in one transaction.
        let tx = self.pool.begin_for(OpClass::AddressedWrite).await?;
        let state = tx
            .rows(&format!(
                "SELECT \"state\" FROM \"$backfills\" WHERE {} FOR UPDATE",
                self.key()
            ))
            .await?;
        if state
            .first()
            .and_then(|r| r.first().cloned().flatten())
            .as_deref()
            == Some("done")
        {
            let _ = tx.rollback().await;
            return Ok(Verified {
                rows: p.rows_done,
                spaces: Vec::new(),
                already: true,
            });
        }
        let mut spaces = Vec::new();
        for (s, (n, h)) in got {
            if self.fill.audit == BackfillAudit::Summarised {
                let group = CommandGroup {
                    correlation: ordo_secevent::correlation::mint(),
                    actor: Actor::System(BACKFILL_COMPONENT.into()),
                    commands: Vec::new(),
                    owner_administration: false,
                    restored_unverified: false,
                    restore: None,
                    backfill: Some(BackfillRecord {
                        space: SpaceId(s.clone()),
                        kind: BackfillAudit::Summarised,
                        step: self.step.to_string(),
                        entity: self.fill.entity.clone(),
                        field: self.fill.field.clone(),
                        mapping: self.fill.mapping.text(),
                        rows: *n as u64,
                        content: *h,
                    }),
                };
                tx.append_group(&group)
                    .await
                    .map_err(|e| BackfillRefusal::Store(format!("the summary group: {e}")))?;
            }
            spaces.push(SpaceVerified {
                space: s.clone(),
                rows: *n,
                content: hex(h),
            });
        }
        let total: i64 = got.values().map(|(n, _)| n).sum();
        tx.rows(&format!(
            "UPDATE \"$backfills\" SET \"state\" = 'done', \"rows_total\" = {total}, \
             \"updated_at\" = {} WHERE {}",
            now(),
            self.key()
        ))
        .await?;
        tx.commit().await?;
        Ok(Verified {
            rows: total,
            spaces,
            already: false,
        })
    }
}

/// The first row's space and id, as a verify refusal names it.
fn first_row(rows: Vec<ordo_exec::TextRow>) -> Option<String> {
    rows.first().map(|r| {
        format!(
            "{}/{}",
            r.first().cloned().flatten().unwrap_or_default(),
            r.get(1).cloned().flatten().unwrap_or_default()
        )
    })
}

/// What verify found, per space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    pub rows: i64,
    pub spaces: Vec<SpaceVerified>,
    /// Verified and recorded by an earlier run.
    pub already: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceVerified {
    pub space: String,
    pub rows: i64,
    /// The content hash, hex.
    pub content: String,
}

/// A row's image as a function's input: field names to JSON values. A
/// sealed value is what `sealed` makes of its handle.
fn image_json(img: &ordo_commandlog::Image, sealed: &mut dyn FnMut(&[u8; 16]) -> Value) -> Value {
    Value::Object(
        img.iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    match v {
                        ordo_commandlog::Value::Null => Value::Null,
                        ordo_commandlog::Value::Bool(b) => Value::Bool(*b),
                        ordo_commandlog::Value::Int(n) => Value::from(*n),
                        ordo_commandlog::Value::Text(s) | ordo_commandlog::Value::Id(s) => {
                            Value::String(s.clone())
                        }
                        ordo_commandlog::Value::Decimal(d) => Value::String(d.to_string()),
                        ordo_commandlog::Value::SealedRef(h) => sealed(h),
                    },
                )
            })
            .collect(),
    )
}

/// One row's answer from the function, or its failure `(class, reason)`.
type Answer = Result<Value, (String, String)>;

/// The function a fill calls and what the plan lets it use.
struct FnCallSpec<'a> {
    functions: &'a dyn BackfillFunctions,
    name: &'a str,
    secrets: &'a [String],
    hosts: &'a [String],
}

/// What the list says of a failure: never the value, nor the function's
/// own message, which may hold one. That message is in the function's run.
fn failure_reason(class: &str, name: &str, tries: u32) -> String {
    match class {
        "threw" => {
            format!("the function threw on it. Its message is in its run: `ordo fn runs {name}`")
        }
        "timeout" => format!("the call ran past the function's time limit, {tries} time(s)"),
        "outside_call" => format!("an outside call failed, {tries} time(s)"),
        "busy" => format!("the function engine was busy, {tries} time(s)"),
        "out_of_memory" => "the call ran out of memory".into(),
        "bad_output" => "its answer was not JSON, or over the function's output limit".into(),
        "bad_input" => "its input was over the function's input limit".into(),
        other => format!("the call failed: {other}"),
    }
}

/// One answer as the text the column takes, checked against the field's
/// type. The refusal names what came and what the field takes, never the
/// value.
fn answer_text(
    entity: &str,
    f: &ordo_schema::Field,
    v: &Value,
) -> Result<String, (String, String)> {
    use ordo_syntax::decl::ScalarTy as T;
    let kind = match v {
        Value::Null => {
            return Err((
                "null".into(),
                format!("it answered null, and `{entity}.{}` is required", f.name),
            ))
        }
        Value::String(_) => "a string",
        Value::Number(_) => "a number",
        Value::Bool(_) => "true or false",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    };
    let wrong = |takes: &str| {
        (
            "wrong_type".to_string(),
            format!(
                "it answered {kind} where `{entity}.{}` takes {takes}",
                f.name
            ),
        )
    };
    match f.ty.value_ty() {
        T::Json => Ok(v.to_string()),
        T::Int | T::Money(_) | T::Duration(_) => match v {
            Value::Number(n) if n.is_i64() => Ok(n.to_string()),
            _ => Err(wrong("a whole number")),
        },
        T::Decimal(_) => match v {
            Value::Number(n) => Ok(n.to_string()),
            Value::String(s) => Ok(s.clone()),
            _ => Err(wrong("a number")),
        },
        T::Bool => match v {
            Value::Bool(b) => Ok(b.to_string()),
            _ => Err(wrong("true or false")),
        },
        T::Text | T::Id | T::Uri | T::Date | T::Datetime | T::Blob => match v {
            Value::String(s) => Ok(s.clone()),
            _ => Err(wrong("a string")),
        },
    }
}

/// A logged value as the text its column renders, for the content hash.
fn value_text(v: &ordo_commandlog::Value) -> Option<String> {
    match v {
        ordo_commandlog::Value::Null => None,
        ordo_commandlog::Value::Bool(b) => Some(if *b { "true" } else { "false" }.into()),
        ordo_commandlog::Value::Int(n) => Some(n.to_string()),
        ordo_commandlog::Value::Text(s) | ordo_commandlog::Value::Id(s) => Some(s.clone()),
        ordo_commandlog::Value::Decimal(d) => Some(d.to_string()),
        ordo_commandlog::Value::SealedRef(_) => None,
    }
}

/// Images are refused for an entity with sealed or file fields
/// (`schema_apply::backfill_step`), so nothing is ever sealed here.
struct NoSeal;

impl ordo_schema::image::SealSink for NoSeal {
    fn seal_ref(
        &mut self,
        entity: &str,
        field: &str,
        _anchor: &str,
        _envelope: &[u8],
    ) -> Result<ordo_commandlog::Value, ordo_schema::image::ImageError> {
        Err(ordo_schema::image::ImageError::Sink(format!(
            "`{entity}.{field}` is sealed; a backfill with images does not reach one"
        )))
    }
}
