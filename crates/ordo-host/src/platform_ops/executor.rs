//! `PlatformExecutor`, the `OpExecutor` decorator that serves platform ops.

use std::sync::Arc;

use futures::future::BoxFuture;
use ordo_api::{BoundParams, ErrorCode, ExecError, ExecOutcome, OpExecutor, OpSpec, ReplayLease};

use super::gates::is_platform_op;
use super::PlatformOps;

/// The executor decorator that serves platform ops and delegates the rest.
///
/// The same shape `crate::metrics::MeteredExecutor` and `MeteredKeys` take,
/// for the same reason: the door's boundary is a small set of traits, and a
/// new capability that fits one of them should wrap it rather than widen it.
/// A deployment assembles `MeteredExecutor::new(PlatformExecutor::new(real))`.
/// The order does not matter to correctness; it decides whether a platform
/// op's own duration is timed, which it should be, so the meter goes
/// outside. Inside, it would only ever see the ops this executor delegates.
pub struct PlatformExecutor {
    pub inner: Arc<dyn OpExecutor>,
    pub ops: Arc<PlatformOps>,
}

impl PlatformExecutor {
    pub fn new(inner: Arc<dyn OpExecutor>, ops: Arc<PlatformOps>) -> PlatformExecutor {
        PlatformExecutor { inner, ops }
    }
}

impl OpExecutor for PlatformExecutor {
    /// The pause gate, for a long-lived read the door re-checks: the hold
    /// `execute_sized` would refuse with, so a feed on a tenant paused under
    /// it ends with `space_paused` (`plan-tenant-pause.md` §5).
    fn held(&self, op: &OpSpec, space: &str) -> Option<ExecError> {
        if let Some(pause) = &self.ops.pause {
            if let Err(e) = crate::pause::gate(&pause.spaces, &op.name, space) {
                return Some(e);
            }
        }
        self.inner.held(op, space)
    }

    fn execute<'a>(
        &'a self,
        op: &'a OpSpec,
        space: &'a str,
        bound: BoundParams,
        refine: Option<ordo_api::Refinement>,
        page: Option<ordo_api::PageCursor>,
        lease: Option<ReplayLease>,
    ) -> BoxFuture<'a, Result<ExecOutcome, ExecError>> {
        self.execute_sized(op, space, bound, refine, page, lease, None)
    }

    fn execute_sized<'a>(
        &'a self,
        op: &'a OpSpec,
        space: &'a str,
        bound: BoundParams,
        refine: Option<ordo_api::Refinement>,
        page: Option<ordo_api::PageCursor>,
        lease: Option<ReplayLease>,
        page_rows: Option<usize>,
    ) -> BoxFuture<'a, Result<ExecOutcome, ExecError>> {
        // 27ar: the pause gate, for every op, app and platform alike. Here
        // rather than at the door so the access check has already answered
        // `access_denied` to anyone with no membership, and a pause tells
        // them nothing.
        if let Some(pause) = &self.ops.pause {
            if let Err(e) = crate::pause::gate(&pause.spaces, &op.name, space) {
                return Box::pin(async move { Err(e) });
            }
        }
        if !is_platform_op(&op.name) {
            return self
                .inner
                .execute_sized(op, space, bound, refine, page, lease, page_rows);
        }
        if let Err(e) = refuse_replay(&op.name, lease.is_some()) {
            return Box::pin(async move { Err(e) });
        }
        Box::pin(async move {
            // `$caller` is router-inserted from the access decision — a
            // reserved key no op parameter can shadow (R-G13). Its absence
            // is a bug in the door, never a caller's doing.
            let caller = bound
                .0
                .get("$caller")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ExecError::internal("no principal reached the platform op"))?
                .to_string();
            self.ops
                .execute(op, space, &bound, &caller)
                .await
                .map(ExecOutcome::Ran)
        })
    }
}

/// Refuse an `Idempotency-Key` on a write whose answer holds a secret shown
/// once: the replay cache keeps a write's whole answer, and nothing may keep
/// that. Both SDK clients mint no key for these ops (`mintsIdempotencyKey`).
fn refuse_replay(op: &str, keyed: bool) -> Result<(), ExecError> {
    if !keyed {
        return Ok(());
    }
    let (secret, nothing, lost) = match op {
        crate::grant_keys::ISSUE => ("key's", "was issued", "revoke that key and issue another"),
        crate::share_links::SHARE_LINK => {
            ("link's", "was shared", "revoke that link and make another")
        }
        _ => return Ok(()),
    };
    Err(ExecError::new(
        ErrorCode::InvalidParam,
        format!(
            "{op} takes no `Idempotency-Key` header: the answer holds the {secret} secret, \
             and the header would keep a copy of it for a retry. Nothing {nothing}. Fix: \
             send the call without it; if an answer is lost, {lost}"
        ),
    ))
}
