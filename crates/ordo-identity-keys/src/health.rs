//! How old the set held is, where the deployment owner looks: the door's
//! `/health/deep` and the console's Health screen.
//!
//! A caller goes on verifying with the set it holds while the service cannot
//! be reached. So an old set is a warning and never takes a caller out of
//! traffic.

use ordo_fault::FaultClass;
use serde_json::{json, Value};

/// The set held, as [`crate::KeySetClient::health`] found it.
#[derive(Debug, Clone)]
pub struct KeySetHealth {
    pub(crate) who: &'static str,
    pub(crate) service: String,
    pub(crate) keys: usize,
    pub(crate) changes: Option<u64>,
    /// `None`: no set is held.
    pub(crate) confirmed_at: Option<u64>,
    pub(crate) now: u64,
    pub(crate) failed: Option<(FaultClass, u64)>,
    pub(crate) warn_after_secs: u64,
    pub(crate) setting: &'static str,
}

impl KeySetHealth {
    /// How long ago the service last confirmed the set; `None` when none is
    /// held.
    pub fn age_secs(&self) -> Option<u64> {
        self.confirmed_at.map(|at| self.now.saturating_sub(at))
    }

    /// Is the set older than the setting allows, or missing?
    pub fn old(&self) -> bool {
        self.age_secs().is_none_or(|a| a > self.warn_after_secs)
    }

    pub fn json(&self) -> Value {
        json!({
            "service": self.service,
            "keys": self.keys,
            // The service's count of keys made and retired. `null` from a
            // release that sends none.
            "changes": self.changes,
            "age_secs": self.age_secs(),
            "last_check_worked_at": self.confirmed_at,
            "last_error": self.failed.map(|(class, at)| json!({
                "class": class.as_str(),
                "at": at,
            })),
            "warn_after_secs": self.warn_after_secs,
            "setting": self.setting,
        })
    }

    /// The entry for a health page's `warnings`, while the set is
    /// [`KeySetHealth::old`].
    pub fn warning(&self) -> Option<Value> {
        if !self.old() {
            return None;
        }
        let class = self
            .failed
            .map(|(class, _)| format!(" (last error: {class})"))
            .unwrap_or_default();
        let what = match self.age_secs() {
            Some(age) => format!(
                "{} last confirmed its keys with the identity service at {} {age} s ago{class}. \
                 It goes on with the ones it holds, so a key retired since is still accepted",
                self.who, self.service
            ),
            None => format!(
                "{} has no keys from the identity service at {}{class}, so it accepts no token \
                 of a deployment person or a machine key",
                self.who, self.service
            ),
        };
        Some(json!({
            "setting": self.setting,
            "value": self.warn_after_secs.to_string(),
            "since": self.confirmed_at.map(|at| at.to_string()).unwrap_or_default(),
            "message": format!(
                "{what}. Check that {} names the service, and that what routes to it asks each \
                 replica's /health/ready",
                crate::URL_ENV
            ),
        }))
    }
}
