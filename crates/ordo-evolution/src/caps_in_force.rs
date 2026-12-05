//! **The input caps in force** in this process, and their setting names.
//!
//! Moved out of `crate::input_caps` (2026-12-05) so the checks in
//! `crate::versions` ([`crate::versions::check_reason`] and
//! [`crate::versions::check_label`]) read them without naming the module
//! that stores the settings, which names `versions` back.
//! `crate::input_caps` re-exports every public item here, so callers keep
//! their paths.

use std::sync::atomic::{AtomicUsize, Ordering};

/// `limits.label_chars`: the longest label a version may carry.
pub const LABEL_CHARS_SETTING: &str = "limits.label_chars";
/// `limits.reason_chars`: the longest reason an evolution command may carry.
pub const REASON_CHARS_SETTING: &str = "limits.reason_chars";
/// `limits.build_name_chars`: the longest name a tenant build may have.
pub const BUILD_NAME_CHARS_SETTING: &str = "limits.build_name_chars";
/// `limits.rollout_group`: the most tenants `rollout.group` may name.
pub const ROLLOUT_GROUP_SETTING: &str = "limits.rollout_group";
/// `limits.query_chars`: the longest `rollout.query` or `rollout.order`.
pub const QUERY_CHARS_SETTING: &str = "limits.query_chars";

/// Every input cap: name, default (what the constant was), and the range a
/// value may take.
pub const SETTINGS: [(&str, i64, i64, i64); 5] = [
    (LABEL_CHARS_SETTING, 80, 1, 1_000),
    (REASON_CHARS_SETTING, 500, 1, 10_000),
    (BUILD_NAME_CHARS_SETTING, 40, 1, 200),
    (ROLLOUT_GROUP_SETTING, 1_000, 1, 100_000),
    (QUERY_CHARS_SETTING, 2_000, 1, 100_000),
];

static LABEL: AtomicUsize = AtomicUsize::new(80);
static REASON: AtomicUsize = AtomicUsize::new(500);
static BUILD_NAME: AtomicUsize = AtomicUsize::new(40);
static GROUP: AtomicUsize = AtomicUsize::new(1_000);
static QUERY: AtomicUsize = AtomicUsize::new(2_000);

/// **The input caps in force.**
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputCaps {
    pub label_chars: usize,
    pub reason_chars: usize,
    pub build_name_chars: usize,
    pub rollout_group: usize,
    pub query_chars: usize,
}

impl Default for InputCaps {
    fn default() -> InputCaps {
        InputCaps {
            label_chars: 80,
            reason_chars: 500,
            build_name_chars: 40,
            rollout_group: 1_000,
            query_chars: 2_000,
        }
    }
}

impl InputCaps {
    /// What this process holds now.
    pub fn current() -> InputCaps {
        InputCaps {
            label_chars: LABEL.load(Ordering::Relaxed),
            reason_chars: REASON.load(Ordering::Relaxed),
            build_name_chars: BUILD_NAME.load(Ordering::Relaxed),
            rollout_group: GROUP.load(Ordering::Relaxed),
            query_chars: QUERY.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn install(&self) {
        LABEL.store(self.label_chars, Ordering::Relaxed);
        REASON.store(self.reason_chars, Ordering::Relaxed);
        BUILD_NAME.store(self.build_name_chars, Ordering::Relaxed);
        GROUP.store(self.rollout_group, Ordering::Relaxed);
        QUERY.store(self.query_chars, Ordering::Relaxed);
    }

    pub(crate) fn put(&mut self, name: &str, n: i64) {
        let u = usize::try_from(n).unwrap_or(0);
        match name {
            LABEL_CHARS_SETTING => self.label_chars = u,
            REASON_CHARS_SETTING => self.reason_chars = u,
            BUILD_NAME_CHARS_SETTING => self.build_name_chars = u,
            ROLLOUT_GROUP_SETTING => self.rollout_group = u,
            QUERY_CHARS_SETTING => self.query_chars = u,
            _ => {}
        }
    }

    /// As the settings op answers them.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "labelChars": self.label_chars,
            "reasonChars": self.reason_chars,
            "buildNameChars": self.build_name_chars,
            "rolloutGroup": self.rollout_group,
            "queryChars": self.query_chars,
        })
    }

    /// The JSON key of one setting.
    pub fn json_key(name: &str) -> &'static str {
        match name {
            LABEL_CHARS_SETTING => "labelChars",
            REASON_CHARS_SETTING => "reasonChars",
            BUILD_NAME_CHARS_SETTING => "buildNameChars",
            ROLLOUT_GROUP_SETTING => "rolloutGroup",
            _ => "queryChars",
        }
    }
}
