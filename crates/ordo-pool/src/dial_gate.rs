//! How many tenant databases the background walkers dial at once, and how
//! long one waits for its turn ([`crate::Pool::sweeping`]). From
//! `ordo_exec::route`, which re-exports it.

use std::sync::Arc;
use std::time::Duration;

use crate::PoolError;
use ordo_env::{Number, Unit};

/// How long a walker waits for a free dial slot before its step for that
/// tenant fails.
pub const TENANT_DIAL_WAIT_MS_ENV: &str = "ORDO_PG_TENANT_DIAL_WAIT_MS";
/// The default for [`TENANT_DIAL_WAIT_MS_ENV`]: 60 seconds.
pub const TENANT_DIAL_WAIT_DEFAULT: Duration =
    TENANT_DIAL_WAIT.duration(TENANT_DIAL_WAIT.default());
/// The most [`TENANT_DIAL_WAIT_MS_ENV`] accepts: one hour.
pub const TENANT_DIAL_WAIT_MAX_MS: u64 = 3_600_000;

/// [`TENANT_DIAL_WAIT_MS_ENV`], declared.
pub const TENANT_DIAL_WAIT: Number = Number::new(TENANT_DIAL_WAIT_MS_ENV, Unit::Millis, 60_000)
    .at_least(1)
    .at_most(TENANT_DIAL_WAIT_MAX_MS);

/// [`TENANT_DIAL_WAIT_MS_ENV`], checked at boot.
pub fn tenant_dial_wait() -> Duration {
    TENANT_DIAL_WAIT.checked_duration()
}

/// Take a permit of the dial gate, or give up after `wait`.
pub async fn wait_for_dial_gate(
    gate: &Arc<tokio::sync::Semaphore>,
    wait: Duration,
) -> Result<tokio::sync::OwnedSemaphorePermit, PoolError> {
    match tokio::time::timeout(wait, gate.clone().acquire_owned()).await {
        Ok(p) => Ok(p.expect("dial gate never closes")),
        Err(_) => Err(PoolError::DialWaitExceeded(wait.as_millis() as u64)),
    }
}

/// How many tenant databases the background walkers dial at once.
pub const TENANT_DIAL_CONCURRENCY_ENV: &str = "ORDO_PG_TENANT_DIAL_CONCURRENCY";
/// The default for [`TENANT_DIAL_CONCURRENCY_ENV`].
pub const TENANT_DIAL_CONCURRENCY_DEFAULT: usize = 8;
/// The most [`TENANT_DIAL_CONCURRENCY_ENV`] accepts.
pub const TENANT_DIAL_CONCURRENCY_MAX: usize = 64;

/// [`TENANT_DIAL_CONCURRENCY_ENV`], declared.
pub const TENANT_DIAL_CONCURRENCY: Number = Number::new(
    TENANT_DIAL_CONCURRENCY_ENV,
    Unit::Count,
    TENANT_DIAL_CONCURRENCY_DEFAULT as u64,
)
.at_least(1)
.at_most(TENANT_DIAL_CONCURRENCY_MAX as u64);

/// [`TENANT_DIAL_CONCURRENCY_ENV`], checked at boot.
pub fn tenant_dial_concurrency() -> usize {
    TENANT_DIAL_CONCURRENCY.checked() as usize
}
