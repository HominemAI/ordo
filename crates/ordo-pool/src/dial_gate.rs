//! How many tenant databases the background walkers dial at once, and how
//! long one waits for its turn ([`crate::Pool::sweeping`]). From
//! `ordo_exec::route`, which re-exports it.

use std::sync::Arc;
use std::time::Duration;

use crate::PoolError;

/// How long a walker waits for a free dial slot before its step for that
/// tenant fails.
pub const TENANT_DIAL_WAIT_MS_ENV: &str = "ORDO_PG_TENANT_DIAL_WAIT_MS";
/// The default for [`TENANT_DIAL_WAIT_MS_ENV`]: 60 seconds.
pub const TENANT_DIAL_WAIT_DEFAULT: Duration = Duration::from_millis(60_000);
/// The most [`TENANT_DIAL_WAIT_MS_ENV`] accepts: one hour.
pub const TENANT_DIAL_WAIT_MAX_MS: u64 = 3_600_000;

/// The setting, clamped to its range. `ordo_host::runtime` refuses an
/// out-of-range value at boot naming the range and default; a library
/// caller gets the nearest allowed one.
pub fn tenant_dial_wait() -> Duration {
    std::env::var(TENANT_DIAL_WAIT_MS_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(TENANT_DIAL_WAIT_DEFAULT, |n| {
            Duration::from_millis(n.clamp(1, TENANT_DIAL_WAIT_MAX_MS))
        })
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

/// The setting, clamped to its range. `ordo_host::runtime` refuses an
/// out-of-range value at boot naming the range; a library caller gets the
/// nearest allowed one.
pub fn tenant_dial_concurrency() -> usize {
    std::env::var(TENANT_DIAL_CONCURRENCY_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map_or(TENANT_DIAL_CONCURRENCY_DEFAULT, |n| {
            n.clamp(1, TENANT_DIAL_CONCURRENCY_MAX)
        })
}
