//! **A body a trigger woke**: what a routine's run and a triggered
//! function's op calls share. What bounds it ([`RowBound`]), whose reads of
//! a peer it makes ([`woken_peers`]), and what its attempt came to
//! ([`settle`]). [`run_used_op`] is the function's half; the routine's is
//! `RoutineRunner` (`routines.rs`).
//!
//! A leaf: `routines.rs` and `functions.rs` both use it, and it names
//! neither.

use std::sync::{Arc, Mutex};

use ordo_conformance::routine::{RoutineRows, UsedOp};
use ordo_exec::triggers;
use ordo_syntax::RoutineTrigger;

use crate::spaces::Spaces;

/// What a routine's run comes to when nothing needed changing. The write
/// protocol builds no group for a statement that matched no rows, and the
/// executor refuses to commit a write without one, so the attempt is rolled
/// back (it wrote nothing) and the run is finished.
pub(crate) const NOTHING_CHANGED: &str = "routine_nothing_changed";

/// **What bounds a run its trigger woke** (R-G20), a routine's or a
/// function's op calls: the change it was woken by, or nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RowBound {
    /// The entity the change landed on, and the changed rows' ids. `None`
    /// is "guards pass": a schedule, or `unguarded`.
    change: Option<(String, Vec<String>)>,
}

impl RowBound {
    pub(crate) fn of(trigger: &RoutineTrigger, unguarded: bool, ids: &[String]) -> RowBound {
        let change = match trigger {
            RoutineTrigger::Change { pattern, .. } if !unguarded => {
                let entity = match &pattern.entity {
                    ordo_syntax::Pos::Named(e) => e.clone(),
                    // `ordo check` refuses a wildcard entity; a run for
                    // one can reach nothing.
                    ordo_syntax::Pos::Any => String::new(),
                };
                Some((entity, ids.to_vec()))
            }
            _ => None,
        };
        RowBound { change }
    }

    /// The rows of `wanted` a body may touch, read in its own transaction.
    pub(crate) fn rows(
        &self,
        db: &dyn ordo_conformance::write::WriteDb,
        schema: &ordo_schema::Schema,
        wanted: &[String],
    ) -> Result<RoutineRows, ordo_conformance::write::WriteFail> {
        match &self.change {
            None => Ok(None),
            Some((entity, ids)) => Ok(Some(
                triggers::reachable(db, schema, entity, ids, wanted)?.0,
            )),
        }
    }
}

/// A read of a peer in a run with no person is served as this deployment
/// itself, from the tenant the run is in (owner, 2026-12-22, ask 8). It
/// reads the peer's default space, unless an `each` row names its tenant
/// there (`peer <name> at <field>`, asks 9 and 10).
pub(crate) fn woken_peers(spaces: &Spaces) -> Option<ordo_exec::peer_reads::PeerWrite> {
    spaces
        .deployment()
        .peer_reads()
        .map(|f| ordo_exec::peer_reads::PeerWrite::routine(f.clone()))
}

/// What a woken body's attempt came to: whether it committed a write.
/// `false` is [`NOTHING_CHANGED`]. When the tenant's pin moved under this
/// node it is read again, so a retry runs under the version it names now.
pub(crate) async fn settle(
    spaces: &Spaces,
    space: &str,
    done: Result<serde_json::Value, ordo_exec::ExecFail>,
) -> Result<bool, ordo_exec::ExecFail> {
    match done {
        Ok(_) => Ok(true),
        Err(ordo_exec::ExecFail::Compile(m)) if m == NOTHING_CHANGED => Ok(false),
        Err(e) => {
            if matches!(e.pool_error(), Some(ordo_exec::PoolError::PinMoved { .. })) {
                spaces.reload_pin(space).await;
            }
            Err(e)
        }
    }
}

/// **One op a triggered function calls**, run as a routine's body is: in
/// one transaction of the run's tenant, with guards passing, held to
/// `bound_by`. `call` is the call as source. Answers the op's rows: a
/// read's first page, a write's summary.
pub(crate) async fn run_used_op(
    spaces: &Spaces,
    bound: &crate::spaces::Bound,
    op: &str,
    call: String,
    actor: ordo_commandlog::Actor,
    bound_by: RowBound,
    now: u64,
) -> Result<Vec<serde_json::Value>, ordo_exec::ExecFail> {
    let fixture = bound.view.fixture.clone();
    let space = bound.view.space.0.clone();
    let name = op.to_string();
    let answer = Arc::new(Mutex::new(Vec::new()));
    let filled = answer.clone();
    let work = move |db: &dyn ordo_conformance::write::WriteDb,
                     log: &mut ordo_conformance::WriteLog| {
        let wanted = fixture
            .registry
            .get(&name)
            .map(|o| ordo_schema::routine::touched_by_op(&fixture.schema, o))
            .unwrap_or_default();
        let rows = bound_by.rows(db, &fixture.schema, &wanted)?;
        let max = crate::executor::PAGE_ROWS as usize;
        let out = fixture.run_used_op_on(db, log, &name, &call, &actor, &rows, now, max)?;
        let (rows, summary) = match out {
            UsedOp::Read { cells, outputs } => (
                ordo_exec::canonical(&cells, &outputs),
                serde_json::Value::Null,
            ),
            UsedOp::Wrote(v) => (v.as_array().cloned().unwrap_or_default(), v),
        };
        *filled.lock().expect("answer is not poisoned") = rows;
        // A read, and a write that matched no row, stage no group.
        match log.pending() {
            Some(_) => Ok(summary),
            None => Err(ordo_conformance::write::WriteFail::from(NOTHING_CHANGED)),
        }
    };
    let done = bound
        .view
        .exec
        .platform_write_retrying(bound.log.clone(), woken_peers(spaces), work)
        .await;
    settle(spaces, &space, done).await?;
    let rows = std::mem::take(&mut *answer.lock().expect("answer is not poisoned"));
    Ok(rows)
}
