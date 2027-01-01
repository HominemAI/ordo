//! The retry of a deleted tenant's last step as a supervised worker. What
//! it retries, [`Finisher`], is `ordo_evolution::tenant_erased`, beside
//! the tenant registry; this is the host's wiring of it.
//!
//! A database that cannot be dropped is 2 entries of the deployment's
//! security stream, however long it lasts: when it is first not dropped, and
//! when it is (`docs/plan-host-jobs.md`, C8). The replica that leads writes
//! them, so a new leader or a restart begins again. `/health/deep` names the
//! tenant meanwhile.

use std::sync::Arc;
use std::time::Duration;

use crate::set_aside::SetAside;
use crate::supervisor::{BoxFut, Cadence, Progress, Worker, WorkerCtx, WorkerError};
use ordo_evolution::tenant_erased::Finisher;

/// Retries what `std.space.delete` could not finish. One replica runs it.
pub struct DeletedFinisher {
    pub finisher: Arc<Finisher>,
    /// `ORDO_ERASED_FINISH_SECS`, default 60.
    pub every: Duration,
    stream: Arc<ordo_secevent::Recorder>,
    aside: Arc<SetAside>,
}

impl DeletedFinisher {
    pub fn new(
        finisher: Arc<Finisher>,
        every: Duration,
        stream: Arc<ordo_secevent::Recorder>,
    ) -> DeletedFinisher {
        DeletedFinisher {
            finisher,
            every,
            stream,
            aside: Arc::new(SetAside::each_pass("tenant.erased", every)),
        }
    }

    fn record(&self, action: String, now: u64) {
        crate::worker::record_act(&self.stream, "tenant.erased", action, now);
    }

    /// `ORDO_ERASED_FINISH_SECS`, checked at boot.
    pub fn period_from_env() -> Duration {
        crate::settings_declared::ERASED_FINISH.checked_duration()
    }
}

impl Worker for DeletedFinisher {
    fn name(&self) -> &'static str {
        "tenant.erased"
    }
    fn set_aside(&self) -> Option<Arc<SetAside>> {
        Some(self.aside.clone())
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.every)
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let now = ctx.now();
            let swept = self.finisher.sweep(now).await?;
            // Each one, also when it works at the first try here: the replica
            // that led before may have written that it did not.
            for tenant in &swept.dropped {
                self.record(format!("deleted-tenant-database-dropped {tenant}"), now);
            }
            for tenant in &swept.destinations {
                self.record(format!("deleted-tenant-destination-removed {tenant}"), now);
            }
            self.aside.keep(
                swept
                    .failed
                    .iter()
                    .chain(&swept.destinations_left)
                    .map(|(t, _)| t.as_str()),
            );
            for (tenant, e) in &swept.destinations_left {
                let why = format!("its attestation destination could not be removed yet: {e}");
                self.aside.unreached(tenant, why, now);
            }
            for (tenant, e) in &swept.failed {
                if !self.aside.holds(tenant) {
                    let what = format!("deleted-tenant-database-not-dropped {tenant}");
                    self.record(what, now);
                }
                let why = format!("its database could not be dropped yet: {e}");
                self.aside.unreached(tenant, why, now);
            }
            Ok(Progress::did(swept.dropped.len() as u64))
        })
    }
}
