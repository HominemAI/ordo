//! **A fill's walk with the writes held**, and the fence that follows.
//!
//! What a pin moves behind when rows must be current at that moment: a
//! move's switch (`crate::dual_writes`) and a space moving onto a tree a
//! direct run made (`crate::tree_places`). It names neither, nor the
//! version store, so both can call it.

use ordo_exec::{sql_lit, Pool, PoolError, TxConn};
use ordo_schema::Entity;
use serde_json::{json, Value};

use crate::backfill::{check_hold_under_timeout, Backfill, BackfillRefusal, BackfillSettings};
use crate::schema_apply::BackfillStep;
use crate::step_context::StepContext;

/// The settings a pass that must reach the end runs with: the move's,
/// with no budget.
pub(crate) fn to_the_end(ctx: &StepContext) -> BackfillSettings {
    let mut s = ctx.settings.clone();
    s.budget = None;
    s
}

/// **One walk of each function fill over the rows still waiting**, to the
/// end (owner ruling 2026-11-30, ask 1): the move's catch-up. A row the
/// version before wrote after the copy was emptied by its write and is
/// computed now from what it holds. With `verify`, each is verified under
/// live writes and closed; a fill already closed is left. A row the
/// function fails on is listed, and the walk refuses as build 1's does.
pub(crate) async fn catch_up(
    target: &Pool,
    step: &str,
    to: &str,
    fills: &[(BackfillStep, Entity)],
    ctx: &StepContext,
    at: CatchUp,
    space: Option<&str>,
) -> Result<Vec<Value>, BackfillRefusal> {
    let verify = at == CatchUp::After;
    let settings = to_the_end(ctx);
    let mut reports = Vec::new();
    for (bf, entity) in fills {
        let worker = Backfill {
            pool: target,
            step,
            version: to,
            fill: bf,
            entity,
            settings: &settings,
            functions: ctx.functions.clone(),
            keys: ctx.keys.clone(),
            space,
        };
        if worker.ensure().await?.finished() {
            continue;
        }
        // After the switch the new version keeps a tree's places itself. A
        // walk beside it could put back a place it has just changed, so the
        // places are only verified: the walk with writes held set them all.
        // The new version grants a create's access itself too, and a person
        // may have taken a grant away since.
        let progress = if verify && (bf.tree().is_some() || bf.creator().is_some()) {
            let mut p = worker.progress().await?;
            p.access = worker.access_report().await?;
            p
        } else {
            worker.restart().await?;
            Box::pin(worker.run_with(&ctx.creators)).await?
        };
        let mut report = json!({
            "entity": bf.entity, "field": bf.field, "mapping": bf.mapping.text(),
            "audit": bf.audit.as_str(), "progress": progress.to_json(),
            "catchUp": at.as_str(),
        });
        if let Some(s) = space {
            report["space"] = json!(s);
        }
        if verify {
            let verified = Box::pin(worker.verify_live_and_close()).await?;
            report["verified"] = json!({
                "rows": verified.rows,
                "already": verified.already,
                "spaces": verified.spaces.iter().map(|s| json!({
                    "space": s.space, "rows": s.rows, "content": s.content,
                })).collect::<Vec<_>>(),
            });
        }
        reports.push(report);
    }
    Ok(reports)
}

/// Which of a move's catch-ups runs ([`catch_up`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CatchUp {
    /// While the version before still writes, no write held.
    Before,
    /// At the switch, the tenant's writes held ([`hold_writes`]).
    Held,
    /// After the switch, verified.
    After,
}

impl CatchUp {
    fn as_str(self) -> &'static str {
        match self {
            CatchUp::Before => "before the switch",
            CatchUp::Held => "at the switch, writes held",
            CatchUp::After => "after the switch",
        }
    }
}

/// **Hold the tenant's writes for the switch** (owner ruling 2026-12-02,
/// board task `backfill-functions-the-10-choices-left` ask 5): take
/// `"$renames"` in `EXCLUSIVE` mode in the tenant's database. Every write
/// takes it in `ROW SHARE` mode as its first statement
/// (`ordo_exec::overlay::renames_in`), so this waits for the writes in
/// flight to end and holds each new one at its first statement, before its
/// snapshot, until the transaction ends. On a database of the tenant's own
/// only its writes wait. On the deployment's own database every space
/// there waits too: a write takes no lock of its own space before its
/// snapshot. The bound is the same. The backfill's own chunks do not take
/// the lock and run.
///
/// The wait for the lock is bounded by `max` too. Ending the transaction,
/// or dropping it, releases every write held.
async fn hold_writes(target: &Pool, max: std::time::Duration) -> Result<TxConn, PoolError> {
    target.rows(ordo_exec::overlay::RENAMES_DDL).await?;
    let tx = target.begin().await?;
    let ms = max.as_millis().max(1);
    tx.rows(&format!("SET LOCAL lock_timeout = {ms}")).await?;
    tx.rows(&format!("SET LOCAL statement_timeout = {ms}"))
        .await?;
    tx.rows("LOCK TABLE \"$renames\" IN EXCLUSIVE MODE").await?;
    Ok(tx)
}

/// The walk [`hold_and_catch_up`] made, verified under live writes and
/// closed, once the version that keeps the places serves.
pub(crate) async fn verify(
    target: &Pool,
    step: &str,
    to: &str,
    fills: &[(BackfillStep, Entity)],
    ctx: &StepContext,
    space: Option<&str>,
) -> Result<(), BackfillRefusal> {
    catch_up(target, step, to, fills, ctx, CatchUp::After, space)
        .await
        .map(|_| ())
}

/// Why [`hold_and_catch_up`] holds no write. Every write is released.
pub(crate) enum NotHeld {
    /// `backfill.switch_hold_max` passed before the walk ended.
    Exceeded(std::time::Duration),
    /// The bound is at or above the database's statement timeout, so a
    /// held write would time out.
    Bound(BackfillRefusal),
    /// The walk refused, naming the row.
    Fill(BackfillRefusal),
    Store(PoolError),
}

/// **Hold every write of `target`, and walk each fill to its end under
/// the hold** (owner ruling 2026-12-02, ask 5). The one hold a pin moves
/// behind: a move's switch (`crate::dual_writes`) and a space
/// moving onto a tree a direct run made ([`crate::tree_places`]). Bounded
/// by `backfill.switch_hold_max`. The caller moves the pin, raises the
/// fence and commits what comes back; dropping it releases the writes.
pub(crate) async fn hold_and_catch_up(
    target: &Pool,
    step: &str,
    to: &str,
    fills: &[(BackfillStep, Entity)],
    ctx: &StepContext,
    space: Option<&str>,
) -> Result<(TxConn, Vec<Value>), NotHeld> {
    let max = ctx.settings.switch_hold_max;
    let started = std::time::Instant::now();
    check_hold_under_timeout(max, target.limits().statement_timeout).map_err(NotHeld::Bound)?;
    let held = match hold_writes(target, max).await {
        Ok(tx) => tx,
        Err(e) if e.is_lock_timeout() || matches!(e, PoolError::StatementTimeout(_)) => {
            return Err(NotHeld::Exceeded(max))
        }
        Err(e) => return Err(NotHeld::Store(e)),
    };
    let left = max.saturating_sub(started.elapsed());
    let caught = tokio::time::timeout(
        left,
        Box::pin(catch_up(target, step, to, fills, ctx, CatchUp::Held, space)),
    )
    .await;
    let refused = match caught {
        Ok(Ok(mut caught)) => {
            let ms = started.elapsed().as_millis() as u64;
            for r in &mut caught {
                r["heldMs"] = json!(ms);
            }
            return Ok((held, caught));
        }
        Ok(Err(e)) => NotHeld::Fill(e),
        Err(_) => NotHeld::Exceeded(max),
    };
    let _ = held.rollback().await;
    Err(refused)
}

/// Each fill's walk started over, so the next switch's catch-up reads
/// every row again: a revert hands the rows back to the version before.
pub(crate) async fn reopen(
    target: &Pool,
    step: &str,
    to: &str,
    fills: &[(BackfillStep, Entity)],
    ctx: &StepContext,
    space: Option<&str>,
) -> Result<(), BackfillRefusal> {
    for (bf, entity) in fills {
        let worker = Backfill {
            pool: target,
            step,
            version: to,
            fill: bf,
            entity,
            settings: &ctx.settings,
            functions: ctx.functions.clone(),
            keys: ctx.keys.clone(),
            space,
        };
        worker.ensure().await?;
        worker.restart().await?;
    }
    Ok(())
}

/// Raise the pin fences of several spaces of one database, in one statement.
/// `crate::dual_writes::raise_fence` says what a fence does.
pub(crate) async fn raise_fences(target: &Pool, fences: &[(String, i64)]) -> Result<(), PoolError> {
    if fences.is_empty() {
        return Ok(());
    }
    target.rows(ordo_exec::PIN_FENCE_DDL).await?;
    let rows: Vec<String> = fences
        .iter()
        .map(|(space, epoch)| format!("({}, {epoch})", sql_lit(space)))
        .collect();
    target
        .rows(&format!(
            "INSERT INTO \"$pin_fence\" (\"space\", \"epoch\") VALUES {} \
             ON CONFLICT (\"space\") DO UPDATE \
             SET \"epoch\" = GREATEST(\"$pin_fence\".\"epoch\", EXCLUDED.\"epoch\")",
            rows.join(", ")
        ))
        .await?;
    Ok(())
}
