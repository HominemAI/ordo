//! The function tables, and one run found by its key. A leaf: the command
//! log ops read a run here without reaching the function runner.

use ordo_exec::{sql_lit, Pool, PoolError};
use serde_json::{json, Value};

/// The code store, and one row per call (§10). Both in the control
/// database. `IF NOT EXISTS`, as every table the host makes itself.
pub const FUNCTIONS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$fncode\" ( \
  \"hash\" text PRIMARY KEY, \
  \"code\" text NOT NULL, \
  \"size\" bigint NOT NULL, \
  \"stored_at\" bigint NOT NULL \
); \
CREATE TABLE IF NOT EXISTS \"$fnruns\" ( \
  \"seq\" bigserial PRIMARY KEY, \
  \"function\" text NOT NULL, \
  \"version\" text NOT NULL, \
  \"space\" text NOT NULL, \
  \"wake\" text NOT NULL, \
  \"principal\" text NOT NULL, \
  \"started_at\" bigint NOT NULL, \
  \"wall_ms\" bigint NOT NULL, \
  \"cpu_ms\" bigint NOT NULL, \
  \"peak_memory\" bigint NOT NULL, \
  \"fetches\" bigint NOT NULL, \
  \"hosts\" text NOT NULL, \
  \"bytes_out\" bigint NOT NULL, \
  \"bytes_in\" bigint NOT NULL, \
  \"outcome\" text NOT NULL, \
  \"message\" text NOT NULL, \
  \"logs\" text NOT NULL \
); \
CREATE INDEX IF NOT EXISTS \"$fnruns_space\" ON \"$fnruns\" (\"space\", \"seq\"); \
CREATE INDEX IF NOT EXISTS \"$fnruns_started\" ON \"$fnruns\" (\"started_at\"); \
ALTER TABLE \"$fnruns\" \
  ADD COLUMN IF NOT EXISTS \"blocked\" text NOT NULL DEFAULT '[]', \
  ADD COLUMN IF NOT EXISTS \"blocked_more\" bigint NOT NULL DEFAULT 0, \
  ADD COLUMN IF NOT EXISTS \"run_key\" text, \
  ADD COLUMN IF NOT EXISTS \"attempt\" integer";

/// Make the function tables, or bring older ones up to date. Under the
/// platform tables' guard ([`Pool::ensure_ddl`]): applies run at once, each
/// in its own process, and on tables already made this takes no table lock.
pub async fn ensure_tables(pool: &Pool) -> Result<(), PoolError> {
    pool.ensure_ddl(FUNCTIONS_DDL).await
}

/// The last attempt of the run a `trigger` woke in `tenant` under
/// `run_key`: its `$fnruns` number, function, version and outcome. `None`
/// when no function ran under that key, or its row was swept.
pub async fn of_run_key(
    control: &Pool,
    tenant: &str,
    run_key: &str,
) -> Result<Option<Value>, PoolError> {
    if !control.table_exists("$fnruns").await? {
        return Ok(None);
    }
    ensure_tables(control).await?;
    let rows = control
        .rows(&format!(
            "SELECT \"seq\", \"function\", \"version\", \"outcome\" FROM \"$fnruns\" \
             WHERE \"space\" = {} AND \"run_key\" = {} ORDER BY \"seq\" DESC LIMIT 1",
            sql_lit(tenant),
            sql_lit(run_key)
        ))
        .await?;
    Ok(rows.first().map(|r| {
        let cell = |i: usize| r.get(i).cloned().flatten().unwrap_or_default();
        json!({
            "seq": cell(0).parse::<u64>().unwrap_or(0),
            "function": cell(1),
            "version": cell(2),
            "outcome": cell(3),
        })
    }))
}
