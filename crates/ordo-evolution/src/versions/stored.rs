//! The named settings' rows in `$version_settings`, read and written one at
//! a time. It names nothing of the version store above it, so the modules
//! that keep a setting there (`crate::backfill`, `crate::windows`) do not
//! join the store's files in a cycle.

use ordo_exec::{sql_lit, Pool, PoolError};

use super::pin_lock::{pin_lock_sql, PINS_CHANNEL};

/// `$version_settings`, beside `$revocations`: every change to the three
/// version settings (`VersionSetting`), append-only, with who, why and
/// when. A setting's value is its newest row's; `value` NULL is unset.
pub(crate) const SETTINGS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$version_settings\" ( \
  \"seq\" bigserial PRIMARY KEY, \
  \"setting\" text NOT NULL, \
  \"value\" text NULL, \
  \"actor\" text NOT NULL, \
  \"reason\" text NOT NULL, \
  \"at\" bigint NOT NULL \
); \
CREATE INDEX IF NOT EXISTS \"$version_settings_setting\" \
  ON \"$version_settings\" (\"setting\", \"seq\")";

/// **One named setting's stored value** in `$version_settings`, for the
/// settings stored beside the version settings by other modules (the
/// window caps, `soak.length`). `None` when unset, cleared, or the table
/// is not there yet.
pub(crate) async fn stored_named(pool: &Pool, name: &str) -> Result<Option<String>, PoolError> {
    match pool
        .rows(&format!(
            "SELECT \"value\" FROM \"$version_settings\" WHERE \"setting\" = {} \
             ORDER BY \"seq\" DESC LIMIT 1",
            sql_lit(name)
        ))
        .await
    {
        Ok(rows) => Ok(rows.first().and_then(|r| r.first().cloned().flatten())),
        Err(e) if e.is_missing_table() => Ok(None),
        Err(e) => Err(e),
    }
}

/// **Write one named setting's row**, checked by the caller, under the pin
/// lock with the pin stream's nudge, with who and why. `false` when it
/// already held that value (or clearing what was never set): nothing is
/// written.
pub(crate) async fn record_named(
    pool: &Pool,
    name: &str,
    value: Option<&str>,
    actor: &str,
    reason: &str,
    at: u64,
) -> Result<bool, PoolError> {
    if pool.rows(SETTINGS_DDL).await.is_err() {
        pool.rows(SETTINGS_DDL).await?;
    }
    let tx = pool.begin().await?;
    tx.rows(&pin_lock_sql()).await?;
    let now = tx
        .rows(&format!(
            "SELECT \"value\" FROM \"$version_settings\" WHERE \"setting\" = {} \
             ORDER BY \"seq\" DESC LIMIT 1",
            sql_lit(name)
        ))
        .await?;
    let current = now.first().and_then(|r| r.first().cloned().flatten());
    if current.as_deref() == value {
        tx.rollback().await?;
        return Ok(false);
    }
    tx.rows(&format!(
        "INSERT INTO \"$version_settings\" (\"setting\", \"value\", \"actor\", \"reason\", \"at\") \
         VALUES ({}, {}, {}, {}, {at})",
        sql_lit(name),
        value.map(sql_lit).unwrap_or_else(|| "NULL".into()),
        sql_lit(actor),
        sql_lit(reason),
    ))
    .await?;
    tx.notify(PINS_CHANNEL, "").await?;
    tx.commit().await?;
    Ok(true)
}
