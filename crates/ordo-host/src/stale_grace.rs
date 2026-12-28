//! How long the door serves what it last read when it cannot read it again
//! (`ORDO_DOOR_STALE_GRACE_SECS`): one setting and one rule for a space's
//! member list (`crate::directory`) and for the API keys and their grants
//! (`crate::peer_door`).

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The setting that bounds how long a space's last good member list is
/// served while its database cannot be read for a passing reason.
pub const STALE_GRACE_SETTING: &str = "ORDO_DOOR_STALE_GRACE_SECS";
/// Its default, in seconds.
pub const STALE_GRACE_DEFAULT_SECS: u64 = 60;
/// Its ceiling, in seconds (one day). A removed member keeps access this
/// long at most, so the ceiling is a safety bound, not a recommendation.
pub const STALE_GRACE_MAX_SECS: u64 = 86_400;

/// Parse [`STALE_GRACE_SETTING`]: unset or empty is the default; `0` turns
/// the grace off (deny at once); anything else that is not a whole number of
/// seconds up to the ceiling is an error naming the setting.
pub fn stale_grace_from(raw: Option<&str>) -> Result<std::time::Duration, String> {
    let Some(raw) = raw.map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok(std::time::Duration::from_secs(STALE_GRACE_DEFAULT_SECS));
    };
    match raw.parse::<u64>() {
        Ok(n) if n <= STALE_GRACE_MAX_SECS => Ok(std::time::Duration::from_secs(n)),
        _ => Err(format!(
            "`{raw}` is not a number of seconds from 0 to {STALE_GRACE_MAX_SECS}; 0 denies a              space at once when its members cannot be read, unset it for the default, \
             {STALE_GRACE_DEFAULT_SECS}"
        )),
    }
}

/// Whether the last read of something the door holds worked, by the rule a
/// space's member list is kept by (`crate::directory::Cache`): a run of
/// passing failures is served for a grace, and a lasting failure is not
/// served at all.
#[derive(Default)]
pub struct LastRead(Mutex<Option<Failing>>);

#[derive(Clone, Copy)]
struct Failing {
    since: Instant,
    lasting: bool,
}

impl LastRead {
    pub fn worked(&self) {
        *self.0.lock().expect("last read") = None;
    }

    pub fn failed(&self, passing: bool, now: Instant) {
        let mut held = self.0.lock().expect("last read");
        *held = Some(Failing {
            since: held.map_or(now, |f| f.since),
            lasting: !passing,
        });
    }

    /// The end of a failed read's log line: what becomes of the API keys.
    pub fn meanwhile(&self, now: Instant, grace: Duration) -> String {
        let setting = STALE_GRACE_SETTING;
        let held = *self.0.lock().expect("last read");
        let left = held.map_or(grace, |f| {
            grace.saturating_sub(now.saturating_duration_since(f.since))
        });
        if self.too_old(now, grace) {
            format!(
                "no API key is admitted until this is read again ({setting}={})",
                grace.as_secs()
            )
        } else {
            format!(
                "the API keys held are admitted for up to {} s more ({setting}={}); the next \
                 access refresh tries again",
                left.as_secs(),
                grace.as_secs()
            )
        }
    }

    pub fn too_old(&self, now: Instant, grace: Duration) -> bool {
        self.0
            .lock()
            .expect("last read")
            .is_some_and(|f| f.lasting || now.saturating_duration_since(f.since) >= grace)
    }
}
