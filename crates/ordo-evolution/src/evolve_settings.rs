//! **The evolution machinery's numbers are settings** (owner, 2026-11-25,
//! `versions-increment-3-three-defaults-for` ask 3: *"Not number should be
//! hard coded"*; `plan-versions.md` §6 conflict 8).
//!
//! Five numbers were constants. Each is now a setting stored in
//! `$version_settings` beside the version settings, with who and why, set
//! with `ordo versions set evolve.<name> <n> --reason "..."` or
//! `std.deployment.setVersionSetting`, and cleared with `--clear` for its
//! default (today's value).
//!
//! | Setting | Default | Range | What it sets |
//! |---|---|---|---|
//! | `evolve.forward_concurrency` | 8 | 1 to 256 | tenant databases one walk brings forward at once |
//! | `evolve.forward_timeout_secs` | 20 | 1 to 3,600 | how long one database gets before the walk moves on |
//! | `evolve.load_wait_secs` | 60 | 0 to 3,600 | how long a move's command waits for this node to serve the new pin |
//! | `evolve.break_glass_secs` | 3,600 | 60 to 86,400 | how long a break-glass lets its step run without a rehearsal |
//! | `evolve.usage_window_days` | 30 | 1 to 3,650 | the days a rollout strategy's usage facts cover |
//!
//! # How a use reads them
//!
//! The uses are deep in walks with no settings in hand, so the values in
//! force sit in this process ([`EvolveSettings::current`]), as the input
//! caps do. [`refresh`] reads them from the database; it runs with the
//! input caps' refresh, before every `std.deployment.*` op and every apply,
//! and when a setting changes, so a change made through another node is in
//! force here from that node's next op.
//!
//! A refusal or a wait that one of them ends names it.

use std::sync::atomic::{AtomicU64, Ordering};

use ordo_exec::Pool;

use crate::input_caps::CapRefusal;

/// `evolve.forward_concurrency`: tenant databases one walk works on at once.
pub const FORWARD_CONCURRENCY_SETTING: &str = "evolve.forward_concurrency";
/// `evolve.forward_timeout_secs`: how long one database gets in a walk.
pub const FORWARD_TIMEOUT_SETTING: &str = "evolve.forward_timeout_secs";
/// `evolve.load_wait_secs`: how long a move's command waits for this node
/// to load the version a tenant was just pinned to.
pub const LOAD_WAIT_SETTING: &str = "evolve.load_wait_secs";
/// `evolve.break_glass_secs`: how long a break-glass lets its step run.
pub const BREAK_GLASS_SETTING: &str = "evolve.break_glass_secs";
/// `evolve.usage_window_days`: the days the usage facts of a rollout
/// strategy cover.
pub const USAGE_WINDOW_SETTING: &str = "evolve.usage_window_days";

/// Every setting: name, default (what the constant was), and the range a
/// value may take.
pub const SETTINGS: [(&str, i64, i64, i64); 5] = [
    (FORWARD_CONCURRENCY_SETTING, 8, 1, 256),
    (FORWARD_TIMEOUT_SETTING, 20, 1, 3_600),
    (LOAD_WAIT_SETTING, 60, 0, 3_600),
    (BREAK_GLASS_SETTING, 3_600, 60, 86_400),
    (USAGE_WINDOW_SETTING, 30, 1, 3_650),
];

static CONCURRENCY: AtomicU64 = AtomicU64::new(8);
static TIMEOUT: AtomicU64 = AtomicU64::new(20);
static LOAD_WAIT: AtomicU64 = AtomicU64::new(60);
static BREAK_GLASS: AtomicU64 = AtomicU64::new(3_600);
static USAGE_DAYS: AtomicU64 = AtomicU64::new(30);

/// **The evolution settings in force.**
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvolveSettings {
    pub forward_concurrency: usize,
    pub forward_timeout_secs: u64,
    pub load_wait_secs: u64,
    pub break_glass_secs: u64,
    pub usage_window_days: u64,
}

impl Default for EvolveSettings {
    fn default() -> EvolveSettings {
        let mut out = EvolveSettings {
            forward_concurrency: 0,
            forward_timeout_secs: 0,
            load_wait_secs: 0,
            break_glass_secs: 0,
            usage_window_days: 0,
        };
        for (name, default, _, _) in SETTINGS {
            out.put(name, default);
        }
        out
    }
}

impl EvolveSettings {
    /// What this process holds now.
    pub fn current() -> EvolveSettings {
        EvolveSettings {
            forward_concurrency: usize::try_from(CONCURRENCY.load(Ordering::Relaxed))
                .unwrap_or(1)
                .max(1),
            forward_timeout_secs: TIMEOUT.load(Ordering::Relaxed),
            load_wait_secs: LOAD_WAIT.load(Ordering::Relaxed),
            break_glass_secs: BREAK_GLASS.load(Ordering::Relaxed),
            usage_window_days: USAGE_DAYS.load(Ordering::Relaxed),
        }
    }

    /// How long one database gets in a walk.
    pub fn forward_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.forward_timeout_secs)
    }

    /// How long a move's command waits for this node to serve a new pin.
    pub fn load_wait(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.load_wait_secs)
    }

    /// The usage facts' window, in seconds.
    pub fn usage_window_secs(&self) -> u64 {
        self.usage_window_days.saturating_mul(86_400)
    }

    fn install(&self) {
        CONCURRENCY.store(self.forward_concurrency as u64, Ordering::Relaxed);
        TIMEOUT.store(self.forward_timeout_secs, Ordering::Relaxed);
        LOAD_WAIT.store(self.load_wait_secs, Ordering::Relaxed);
        BREAK_GLASS.store(self.break_glass_secs, Ordering::Relaxed);
        USAGE_DAYS.store(self.usage_window_days, Ordering::Relaxed);
    }

    fn put(&mut self, name: &str, n: i64) {
        let u = u64::try_from(n).unwrap_or(0);
        match name {
            FORWARD_CONCURRENCY_SETTING => {
                self.forward_concurrency = usize::try_from(u).unwrap_or(1)
            }
            FORWARD_TIMEOUT_SETTING => self.forward_timeout_secs = u,
            LOAD_WAIT_SETTING => self.load_wait_secs = u,
            BREAK_GLASS_SETTING => self.break_glass_secs = u,
            USAGE_WINDOW_SETTING => self.usage_window_days = u,
            _ => {}
        }
    }

    /// As the settings op answers them.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "forwardConcurrency": self.forward_concurrency,
            "forwardTimeoutSecs": self.forward_timeout_secs,
            "loadWaitSecs": self.load_wait_secs,
            "breakGlassSecs": self.break_glass_secs,
            "usageWindowDays": self.usage_window_days,
        })
    }

    /// The JSON key of one setting.
    pub fn json_key(name: &str) -> &'static str {
        match name {
            FORWARD_CONCURRENCY_SETTING => "forwardConcurrency",
            FORWARD_TIMEOUT_SETTING => "forwardTimeoutSecs",
            LOAD_WAIT_SETTING => "loadWaitSecs",
            BREAK_GLASS_SETTING => "breakGlassSecs",
            _ => "usageWindowDays",
        }
    }
}

/// The full name of a setting from what a person typed:
/// `evolve.load_wait_secs`, `load_wait_secs` or `load-wait-secs`.
pub fn setting_name(text: &str) -> Option<&'static str> {
    let t = text.trim();
    let t = t.strip_prefix("evolve.").unwrap_or(t).replace('-', "_");
    SETTINGS
        .into_iter()
        .map(|(n, ..)| n)
        .find(|n| n.strip_prefix("evolve.") == Some(t.as_str()))
}

/// Check a value for a setting, and answer it as stored. `None` clears it,
/// back to the default. A refusal names the setting, the range and the
/// command.
pub fn check_setting(name: &str, value: Option<&str>) -> Result<Option<String>, CapRefusal> {
    let Some((name, _, lo, hi)) = SETTINGS.into_iter().find(|(n, ..)| *n == name) else {
        return Err(CapRefusal::Input(format!(
            "`{}` is not an evolution setting; there are {}",
            name.chars().take(60).collect::<String>(),
            SETTINGS.map(|(n, ..)| n).join(", ")
        )));
    };
    let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    match v.parse::<i64>() {
        Ok(n) if (lo..=hi).contains(&n) => Ok(Some(n.to_string())),
        _ => Err(CapRefusal::Input(format!(
            "`{name}` is a whole number from {lo} to {hi}, not `{}`. Set it with `ordo \
             versions set {name} <n> --reason \"...\"`, or `--clear` for its default",
            v.chars().take(40).collect::<String>()
        ))),
    }
}

/// **Read the settings from the database and put them in force** in this
/// process. A deployment with no table, or no row, holds the defaults.
pub async fn refresh(pool: &Pool) -> Result<EvolveSettings, CapRefusal> {
    let rows = match pool
        .rows(
            "SELECT DISTINCT ON (\"setting\") \"setting\", \"value\" \
             FROM \"$version_settings\" WHERE \"setting\" LIKE 'evolve.%' \
             ORDER BY \"setting\", \"seq\" DESC",
        )
        .await
    {
        Ok(r) => r,
        Err(e) if e.is_missing_table() => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    let mut out = EvolveSettings::default();
    for r in rows {
        let (Some(Some(name)), Some(Some(value))) = (r.first().cloned(), r.get(1).cloned()) else {
            continue;
        };
        if let Ok(Some(v)) = check_setting(&name, Some(&value)) {
            if let Ok(n) = v.parse::<i64>() {
                out.put(&name, n);
            }
        }
    }
    out.install();
    Ok(out)
}

/// **Change one setting**, or clear it with `None`, with who and why.
/// Checked first ([`check_setting`]); written beside the version settings
/// and put in force here. `true` when it changed.
pub async fn set_setting(
    pool: &Pool,
    setting: &str,
    value: Option<&str>,
    actor: &str,
    reason: &str,
    at: u64,
) -> Result<(bool, EvolveSettings), CapRefusal> {
    let reason =
        crate::versions::check_reason(reason).map_err(|e| CapRefusal::Input(e.to_string()))?;
    let Some(name) = setting_name(setting) else {
        return Err(check_setting(setting, value).expect_err("not an evolution setting"));
    };
    let value = check_setting(name, value)?;
    let changed =
        crate::versions::record_named(pool, name, value.as_deref(), actor, &reason, at).await?;
    Ok((changed, refresh(pool).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_are_the_old_constants() {
        let d = EvolveSettings::default();
        assert_eq!(d.forward_concurrency, 8);
        assert_eq!(d.forward_timeout_secs, 20);
        assert_eq!(d.load_wait_secs, 60);
        assert_eq!(d.break_glass_secs, 3_600);
        assert_eq!(d.usage_window_secs(), 30 * 86_400);
    }

    #[test]
    fn a_value_out_of_range_is_refused_naming_the_setting_and_command() {
        let e = check_setting(FORWARD_CONCURRENCY_SETTING, Some("0")).unwrap_err();
        let t = e.to_string();
        assert!(t.contains("evolve.forward_concurrency"), "{t}");
        assert!(t.contains("ordo versions set"), "{t}");
        assert_eq!(setting_name("load-wait-secs"), Some(LOAD_WAIT_SETTING));
        assert!(check_setting("evolve.nope", Some("1")).is_err());
    }
}
