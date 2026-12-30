//! **Dual writes on one tenant** (`plan-versions.md` increment 11a;
//! `plan-backfill-dual-writes.md` steps B2 and B4; owner rulings
//! 2026-10-01, D10, D11, Q1).
//!
//! A stored step that rewrites data (a rename declared with `prev`, a field
//! filled by `--fill`) moves one tenant from version X to version Y while it
//! keeps writing. Nothing it writes is lost, and a revert inside the soak
//! is a pin switch.
//!
//! # The phases (`$moves.phase`)
//!
//! | Phase | Serves | Writes |
//! |---|---|---|
//! | `expanding` | X | both, once the new columns exist |
//! | `backfilling` | X | both: X's ops, then the forward overlay |
//! | `gated` | X | both; verified, ready to switch |
//! | `soaking` | Y | both: Y's ops, then the reverse overlay |
//! | closed | Y | Y only; the row leaves `$moves` |
//!
//! - [`run`] opens the move, runs the expand, the backfill (to its end or
//!   its budget), verify under live writes, and the switch. Run again, it
//!   resumes where it stopped.
//! - [`revert`] moves the pin back in the soak. Every write made on Y is
//!   there on X, because Y also wrote X's columns.
//! - [`close`] ends the soak, early by the deployment owner or when
//!   `soak_until` passes ([`close_due`], on the tenant catch-up's tick).
//!
//! # The overlays
//!
//! Rendered once from the stored receipt when the move opens, and kept in
//! `$moves.overlay`, so every node reads the same ones ([`overlays_of`]).
//! The **forward** overlay sets each new column by the step's forward
//! mapping, and guards what Y requires. The **reverse** overlay sets each
//! renamed field's old column from the new one, and guards what X
//! requires. A write is checked under both versions (D10); a write one of
//! them refuses names both (`ordo_exec::overlay::Refused`).
//!
//! Opening, switching, reverting and closing each raise the tenant's pin
//! epoch in the transaction that changes the move, and the fence in the
//! tenant's database is raised to it at once ([`raise_fence`]). A node that
//! has not read the change yet is refused its next write there, reads the
//! pin and the move again, and writes once more with the right overlay.
//!
//! # The close (Q1)
//!
//! The `NOT NULL` each new column declares lands, the database records Y,
//! each renamed field's old column is recorded in `$orphans`, and the reader
//! grants are made again: a reader loses the old column at the soak's close
//! by a column grant (owner ruling 2026-11-23, Q1;
//! `plan-evolution-federation.md` F2). Then the move leaves `$moves`.
//!
//! # The deployment's own database (increment 11b part 2, §4)
//!
//! A tenant with no database of its own keeps its rows there, beside the
//! deployment's own space and other such tenants. Its move is the same
//! move, with three differences:
//!
//! - The expand and the copy run once for the database, at the first
//!   tenant's move. Later tenants find them done. `$renames` keeps both
//!   columns current for every space there, whatever version it serves.
//! - A step that fills a field records each fill in `$fills` there before
//!   its copy (11b part 4, [`record_fills`]). Every space there, whatever
//!   version it serves, then sets the column by the mapping while its
//!   version does not require the field, as `$renames` keeps a rename.
//! - The soaks of one step there close together ([`close`], [`close_due`]):
//!   when the last is due, and only once no space there serves the version
//!   before ([`still_on`]). The close lands the new shape's constraints,
//!   records the version, orphans the old column and remakes the reader
//!   grants once, for the whole database. A reader of a table there reads
//!   the old column until then (Q1). `ordo evolve --run` of the step there
//!   is refused while such a move is open (`moves_open`).
//!
//! # Uniques and checks the new version adds (11b part 4)
//!
//! In a step with dual writes the version before keeps writing until the
//! soaks close, so a unique or a check Y adds leaves the expand
//! (`schema_apply::Triaged::held`). The move's overlays hold it on every
//! row the moving tenant writes. On a shared database a held check is
//! recorded in `$held` after the expand ([`record_held`]), so every space
//! there, the ones still on the version before too, writes under it and is
//! refused by name. The copied rows are checked against it
//! before the switch, and every row again at the close; one that breaks it
//! refuses by name (`held_constraint_broken`), naming the rows. A check
//! lands at the close. A unique lands at the switch ([`land_uniques`]):
//! Y's writes that converge on its key need its index.
//! The guard of a unique reads the table for each row written, with no
//! index over the new column yet.
//!
//! # Backfill functions (D16; owner rulings 2026-11-30)
//!
//! A function is too slow for the write path, so it has no per-row
//! overlay. A field one fills is emptied by each write of the version
//! before (the forward overlay sets it `NULL`), and the move's **catch-up**
//! computes it again ([`catch_up`]): once before the switch while the
//! version before still writes, and once after it, when it writes no more,
//! with verify. The fill holds no write. At the switch alone the tenant's
//! writes are held ([`hold_writes`], owner ruling 2026-12-02, ask 5) while
//! one more catch-up fills the rows written since the one before, so the
//! new version never serves an empty required field. The hold is bounded
//! by `backfill.switch_hold_max` (`switch_hold_exceeded`). A held write
//! waits, then lands under the new version. A row the function fails on is
//! listed (build 1's list); the switch and the close wait while the list
//! holds it. The function reads the row as the new version declares it, with a
//! split's old fields ([`function_entity`]).
//!
//! A split's or a merge's **reverse function** runs at a revert in the soak
//! ([`revert_with`]): over each row whose `rev` differs from the one
//! recorded before the switch, while the new version still serves, then
//! once more after the pin moves back. With no reverse the step is one way
//! (`--one-way`), and the revert is refused as before. A rollback across a
//! reverse function runs it for every tenant, as a rollout's turns run
//! moves (`crate::every_tenant::revert_soaks_from`); one tenant still
//! reverts on its own.
//!
//! # Backfill functions on the deployment's own database
//!
//! (Board task `evolution-3-refusals-still-in-place`, ask 2, ruled "yes".)
//! A function move there is one tenant's: each walk, its list, its
//! hashes, its verify and the revisions a reverse reads are that space's
//! rows alone ([`crate::backfill::Backfill::space`]), so one tenant may be
//! on one version while another is on the next. A write of any space
//! still on the version before empties the column, as the forward overlay
//! does a moving tenant's: the fill is recorded in `$fills` with no rule
//! but `NULL` ([`record_fills`]), and each space's own move computes its
//! rows. The hold at the switch takes the database's write lock, so every
//! space there waits, for at most `backfill.switch_hold_max`.
//!
//! The soaks close together, as every step's there do. The close catches
//! up each closing tenant's rows, and refuses by name while a row of
//! another space is empty (`function_fill_rows_left`).
//!
//! The deployment's own space takes such a step at the rollout's step for
//! it, with no soak, as it moves for every other change ([`move_own_space`],
//! board task `evolution-3-refusals-still-in-place` ask 4): its rows
//! filled by the same walk, its writes held at the switch, its pin moved.
//! While it serves the version before, the close names it (`soak_shared`).
//! A rollback puts it back with its reverse function ([`OwnBack`]).
//!
//! # What waits
//!
//! - A rollout drives moves of tenants with a database of their own
//!   (`crate::every_tenant`); a tenant on the deployment's own database
//!   is still pinned by the rollout once that database holds the target.

use std::collections::HashMap;
use std::sync::Arc;

use ordo_exec::overlay::{Guard, MoveOverlay, OverlayEntity};
use ordo_exec::{sql_lit, Pool};
use ordo_schema::ddl::q;
use serde_json::{json, Value};

use crate::evolve::{EvolveRefusal, StepContext, StoredPlan};
use crate::schema_apply::{self as sa, BackfillStep, Program};
use crate::versions::{Move, MovePhase, PinChange, Versions};

/// `soak.length`'s default (§2.2): 7 days. 0 is allowed and closes the soak
/// at the switch.
pub const SOAK_DEFAULT_SECS: u64 = crate::evolve::SOAK_DEFAULT_DAYS * 86_400;

/// **`soak.length`, stored** (§7; owner, 2026-11-25: no number is hard
/// coded). Kept in `$version_settings` beside the version settings and set
/// with `ordo versions set soak.length <length> --reason "..."`. What a
/// move with no `--soak` of its own soaks for, a rollout's moves
/// included. Unset, [`SOAK_DEFAULT_SECS`].
pub const SOAK_SETTING: &str = "soak.length";

/// `soak.length` as stored, in seconds; the default when unset or
/// unreadable.
pub async fn stored_soak_secs(pool: &ordo_exec::Pool) -> Result<u64, EvolveRefusal> {
    Ok(
        match crate::versions::stored_named(pool, SOAK_SETTING).await? {
            Some(v) => soak_secs(&v).unwrap_or(SOAK_DEFAULT_SECS),
            None => SOAK_DEFAULT_SECS,
        },
    )
}

/// **Change `soak.length`**, or clear it with `None`, with who and why.
/// A value that is not a length is refused, naming the setting. `true`
/// when it changed, and the length in force after.
pub async fn set_soak(
    pool: &ordo_exec::Pool,
    value: Option<&str>,
    actor: &str,
    reason: &str,
    at: u64,
) -> Result<(bool, u64), EvolveRefusal> {
    let reason = crate::versions::check_reason(reason)?;
    let value = match value.map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) => {
            soak_secs(v).map_err(|_| {
                EvolveRefusal::Options(format!(
                    "`{SOAK_SETTING}` is a length like `7d`, `12h`, `30m`, or `0`, not `{}`. \
                     Set it with `ordo versions set {SOAK_SETTING} <length> --reason \"...\"`",
                    v.chars().take(40).collect::<String>()
                ))
            })?;
            Some(v.to_string())
        }
        None => None,
    };
    let changed =
        crate::versions::record_named(pool, SOAK_SETTING, value.as_deref(), actor, &reason, at)
            .await?;
    Ok((changed, stored_soak_secs(pool).await?))
}

/// The actor a soak closed by its time is recorded under.
pub const SOAK_ACTOR: &str = "system:soak";

/// Parse `soak.length`: `7d`, `12h`, `30m`, `90s`, or `0`.
pub fn soak_secs(text: &str) -> Result<u64, EvolveRefusal> {
    let t = text.trim();
    if t == "0" {
        return Ok(0);
    }
    ordo_exec::clock::duration_secs(t).ok_or_else(|| {
        EvolveRefusal::Options(format!(
            "`--soak {t}` is not a length: write `7d`, `12h`, `30m`, or `0` to close the soak \
             at the switch"
        ))
    })
}

// ── the overlays ─────────────────────────────────────────────────────────

/// **The one space a function's walk reads** (board task
/// `evolution-3-refusals-still-in-place`, ask 2): the tenant's, on the
/// deployment's own database, where other spaces' rows sit in the same
/// table; `None`, every row, on a database of the tenant's own.
fn walk_space(shared: bool, tenant: &str) -> Option<&str> {
    shared.then_some(tenant)
}

/// The entity a function fill reads and writes: as the version the step
/// goes to declares it, with the old fields of a split or a merge of it
/// that version no longer declares, as the version before does. A part's
/// function reads them; a reverse function fills one.
fn function_entity(
    x: &Program,
    y: &Program,
    entity: &str,
    maps: &[sa::MapStep],
) -> Option<ordo_schema::Entity> {
    let mut e = y.schema.native(entity)?.clone();
    let was = x.schema.native(entity);
    for m in maps.iter().filter(|m| m.entity == entity) {
        for f in &m.from {
            if e.field(f).is_none() {
                if let Some(old) = was.and_then(|w| w.field(f)) {
                    e.fields.push(old.clone());
                }
            }
        }
    }
    Some(e)
}

/// The fills a move computes at its catch-ups, from its overlays: a
/// backend function's and a tree's ([`sa::FillMapping::by_catch_up`]), each
/// with the entity it reads.
fn function_fills(
    x: &Program,
    y: &Program,
    overlay: &Value,
) -> Vec<(BackfillStep, ordo_schema::Entity)> {
    let maps: Vec<sa::MapStep> = overlay["maps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(sa::MapStep::from_json)
        .collect();
    overlay["backfills"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(BackfillStep::from_json)
        .filter(|b| b.mapping.by_catch_up())
        .filter_map(|b| {
            let e = function_entity(x, y, &b.entity, &maps)?;
            Some((b, e))
        })
        .collect()
}

/// The reverse functions of a move's splits and merges, from its
/// overlays: each as the fill a revert runs, with the entity it reads.
fn reverse_fills(
    x: &Program,
    y: &Program,
    overlay: &Value,
) -> Vec<(BackfillStep, ordo_schema::Entity)> {
    let maps: Vec<sa::MapStep> = overlay["maps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(sa::MapStep::from_json)
        .collect();
    let mut out = Vec::new();
    for m in &maps {
        for r in &m.reverse {
            let Some(old) = x.schema.native(&m.entity).and_then(|e| e.field(&r.field)) else {
                continue;
            };
            let Some(fill) = r.fill(&m.entity, &ordo_schema::ddl::column_ty(old)) else {
                continue;
            };
            if let Some(e) = function_entity(x, y, &m.entity, &maps) {
                out.push((fill, e));
            }
        }
    }
    out
}

/// The settings a pass that must reach the end runs with: the move's,
/// with no budget.
fn to_the_end(ctx: &StepContext) -> crate::backfill::BackfillSettings {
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
async fn catch_up(
    target: &Pool,
    step: &str,
    to: &str,
    fills: &[(BackfillStep, ordo_schema::Entity)],
    ctx: &StepContext,
    at: CatchUp,
    space: Option<&str>,
) -> Result<Vec<Value>, crate::backfill::BackfillRefusal> {
    let verify = at == CatchUp::After;
    let settings = to_the_end(ctx);
    let mut reports = Vec::new();
    for (bf, entity) in fills {
        let worker = crate::backfill::Backfill {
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
enum CatchUp {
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
async fn hold_writes(
    target: &Pool,
    max: std::time::Duration,
) -> Result<ordo_exec::TxConn, ordo_exec::PoolError> {
    target.rows(ordo_exec::overlay::RENAMES_DDL).await?;
    let tx = target.begin().await?;
    let ms = max.as_millis().max(1);
    tx.rows(&format!("SET LOCAL lock_timeout = {ms}")).await?;
    tx.rows(&format!("SET LOCAL statement_timeout = {ms}"))
        .await?;
    tx.rows("LOCK TABLE \"$renames\" IN EXCLUSIVE MODE").await?;
    Ok(tx)
}

/// One walk of each fill with no write held, before [`hold_and_catch_up`].
pub(crate) async fn walk(
    target: &Pool,
    step: &str,
    to: &str,
    fills: &[(BackfillStep, ordo_schema::Entity)],
    ctx: &StepContext,
    space: Option<&str>,
) -> Result<(), crate::backfill::BackfillRefusal> {
    catch_up(target, step, to, fills, ctx, CatchUp::Before, space)
        .await
        .map(|_| ())
}

/// The walk [`hold_and_catch_up`] made, verified under live writes and
/// closed, once the version that keeps the places serves.
pub(crate) async fn verify(
    target: &Pool,
    step: &str,
    to: &str,
    fills: &[(BackfillStep, ordo_schema::Entity)],
    ctx: &StepContext,
    space: Option<&str>,
) -> Result<(), crate::backfill::BackfillRefusal> {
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
    Bound(crate::backfill::BackfillRefusal),
    /// The walk refused, naming the row.
    Fill(crate::backfill::BackfillRefusal),
    Store(ordo_exec::PoolError),
}

/// **Hold every write of `target`, and walk each fill to its end under
/// the hold** (owner ruling 2026-12-02, ask 5). The one hold a pin moves
/// behind: a move's switch ([`RunMove::hold_for_switch`]) and a space
/// moving onto a tree a direct run made ([`crate::tree_places`]). Bounded
/// by `backfill.switch_hold_max`. The caller moves the pin, raises the
/// fence and commits what comes back; dropping it releases the writes.
pub(crate) async fn hold_and_catch_up(
    target: &Pool,
    step: &str,
    to: &str,
    fills: &[(BackfillStep, ordo_schema::Entity)],
    ctx: &StepContext,
    space: Option<&str>,
) -> Result<(ordo_exec::TxConn, Vec<Value>), NotHeld> {
    let max = ctx.settings.switch_hold_max;
    let started = std::time::Instant::now();
    crate::backfill::check_hold_under_timeout(max, target.limits().statement_timeout)
        .map_err(NotHeld::Bound)?;
    let held = match hold_writes(target, max).await {
        Ok(tx) => tx,
        Err(e) if e.is_lock_timeout() || matches!(e, ordo_exec::PoolError::StatementTimeout(_)) => {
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
    fills: &[(BackfillStep, ordo_schema::Entity)],
    ctx: &StepContext,
    space: Option<&str>,
) -> Result<(), crate::backfill::BackfillRefusal> {
    for (bf, entity) in fills {
        let worker = crate::backfill::Backfill {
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

/// Render the move's overlays and what its close needs, as `$moves.overlay`
/// keeps them. A function fill has no per-row mapping: the forward
/// overlay empties its column on each write, for the catch-up. So has a
/// tree's path. `None`
/// when the receipt names a field the versions do not declare.
#[allow(clippy::too_many_arguments)]
pub fn render(
    x: &Program,
    y: &Program,
    step: &str,
    backfills: &[BackfillStep],
    after: &[String],
    held: &[sa::Held],
    maps: &[sa::MapStep],
    entities: &[(String, String)],
) -> Option<Value> {
    let mut forward: Vec<(String, Vec<Value>, Vec<Value>)> = Vec::new();
    let mut reverse: Vec<(String, Vec<Value>, Vec<Value>)> = Vec::new();
    let mut orphans = Vec::new();
    fn slot<'a>(
        list: &'a mut Vec<(String, Vec<Value>, Vec<Value>)>,
        entity: &str,
    ) -> &'a mut (String, Vec<Value>, Vec<Value>) {
        if let Some(i) = list.iter().position(|e| e.0 == entity) {
            return &mut list[i];
        }
        list.push((entity.to_string(), Vec::new(), Vec::new()));
        list.last_mut().expect("just pushed")
    }
    for bf in backfills {
        // An entity rename's copy: `$renames` keeps both tables current.
        if bf.copy_from().is_some() {
            continue;
        }
        // A move's or a merge's copy: `$renames` keeps both shapes current.
        // A move's old columns are orphaned at the close; a merge's old
        // entity is, whole ([`merges_of`]).
        if let Some((from, _, columns, merge)) = bf.merge_from() {
            if !merge {
                let was = x.schema.native(from)?;
                for c in columns {
                    let old = was.fields.iter().find(|f| f.column() == *c)?;
                    orphans.push(json!({
                        "entity": from, "field": old.name, "columns": [old.column()],
                        "sealed": old.sealed || old.private,
                    }));
                }
            }
            continue;
        }
        // An entity split's copy: `$renames` keeps both shapes current, and
        // the moved columns of the whole are orphaned at the close.
        if let Some((whole, link, _)) = bf.part_of() {
            // A whole this step renames is orphaned whole when the rename
            // lands.
            if y.schema.native(whole).is_none() {
                continue;
            }
            let part = y.schema.native(&bf.entity)?;
            let was = x.schema.native(whole)?;
            for f in part.declared().filter(|f| f.column() != link) {
                let old = was.field(&f.name)?;
                orphans.push(json!({
                    "entity": whole, "field": f.name, "columns": [old.column()],
                    "sealed": old.sealed || old.private,
                }));
            }
            continue;
        }
        // A field a backend function fills (owner ruling 2026-11-30, ask
        // 1): no per-row rule for the write path. A write by the version
        // before empties a new column it fills, so the move's catch-up
        // computes it again from what the row holds then. An optional field
        // made required (B5) keeps what the version before writes; an
        // empty one is filled at the catch-up. Nothing is guarded: the new
        // version's `required` waits for the catch-up and the close.
        // A tree's path is the same: emptied, and worked out again.
        // An `acl` step fills no column: the creator is on the log.
        if bf.mapping.by_catch_up() {
            if bf.code != "B5" && bf.creator().is_none() {
                slot(&mut forward, &bf.entity)
                    .1
                    .push(json!([bf.column, "NULL"]));
            }
            continue;
        }
        let sql = bf.sql.as_ref()?;
        let col = q(&bf.column);
        let set = match bf.code {
            // An optional field made required keeps what a row holds.
            // So does a value the migration makes: another each time.
            "B5" => format!("coalesce({col}, ({sql}))"),
            _ if bf.is_migration_value() => format!("coalesce({col}, ({sql}))"),
            _ => format!("({sql})"),
        };
        let e = slot(&mut forward, &bf.entity);
        e.1.push(json!([bf.column, set]));
        let required_in_y = y
            .schema
            .native(&bf.entity)
            .and_then(|e| e.field(&bf.field))
            .is_some_and(|f| !f.optional);
        if required_in_y {
            e.2.push(json!({
                "holds": format!("{col} IS NOT NULL"), "field": bf.field, "rule": "is required",
            }));
        }
        if bf.code == "B4" {
            let sa::FillMapping::Expr(from) = &bf.mapping else {
                return None;
            };
            let old = x.schema.native(&bf.entity).and_then(|e| e.field(from))?;
            let r = slot(&mut reverse, &bf.entity);
            if old.optional {
                r.1.push(json!([old.column(), col]));
            } else {
                // The old column keeps its `NOT NULL`, so the version
                // before still loads: an empty new value leaves it as it
                // was, and the guard refuses the write by name.
                r.1.push(json!([
                    old.column(),
                    format!("coalesce({col}, {})", q(&old.column()))
                ]));
                r.2.push(json!({
                    "holds": format!("{col} IS NOT NULL"),
                    "field": from, "rule": "is required",
                }));
            }
            orphans.push(json!({
                "entity": bf.entity, "field": from, "columns": [old.column()],
                "sealed": old.sealed || old.private,
            }));
        }
    }
    // A split or a merge (15b): each old column set from the new ones by
    // its reverse while Y writes, guarded when X requires it, and orphaned
    // at the close. An old field with no reverse (one way) is left to its
    // placeholder default, and the soak cannot be reverted.
    for m in maps {
        // A reverse by a backend function has no per-row rule: a revert
        // runs it over the rows the new version wrote ([`revert_with`]).
        for r in m.reverse.iter().filter(|r| r.function().is_none()) {
            let e = slot(&mut reverse, &m.entity);
            if r.required {
                e.1.push(json!([
                    r.column,
                    format!("coalesce(({}), {})", r.sql, q(&r.column))
                ]));
                e.2.push(json!({
                    "holds": format!("({}) IS NOT NULL", r.sql),
                    "field": r.field, "rule": "is required",
                }));
            } else {
                e.1.push(json!([r.column, format!("({})", r.sql)]));
            }
        }
        for f in &m.from {
            let old = x.schema.native(&m.entity).and_then(|e| e.field(f))?;
            orphans.push(json!({
                "entity": m.entity, "field": f, "columns": [old.column()],
                "sealed": old.sealed || old.private,
            }));
        }
    }
    // A field Y makes optional and X requires (B6): X is held to its own
    // rule, which the database no longer holds, and through the soak so is
    // Y, so a revert finds a value in every row.
    for e in &y.schema.entities {
        let Some(was) = x.schema.native(&e.name) else {
            continue;
        };
        for f in e.declared().filter(|f| f.optional) {
            if !was.field(&f.name).is_some_and(|o| !o.optional) {
                continue;
            }
            let holds = format!("{} IS NOT NULL", q(&f.column()));
            slot(&mut forward, &e.name).2.push(json!({
                "holds": holds, "field": f.name, "rule": ordo_exec::overlay::RELAXED_RULE,
            }));
            slot(&mut reverse, &e.name).2.push(json!({
                "holds": holds, "field": f.name, "rule": "is required",
            }));
        }
    }
    // A unique or a check Y adds is held to the close (11b part 4, §4): the
    // host holds it on every row either version writes in the move.
    for h in held {
        let (rule, asks) = h.rule(&y.version);
        let guard = json!({ "holds": h.holds(), "field": asks, "rule": rule });
        slot(&mut forward, &h.entity).2.push(guard.clone());
        slot(&mut reverse, &h.entity).2.push(guard);
    }
    let side = |serving: &str, other: &str, list: Vec<(String, Vec<Value>, Vec<Value>)>| {
        json!({
            "step": step, "serving": serving, "other": other,
            "entities": list.into_iter().map(|(entity, sets, guards)| json!({
                "entity": entity, "sets": sets, "guards": guards,
            })).collect::<Vec<_>>(),
        })
    };
    Some(json!({
        "forward": side(&x.version, &y.version, forward),
        "reverse": side(&y.version, &x.version, reverse),
        "backfills": backfills.iter().map(BackfillStep::to_json).collect::<Vec<_>>(),
        "after": after,
        "orphans": orphans,
        "held": held.iter().map(sa::Held::to_json).collect::<Vec<_>>(),
        "maps": maps.iter().map(sa::MapStep::to_json).collect::<Vec<_>>(),
        // A move whose old entity stays is one way too (`--one-way`).
        "oneWay": maps.iter().any(|m| m.one_way)
            || backfills.iter().any(|b| {
                matches!(b.merge_from(), Some((.., false))) || b.pick().is_some()
            }),
        // Each entity the step renames, `{entity, from}`: both tables are
        // kept current through `$renames` by every write, and the rename
        // lands at the close (`schema_apply::land_entity_rename`).
        "entities": entities.iter().map(|(entity, from)| json!({
            "entity": entity, "from": from,
        })).collect::<Vec<_>>(),
        // Each part an entity split makes, `{entity, from}`: both shapes
        // are kept current through `$renames` until the close.
        "parts": backfills.iter().filter_map(|b| {
            let (whole, _, _) = b.part_of()?;
            Some(json!({ "entity": b.entity, "from": whole }))
        }).collect::<Vec<_>>(),
        // Each move or merge, `{entity, from, merge}`: both shapes are kept
        // current through `$renames` until the close.
        "merges": backfills.iter().filter_map(|b| {
            let (from, _, _, merge) = b.merge_from()?;
            Some(json!({ "entity": b.entity, "from": from, "merge": merge }))
        }).collect::<Vec<_>>(),
    }))
}

/// Each move or entity merge a move makes, `(entity, from, merge)`, from
/// its overlays.
fn merges_of(overlay: &Value) -> Vec<(String, String, bool)> {
    overlay["merges"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            Some((
                e["entity"].as_str()?.to_string(),
                e["from"].as_str()?.to_string(),
                e["merge"].as_bool()?,
            ))
        })
        .collect()
}

/// Each entity split a move makes, `(part, whole)`, from its overlays.
fn parts_of(overlay: &Value) -> Vec<(String, String)> {
    overlay["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            Some((
                e["entity"].as_str()?.to_string(),
                e["from"].as_str()?.to_string(),
            ))
        })
        .collect()
}

/// Each entity a move renames, `(new name, old name)`, from its overlays.
fn entities_of(overlay: &Value) -> Vec<(String, String)> {
    overlay["entities"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            Some((
                e["entity"].as_str()?.to_string(),
                e["from"].as_str()?.to_string(),
            ))
        })
        .collect()
}

fn overlay_of(v: &Value) -> Option<MoveOverlay> {
    Some(MoveOverlay {
        step: v["step"].as_str()?.to_string(),
        serving: v["serving"].as_str()?.to_string(),
        other: v["other"].as_str()?.to_string(),
        entities: v["entities"]
            .as_array()?
            .iter()
            .map(|e| {
                Some(OverlayEntity {
                    entity: e["entity"].as_str()?.to_string(),
                    sets: e["sets"]
                        .as_array()?
                        .iter()
                        .map(|s| Some((s[0].as_str()?.to_string(), s[1].as_str()?.to_string())))
                        .collect::<Option<Vec<_>>>()?,
                    guards: e["guards"]
                        .as_array()?
                        .iter()
                        .map(|g| {
                            Some(Guard {
                                holds: g["holds"].as_str()?.to_string(),
                                field: g["field"].as_str()?.to_string(),
                                rule: g["rule"].as_str()?.to_string(),
                            })
                        })
                        .collect::<Option<Vec<_>>>()?,
                })
            })
            .collect::<Option<Vec<_>>>()?,
    })
}

/// A tenant's move with dual writes, as a node serves it (increment 11a,
/// [`ordo_exec::overlay`]).
#[derive(Debug, Clone)]
pub struct MoveOverlays {
    pub from: String,
    pub to: String,
    /// What a write on `from` also writes: the new shape.
    pub forward: Arc<ordo_exec::overlay::MoveOverlay>,
    /// What a write on `to` also writes: the old shape.
    pub reverse: Arc<ordo_exec::overlay::MoveOverlay>,
}

/// A move's overlays as a node serves them, read from `$moves.overlay`.
pub fn overlays_of(m: &Move) -> Option<MoveOverlays> {
    let v: Value = serde_json::from_str(&m.overlay).ok()?;
    Some(MoveOverlays {
        from: m.from.clone(),
        to: m.to.clone(),
        forward: Arc::new(overlay_of(&v["forward"])?),
        reverse: Arc::new(overlay_of(&v["reverse"])?),
    })
}

/// Every open move's overlays, for a node's whole read.
pub async fn read_all(control: &Pool) -> Result<HashMap<String, MoveOverlays>, EvolveRefusal> {
    let mut out = HashMap::new();
    for m in Versions::on(control).dual_moves().await? {
        match overlays_of(&m) {
            Some(o) => {
                out.insert(m.space.clone(), o);
            }
            None => eprintln!(
                "moves: the overlays of tenant {}'s move from {} to {} do not read; its writes \
                 run none",
                m.space, m.from, m.to
            ),
        }
    }
    Ok(out)
}

/// Whether the database holds every column the move's backfills fill.
async fn expanded(target: &Pool, overlay: &Value) -> Result<bool, EvolveRefusal> {
    let live = ordo_exec::migrate::live_shape(target, target.schema())
        .await
        .map_err(|e| {
            EvolveRefusal::Store(ordo_exec::store_fault_in("reading the live schema", e))
        })?;
    // A move or a merge has expanded once `$renames` records it: its
    // columns alone may be an earlier step's orphans.
    for (entity, from, _) in merges_of(overlay) {
        let recorded = match target
            .rows(&format!(
                "SELECT 1 FROM \"$renames\" WHERE \"entity\" = {} AND \"from\" = {} \
                 AND \"field\" = {}",
                sql_lit(&from),
                sql_lit(&entity),
                sql_lit(ordo_exec::overlay::MERGE_FIELD)
            ))
            .await
        {
            Ok(r) => !r.is_empty(),
            Err(e) if e.is_missing_table() => false,
            Err(e) => {
                return Err(EvolveRefusal::Store(ordo_exec::store_fault_in(
                    "$renames", e,
                )))
            }
        };
        if !recorded {
            return Ok(false);
        }
    }
    Ok(overlay["backfills"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(BackfillStep::from_json)
        .all(|bf| {
            // An `acl` step makes its access table; the entity was there.
            if let Some(g) = bf.creator() {
                return live.table(&g.access.link).is_some();
            }
            live.table(&bf.entity).is_some_and(|t| {
                bf.copy_from().is_some()
                    || bf.part_of().is_some()
                    || t.columns.contains_key(&bf.column)
            })
        })
        && entities_of(overlay)
            .iter()
            .all(|(entity, _)| live.table(entity).is_some()))
}

/// Raise the pin fence in the tenant's database to `epoch`: a node still
/// under an older pin, with the older overlays, writes nothing more there.
pub async fn raise_fence(target: &Pool, space: &str, epoch: i64) -> Result<(), EvolveRefusal> {
    raise_fences(target, &[(space.to_string(), epoch)]).await
}

/// [`raise_fence`] for several spaces of one database, in one statement.
pub(crate) async fn raise_fences(
    target: &Pool,
    fences: &[(String, i64)],
) -> Result<(), EvolveRefusal> {
    if fences.is_empty() {
        return Ok(());
    }
    target
        .rows(ordo_exec::PIN_FENCE_DDL)
        .await
        .map_err(|e| EvolveRefusal::Store(ordo_exec::store_fault(e)))?;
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
        .await
        .map_err(|e| EvolveRefusal::Store(ordo_exec::store_fault(e)))?;
    Ok(())
}

// ── the move ─────────────────────────────────────────────────────────────

/// Where one tenant's move stands after a command.
#[derive(Debug, Clone)]
pub struct Moved {
    pub tenant: String,
    pub from: String,
    pub to: String,
    pub phase: MovePhase,
    /// Statements the expand sent this time.
    pub statements: usize,
    /// Each backfill's report, as `evolve::run_step` gives it.
    pub backfills: Vec<Value>,
    /// The pin change, when this command moved it.
    pub pinned: Option<PinChange>,
    /// When the soak ends, in seconds.
    pub soak_until: u64,
    /// The soak closed: the move is over.
    pub closed: bool,
    /// What the close recorded in `$orphans`.
    pub orphaned: Vec<String>,
    /// The other tenants whose soaks closed with this one: on the
    /// deployment's own database the soaks of one step close together.
    pub together: Vec<String>,
}

impl Moved {
    pub fn to_json(&self) -> Value {
        json!({
            "tenant": self.tenant,
            "from": self.from,
            "to": self.to,
            "phase": if self.closed { "closed" } else { self.phase.as_str() },
            "statements": self.statements as i64,
            "backfills": self.backfills,
            "pinned": self.pinned.as_ref().map(|p| json!({
                "from": p.from, "to": p.to, "epoch": p.epoch,
            })),
            "soakUntil": (self.soak_until > 0).then_some(self.soak_until),
            "closed": self.closed,
            "orphaned": self.orphaned,
            "closedWith": self.together,
        })
    }
}

/// Everything a move needs from the deployment.
pub struct MoveContext<'a> {
    /// The control database: the registry, `$moves`, the pins.
    pub control: &'a Pool,
    pub pools: &'a dyn ordo_exec::route::PoolResolver,
    /// This node's resolver, to take each change at once. `None` leaves it
    /// to the pin stream.
    pub spaces: Option<&'a dyn crate::deployment_ops::ServingNode>,
}

impl MoveContext<'_> {
    fn err(
        &self,
        tenant: &str,
        plan_from: &str,
        plan_to: &str,
        class: &'static str,
        why: String,
        transient: bool,
    ) -> EvolveRefusal {
        EvolveRefusal::Run {
            database: tenant.to_string(),
            from: plan_from.to_string(),
            to: plan_to.to_string(),
            class,
            why,
            transient,
        }
    }

    /// The tenant's database, and whether it is the deployment's own,
    /// shared with every space there (§4, increment 11b part 2).
    async fn target(
        &self,
        tenant: &str,
        from: &str,
        to: &str,
    ) -> Result<(Pool, bool), EvolveRefusal> {
        let space = ordo_crypto::SpaceId(tenant.to_string());
        let target = self
            .pools
            .resolve(&space)
            .await
            .map_err(|e| self.err(tenant, from, to, "unreachable", e.to_string(), true))?;
        let shared = same_database(&target, self.control);
        Ok((target, shared))
    }

    /// Take the tenant's new pin and move on this node now, and wait (up to
    /// `evolve.load_wait_secs`, [`crate::evolve_settings`]) for this node to serve the version the pin names, so
    /// the command answers once the tenant is served again. The pin stream
    /// loads a version a pin names when it reads the pin.
    pub(crate) async fn take(&self, tenant: &str) {
        let Some(s) = self.spaces else {
            return;
        };
        s.reload_pin(tenant).await;
        let deadline = std::time::Instant::now()
            + crate::evolve_settings::EvolveSettings::current().load_wait();
        while !s.serves(tenant) && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
}

/// **Run one tenant's move** through `plan`, a stored step with
/// backfills: open it, expand, backfill under live writes, verify, switch
/// the pin and start the soak. A budget that stops the backfill answers
/// `backfilling`; run again, it resumes from the cursor. A move already in
/// its soak answers where it stands.
pub async fn run(
    cx: &MoveContext<'_>,
    tenant: &str,
    plan: &StoredPlan,
    ctx: &StepContext,
    soak: u64,
    actor: &str,
) -> Result<Moved, EvolveRefusal> {
    let v = Versions::on(cx.control);
    let (target, shared) = cx.target(tenant, &plan.from, &plan.to).await?;
    let rm = RunMove {
        cx,
        tenant,
        plan,
        ctx,
        actor,
        v: &v,
        target: &target,
        shared,
    };
    let mut statements = 0usize;
    let mut m = match v.dual_move(tenant).await? {
        Some(m) if m.step != plan.digest => {
            return Err(crate::versions::VersionRefusal::Moving {
                space: m.space,
                from: m.from,
                to: m.to,
                phase: m.phase.as_str().to_string(),
            }
            .into())
        }
        Some(m) => m,
        None => rm.open().await?,
    };
    let overlay: Value = serde_json::from_str(&m.overlay)
        .map_err(|e| EvolveRefusal::Store(format!("the move's overlays: {e}").into()))?;
    let mut reports = Vec::new();
    if shared && matches!(m.phase, MovePhase::Expanding | MovePhase::Backfilling) {
        // Every space there keeps a fill's column current, whatever version
        // it serves: recorded before the expand and the copy (11b part 4).
        record_fills(&target, &overlay, &plan.from, &plan.to)
            .await
            .map_err(|e| cx.err(tenant, &plan.from, &plan.to, "internal", e, true))?;
    }
    if matches!(m.phase, MovePhase::Expanding | MovePhase::Backfilling) {
        rm.expand(&mut m, &overlay, &mut statements).await?;
        if !rm.backfill(&overlay, &mut reports).await? {
            return Ok(Moved {
                tenant: tenant.to_string(),
                from: m.from,
                to: m.to,
                phase: MovePhase::Backfilling,
                statements,
                backfills: reports,
                pinned: None,
                soak_until: 0,
                closed: false,
                orphaned: Vec::new(),
                together: Vec::new(),
            });
        }
        v.note_dual_move(tenant, MovePhase::Gated, "").await?;
        m.phase = MovePhase::Gated;
    }
    let mut pinned = None;
    let (fx, fy) = programs(cx.control, &m.from, &m.to).await?;
    let fills = function_fills(&fx, &fy, &overlay);
    let reverses = reverse_fills(&fx, &fy, &overlay);
    if m.phase == MovePhase::Gated {
        rm.before_switch(&m, &overlay, &fills, &reverses, &mut reports)
            .await?;
        let hold = rm.hold_for_switch(&fills, &mut reports).await?;
        pinned = Some(rm.switch(&mut m, hold, soak).await?);
        if soak == 0 {
            let closed = Box::pin(close_with(cx, tenant, actor, Some(ctx))).await?;
            return Ok(Moved {
                statements,
                backfills: reports,
                pinned,
                ..closed
            });
        }
    }
    if m.phase == MovePhase::Soaking && !fills.is_empty() {
        rm.catch_up_after(&fills, &mut reports).await?;
    }
    Ok(Moved {
        tenant: tenant.to_string(),
        from: m.from,
        to: m.to,
        phase: m.phase,
        statements,
        backfills: reports,
        pinned,
        soak_until: m.soak_until,
        closed: false,
        orphaned: Vec::new(),
        together: Vec::new(),
    })
}

/// What every stage of [`run`] reads: the tenant, its step, the registry
/// and the tenant's database.
struct RunMove<'a> {
    cx: &'a MoveContext<'a>,
    tenant: &'a str,
    plan: &'a StoredPlan,
    ctx: &'a StepContext,
    actor: &'a str,
    v: &'a Versions<'a>,
    target: &'a Pool,
    shared: bool,
}

impl RunMove<'_> {
    /// The one space a function's walk reads: the tenant's, on the
    /// deployment's own database ([`walk_space`]).
    fn walk_space(&self) -> Option<&str> {
        walk_space(self.shared, self.tenant)
    }

    /// A backfill worker's refusal, as this move answers it.
    fn fail(&self, e: crate::backfill::BackfillRefusal) -> EvolveRefusal {
        self.cx.err(
            self.tenant,
            &self.plan.from,
            &self.plan.to,
            e.class(),
            e.to_string(),
            e.transient(),
        )
    }

    /// Open the move: read the step's receipt, probe the rows it cannot
    /// move, render the overlays, record the move and raise the fence.
    async fn open(&self) -> Result<Move, EvolveRefusal> {
        let (cx, tenant, plan, v, target) = (self.cx, self.tenant, self.plan, self.v, self.target);
        // The overlays come from the stored receipt, rendered as this
        // release renders it: the step's expand is what checks the
        // digest, and it runs next.
        let (a, b) = match (v.get(&plan.from).await?, v.get(&plan.to).await?) {
            (Some(a), Some(b)) => (a, b),
            _ => {
                return Err(crate::versions::VersionRefusal::UnknownVersion(plan.to.clone()).into())
            }
        };
        let (x, y) = (crate::evolve::compiled(&a)?, crate::evolve::compiled(&b)?);
        let receipt: Value = serde_json::from_str(&plan.receipt)
            .map_err(|e| EvolveRefusal::Store(format!("the stored receipt: {e}").into()))?;
        let backfills: Vec<BackfillStep> = receipt["backfills"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(BackfillStep::from_json)
            .collect();
        let after: Vec<String> = receipt["after"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s.as_str().map(String::from))
            .collect();
        let backfills = crate::evolve::with_origins(cx.control, &x, backfills).await?;
        let held = crate::evolve::held_of(&receipt);
        let maps = sa::MapStep::all_of(&receipt);
        let entities = crate::evolve::entity_renames(&receipt);
        self.probe_unparsed(&y, &backfills, &maps).await?;
        self.probe_unmatched(&backfills).await?;
        self.probe_trees(&backfills).await?;
        let Some(overlay) = render(
            &x,
            &y,
            &plan.digest,
            &backfills,
            &after,
            &held,
            &maps,
            &entities,
        ) else {
            return Err(cx.err(
                tenant,
                &plan.from,
                &plan.to,
                "internal",
                format!(
                    "the step's receipt names a field `{}` or `{}` does not declare; render \
                     the step again (`ordo evolve --from {} --to {}`)",
                    plan.from, plan.to, plan.from, plan.to,
                ),
                false,
            ));
        };
        let at = ordo_exec::clock::now_secs();
        let epoch = v
            .open_dual_move(
                tenant,
                &plan.from,
                &plan.to,
                &plan.digest,
                &overlay.to_string(),
                self.actor,
                at,
            )
            .await?;
        raise_fence(target, tenant, epoch).await?;
        cx.take(tenant).await;
        v.dual_move(tenant)
            .await?
            .ok_or_else(|| EvolveRefusal::Store("the move just opened is gone".into()))
    }

    /// A split or a merge (15b): a row whose required new field the
    /// mapping does not parse stops the move before it opens.
    async fn probe_unparsed(
        &self,
        y: &Program,
        backfills: &[BackfillStep],
        maps: &[sa::MapStep],
    ) -> Result<(), EvolveRefusal> {
        let (cx, tenant, plan, target) = (self.cx, self.tenant, self.plan, self.target);
        if !maps.is_empty() {
            let probed = sa::unparsed(target, &y.schema, backfills)
                .await
                .map_err(|e| {
                    cx.err(
                        tenant,
                        &plan.from,
                        &plan.to,
                        "internal",
                        e.to_string(),
                        true,
                    )
                })?;
            if let sa::Probe::Dirty { lines, .. } = probed {
                return Err(cx.err(
                    tenant,
                    &plan.from,
                    &plan.to,
                    "map_unparsed",
                    format!(
                        "{}. Nothing moved. Change those rows so the mapping parses them, \
                         or render the step with another `--fill`, then run the move \
                         again (`ordo evolve --tenant {tenant} --to {}`)",
                        lines.join("; "),
                        plan.to
                    ),
                    false,
                ));
            }
        }
        Ok(())
    }

    /// A move through a link that is not unique (`forward-gaps` ask
    /// 7): a row its rules leave out stops the move before it opens.
    async fn probe_unmatched(&self, backfills: &[BackfillStep]) -> Result<(), EvolveRefusal> {
        let (cx, tenant, plan, target) = (self.cx, self.tenant, self.plan, self.target);
        for p in backfills.iter().filter_map(BackfillStep::pick) {
            let probed = Box::pin(sa::unmatched(target, &p)).await.map_err(|e| {
                cx.err(
                    tenant,
                    &plan.from,
                    &plan.to,
                    "internal",
                    e.to_string(),
                    true,
                )
            })?;
            if let sa::Probe::Dirty { lines, .. } = probed {
                return Err(cx.err(
                    tenant,
                    &plan.from,
                    &plan.to,
                    "move_unmatched",
                    format!(
                        "{}. Nothing moved. Render the step with a rule those rows meet (a \
                         last rule with no `where` meets every row), or change them through \
                         the app's own ops, then run the move again (`ordo evolve --tenant \
                         {tenant} --to {}`)",
                        lines.join("; "),
                        plan.to
                    ),
                    false,
                ));
            }
        }
        Ok(())
    }

    /// An entity that becomes a tree (`forward-gaps` ask 5): a row that
    /// reaches no root stops the move before it opens.
    async fn probe_trees(&self, backfills: &[BackfillStep]) -> Result<(), EvolveRefusal> {
        for t in backfills.iter().filter_map(BackfillStep::tree) {
            let probed = Box::pin(t.probe(self.target))
                .await
                .map_err(|e| self.fail(e.into()))?;
            if let sa::Probe::Dirty { lines, .. } = probed {
                return Err(self.fail(crate::backfill::BackfillRefusal::TreeBroken {
                    entity: t.entity.to_string(),
                    lines,
                    fix: t.fix(),
                }));
            }
        }
        Ok(())
    }

    /// The expand, the held indexes and checks, and the move into
    /// `backfilling`.
    async fn expand(
        &self,
        m: &mut Move,
        overlay: &Value,
        statements: &mut usize,
    ) -> Result<(), EvolveRefusal> {
        let (cx, tenant, plan, actor, v, target) = (
            self.cx,
            self.tenant,
            self.plan,
            self.actor,
            self.v,
            self.target,
        );
        // The expand, once. The database still records X after it. A move
        // stopped after its expand landed and before its phase moved finds
        // every new column there and runs it no more: run again, the drift
        // check would read the old column the expand opened to nulls as X's
        // drift.
        if m.phase == MovePhase::Expanding && !expanded(target, overlay).await? {
            if let Some(e) = Box::pin(crate::evolve::expand_step(
                cx.control, target, tenant, plan, actor,
            ))
            .await?
            {
                *statements = e.statements;
            }
        }
        // The plain index each held unique's guard reads, once the expand
        // has made its columns (11b part 5). Run again, it is found there.
        index_held(
            target,
            overlay,
            &sa::Sent {
                actor,
                op: crate::evolve::OP,
                what: &format!("held indexes, move {} → {}", plan.from, plan.to),
            },
        )
        .await
        .map_err(|why| cx.err(tenant, &plan.from, &plan.to, "execute_failed", why, true))?;
        if self.shared {
            // Every space there writes under a check the step holds, once
            // the expand has made the columns it reads (11b): a space on
            // the version before is refused by name, not named at the close.
            record_held(target, overlay, &plan.from, &plan.to)
                .await
                .map_err(|e| cx.err(tenant, &plan.from, &plan.to, "internal", e, true))?;
        }
        if m.phase == MovePhase::Expanding {
            v.note_dual_move(tenant, MovePhase::Backfilling, "").await?;
            m.phase = MovePhase::Backfilling;
        }
        Ok(())
    }

    /// Every backfill of the move, each to its end and verified. `false`:
    /// one stopped at its budget, and the move answers `backfilling`.
    async fn backfill(
        &self,
        overlay: &Value,
        reports: &mut Vec<Value>,
    ) -> Result<bool, EvolveRefusal> {
        let (plan, v) = (self.plan, self.v);
        let (Some(b), _) = (v.get(&plan.to).await?, ()) else {
            return Err(crate::versions::VersionRefusal::UnknownVersion(plan.to.clone()).into());
        };
        let y = crate::evolve::compiled(&b)?;
        let x = match v.get(&plan.from).await? {
            Some(a) => crate::evolve::compiled(&a)?,
            None => {
                return Err(
                    crate::versions::VersionRefusal::UnknownVersion(plan.from.clone()).into(),
                )
            }
        };
        let maps: Vec<sa::MapStep> = overlay["maps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(sa::MapStep::from_json)
            .collect();
        for r in overlay["backfills"].as_array().into_iter().flatten() {
            let Some(bf) = BackfillStep::from_json(r) else {
                continue;
            };
            if !self.backfill_one(&x, &y, &maps, &bf, reports).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// One backfill: run it, and verify it under live writes unless a
    /// function fills it. `false`: it stopped at its budget.
    async fn backfill_one(
        &self,
        x: &Program,
        y: &Program,
        maps: &[sa::MapStep],
        bf: &BackfillStep,
        reports: &mut Vec<Value>,
    ) -> Result<bool, EvolveRefusal> {
        let (tenant, plan, ctx, v, target) =
            (self.tenant, self.plan, self.ctx, self.v, self.target);
        let by_catch_up = bf.mapping.by_catch_up();
        // A function reads the old fields of a split it fills a part of.
        let Some(entity) = (if by_catch_up {
            function_entity(x, y, &bf.entity, maps)
        } else {
            y.schema.native(&bf.entity).cloned()
        }) else {
            return Ok(true);
        };
        let worker = crate::backfill::Backfill {
            pool: target,
            step: &plan.digest,
            version: &plan.to,
            fill: bf,
            entity: &entity,
            settings: &ctx.settings,
            functions: ctx.functions.clone(),
            keys: ctx.keys.clone(),
            // A function, or a tree, walks the tenant's rows alone; an
            // expression's copy runs once for the database (`$fills` keeps
            // the rest).
            space: if by_catch_up { self.walk_space() } else { None },
        };
        let progress = match Box::pin(worker.run_with(&ctx.creators)).await {
            Ok(p) => p,
            Err(e) => {
                let _ = v
                    .note_dual_move(tenant, MovePhase::Backfilling, &e.to_string())
                    .await;
                return Err(self.fail(e));
            }
        };
        let mut report = json!({
            "entity": bf.entity, "field": bf.field, "mapping": bf.mapping.text(),
            "audit": bf.audit.as_str(), "progress": progress.to_json(),
        });
        if !progress.ended {
            reports.push(report);
            return Ok(false);
        }
        if by_catch_up {
            // Verified after the switch, at the catch-up: a row the
            // version before wrote since the copy waits for it.
            report["catchUp"] = json!("the copy");
            reports.push(report);
            return Ok(true);
        }
        let verified = match Box::pin(worker.verify_live_and_close()).await {
            Ok(v) => v,
            Err(e) => {
                let _ = v
                    .note_dual_move(tenant, MovePhase::Backfilling, &e.to_string())
                    .await;
                return Err(self.fail(e));
            }
        };
        report["verified"] = json!({
            "rows": verified.rows,
            "already": verified.already,
            "spaces": verified.spaces.iter().map(|s| json!({
                "space": s.space, "rows": s.rows, "content": s.content,
            })).collect::<Vec<_>>(),
        });
        reports.push(report);
        Ok(true)
    }

    /// Before the switch, with nothing held: the first catch-up, each
    /// row's revision, the held constraints checked and the uniques landed.
    async fn before_switch(
        &self,
        m: &Move,
        overlay: &Value,
        fills: &[(BackfillStep, ordo_schema::Entity)],
        reverses: &[(BackfillStep, ordo_schema::Entity)],
        reports: &mut Vec<Value>,
    ) -> Result<(), EvolveRefusal> {
        let (cx, tenant, plan, ctx, actor, target) = (
            self.cx,
            self.tenant,
            self.plan,
            self.ctx,
            self.actor,
            self.target,
        );
        let fail = |e| self.fail(e);
        // A function fill's catch-up, once while the version before still
        // writes, so few rows wait for the one after the switch (owner
        // ruling 2026-11-30, ask 1: no write hold). A listed row keeps the
        // tenant on the version before.
        if !fills.is_empty() {
            let caught = Box::pin(catch_up(
                target,
                &plan.digest,
                &plan.to,
                fills,
                ctx,
                CatchUp::Before,
                self.walk_space(),
            ))
            .await
            .map_err(fail)?;
            reports.extend(caught);
        }
        // A reverse function reads, at a revert, which rows the new
        // version wrote: each row's revision, recorded before the switch.
        for (bf, entity) in reverses {
            crate::backfill::Backfill {
                pool: target,
                step: &plan.digest,
                version: &plan.to,
                fill: bf,
                entity,
                settings: &ctx.settings,
                functions: None,
                keys: None,
                space: self.walk_space(),
            }
            .mark_revisions()
            .await
            .map_err(fail)?;
        }
        // A unique or a check Y adds must hold over the copied rows before
        // Y serves them (11b part 4). One that would not is named, with its
        // rows, and the move waits here.
        let fix = format!(
            "run the move again (`ordo evolve --tenant {tenant} --to {}`). The tenant serves \
             `{}` meanwhile",
            plan.to, plan.from
        );
        sa::check_held(target, &held_in(overlay), &m.to, &fix)
            .await
            .map_err(|why| {
                cx.err(
                    tenant,
                    &plan.from,
                    &plan.to,
                    "held_constraint_broken",
                    why.to_string(),
                    why.store().is_some_and(|f| f.is_busy()),
                )
            })?;
        // A unique lands now, before Y serves: Y's writes that converge on
        // its key (`INSERT … ON CONFLICT`) need its index. A check waits for
        // the close.
        land_uniques(
            target,
            overlay,
            &sa::Sent {
                actor,
                op: crate::evolve::OP,
                what: &format!(
                    "held uniques at the switch, move {} → {}",
                    plan.from, plan.to
                ),
            },
        )
        .await
        .map_err(|why| {
            let busy = why.store().is_some_and(|f| f.is_busy());
            cx.err(
                tenant,
                &plan.from,
                &plan.to,
                "execute_failed",
                why.to_string(),
                busy,
            )
        })?;
        Ok(())
    }

    /// **The hold at the switch** (owner ruling 2026-12-02, ask 5): a
    /// row the version before wrote since the catch-up above is empty,
    /// and the new version must never serve it so. The tenant's writes
    /// wait, the last catch-up fills those rows, the pin moves, and the
    /// writes are released. Bounded by `backfill.switch_hold_max`:
    /// past it, or at a listed row, the writes are released and the
    /// tenant stays on the version before. The only write hold a move
    /// takes; the fill above held none (ask 1). The hold is begun here
    /// and rolled back here on a failure; [`RunMove::switch`] commits it.
    async fn hold_for_switch(
        &self,
        fills: &[(BackfillStep, ordo_schema::Entity)],
        reports: &mut Vec<Value>,
    ) -> Result<Option<ordo_exec::TxConn>, EvolveRefusal> {
        let (cx, tenant, plan, ctx, target) =
            (self.cx, self.tenant, self.plan, self.ctx, self.target);
        let fail = |e| self.fail(e);
        let hold = if fills.is_empty() {
            None
        } else {
            let refused =
                |class, why, transient| cx.err(tenant, &plan.from, &plan.to, class, why, transient);
            let (held, caught) = hold_and_catch_up(
                target,
                &plan.digest,
                &plan.to,
                fills,
                ctx,
                self.walk_space(),
            )
            .await
            .map_err(|e| match e {
                NotHeld::Exceeded(max) => refused(
                    "switch_hold_exceeded",
                    format!(
                        "the switch held the tenant's writes for {}s, the most \
                         `{setting}` allows, and the last catch-up had not ended. The writes \
                         were released and the tenant serves `{}`. Run the move again \
                         (`ordo evolve --tenant {tenant} --to {}`), or raise the bound \
                         (`ordo versions set {setting} 30s --reason \"...\"`)",
                        max.as_secs(),
                        plan.from,
                        plan.to,
                        setting = crate::backfill::SWITCH_HOLD_MAX_SETTING,
                    ),
                    true,
                ),
                // A bound at or above the statement timeout (stored before
                // the timeout was lowered) would time held writes out:
                // refused, nothing held, the tenant on the version before.
                NotHeld::Bound(e) => refused("invalid_param", e.to_string(), false),
                NotHeld::Fill(e) => fail(e),
                NotHeld::Store(e) => refused(
                    "store_failed",
                    format!("holding the tenant's writes for the switch: {e}"),
                    true,
                ),
            })?;
            reports.extend(caught);
            Some(held)
        };
        Ok(hold)
    }

    /// The switch (§2.1 step 5): the grants Y refuses, the pin, the fence,
    /// then the held writes released, and the move into its soak.
    async fn switch(
        &self,
        m: &mut Move,
        hold: Option<ordo_exec::TxConn>,
        soak: u64,
    ) -> Result<PinChange, EvolveRefusal> {
        let (cx, tenant, actor, v, target) =
            (self.cx, self.tenant, self.actor, self.v, self.target);
        // The switch (§2.1 step 5).
        let at = ordo_exec::clock::now_secs();
        let until = at.saturating_add(soak).max(at);
        // The grants Y refuses die at the switch, and stay dead after a
        // revert (§2.5). Recorded before the pin moves, so a node that reads
        // the new pin reads them too.
        crate::grant_kills::record_at_switch(cx.control, tenant, &m.from, &m.to, at)
            .await
            .map_err(EvolveRefusal::Store)?;
        let change = v.switch_dual_move(tenant, actor, at, until).await?;
        raise_fence(target, tenant, change.epoch).await?;
        // Released once the fence names the new pin: a write held under
        // the version before is refused by the fence, and its node writes
        // it again under the new version.
        if let Some(held) = hold {
            held.commit().await.map_err(|e| {
                EvolveRefusal::Store(ordo_exec::store_fault_in("releasing the held writes", e))
            })?;
        }
        cx.take(tenant).await;
        m.phase = MovePhase::Soaking;
        m.soak_until = until;
        Ok(change)
    }

    /// The catch-up after the switch: the version before writes no
    /// more, so every row it emptied is computed now and each fill is
    /// verified. A listed row leaves the tenant soaking on the new
    /// version, and the soak does not close while the list holds it.
    async fn catch_up_after(
        &self,
        fills: &[(BackfillStep, ordo_schema::Entity)],
        reports: &mut Vec<Value>,
    ) -> Result<(), EvolveRefusal> {
        let (plan, ctx, target) = (self.plan, self.ctx, self.target);
        let caught = Box::pin(catch_up(
            target,
            &plan.digest,
            &plan.to,
            fills,
            ctx,
            CatchUp::After,
            self.walk_space(),
        ))
        .await
        .map_err(|e| {
            let soaking = format!(
                " The tenant serves `{}` in its soak, and the soak does not close while the \
                 list holds a row",
                plan.to
            );
            let mut err = self.fail(e);
            if let EvolveRefusal::Run { why, .. } = &mut err {
                why.push_str(&soaking);
            }
            err
        })?;
        reports.extend(caught);
        Ok(())
    }
}

/// The two versions of a move, compiled.
async fn programs(
    control: &Pool,
    from: &str,
    to: &str,
) -> Result<(Program, Program), EvolveRefusal> {
    let v = Versions::on(control);
    match (v.get(from).await?, v.get(to).await?) {
        (Some(a), Some(b)) => Ok((crate::evolve::compiled(&a)?, crate::evolve::compiled(&b)?)),
        (None, _) => Err(crate::versions::VersionRefusal::UnknownVersion(from.to_string()).into()),
        (_, None) => Err(crate::versions::VersionRefusal::UnknownVersion(to.to_string()).into()),
    }
}

/// Whether a move's step has a split's or a merge's reverse by a backend
/// function (D16): its revert runs the function ([`revert_with`]).
pub fn has_reverse_function(m: &Move) -> bool {
    serde_json::from_str::<Value>(&m.overlay)
        .ok()
        .map(|o| {
            o["maps"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(sa::MapStep::from_json)
                .any(|m| m.reverse.iter().any(|r| r.function().is_some()))
        })
        .unwrap_or(false)
}

/// Whether a move's step has a fill its catch-ups make
/// ([`sa::FillMapping::by_catch_up`]): once its revert is over, the fill is
/// opened again and an `acl` step's grants are taken back
/// ([`after_revert`]).
pub fn has_catch_up(m: &Move) -> bool {
    serde_json::from_str::<Value>(&m.overlay)
        .ok()
        .map(|o| {
            o["backfills"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(BackfillStep::from_json)
                .any(|b| b.mapping.by_catch_up())
        })
        .unwrap_or(false)
}

/// Whether a move's step is a split or merge accepted as one way (15b):
/// its soak cannot be reverted.
pub fn is_one_way(m: &Move) -> bool {
    serde_json::from_str::<Value>(&m.overlay)
        .ok()
        .and_then(|o| o["oneWay"].as_bool())
        .unwrap_or(false)
}

/// **Revert in the soak**: the pin back to the move's `from`. Every write
/// made on `to` also wrote `from`'s columns, so nothing is lost. The move
/// returns to `gated`, both shapes current; [`run`] switches it again.
/// A one way split or merge is refused (`one_way_step`).
pub async fn revert(
    cx: &MoveContext<'_>,
    tenant: &str,
    actor: &str,
) -> Result<Moved, EvolveRefusal> {
    revert_with(cx, tenant, actor, None).await
}

/// [`revert`], with what a reverse function runs with (D16). A split's or
/// a merge's old field with a reverse function is filled before the pin
/// moves back: the function over every row the new version wrote, read by
/// its revision ([`crate::backfill::Backfill::mark_revisions`]). A row it
/// fails on is listed, and the revert waits for it, the tenant still on
/// the new version. Once the pin is back, a last walk takes the rows the
/// new version wrote meanwhile. With no `ctx`, a step with a reverse
/// function is refused, naming why.
pub async fn revert_with(
    cx: &MoveContext<'_>,
    tenant: &str,
    actor: &str,
    ctx: Option<&StepContext>,
) -> Result<Moved, EvolveRefusal> {
    let v = Versions::on(cx.control);
    let Some(m) = v.dual_move(tenant).await? else {
        return Err(crate::versions::VersionRefusal::NoMove {
            space: tenant.to_string(),
        }
        .into());
    };
    // A split or a merge with an old field that has no reverse (15b): the
    // version before would read that field's placeholder on every row the
    // new version wrote.
    if is_one_way(&m) {
        return Err(cx.err(
            tenant,
            &m.from,
            &m.to,
            "one_way_step",
            format!(
                "the step from `{}` to `{}` splits or merges a field with no reverse, accepted \
                 as one way (`--one-way`), so `{}` would not read what `{}` wrote. Close the \
                 soak (`ordo evolve --tenant {tenant} --close-soak`), or render the step again \
                 with a `--reverse` for each old field; revert requires this or manual \
                 intervention",
                m.from, m.to, m.from, m.to
            ),
            false,
        ));
    }
    let (target, shared) = cx.target(tenant, &m.from, &m.to).await?;
    let space = walk_space(shared, tenant);
    let overlay: Value = serde_json::from_str(&m.overlay)
        .map_err(|e| EvolveRefusal::Store(format!("the move's overlays: {e}").into()))?;
    let (fx, fy) = programs(cx.control, &m.from, &m.to).await?;
    let reverses = reverse_fills(&fx, &fy, &overlay);
    let fills = function_fills(&fx, &fy, &overlay);
    let default_ctx;
    let ctx = match ctx {
        Some(c) => c,
        None => {
            default_ctx = StepContext {
                settings: crate::backfill::stored_settings(cx.control)
                    .await
                    .unwrap_or_default(),
                ..Default::default()
            };
            &default_ctx
        }
    };
    let fail = |e: crate::backfill::BackfillRefusal, serving: &str| {
        let mut err = cx.err(
            tenant,
            &m.from,
            &m.to,
            e.class(),
            e.to_string(),
            e.transient(),
        );
        if let EvolveRefusal::Run { why, .. } = &mut err {
            why.push_str(&format!(
                " The tenant serves `{serving}`; revert again once the list is empty \
                 (`ordo evolve --tenant {tenant} --revert`)"
            ));
        }
        err
    };
    // The reverse functions, while the new version still serves.
    reverse_walk(&target, &m, &reverses, ctx, space)
        .await
        .map_err(|e| fail(e, &m.to))?;
    let change = v
        .revert_dual_move(tenant, actor, ordo_exec::clock::now_secs())
        .await?;
    raise_fence(&target, tenant, change.epoch).await?;
    cx.take(tenant).await;
    // The grants (shares and approvals) go back to the names the version
    // before reads (`crate::grant_names`). The pin is back already: a
    // failure here is said, and the next window opened or pin read does it
    // again.
    let back = [(tenant.to_string(), m.from.clone())];
    if let Err(e) =
        crate::grant_names::follow(cx.control, &back, ordo_exec::clock::now_secs()).await
    {
        eprintln!(
            "revert {tenant}: the grants keep the names of `{}` for now: {e}",
            m.to
        );
    }
    // The last walk: rows the new version wrote while the first ran. It
    // writes no more there. Then each function fill is opened again.
    after_revert(&target, &m, &reverses, &fills, ctx, space)
        .await
        .map_err(|e| fail(e, &m.from))?;
    Ok(Moved {
        tenant: tenant.to_string(),
        from: m.from,
        to: m.to,
        phase: MovePhase::Gated,
        statements: 0,
        backfills: Vec::new(),
        pinned: Some(change),
        soak_until: 0,
        closed: false,
        orphaned: Vec::new(),
        together: Vec::new(),
    })
}

/// **One walk of each reverse function** over the rows of `space` (every
/// row with `None`) the new version wrote, read by their revision
/// ([`crate::backfill::Backfill::mark_revisions`]), to the end. A revert
/// runs it before the pin moves back and once after ([`after_revert`]).
async fn reverse_walk(
    target: &Pool,
    m: &Move,
    reverses: &[(BackfillStep, ordo_schema::Entity)],
    ctx: &StepContext,
    space: Option<&str>,
) -> Result<(), crate::backfill::BackfillRefusal> {
    for (bf, entity) in reverses {
        let worker = crate::backfill::Backfill {
            pool: target,
            step: &m.step,
            version: &m.to,
            fill: bf,
            entity,
            settings: &to_the_end(ctx),
            functions: ctx.functions.clone(),
            keys: ctx.keys.clone(),
            space,
        };
        worker.ensure().await?;
        worker.restart().await?;
        Box::pin(worker.run()).await?;
    }
    Ok(())
}

/// What a revert does once the pin is back: the last reverse walk, over
/// the rows the new version wrote while the first ran, and each function
/// fill opened again, so the next switch's catch-up reads every row: the
/// version before writes them again. An `acl` step's own grants go
/// ([`crate::backfill::Backfill::take_back`]). Run again, it does the same.
async fn after_revert(
    target: &Pool,
    m: &Move,
    reverses: &[(BackfillStep, ordo_schema::Entity)],
    fills: &[(BackfillStep, ordo_schema::Entity)],
    ctx: &StepContext,
    space: Option<&str>,
) -> Result<(), crate::backfill::BackfillRefusal> {
    reverse_walk(target, m, reverses, ctx, space).await?;
    for (bf, entity) in fills {
        let worker = crate::backfill::Backfill {
            pool: target,
            step: &m.step,
            version: &m.to,
            fill: bf,
            entity,
            settings: &ctx.settings,
            functions: None,
            keys: None,
            space,
        };
        worker.take_back().await?;
    }
    reopen(target, &m.step, &m.to, fills, ctx, space).await
}

/// **The end of a revert a stopped turn left** (board task
/// `evolution-3-refusals-still-in-place`, ask 3): the tenant's pin is back
/// on the move's `from` (`gated`), and [`after_revert`] may not have run.
/// It runs now, as [`revert_with`] runs it. A move in another phase, or
/// one whose pin is not back, is refused by name.
pub async fn finish_revert(
    cx: &MoveContext<'_>,
    tenant: &str,
    ctx: &StepContext,
) -> Result<(), EvolveRefusal> {
    let v = Versions::on(cx.control);
    let Some(m) = v.dual_move(tenant).await? else {
        return Err(crate::versions::VersionRefusal::NoMove {
            space: tenant.to_string(),
        }
        .into());
    };
    let on = v.pin_of(tenant).await?.and_then(|p| p.version);
    if m.phase != MovePhase::Gated || on.as_deref() != Some(m.from.as_str()) {
        return Err(cx.err(
            tenant,
            &m.from,
            &m.to,
            "not_reverted",
            format!(
                "the tenant's move is {} and it serves `{}`, so no revert is left to end. \
                 `ordo evolve --tenant {tenant} --revert` reverts a soak",
                m.phase.as_str(),
                on.unwrap_or_default(),
            ),
            false,
        ));
    }
    let (target, shared) = cx.target(tenant, &m.from, &m.to).await?;
    let overlay: Value = serde_json::from_str(&m.overlay)
        .map_err(|e| EvolveRefusal::Store(format!("the move's overlays: {e}").into()))?;
    let (fx, fy) = programs(cx.control, &m.from, &m.to).await?;
    let reverses = reverse_fills(&fx, &fy, &overlay);
    let fills = function_fills(&fx, &fy, &overlay);
    after_revert(
        &target,
        &m,
        &reverses,
        &fills,
        ctx,
        walk_space(shared, tenant),
    )
    .await
    .map_err(|e| {
        cx.err(
            tenant,
            &m.from,
            &m.to,
            e.class(),
            format!(
                "{e} The tenant serves `{}`; once the list is empty the rollback's next turn \
                 ends its revert",
                m.from
            ),
            e.transient(),
        )
    })
}

// ── the deployment's own space ───────────────────────────────────────────

/// Where the deployment's own space stands after [`move_own_space`].
#[derive(Debug, Clone)]
pub enum OwnStep {
    /// Its walk stopped at `backfill.budget`. It serves the version before,
    /// and the next turn resumes from the cursor. Each fill's report.
    Filling(Vec<Value>),
    /// It serves the step's `to`, its rows filled and verified.
    Moved(Vec<Value>),
}

/// The move of `plan`'s step a tenant on the deployment's own database has
/// open, past its copy: its overlays are the ones every space there writes
/// under. `None` while no such move has copied.
async fn shared_move_of(control: &Pool, plan: &StoredPlan) -> Result<Option<Move>, EvolveRefusal> {
    let shared: std::collections::BTreeSet<String> = shared_spaces(control)
        .await?
        .into_iter()
        .map(|(s, _)| s)
        .collect();
    Ok(Versions::on(control)
        .dual_moves()
        .await?
        .into_iter()
        .find(|m| {
            m.step == plan.digest
                && shared.contains(&m.space)
                && matches!(m.phase, MovePhase::Gated | MovePhase::Soaking)
        }))
}

/// **The deployment's own space takes a step filled by a backend
/// function** (board task `evolution-3-refusals-still-in-place`, ask 4,
/// ruled "ok"): at the rollout's step for it, as it moves for every other
/// change, with no soak. `home` is its id; its rows are in the
/// deployment's own database beside the tenants there.
///
/// The stages a tenant's move runs there ([`RunMove`]), over the rows of
/// `home` alone ([`crate::backfill::Backfill::space`]): the walk,
/// `backfill.budget` chunks per turn ([`OwnStep::Filling`] until it ends);
/// the catch-up, each row's revision for a reverse function, and the held
/// constraints ([`RunMove::before_switch`]); the writes held while the last
/// catch-up runs ([`RunMove::hold_for_switch`]). Then its pin moves
/// (`Versions::pin_own`, naming `rollout`), the fence rises to it, and the
/// writes are released. A last catch-up verifies each fill. Run again once
/// the pin has moved, only that catch-up runs.
///
/// A tenant's move of the step there must have copied first: its overlays
/// are the database's. Refused by name until one has (`own_space_waits`).
pub async fn move_own_space(
    cx: &MoveContext<'_>,
    home: &str,
    plan: &StoredPlan,
    ctx: &StepContext,
    rollout: i64,
    actor: &str,
) -> Result<OwnStep, EvolveRefusal> {
    let v = Versions::on(cx.control);
    let Some(m) = shared_move_of(cx.control, plan).await? else {
        return Err(cx.err(
            home,
            &plan.from,
            &plan.to,
            "own_space_waits",
            "no tenant on the deployment's own database has copied this step yet; the \
             deployment's own space takes it once one has"
                .into(),
            true,
        ));
    };
    let overlay: Value = serde_json::from_str(&m.overlay)
        .map_err(|e| EvolveRefusal::Store(format!("the move's overlays: {e}").into()))?;
    let rm = RunMove {
        cx,
        tenant: home,
        plan,
        ctx,
        actor,
        v: &v,
        target: cx.control,
        shared: true,
    };
    let (x, y) = programs(cx.control, &plan.from, &plan.to).await?;
    let fills = function_fills(&x, &y, &overlay);
    let reverses = reverse_fills(&x, &y, &overlay);
    let mut reports = Vec::new();
    let on = v.own_pin().await?.map(|(_, version, _)| version);
    if on.as_deref() != Some(plan.to.as_str()) {
        let maps: Vec<sa::MapStep> = overlay["maps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(sa::MapStep::from_json)
            .collect();
        // The walk of the own space's rows. An expression's copy ran once
        // for the database, at the first tenant's move.
        for r in overlay["backfills"].as_array().into_iter().flatten() {
            let Some(bf) = BackfillStep::from_json(r) else {
                continue;
            };
            if !bf.mapping.by_catch_up() {
                continue;
            }
            if !rm.backfill_one(&x, &y, &maps, &bf, &mut reports).await? {
                return Ok(OwnStep::Filling(reports));
            }
        }
        rm.before_switch(&m, &overlay, &fills, &reverses, &mut reports)
            .await?;
        let hold = rm.hold_for_switch(&fills, &mut reports).await?;
        let at = ordo_exec::clock::now_secs();
        let epoch = match v.pin_own_held(home, &plan.to, rollout, actor, at).await {
            Ok(_) => v.own_pin().await?.map(|(_, _, e)| e).unwrap_or(0),
            Err(e) => {
                if let Some(h) = hold {
                    let _ = h.rollback().await;
                }
                return Err(e.into());
            }
        };
        raise_fence(cx.control, home, epoch).await?;
        if let Some(held) = hold {
            held.commit().await.map_err(|e| {
                EvolveRefusal::Store(ordo_exec::store_fault_in("releasing the held writes", e))
            })?;
        }
        if let Some(s) = cx.spaces {
            s.note_pin(home, &plan.to, epoch, 0);
        }
    }
    if !fills.is_empty() {
        rm.catch_up_after(&fills, &mut reports).await?;
    }
    Ok(OwnStep::Moved(reports))
}

/// **The deployment's own space put back by a rollback**, when it took a
/// step whose reverse is a backend function at the rollout's step
/// ([`move_own_space`]): the reverse function runs over the rows of its
/// space the new version wrote before its pin moves back
/// ([`OwnBack::before`]), and once more after ([`OwnBack::after`]), as a
/// tenant's revert runs it.
#[derive(Debug)]
pub struct OwnBack {
    home: String,
    m: Move,
}

impl OwnBack {
    /// Before a rollback to `version` moves the own space: when it serves
    /// the `to` of a step from `version` a tenant on the deployment's own
    /// database soaks on, and the step's reverse is a backend function, the
    /// first walk over its rows. `None` when there is nothing to put back
    /// this way. With no functions on the node, refused by name. A step with
    /// a fill its catch-ups make and no reverse function has only the part
    /// after ([`OwnBack::after`]).
    pub async fn before(
        control: &Pool,
        version: &str,
        ctx: Option<&StepContext>,
    ) -> Result<Option<OwnBack>, EvolveRefusal> {
        let v = Versions::on(control);
        let Some((home, on, _)) = v.own_pin().await? else {
            return Ok(None);
        };
        let moves = match v.dual_moves().await {
            Ok(m) => m,
            Err(e) if e.is_missing_table() => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let shared: std::collections::BTreeSet<String> = shared_spaces(control)
            .await?
            .into_iter()
            .map(|(s, _)| s)
            .collect();
        let Some(m) = moves.into_iter().find(|m| {
            m.from == version
                && m.to == on
                && m.phase == MovePhase::Soaking
                && shared.contains(&m.space)
                && (has_reverse_function(m) || has_catch_up(m))
        }) else {
            return Ok(None);
        };
        // Nothing to compute: what is left runs after the pin moves.
        if !has_reverse_function(&m) {
            return Ok(Some(OwnBack { home, m }));
        }
        let Some(ctx) = ctx.filter(|c| c.functions.is_some()) else {
            return Err(EvolveRefusal::Run {
                database: home.clone(),
                from: m.from.clone(),
                to: m.to.clone(),
                class: "reverse_function_revert",
                why: format!(
                    "the deployment's own space serves `{on}` after a step whose reverse is a \
                     backend function, which fills the old field of each row `{on}` wrote \
                     before the space moves back. This node runs no backend functions. Roll \
                     back through the door, on a node that runs them (`ordo rollback \
                     --version {version}`, without `--direct`)"
                ),
                transient: false,
            });
        };
        let (x, y) = programs(control, &m.from, &m.to).await?;
        let overlay: Value = serde_json::from_str(&m.overlay)
            .map_err(|e| EvolveRefusal::Store(format!("the move's overlays: {e}").into()))?;
        reverse_walk(
            control,
            &m,
            &reverse_fills(&x, &y, &overlay),
            ctx,
            Some(&home),
        )
        .await
        .map_err(|e| own_back_err(&home, &m, e))?;
        Ok(Some(OwnBack { home, m }))
    }

    /// After the rollback: when the own space serves the version before
    /// again, the last walk over its rows and its fills opened again
    /// ([`after_revert`]). When it stays on the new version, nothing runs.
    pub async fn after(self, control: &Pool, ctx: &StepContext) -> Result<(), EvolveRefusal> {
        let on = Versions::on(control).own_pin().await?.map(|(_, v, _)| v);
        if on.as_deref() != Some(self.m.from.as_str()) {
            return Ok(());
        }
        let (x, y) = programs(control, &self.m.from, &self.m.to).await?;
        let overlay: Value = serde_json::from_str(&self.m.overlay)
            .map_err(|e| EvolveRefusal::Store(format!("the move's overlays: {e}").into()))?;
        after_revert(
            control,
            &self.m,
            &reverse_fills(&x, &y, &overlay),
            &function_fills(&x, &y, &overlay),
            ctx,
            Some(&self.home),
        )
        .await
        .map_err(|e| own_back_err(&self.home, &self.m, e))
    }
}

/// A reverse walk's refusal over the own space's rows, naming what to do.
fn own_back_err(home: &str, m: &Move, e: crate::backfill::BackfillRefusal) -> EvolveRefusal {
    EvolveRefusal::Run {
        database: home.to_string(),
        from: m.from.clone(),
        to: m.to.clone(),
        class: e.class(),
        why: format!(
            "{e} Roll back again once the list is empty (`ordo rollback --version {}`)",
            m.from
        ),
        transient: e.transient(),
    }
}

/// **The soak's close**: the database becomes the move's `to` alone. The
/// new columns' `NOT NULL` lands, the database records `to`, each renamed
/// field's old column goes to `$orphans`, the reader grants are made again
/// without it (Q1), and the move leaves `$moves`. After it, a revert needs
/// the step's reverse run as a new move.
pub async fn close(
    cx: &MoveContext<'_>,
    tenant: &str,
    actor: &str,
) -> Result<Moved, EvolveRefusal> {
    close_with(cx, tenant, actor, None).await
}

/// [`close`], with what a function fill's catch-up runs with (owner
/// ruling 2026-11-30, ask 1). Every function fill not yet verified is
/// caught up and verified first; a row on its list refuses the close
/// (`backfill_rows_listed`), so the field's `NOT NULL` never lands over an
/// empty row. With no `ctx`, such a fill refuses, naming why.
pub async fn close_with(
    cx: &MoveContext<'_>,
    tenant: &str,
    actor: &str,
    ctx: Option<&StepContext>,
) -> Result<Moved, EvolveRefusal> {
    let v = Versions::on(cx.control);
    let Some(m) = v.dual_move(tenant).await? else {
        return Err(crate::versions::VersionRefusal::NoMove {
            space: tenant.to_string(),
        }
        .into());
    };
    if m.phase != MovePhase::Soaking {
        return Err(crate::versions::VersionRefusal::Moving {
            space: m.space,
            from: m.from,
            to: m.to,
            phase: m.phase.as_str().to_string(),
        }
        .into());
    }
    let (target, shared) = cx.target(tenant, &m.from, &m.to).await?;
    let overlay: Value = serde_json::from_str(&m.overlay)
        .map_err(|e| EvolveRefusal::Store(format!("the move's overlays: {e}").into()))?;
    let together = closing_together(cx, tenant, &m, shared).await?;
    let cl = Closing {
        cx,
        tenant,
        actor,
        m: &m,
        target: &target,
        shared,
        together: &together,
    };
    let (Some(a), Some(b)) = (v.get(&m.from).await?, v.get(&m.to).await?) else {
        return Err(crate::versions::VersionRefusal::UnknownVersion(m.to.clone()).into());
    };
    let (x, y) = (crate::evolve::compiled(&a)?, crate::evolve::compiled(&b)?);
    cl.catch_up_fills(&x, &y, &overlay, ctx).await?;
    let what = format!("soak closed, step {}", m.step);
    cl.land_after(&overlay, &what).await?;
    cl.forget_map_fills(&overlay).await?;
    // The guards end with the move: their plain indexes go (11b part 5).
    drop_held_indexes(&target, &overlay)
        .await
        .map_err(|e| cl.run_err("internal", format!("the held indexes: {e}")))?;
    cl.forget_reverse_revisions(&x, &y, &overlay).await?;
    let sent = || sa::Sent {
        actor,
        op: crate::evolve::OP,
        what: &what,
    };
    sa::record_step(&target, &y.schema, &m.from, &m.to, &sent())
        .await
        .map_err(|e| match e {
            sa::NotRecorded::StillBehind(other) => cl.run_err(
                "still_behind",
                format!(
                    "the database lacks part of `{}` at the close: {other:?}",
                    m.to
                ),
            ),
            sa::NotRecorded::Internal(e) => cl.run_err("internal", e),
        })?;
    // The old columns: kept, never written again, and recorded (§2.7).
    let mut left = orphans_in(&overlay);
    cl.land_entity_renames(&y, &overlay, &mut left).await?;
    cl.land_splits(&overlay).await?;
    cl.land_merges(&x, &overlay, &mut left).await?;
    let at = ordo_exec::clock::now_secs();
    let orphaned = cl.record_left(&x, &y, &left, at).await?;
    for t in &together {
        let epoch = v.close_dual_move(t, actor, at).await?;
        raise_fence(&target, t, epoch).await?;
        cx.take(t).await;
    }
    Ok(Moved {
        tenant: tenant.to_string(),
        from: m.from,
        to: m.to,
        phase: MovePhase::Soaking,
        statements: 0,
        backfills: Vec::new(),
        pinned: None,
        soak_until: m.soak_until,
        closed: true,
        orphaned,
        together: together.into_iter().filter(|t| t != tenant).collect(),
    })
}

/// The tenants whose soaks this close ends. On the deployment's own
/// database the soaks of one step close together, once no space there
/// serves the version before (§4, Q1).
async fn closing_together(
    cx: &MoveContext<'_>,
    tenant: &str,
    m: &Move,
    shared: bool,
) -> Result<Vec<String>, EvolveRefusal> {
    // On the deployment's own database the soaks of one step close
    // together, once no space there serves the version before (§4, Q1).
    let together: Vec<String> = if shared {
        // A backend function's step: the deployment's own space fills its
        // rows at the rollout's step for it ([`move_own_space`]); while it
        // serves the version before, it is named below like any space.
        let on_x = still_on(cx.control, m).await?;
        if !on_x.is_empty() {
            return Err(cx.err(
                tenant,
                &m.from,
                &m.to,
                "soak_shared",
                format!(
                    "the tenant's rows are in the deployment's own database, beside {} still \
                     serving `{}`: {}. The new shape's constraints land, and the soaks of this \
                     step there close together, once every space there serves `{}`. Move them \
                     first (`ordo evolve --tenant <id> --to {}`, or a rollout to `{}`, which \
                     moves the deployment's own space too)",
                    spaces_count(on_x.len()),
                    m.from,
                    on_x.join(", "),
                    m.to,
                    m.to,
                    m.to,
                ),
                true,
            ));
        }
        soaks_together(cx.control, m).await?
    } else {
        vec![tenant.to_string()]
    };
    Ok(together)
}

/// The old columns the move leaves, as its overlay lists them.
fn orphans_in(overlay: &Value) -> Vec<ordo_exec::orphans::Left> {
    overlay["orphans"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| {
            Some(ordo_exec::orphans::Left {
                entity: o["entity"].as_str()?.to_string(),
                field: Some(o["field"].as_str()?.to_string()),
                columns: o["columns"]
                    .as_array()?
                    .iter()
                    .filter_map(|c| c.as_str().map(String::from))
                    .collect(),
                sealed: o["sealed"].as_bool().unwrap_or(true),
            })
        })
        .collect()
}

/// What every stage of [`close_with`] reads: the tenant, its move and
/// its database.
struct Closing<'a> {
    cx: &'a MoveContext<'a>,
    tenant: &'a str,
    actor: &'a str,
    m: &'a Move,
    target: &'a Pool,
    /// The deployment's own database, shared with every space there.
    shared: bool,
    /// The tenants whose soaks this close ends ([`closing_together`]).
    together: &'a [String],
}

impl Closing<'_> {
    /// A refusal of this close, never transient.
    fn run_err(&self, class: &'static str, why: String) -> EvolveRefusal {
        self.cx
            .err(self.tenant, &self.m.from, &self.m.to, class, why, false)
    }

    /// A function fill's catch-up, verified, before anything lands: of
    /// each closing tenant's rows on the deployment's own database, where
    /// no other space's row may be left empty ([`Closing::rows_left`]).
    async fn catch_up_fills(
        &self,
        x: &Program,
        y: &Program,
        overlay: &Value,
        ctx: Option<&StepContext>,
    ) -> Result<(), EvolveRefusal> {
        let (cx, tenant, m, target) = (self.cx, self.tenant, self.m, self.target);
        let fills = function_fills(x, y, overlay);
        if !fills.is_empty() {
            let default_ctx;
            let ctx = match ctx {
                Some(c) => c,
                None => {
                    default_ctx = StepContext {
                        settings: crate::backfill::stored_settings(cx.control)
                            .await
                            .unwrap_or_default(),
                        ..Default::default()
                    };
                    &default_ctx
                }
            };
            let spaces: Vec<Option<&str>> = if self.shared {
                self.together.iter().map(|t| Some(t.as_str())).collect()
            } else {
                vec![None]
            };
            for space in spaces {
                Box::pin(catch_up(
                    target,
                    &m.step,
                    &m.to,
                    &fills,
                    ctx,
                    CatchUp::After,
                    space,
                ))
                .await
                .map_err(|e| {
                    cx.err(
                        tenant,
                        &m.from,
                        &m.to,
                        e.class(),
                        format!(
                            "{e} Nothing closed: the tenant keeps its soak on `{}` until the \
                             list is empty, then close it again (`ordo evolve --tenant {tenant} \
                             --close-soak`)",
                            m.to
                        ),
                        e.transient(),
                    )
                })?;
            }
            if self.shared {
                self.rows_left(&fills).await?;
            }
        }
        Ok(())
    }

    /// **No other space's row is left empty** on the deployment's own
    /// database: each space's own move computes its rows, so a space with
    /// no move of this step (a tenant this deployment no longer pins, say)
    /// would meet the `NOT NULL` the close lands. Refused by name, naming
    /// up to 5 spaces, before anything lands.
    async fn rows_left(
        &self,
        fills: &[(BackfillStep, ordo_schema::Entity)],
    ) -> Result<(), EvolveRefusal> {
        let sp = q(ordo_schema::ddl::SPACE_COLUMN);
        let closing = self
            .together
            .iter()
            .map(|t| sql_lit(t))
            .collect::<Vec<_>>()
            .join(", ");
        for (bf, _) in fills {
            // An `acl` step leaves no column empty: what it has not given
            // out is the rows of a space whose own walk has not ended.
            let empty = match bf.creator() {
                None => format!("{} IS NULL", q(&bf.column)),
                Some(_) => format!(
                    "NOT EXISTS (SELECT 1 FROM \"$backfills\" b WHERE b.\"step\" = {} AND \
                     b.\"entity\" = {} AND b.\"field\" = {} AND b.\"space\" = {t}.{sp} AND \
                     b.\"state\" = 'done')",
                    sql_lit(&self.m.step),
                    sql_lit(&bf.entity),
                    sql_lit(&bf.field),
                    t = q(&bf.entity),
                ),
            };
            let rows = self
                .target
                .rows(&format!(
                    "SELECT {sp}, count(*) FROM {t} WHERE {empty} AND {sp} NOT IN ({closing}) \
                     GROUP BY {sp} ORDER BY {sp} LIMIT 5",
                    t = q(&bf.entity),
                ))
                .await
                .map_err(|e| self.run_err("internal", format!("`{}`: {e}", bf.entity)))?;
            if rows.is_empty() {
                continue;
            }
            let named: Vec<String> = rows
                .iter()
                .map(|r| {
                    format!(
                        "`{}` ({} rows)",
                        r.first().cloned().flatten().unwrap_or_default(),
                        r.get(1).cloned().flatten().unwrap_or_default()
                    )
                })
                .collect();
            return Err(self.run_err(
                "function_fill_rows_left",
                format!(
                    "`{}.{}` is empty on rows of {} on the deployment's own database, and only \
                     a space's own move computes them. Nothing closed. Move each \
                     (`ordo evolve --tenant <id> --to {}`), then close the soak again \
                     (`ordo evolve --tenant {} --close-soak`)",
                    bf.entity,
                    bf.field,
                    named.join(", "),
                    self.m.to,
                    self.tenant,
                ),
            ));
        }
        Ok(())
    }

    /// What waited for the close: each new column's `NOT NULL`. Y has
    /// written every row since the switch, and the backfill every row before.
    /// And each unique or check Y adds, once the rows are checked against
    /// it (11b part 4): one that would not land is named, with its rows. A
    /// unique the switch landed is not sent again.
    async fn land_after(&self, overlay: &Value, what: &str) -> Result<(), EvolveRefusal> {
        let (tenant, actor, m, target) = (self.tenant, self.actor, self.m, self.target);
        let run_err = |class: &'static str, why: String| self.run_err(class, why);
        let landed = existing_constraints(target, overlay).await.map_err(|e| {
            // A busy database may answer next time.
            self.cx.err(
                tenant,
                &m.from,
                &m.to,
                "internal",
                e.to_string(),
                e.is_busy(),
            )
        })?;
        let after: Vec<sa::Step> = overlay["after"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s.as_str())
            .filter(|sql| !landed.iter().any(|n| sql.contains(&q(n))))
            .map(sa::after_step)
            .collect();
        let fix = format!(
            "close the soak again (`ordo evolve --tenant {tenant} --close-soak`), or revert it \
             (`--revert`)"
        );
        // A move through a link that is not unique (`forward-gaps` ask 7): a
        // row written during the move that meets no rule took the default, and
        // is not resolved silently. The close lists each by id and waits, as
        // the start does; the writes themselves were never refused.
        for p in overlay["backfills"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(BackfillStep::from_json)
            .filter_map(|b| b.pick())
        {
            let probed = Box::pin(sa::unmatched(target, &p))
                .await
                .map_err(|e| run_err("internal", e.to_string()))?;
            if let sa::Probe::Dirty { lines, .. } = probed {
                return Err(run_err(
                    "move_unmatched",
                    format!(
                        "{}, written during the move, took the default. Nothing closed. Add a rule \
                         those rows meet (a last rule with no `where` meets every row: `--correspond \
                         \"{}.{} first by <field>\"`) and render the step again, or change or remove \
                         the rows through the app's own ops, then {fix}",
                        lines.join("; "),
                        p.many,
                        p.link
                    ),
                ));
            }
        }
        let filled: Vec<BackfillStep> = overlay["backfills"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(BackfillStep::from_json)
            .collect();
        let sent = || sa::Sent {
            actor,
            op: crate::evolve::OP,
            what,
        };
        // The close lands the one way a step finishes (`sa::land_step`): the
        // held rows checked, the statements sent, each fill and held check
        // forgotten.
        sa::land_step(
            target,
            &sa::Landing {
                held: &held_in(overlay),
                after: &after,
                fills: &filled,
                to: &m.to,
                fix: &fix,
                sent: sent(),
            },
        )
        .await
        .map_err(|e| run_err(e.class(), e.to_string()))?;
        Ok(())
    }

    /// A split's or a merge's old fields (15b): orphaned now, never kept
    /// current again.
    async fn forget_map_fills(&self, overlay: &Value) -> Result<(), EvolveRefusal> {
        let target = self.target;
        for m in overlay["maps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(sa::MapStep::from_json)
        {
            for f in &m.from {
                match target
                    .rows(&format!(
                        "DELETE FROM \"$fills\" WHERE \"entity\" = {} AND \"field\" = {}",
                        sql_lit(&m.entity),
                        sql_lit(f)
                    ))
                    .await
                {
                    Ok(_) => {}
                    Err(e) if e.is_missing_table() => {}
                    Err(e) => return Err(self.run_err("internal", format!("$fills: {e}"))),
                }
            }
        }
        Ok(())
    }

    /// No revert reads the revisions a reverse function recorded now.
    async fn forget_reverse_revisions(
        &self,
        x: &Program,
        y: &Program,
        overlay: &Value,
    ) -> Result<(), EvolveRefusal> {
        let (m, target) = (self.m, self.target);
        let none = crate::backfill::BackfillSettings::default();
        for (bf, entity) in &reverse_fills(x, y, overlay) {
            crate::backfill::Backfill {
                pool: target,
                step: &m.step,
                version: &m.to,
                fill: bf,
                entity,
                settings: &none,
                functions: None,
                keys: None,
                // Every space's: the soaks of the step there close together.
                space: None,
            }
            .forget_revisions()
            .await
            .map_err(|e| self.run_err("internal", format!("$move_revs: {e}")))?;
        }
        Ok(())
    }

    /// Each entity rename lands: the references move to the new table, the
    /// rename leaves `$renames`, and the old table is an orphan.
    async fn land_entity_renames(
        &self,
        y: &Program,
        overlay: &Value,
        left: &mut Vec<ordo_exec::orphans::Left>,
    ) -> Result<(), EvolveRefusal> {
        for (entity, from) in entities_of(overlay) {
            let landed = sa::land_entity_rename(self.target, &y.schema, &entity, &from)
                .await
                .map_err(|e| self.run_err("execute_failed", e.to_string()))?;
            if landed {
                left.push(ordo_exec::orphans::Left {
                    entity: from,
                    field: None,
                    columns: Vec::new(),
                    sealed: false,
                });
            }
        }
        Ok(())
    }

    /// One row of `$renames` forgotten; a database without the table has
    /// none. One helper for 3 deletes that were the same.
    async fn leave_renames(&self, entity: &str, from: &str) -> Result<(), EvolveRefusal> {
        match self
            .target
            .rows(&format!(
                "DELETE FROM \"$renames\" WHERE \"entity\" = {} AND \"from\" = {}",
                sql_lit(entity),
                sql_lit(from)
            ))
            .await
        {
            Ok(_) => {}
            Err(e) if e.is_missing_table() => {}
            Err(e) => return Err(self.run_err("internal", format!("$renames: {e}"))),
        }
        Ok(())
    }

    /// Each entity split lands: no version writes the whole's moved
    /// columns again, so the split leaves `$renames`.
    async fn land_splits(&self, overlay: &Value) -> Result<(), EvolveRefusal> {
        for (part, whole) in parts_of(overlay) {
            self.leave_renames(&part, &whole).await?;
        }
        Ok(())
    }

    /// Each move or merge lands: no version writes the old fields again, so
    /// it leaves `$renames`. A merged entity is an orphan, whole.
    async fn land_merges(
        &self,
        x: &Program,
        overlay: &Value,
        left: &mut Vec<ordo_exec::orphans::Left>,
    ) -> Result<(), EvolveRefusal> {
        let target = self.target;
        for (entity, from, merge) in merges_of(overlay) {
            self.leave_renames(&from, &entity).await?;
            if merge {
                // The orphaned table's references go, so it never holds a
                // write to the tables it named.
                let refs: Vec<String> = x
                    .schema
                    .native(&from)
                    .map(|e| {
                        e.fields
                            .iter()
                            .filter(|f| matches!(f.ty, ordo_schema::FieldTy::Ref { .. }))
                            .map(|f| format!("{from}${}$fk", f.name))
                            .collect()
                    })
                    .unwrap_or_default();
                for fk in refs {
                    target
                        .rows(&format!(
                            "ALTER TABLE {} DROP CONSTRAINT IF EXISTS {}",
                            q(&from),
                            q(&fk)
                        ))
                        .await
                        .map_err(|e| {
                            self.run_err("internal", format!("`{from}`'s references: {e}"))
                        })?;
                }
                let sealed = x
                    .schema
                    .native(&from)
                    .is_some_and(|e| e.fields.iter().any(|f| f.sealed || f.private));
                left.push(ordo_exec::orphans::Left {
                    entity: from,
                    field: None,
                    columns: Vec::new(),
                    sealed,
                });
            }
        }
        Ok(())
    }

    /// The orphans recorded, each orphaned old column out of `$renames`,
    /// and the readers' grants made again. Answers what was orphaned.
    async fn record_left(
        &self,
        x: &Program,
        y: &Program,
        left: &[ordo_exec::orphans::Left],
        at: u64,
    ) -> Result<Vec<String>, EvolveRefusal> {
        let (actor, m, target) = (self.actor, self.m, self.target);
        let run_err = |class: &'static str, why: String| self.run_err(class, why);
        ordo_exec::orphans::record(target, left, Some(&m.from), &m.to, actor, at)
            .await
            .map_err(|e| run_err("internal", format!("$orphans: {e}")))?;
        // Each orphaned old column leaves `$renames`: no version writes it
        // again, and Y's writes stop keeping it current.
        for l in left {
            let Some(field) = &l.field else { continue };
            self.leave_renames(&l.entity, field).await?;
        }
        let mut orphaned: Vec<String> = left
            .iter()
            .map(|l| match &l.field {
                Some(f) => format!("{}.{f}", l.entity),
                None => l.entity.clone(),
            })
            .collect();
        orphaned.extend(
            sa::record_orphans(target, &x.schema, y, Some(&m.from), actor)
                .await
                .map_err(|e| run_err("internal", e.to_string()))?,
        );
        Ok(orphaned)
    }
}

fn spaces_count(n: usize) -> String {
    if n == 1 {
        "1 space".to_string()
    } else {
        format!("{n} spaces")
    }
}

/// Whether two pools reach one database.
pub fn same_database(a: &Pool, b: &Pool) -> bool {
    a.same_database(b)
}

/// **A fill on the deployment's own database keeps every space current**
/// (11b part 4). Each fill of the move's step is recorded in that
/// database's `$fills`, under `"$renames"` in `EXCLUSIVE` mode, before the
/// expand and the copy: every write takes that lock in `ROW SHARE` mode
/// first, so a write that read the table before has committed when the copy
/// starts, and every write after reads the fill and, while its version
/// does not require the field, sets the column by the mapping
/// (`ordo_exec::overlay::MoveOverlay::for_database`). The copy runs once
/// for the database. Run again, it records the same rows.
async fn record_fills(target: &Pool, overlay: &Value, from: &str, to: &str) -> Result<(), String> {
    // `(entity, field, column, sql, required, absent)`.
    let mut sets: Vec<(String, String, String, String, bool, bool)> = Vec::new();
    let maps: Vec<sa::MapStep> = overlay["maps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(sa::MapStep::from_json)
        .collect();
    for e in overlay["forward"]["entities"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let entity = e["entity"].as_str().unwrap_or_default();
        for s in e["sets"].as_array().into_iter().flatten() {
            let (Some(column), Some(sql)) = (s[0].as_str(), s[1].as_str()) else {
                continue;
            };
            // A rename's copy is `$renames`' already.
            let fill = overlay["backfills"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(BackfillStep::from_json)
                .find(|b| b.entity == entity && b.column == column && b.code != "B4");
            if let Some(b) = fill {
                // A split's or a merge's new field (15b) is set by a version
                // that does not declare it, and required only when the new
                // version requires it (its guard in the forward overlay).
                // A field a backend function fills is emptied by each
                // write of a space still on the version before, never
                // required of it: that space's own move computes it.
                // So does its move work out a tree's path.
                let (required, absent) = if b.mapping.by_catch_up() {
                    (false, b.code == "B12")
                } else if b.code == "B12" {
                    let guarded = e["guards"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|g| g["field"] == b.field.as_str() && g["rule"] == "is required");
                    (guarded, true)
                } else {
                    (true, false)
                };
                sets.push((
                    entity.to_string(),
                    b.field,
                    column.to_string(),
                    sql.to_string(),
                    required,
                    absent,
                ));
            }
        }
    }
    // Each old field a split or a merge keeps current: set by the new
    // version, which does not declare it, by its reverse. A reverse by a
    // backend function has no per-row rule: a revert runs it over the
    // tenant's rows the new version wrote.
    for m in &maps {
        for r in m.reverse.iter().filter(|r| r.function().is_none()) {
            let sql = if r.required {
                format!("coalesce(({}), {})", r.sql, q(&r.column))
            } else {
                format!("({})", r.sql)
            };
            sets.push((
                m.entity.clone(),
                r.field.clone(),
                r.column.clone(),
                sql,
                r.required,
                true,
            ));
        }
    }
    if sets.is_empty() {
        return Ok(());
    }
    let e = |x: ordo_exec::PoolError| x.to_string();
    target
        .rows(ordo_exec::overlay::RENAMES_DDL)
        .await
        .map_err(e)?;
    target
        .rows(ordo_exec::overlay::FILLS_DDL)
        .await
        .map_err(e)?;
    target
        .rows(ordo_exec::overlay::FILLS_MAP_DDL)
        .await
        .map_err(e)?;
    let tx = target
        .begin_for(ordo_exec::OpClass::AddressedWrite)
        .await
        .map_err(e)?;
    tx.rows("LOCK TABLE \"$renames\" IN EXCLUSIVE MODE")
        .await
        .map_err(e)?;
    for (entity, field, column, sql, required, absent) in &sets {
        tx.rows(&format!(
            "INSERT INTO \"$fills\" (\"entity\", \"field\", \"column\", \"sql\", \"from\", \"to\", \
             \"required\", \"absent\") \
             VALUES ({}, {}, {}, {}, {}, {}, {required}, {absent}) ON CONFLICT (\"entity\", \"field\") \
             DO UPDATE SET \
             \"column\" = EXCLUDED.\"column\", \"sql\" = EXCLUDED.\"sql\", \
             \"from\" = EXCLUDED.\"from\", \"to\" = EXCLUDED.\"to\", \
             \"required\" = EXCLUDED.\"required\", \"absent\" = EXCLUDED.\"absent\"",
            sql_lit(entity),
            sql_lit(field),
            sql_lit(column),
            sql_lit(sql),
            sql_lit(from),
            sql_lit(to),
        ))
        .await
        .map_err(e)?;
    }
    tx.commit().await.map_err(e)
}

/// **A check the step holds binds every space on a shared database**
/// (11b): each held check is recorded in that database's `$held`
/// ([`ordo_exec::overlay::HELD_DDL`]), under `"$renames"` in `EXCLUSIVE`
/// mode as a fill is, so a write that read the table before has committed,
/// and every write after is held to it, whatever version it serves. A
/// held unique is not recorded: it lands at the switch, and a space on the
/// version before meets it there (11b part 5). Run again, it records the
/// same rows.
async fn record_held(target: &Pool, overlay: &Value, from: &str, to: &str) -> Result<(), String> {
    let checks: Vec<sa::Held> = held_in(overlay)
        .into_iter()
        .filter(|h| matches!(h.kind, sa::HeldKind::Check { .. }))
        .collect();
    if checks.is_empty() {
        return Ok(());
    }
    let e = |x: ordo_exec::PoolError| x.to_string();
    target
        .rows(ordo_exec::overlay::RENAMES_DDL)
        .await
        .map_err(e)?;
    target.rows(ordo_exec::overlay::HELD_DDL).await.map_err(e)?;
    let tx = target
        .begin_for(ordo_exec::OpClass::AddressedWrite)
        .await
        .map_err(e)?;
    tx.rows("LOCK TABLE \"$renames\" IN EXCLUSIVE MODE")
        .await
        .map_err(e)?;
    for h in &checks {
        let (rule, field) = h.rule(to);
        tx.rows(&format!(
            "INSERT INTO \"$held\" (\"entity\", \"name\", \"holds\", \"field\", \"rule\", \
               \"from\", \"to\") VALUES ({}, {}, {}, {}, {}, {}, {}) \
             ON CONFLICT (\"entity\", \"name\") DO UPDATE SET \"holds\" = EXCLUDED.\"holds\", \
               \"field\" = EXCLUDED.\"field\", \"rule\" = EXCLUDED.\"rule\", \
               \"from\" = EXCLUDED.\"from\", \"to\" = EXCLUDED.\"to\"",
            sql_lit(&h.entity),
            sql_lit(&h.name),
            sql_lit(&h.holds()),
            sql_lit(&field),
            sql_lit(&rule),
            sql_lit(from),
            sql_lit(to),
        ))
        .await
        .map_err(e)?;
    }
    tx.commit().await.map_err(e)
}

/// What the move holds (`$moves.overlay`'s `held`, 11b part 4).
fn held_in(overlay: &Value) -> Vec<sa::Held> {
    overlay["held"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(sa::Held::from_json)
        .collect()
}

/// **The plain index each held unique's guard reads** (11b part 5): over
/// the space and the unique's columns, built `CONCURRENTLY` so writes go on.
/// Without it the guard reads the whole table for each row written. Made
/// once the expand has made the columns; found there on a run again or by a
/// later tenant's move on the same database.
async fn index_held(target: &Pool, overlay: &Value, sent: &sa::Sent<'_>) -> Result<(), String> {
    let steps: Vec<sa::Step> = held_in(overlay)
        .iter()
        .filter_map(|h| {
            let (name, sql) = h.index()?;
            Some(sa::Step {
                code: "C1",
                phase: sa::Phase::ConcurrentIndex,
                sql,
                index: Some(name),
                constraint: None,
                table: h.entity.clone(),
            })
        })
        .collect();
    if steps.is_empty() {
        return Ok(());
    }
    sa::execute_recorded(target, &steps, sent)
        .await
        .map(|_| ())
        .map_err(|f| f.to_string())
}

/// The held indexes go at the close: the unique's own index, landed at the
/// switch, serves from then on.
async fn drop_held_indexes(target: &Pool, overlay: &Value) -> Result<(), ordo_exec::PoolError> {
    for h in held_in(overlay) {
        if let Some((name, _)) = h.index() {
            target
                .rows_in_session(&[&format!("DROP INDEX CONCURRENTLY IF EXISTS {}", q(&name))])
                .await?;
        }
    }
    Ok(())
}

/// The held constraints the database already has, by name, and the
/// references landed at the switch ([`land_uniques`]).
async fn existing_constraints(
    target: &Pool,
    overlay: &Value,
) -> Result<Vec<String>, ordo_exec::PoolError> {
    let names: Vec<String> = held_in(overlay)
        .into_iter()
        .map(|h| h.name)
        .chain(
            after_of(overlay)
                .filter_map(sa::link_reference_name)
                .map(String::from),
        )
        .collect();
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let list = names
        .iter()
        .map(|n| sql_lit(n))
        .collect::<Vec<_>>()
        .join(", ");
    let rows = target
        .rows(&format!(
            "SELECT conname::text FROM pg_constraint WHERE conname IN ({list})"
        ))
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|r| r.into_iter().next().flatten())
        .collect())
}

/// The statements of a move that land after its copy.
fn after_of(overlay: &Value) -> impl Iterator<Item = &str> {
    overlay["after"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s.as_str())
}

/// **A unique lands at the switch** (11b part 4), its rows checked first:
/// the version after converges on its key (`INSERT … ON CONFLICT`), which
/// needs its index. So does an `acl` link's back-ref into its renamed root
/// (`sa::link_reference_name`): the version after's load gate reads
/// through it, and the copy has filled both tables. Once there, a later
/// switch on the same database finds it and sends nothing.
async fn land_uniques(
    target: &Pool,
    overlay: &Value,
    sent: &sa::Sent<'_>,
) -> Result<(), sa::SchemaFail> {
    let landed = existing_constraints(target, overlay).await?;
    let steps: Vec<sa::Step> = held_in(overlay)
        .into_iter()
        .filter(|h| matches!(h.kind, sa::HeldKind::Unique { .. }) && !landed.contains(&h.name))
        .flat_map(|h| {
            after_of(overlay)
                .filter(|sql| sql.contains(&q(&h.name)))
                .map(sa::after_step)
                .collect::<Vec<_>>()
        })
        .chain(
            after_of(overlay)
                .filter(|sql| {
                    sa::link_reference_name(sql).is_some_and(|n| !landed.iter().any(|l| l == n))
                })
                .map(sa::after_step),
        )
        .collect();
    if steps.is_empty() {
        return Ok(());
    }
    sa::execute_recorded(target, &steps, sent)
        .await
        .map(|_| ())
        .map_err(|f| sa::SchemaFail::Refused(f.to_string()))
}

/// The tenants in the deployment's own database, with their versions:
/// every pinned tenant with no database of its own.
pub(crate) async fn shared_spaces(control: &Pool) -> Result<Vec<(String, String)>, EvolveRefusal> {
    let own: std::collections::BTreeSet<String> = match ordo_exec::spacedb::all(control).await {
        Ok(a) => a.into_iter().map(|(s, _)| s.0).collect(),
        Err(e) if e.is_missing_table() => Default::default(),
        Err(e) => return Err(EvolveRefusal::Store(ordo_exec::store_fault(e))),
    };
    let (pins, _) = Versions::on(control).all_pins().await?;
    Ok(pins
        .into_iter()
        .filter(|(s, _, _)| !own.contains(s))
        .map(|(s, v, _)| (s, v))
        .collect())
}

/// Every soak of `m`'s step on the deployment's own database: they close
/// together.
async fn soaks_together(control: &Pool, m: &Move) -> Result<Vec<String>, EvolveRefusal> {
    let shared: std::collections::BTreeSet<String> = shared_spaces(control)
        .await?
        .into_iter()
        .map(|(s, _)| s)
        .collect();
    let mut out: Vec<String> = Versions::on(control)
        .dual_moves()
        .await?
        .into_iter()
        .filter(|o| o.step == m.step && o.phase == MovePhase::Soaking)
        .filter(|o| o.space == m.space || shared.contains(&o.space))
        .map(|o| o.space)
        .collect();
    if !out.contains(&m.space) {
        out.push(m.space.clone());
    }
    out.sort();
    Ok(out)
}

/// **Who on the deployment's own database still writes `m.from`**: a
/// tenant pinned there outside a soak of this step, and the deployment's
/// own space while it serves it.
pub async fn still_on(control: &Pool, m: &Move) -> Result<Vec<String>, EvolveRefusal> {
    let v = Versions::on(control);
    let soaking: std::collections::BTreeSet<String> = v
        .dual_moves()
        .await?
        .into_iter()
        .filter(|o| o.step == m.step && o.phase == MovePhase::Soaking)
        .map(|o| o.space)
        .collect();
    let mut out: Vec<String> = shared_spaces(control)
        .await?
        .into_iter()
        .filter(|(s, version)| *version == m.from && !soaking.contains(s))
        .map(|(s, _)| s)
        .collect();
    out.extend(own_still_on(&v, m).await?);
    out.sort();
    out.dedup();
    Ok(out)
}

/// The deployment's own space, by its id or in words, while it serves
/// `m.from`: by its pin, or by "active" when a rollout never pinned it.
async fn own_still_on(v: &Versions<'_>, m: &Move) -> Result<Option<String>, EvolveRefusal> {
    Ok(match v.own_pin().await? {
        Some((space, version, _)) => (version == m.from).then_some(space),
        None => (v.active_version().await?.as_deref() == Some(m.from.as_str()))
            .then(|| "the deployment's own space".to_string()),
    })
}

/// **Close every soak whose time has passed**, under the apply lock so two
/// nodes never close one twice. Run on the tenant catch-up's tick. Each
/// close that fails is said and tried again on the next tick.
pub async fn close_due(cx: &MoveContext<'_>) -> Vec<String> {
    close_due_with(cx, None).await
}

/// [`close_due`], with what a function fill's catch-up runs with: a soak
/// whose step fills a field by a backend function is caught up and
/// verified before it closes ([`close_with`]).
pub async fn close_due_with(cx: &MoveContext<'_>, ctx: Option<&StepContext>) -> Vec<String> {
    let now = ordo_exec::clock::now_secs();
    let open: Vec<Move> = match Versions::on(cx.control).dual_moves().await {
        Ok(m) => m
            .into_iter()
            .filter(|m| m.phase == MovePhase::Soaking)
            .collect(),
        Err(e) if e.is_missing_table() => return Vec::new(),
        Err(e) => {
            eprintln!("soaks: the open moves could not be read ({e})");
            return Vec::new();
        }
    };
    if !open.iter().any(|m| m.soak_until <= now) {
        return Vec::new();
    }
    // On the deployment's own database the soaks of one step close
    // together, when the last is due (Q1): a reader of a table there reads
    // the old column until then.
    let shared: std::collections::BTreeSet<String> = match shared_spaces(cx.control).await {
        Ok(s) => s.into_iter().map(|(s, _)| s).collect(),
        Err(e) => {
            eprintln!(
                "soaks: the tenants on the deployment's own database could not be read ({e})"
            );
            return Vec::new();
        }
    };
    let due: Vec<&Move> = open
        .iter()
        .filter(|m| m.soak_until <= now)
        .filter(|m| {
            !shared.contains(&m.space)
                || open
                    .iter()
                    .filter(|o| o.step == m.step && shared.contains(&o.space))
                    .all(|o| o.soak_until <= now)
        })
        .collect();
    if due.is_empty() {
        return Vec::new();
    }
    let lock = match crate::change_lock::ChangeLock::take(cx.control).await {
        Ok(Some(l)) => l,
        _ => return Vec::new(),
    };
    let mut closed: Vec<String> = Vec::new();
    for m in due {
        if closed.contains(&m.space) {
            continue;
        }
        match close_with(cx, &m.space, SOAK_ACTOR, ctx).await {
            Ok(done) => {
                println!(
                    "soaks: tenant {}'s soak on {} closed{}; {}'s columns are orphaned",
                    m.space,
                    m.to,
                    if done.together.is_empty() {
                        String::new()
                    } else {
                        format!(", with {}", done.together.join(", "))
                    },
                    m.from
                );
                closed.push(m.space.clone());
                closed.extend(done.together);
            }
            Err(e) => eprintln!(
                "soaks: tenant {}'s soak did not close ({e}); tried again",
                m.space
            ),
        }
    }
    drop(lock);
    closed
}
