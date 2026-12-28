//! The retry of a deleted tenant's last step as a supervised worker. What
//! it retries, [`Finisher`], is `ordo_evolution::tenant_erased`, beside
//! the tenant registry; this is the host's wiring of it.

use std::sync::Arc;
use std::time::Duration;

use crate::supervisor::{BoxFut, Cadence, Progress, Worker, WorkerCtx, WorkerError};
use ordo_evolution::tenant_erased::Finisher;

/// Retries what `std.space.delete` could not finish. One replica runs it.
pub struct DeletedFinisher {
    pub finisher: Arc<Finisher>,
    /// `ORDO_ERASED_FINISH_SECS`, default 60.
    pub every: Duration,
}

impl DeletedFinisher {
    /// `ORDO_ERASED_FINISH_SECS`, checked at boot.
    pub fn period_from_env() -> Duration {
        crate::settings_declared::ERASED_FINISH.checked_duration()
    }
}

impl Worker for DeletedFinisher {
    fn name(&self) -> &'static str {
        "tenant.erased"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.every)
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let done = self.finisher.sweep(ctx.now()).await?;
            Ok(if done == 0 {
                Progress::idle()
            } else {
                Progress::did(done)
            })
        })
    }
}
