//! The pin lock, and the statements every pin change runs under it: the
//! lock itself, the re-pin with its nudge, the active version, and the one
//! statement that moves tenants.

use ordo_exec::{sql_lit, PoolError};

use super::*;

/// The tenant states that hold a pin. The same three the own-of latch
/// covers (`crate::tenants`): a tenant that is being built, serving, or
/// held still. Kept as SQL because every query below uses it so.
pub(super) const PINNED_STATES: &str = "('provisioning', 'active', 'paused')";

/// The advisory lock every pin change takes first, in its own
/// transaction: an activation, a new tenant's pin and the backfill. A new
/// tenant whose row committed while an activation's re-pin was running is
/// not in that statement's view, so without the turn it read the old active
/// version and kept it until the next activation (review, 2026-11-04).
pub const PIN_LOCK_NS: i32 = 0x4F52_5049;

/// **The pin stream's nudge** (`plan-versions.md` §1.8, ask 17): every
/// transaction that changes a pin notifies this channel before it commits.
/// The stream itself is `$pins`, read by `seq` ([`Versions::pins_since`]);
/// the nudge only says "read it now". A node that misses one reads it on
/// its reconcile tick, so a second region needs no shared `NOTIFY`.
///
/// Every pin change holds [`PIN_LOCK_NS`] until it commits, and `seq` is
/// drawn under it, so rows commit in `seq` order and a reader that has
/// seen row `n` has seen every row below it.
pub const PINS_CHANNEL: &str = "ordo_pins";

/// Run one pin-changing statement in `tx`, and nudge the pin stream in the
/// same transaction. The rows the statement returned.
pub(super) async fn repin(
    tx: &ordo_exec::TxConn,
    sql: &str,
) -> Result<Vec<Vec<Option<String>>>, PoolError> {
    let rows = tx.rows(sql).await?;
    if !rows.is_empty() {
        tx.notify(PINS_CHANNEL, "").await?;
    }
    Ok(rows)
}

pub(super) fn pin_lock_sql() -> String {
    format!("SELECT pg_advisory_xact_lock({PIN_LOCK_NS}, 0)")
}

/// The active version, read inside `tx`, after its pin lock.
pub(super) async fn active_in(tx: &ordo_exec::TxConn) -> Result<Option<String>, PoolError> {
    let rows = tx
        .rows("SELECT \"version\" FROM \"$activations\" ORDER BY \"seq\" DESC LIMIT 1")
        .await?;
    Ok(rows.first().and_then(|r| r.first().cloned().flatten()))
}

/// One statement that moves every tenant in a pinned state, and not yet on
/// `to`, onto `to`: the pin, its epoch, and a `$pins` row each. `filter`
/// narrows the tenants (`AND ...`). Returns one row per tenant moved.
///
/// One statement, so the rows it reads are locked (`FOR UPDATE`) for the
/// update that follows, and the history it writes is the change it made.
pub(super) fn repin_sql(
    to: &str,
    actor: &str,
    cause: PinCause,
    at: u64,
    filter: Option<&str>,
) -> String {
    let to = sql_lit(to);
    format!(
        "WITH old AS ( \
           SELECT \"$space\", \"version\" FROM \"$spaces\" \
           WHERE \"state\" IN {PINNED_STATES} AND \"version\" IS DISTINCT FROM {to} {} \
           FOR UPDATE), \
         moved AS ( \
           UPDATE \"$spaces\" s SET \"version\" = {to}, \"pin_epoch\" = s.\"pin_epoch\" + 1 \
           FROM old WHERE s.\"$space\" = old.\"$space\" \
           RETURNING s.\"$space\" AS \"space\", old.\"version\" AS \"from\", s.\"pin_epoch\") \
         INSERT INTO \"$pins\" (\"space\", \"from\", \"to\", \"epoch\", \"actor\", \"cause\", \"at\") \
         SELECT \"space\", \"from\", {to}, \"pin_epoch\", {}, {}, {at} FROM moved \
         RETURNING \"space\"",
        filter.unwrap_or(""),
        sql_lit(actor),
        sql_lit(cause.as_str()),
    )
}
