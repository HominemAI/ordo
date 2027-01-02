//! How old the set held is, where the deployment owner looks: the door's
//! `/health/deep` and the console's Health screen.
//!
//! A caller goes on verifying with the set it holds while the service cannot
//! be reached. So an old set is a warning and never takes a caller out of
//! traffic.

use ordo_fault::FaultClass;
use serde_json::{json, Value};

/// What to look at when the set cannot be stored. Only the door stores one, in
/// its deployment's database.
const STORE_SETTING: &str = "ORDO_PG_HOST";

/// The set held, as [`crate::KeySetClient::health`] found it.
#[derive(Debug, Clone)]
pub struct KeySetHealth {
    pub(crate) who: &'static str,
    /// Where the service is, for the deployment owner alone.
    pub(crate) service: Option<String>,
    pub(crate) keys: usize,
    pub(crate) changes: Option<u64>,
    /// `None`: not since this client began.
    pub(crate) confirmed_at: Option<u64>,
    /// When the stored copy in use until then was written.
    pub(crate) stored_at: Option<u64>,
    pub(crate) now: u64,
    pub(crate) failed: Option<(FaultClass, u64)>,
    pub(crate) store_failed: Option<(FaultClass, u64)>,
    pub(crate) warn_after_secs: u64,
    pub(crate) setting: &'static str,
}

impl KeySetHealth {
    /// The same without the service's address, for a reader who is not known
    /// to be the deployment owner.
    pub fn without_address(mut self) -> KeySetHealth {
        self.service = None;
        self
    }

    /// How long ago the service last confirmed the set; `None` when it has
    /// not since this client began.
    pub fn age_secs(&self) -> Option<u64> {
        self.confirmed_at.map(|at| self.now.saturating_sub(at))
    }

    /// Is the set older than the setting allows, or never confirmed?
    pub fn old(&self) -> bool {
        self.age_secs().is_none_or(|a| a > self.warn_after_secs)
    }

    pub fn json(&self) -> Value {
        let error = |failed: Option<(FaultClass, u64)>| {
            failed.map(|(class, at)| json!({ "class": class.as_str(), "at": at }))
        };
        let mut v = json!({
            "keys": self.keys,
            // The service's count of keys made and retired. `null` from a
            // release that sends none.
            "changes": self.changes,
            "age_secs": self.age_secs(),
            "last_check_worked_at": self.confirmed_at,
            "stored_copy_from": self.stored_at,
            "last_error": error(self.failed),
            "store_last_error": error(self.store_failed),
            "warn_after_secs": self.warn_after_secs,
            "setting": self.setting,
        });
        if let Some(service) = &self.service {
            v["service"] = service.as_str().into();
        }
        v
    }

    /// The entries for a health page's `warnings`.
    pub fn warnings(&self) -> Vec<Value> {
        self.warning().into_iter().chain(self.unstored()).collect()
    }

    /// The set held is not in the store, so the next start would begin with
    /// the one before, or with none.
    fn unstored(&self) -> Option<Value> {
        let (class, at) = self.store_failed?;
        Some(json!({
            "setting": STORE_SETTING,
            "value": "",
            "since": utc(at),
            "message": format!(
                "{} could not store the identity service's keys (last error: {class}). It goes \
                 on with the ones it holds. If it starts while the service is down, it begins \
                 with the older copy. Check its database, and its log for the reason",
                self.who
            ),
        }))
    }

    /// The entry about its age, while the set is
    /// [`KeySetHealth::old`]. Its words stay the same while the cause does,
    /// so a page that reads it again has nothing new to announce.
    pub(crate) fn warning(&self) -> Option<Value> {
        if !self.old() {
            return None;
        }
        const ON: &str = "It goes on with the ones it holds, so a key retired since is still \
                          accepted";
        let who = self.who;
        let service = match &self.service {
            Some(at) => format!("the identity service at {at}"),
            None => "the identity service".to_string(),
        };
        let class = self
            .failed
            .map(|(class, _)| format!(" (last error: {class})"))
            .unwrap_or_default();
        let what = match (self.confirmed_at, self.stored_at) {
            (Some(at), _) => format!(
                "{who} last confirmed its keys with {service} at {}{class}. {ON}",
                utc(at)
            ),
            (None, Some(at)) => format!(
                "{who} has not confirmed its keys with {service} since it started{class}; the \
                 stored copy is from {}. {ON}",
                utc(at)
            ),
            (None, None) => format!(
                "{who} has no keys from {service}{class}, so it accepts no token of a \
                 deployment person or a machine key"
            ),
        };
        let since = self.confirmed_at.or(self.stored_at);
        Some(json!({
            "setting": self.setting,
            "value": self.warn_after_secs.to_string(),
            "since": since.map(utc).unwrap_or_default(),
            "message": format!(
                "{what}. Check that {} names the service, and that what routes to it asks each \
                 replica's /health/ready",
                crate::URL_ENV
            ),
        }))
    }
}

/// `2027-01-01 14:02 UTC`.
fn utc(at: u64) -> String {
    let (y, m, d) = ordo_schema::temporal::civil_from_days((at / 86_400) as i64);
    let secs = at % 86_400;
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        secs / 3600,
        secs % 3600 / 60
    )
}
