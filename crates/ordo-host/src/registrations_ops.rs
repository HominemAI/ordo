//! The registration sweep as a supervised worker. The sweep itself, the
//! tables it reads and the identity removal it calls are
//! `ordo_signin::registrations`; this is the host's wiring of it.

use std::sync::Arc;
use std::time::Duration;

use ordo_exec::route::PoolResolver;
use ordo_secevent::Recorder;

use crate::supervisor::{BoxFut, Cadence, Progress, Worker, WorkerCtx, WorkerError};
use ordo_signin::registrations::{sweep, sweep_guests};

/// The supervised worker: one pass per tick, on the `access.refresh`
/// pattern. **One replica**, because two would each read the same rows and
/// each delete them, which is idempotent and is work the second one wasted.
pub struct RegistrationSweep {
    pub pools: Arc<dyn PoolResolver>,
    pub stream: Arc<Recorder>,
    pub ttl_secs: u64,
    /// `ORDO_AUTH_GUEST_TTL_SECS`: a guest's own lifetime, when set. `None`
    /// keeps a guest as long as any registration.
    pub guest_ttl_secs: Option<u64>,
    pub every: Duration,
}

impl RegistrationSweep {
    pub const NAME: &'static str = "registrations.sweep";

    /// Ten minutes, or the ttl when that is shorter.
    pub fn period_for(ttl_secs: u64) -> Duration {
        Duration::from_secs(600.min(ttl_secs.max(1)))
    }
}

impl Worker for RegistrationSweep {
    fn name(&self) -> &'static str {
        RegistrationSweep::NAME
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.every)
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let report = sweep(
                &ctx.pool,
                self.pools.as_ref(),
                self.ttl_secs,
                ctx.now(),
                Some(&self.stream),
            )
            .await
            .map_err(WorkerError::from)?;
            let mut report = report;
            if let Some(g) = self.guest_ttl_secs.filter(|g| *g < self.ttl_secs) {
                let guests = sweep_guests(
                    &ctx.pool,
                    self.pools.as_ref(),
                    g,
                    ctx.now(),
                    Some(&self.stream),
                )
                .await
                .map_err(WorkerError::from)?;
                report.removed.extend(guests.removed);
                report.skipped = report.skipped.or(guests.skipped);
            }
            if let Some(why) = report.skipped {
                // Not an error: the pass took the safe direction. Named
                // once per tick so an operator can see it is happening.
                eprintln!("registrations.sweep: nothing removed this pass, {why}");
            }
            Ok(if report.removed.is_empty() {
                Progress::idle()
            } else {
                Progress::did(report.removed.len() as u64)
            })
        })
    }
}
