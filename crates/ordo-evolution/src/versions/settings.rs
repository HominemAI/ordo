//! The version settings: their names, defaults and limits, how a value is
//! checked, where they are stored, and the served policy they set.

use ordo_exec::registry;
use ordo_exec::{sql_lit, Pool, PoolError};

use super::pin_lock::pin_lock_sql;
use super::revocations::ensure_revocations;
use super::*;

/// The setting naming the version a new tenant starts on (§7). Stored in
/// the control database ([`VersionSetting`], owner 2026-11-05).
pub const NEW_TENANT_SETTING: &str = "versions.new_tenant";
/// The environment variable that set it before 2026-11-05. Read once, to
/// adopt its value ([`Versions::adopt_env`]); ignored after.
pub const NEW_TENANT_ENV: &str = "ORDO_VERSIONS_NEW_TENANT";

/// The setting naming which versions this deployment serves (§1.6, D15).
pub const SERVED_SETTING: &str = "versions.served";
/// Its former environment variable, read only to adopt it.
pub const SERVED_ENV: &str = "ORDO_VERSIONS_SERVED";
/// The setting naming the oldest version a tenant may stay on (§1.6).
pub const MINIMUM_SETTING: &str = "versions.minimum";
/// Its former environment variable, read only to adopt it.
pub const MINIMUM_ENV: &str = "ORDO_VERSIONS_MINIMUM";

/// **The three version settings** (owner, 2026-11-05: *"that lives within
/// ordo and should likely not be an env because it is dependany on what is
/// applied"*). Each is about program versions, so each is stored in the
/// control database, `$version_settings`, with who set it, when and why.
/// They are set through the door (`std.deployment.setVersionSetting`), the
/// CLI (`ordo versions set`) and the console's Deploys screen. Every node
/// reads them where it needs them, and the pin stream's nudge tells a node
/// to read them again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionSetting {
    Served,
    Minimum,
    NewTenant,
    /// `versions.min_residency`: how long a loaded version stays loaded
    /// at the least, so a pin moved away and back does not compile it
    /// twice (`plan-versions.md` §1.4 step 5, §7).
    MinResidency,
    /// `versions.idle_evict_after`: a version beside the active one that
    /// served no request for this long is unloaded, and loaded again on the
    /// next signed-in request for one of its tenants (§1.5).
    IdleEvictAfter,
    /// `versions.restore_window`: how long the deployment owner keeps
    /// database backups and exit bundles. A version some tenant or the
    /// deployment was on within it is one a restore may still need, so it
    /// is not removed, and a field it declares is not pruned (§1.6, §2.7,
    /// increment 17). Unset, it is the deployment's backup retention, or 30
    /// days when Ordo does not know that (owner, 2026-11-25).
    RestoreWindow,
    /// `versions.max_loaded`: how many versions a node holds loaded at
    /// once, the active one included (§1.5). Owner, 2026-11-25: no number
    /// is hard coded.
    MaxLoaded,
    /// `versions.memory_budget`: the memory a node gives per-space views
    /// across every loaded version (§1.5).
    MemoryBudget,
    /// `versions.max_concurrent_loads`: versions a node compiles and gates
    /// at once.
    MaxConcurrentLoads,
    /// `versions.at_capacity`: what a load past `versions.max_loaded` does.
    /// `evict-idle` (the default, ruled 2026-11-25) pushes out the least
    /// recently used idle version; `refuse` refuses the load.
    AtCapacity,
    /// `versions.wake_wait`: how long a request for a tenant whose version
    /// was unloaded for idleness waits for it to load again.
    WakeWait,
}

/// `versions.max_loaded`.
pub const MAX_LOADED_SETTING: &str = "versions.max_loaded";
/// `versions.memory_budget`.
pub const MEMORY_BUDGET_SETTING: &str = "versions.memory_budget";
/// `versions.max_concurrent_loads`.
pub const MAX_CONCURRENT_LOADS_SETTING: &str = "versions.max_concurrent_loads";
/// `versions.at_capacity`.
pub const AT_CAPACITY_SETTING: &str = "versions.at_capacity";
/// `versions.wake_wait`.
pub const WAKE_WAIT_SETTING: &str = "versions.wake_wait";
/// Their defaults (§7): 8 versions, 512 MB, 1 load at once, 5 seconds.
pub const DEFAULT_MAX_LOADED: usize = 8;
pub const DEFAULT_MEMORY_BUDGET: u64 = 512 * 1024 * 1024;
pub const DEFAULT_MAX_CONCURRENT_LOADS: usize = 1;
pub const DEFAULT_WAKE_WAIT_SECS: u64 = 5;
/// The bounds a value is checked against: `max_loaded` 1 to 256, loads at
/// once 1 to 16, the budget at least one view (256 KB), the wake wait 0
/// to 5 minutes, so a request never holds its connection longer.
pub const MAX_MAX_LOADED: usize = 256;
pub const MAX_CONCURRENT_LOADS: usize = 16;
pub const MIN_MEMORY_BUDGET: u64 = 256 * 1024;
pub const MAX_WAKE_WAIT_SECS: u64 = 300;

/// What a load past `versions.max_loaded` does (`versions.at_capacity`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AtCapacity {
    /// Push out the least recently used idle version beside the active
    /// one; refuse only when none is idle (owner, 2026-11-25).
    #[default]
    EvictIdle,
    /// Refuse the load; the version's tenants stay closed on the node.
    Refuse,
}

impl AtCapacity {
    pub fn parse(v: &str) -> Option<AtCapacity> {
        match v.trim() {
            "evict-idle" | "evict_idle" => Some(AtCapacity::EvictIdle),
            "refuse" => Some(AtCapacity::Refuse),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            AtCapacity::EvictIdle => "evict-idle",
            AtCapacity::Refuse => "refuse",
        }
    }
}

/// `512MB`, `2GB`, `256KB` or a number of bytes.
pub fn parse_bytes(v: &str) -> Option<u64> {
    let t = v.trim().to_ascii_uppercase();
    let (n, unit) = match t.find(|c: char| !c.is_ascii_digit()) {
        Some(i) => (&t[..i], t[i..].trim()),
        None => (t.as_str(), ""),
    };
    let n: u64 = n.parse().ok()?;
    let mul = match unit {
        "" | "B" => 1,
        "KB" | "K" => 1024,
        "MB" | "M" => 1024 * 1024,
        "GB" | "G" => 1024 * 1024 * 1024,
        _ => return None,
    };
    n.checked_mul(mul)
}

/// **Check a value for a setting that names no version**, and answer it
/// as stored (trimmed). `None` when the value is not of the setting's
/// form; [`guard_form`] says what the form is.
pub fn check_guard(setting: VersionSetting, value: &str) -> Option<String> {
    let v = value.trim();
    let count = |hi: usize| match v.parse::<usize>() {
        Ok(n) if (1..=hi).contains(&n) => Some(n.to_string()),
        _ => None,
    };
    match setting {
        VersionSetting::MaxLoaded => count(MAX_MAX_LOADED),
        VersionSetting::MaxConcurrentLoads => count(MAX_CONCURRENT_LOADS),
        VersionSetting::MemoryBudget => parse_bytes(v)
            .filter(|b| *b >= MIN_MEMORY_BUDGET)
            .map(|_| v.to_string()),
        VersionSetting::AtCapacity => AtCapacity::parse(v).map(|a| a.as_str().to_string()),
        VersionSetting::WakeWait => guard_secs(setting, v)
            .flatten()
            .filter(|s| *s <= MAX_WAKE_WAIT_SECS)
            .map(|_| v.to_string()),
        VersionSetting::MinResidency
        | VersionSetting::IdleEvictAfter
        | VersionSetting::RestoreWindow => guard_secs(setting, v).map(|_| v.to_string()),
        VersionSetting::Served | VersionSetting::Minimum | VersionSetting::NewTenant => None,
    }
}

/// What a value of `setting` looks like, for its refusal.
pub fn guard_form(setting: &str) -> String {
    match VersionSetting::from_name(setting) {
        Some(VersionSetting::MaxLoaded) => {
            format!("a whole number of versions from 1 to {MAX_MAX_LOADED}")
        }
        Some(VersionSetting::MaxConcurrentLoads) => {
            format!("a whole number of loads from 1 to {MAX_CONCURRENT_LOADS}")
        }
        Some(VersionSetting::MemoryBudget) => {
            "a size like `512MB` or `2GB`, at least `256KB`".to_string()
        }
        Some(VersionSetting::AtCapacity) => "`evict-idle` or `refuse`".to_string(),
        Some(VersionSetting::WakeWait) => format!(
            "a duration like `5s` or `1m`, or `0`, at most {} minutes",
            MAX_WAKE_WAIT_SECS / 60
        ),
        Some(VersionSetting::IdleEvictAfter) => {
            "a duration like `10m`, `30s` or `2h`, or `0`, or `off`".to_string()
        }
        _ => "a duration like `10m`, `30s` or `2h`, or `0`".to_string(),
    }
}

/// `versions.min_residency`.
pub const MIN_RESIDENCY_SETTING: &str = "versions.min_residency";
/// `versions.idle_evict_after`.
pub const IDLE_EVICT_SETTING: &str = "versions.idle_evict_after";
/// `versions.restore_window`.
pub const RESTORE_WINDOW_SETTING: &str = "versions.restore_window";
/// Their defaults, in seconds: 10 minutes and 30 minutes (§7).
pub const DEFAULT_MIN_RESIDENCY_SECS: u64 = 600;
pub const DEFAULT_IDLE_EVICT_SECS: u64 = 1_800;
/// `versions.restore_window` when unset and the deployment's backup
/// retention is not known: 30 days (owner, 2026-11-25).
pub const DEFAULT_RESTORE_WINDOW_SECS: u64 = 30 * 86_400;

/// A load guard's value: a duration like `10m`, `30s` or `2h`, `0`, or
/// for `versions.idle_evict_after` also `off`. `None` when it is none of
/// these.
pub fn guard_secs(setting: VersionSetting, value: &str) -> Option<Option<u64>> {
    let v = value.trim();
    if v == "off" && setting == VersionSetting::IdleEvictAfter {
        return Some(None);
    }
    if v == "0" {
        return Some(Some(0));
    }
    ordo_exec::clock::duration_secs(v).map(Some)
}

impl VersionSetting {
    pub const ALL: [VersionSetting; 11] = [
        VersionSetting::Served,
        VersionSetting::Minimum,
        VersionSetting::NewTenant,
        VersionSetting::MinResidency,
        VersionSetting::IdleEvictAfter,
        VersionSetting::RestoreWindow,
        VersionSetting::MaxLoaded,
        VersionSetting::MemoryBudget,
        VersionSetting::MaxConcurrentLoads,
        VersionSetting::AtCapacity,
        VersionSetting::WakeWait,
    ];

    /// Names no version: the load guards, the residency limits and the
    /// restore window. Each is checked alone ([`check_guard`]).
    pub fn is_guard(self) -> bool {
        !matches!(
            self,
            VersionSetting::Served | VersionSetting::Minimum | VersionSetting::NewTenant
        )
    }

    /// `versions.served`, `versions.minimum`, `versions.new_tenant`.
    pub fn name(self) -> &'static str {
        match self {
            VersionSetting::Served => SERVED_SETTING,
            VersionSetting::Minimum => MINIMUM_SETTING,
            VersionSetting::NewTenant => NEW_TENANT_SETTING,
            VersionSetting::MinResidency => MIN_RESIDENCY_SETTING,
            VersionSetting::IdleEvictAfter => IDLE_EVICT_SETTING,
            VersionSetting::RestoreWindow => RESTORE_WINDOW_SETTING,
            VersionSetting::MaxLoaded => MAX_LOADED_SETTING,
            VersionSetting::MemoryBudget => MEMORY_BUDGET_SETTING,
            VersionSetting::MaxConcurrentLoads => MAX_CONCURRENT_LOADS_SETTING,
            VersionSetting::AtCapacity => AT_CAPACITY_SETTING,
            VersionSetting::WakeWait => WAKE_WAIT_SETTING,
        }
    }

    /// The environment variable it was read from before it was stored
    /// (2026-11-05 for the first three, 2026-11-25 for the node limits).
    /// Empty for one that never was.
    pub fn env(self) -> &'static str {
        match self {
            VersionSetting::Served => SERVED_ENV,
            VersionSetting::Minimum => MINIMUM_ENV,
            VersionSetting::NewTenant => NEW_TENANT_ENV,
            VersionSetting::MaxLoaded => "ORDO_VERSIONS_MAX_LOADED",
            VersionSetting::MemoryBudget => "ORDO_VERSIONS_MEMORY_BUDGET",
            VersionSetting::MaxConcurrentLoads => "ORDO_VERSIONS_MAX_CONCURRENT_LOADS",
            // Never an environment variable: stored in Ordo from the start.
            VersionSetting::MinResidency
            | VersionSetting::IdleEvictAfter
            | VersionSetting::RestoreWindow
            | VersionSetting::AtCapacity
            | VersionSetting::WakeWait => "",
        }
    }

    /// The command that sets it.
    pub fn command(self) -> &'static str {
        match self {
            VersionSetting::Served => "ordo versions set served",
            VersionSetting::Minimum => "ordo versions set minimum",
            VersionSetting::NewTenant => "ordo versions set new-tenant",
            VersionSetting::MinResidency => "ordo versions set min-residency",
            VersionSetting::IdleEvictAfter => "ordo versions set idle-evict-after",
            VersionSetting::RestoreWindow => "ordo versions set restore-window",
            VersionSetting::MaxLoaded => "ordo versions set max-loaded",
            VersionSetting::MemoryBudget => "ordo versions set memory-budget",
            VersionSetting::MaxConcurrentLoads => "ordo versions set max-concurrent-loads",
            VersionSetting::AtCapacity => "ordo versions set at-capacity",
            VersionSetting::WakeWait => "ordo versions set wake-wait",
        }
    }

    /// What it means when it is not set.
    pub fn unset_reads(self) -> &'static str {
        match self {
            VersionSetting::Served => "in-use",
            VersionSetting::Minimum => "none",
            VersionSetting::NewTenant => "the active version",
            VersionSetting::MinResidency => "10m",
            VersionSetting::IdleEvictAfter => "30m",
            VersionSetting::RestoreWindow => "30d, or your backup retention when known",
            VersionSetting::MaxLoaded => "8",
            VersionSetting::MemoryBudget => "512MB",
            VersionSetting::MaxConcurrentLoads => "1",
            VersionSetting::AtCapacity => "evict-idle",
            VersionSetting::WakeWait => "5s",
        }
    }

    /// From its name (`versions.served`), its short name (`served`), or
    /// `new-tenant` / `new_tenant`.
    pub fn parse(text: &str) -> Option<VersionSetting> {
        let t = text.trim();
        let t = t.strip_prefix("versions.").unwrap_or(t);
        match t {
            "served" => Some(VersionSetting::Served),
            "minimum" => Some(VersionSetting::Minimum),
            "new_tenant" | "new-tenant" | "newTenant" => Some(VersionSetting::NewTenant),
            "min_residency" | "min-residency" | "minResidency" => {
                Some(VersionSetting::MinResidency)
            }
            "idle_evict_after" | "idle-evict-after" | "idleEvictAfter" => {
                Some(VersionSetting::IdleEvictAfter)
            }
            "restore_window" | "restore-window" | "restoreWindow" => {
                Some(VersionSetting::RestoreWindow)
            }
            "max_loaded" | "max-loaded" | "maxLoaded" => Some(VersionSetting::MaxLoaded),
            "memory_budget" | "memory-budget" | "memoryBudget" => {
                Some(VersionSetting::MemoryBudget)
            }
            "max_concurrent_loads" | "max-concurrent-loads" | "maxConcurrentLoads" => {
                Some(VersionSetting::MaxConcurrentLoads)
            }
            "at_capacity" | "at-capacity" | "atCapacity" => Some(VersionSetting::AtCapacity),
            "wake_wait" | "wake-wait" | "wakeWait" => Some(VersionSetting::WakeWait),
            _ => None,
        }
    }

    fn from_name(name: &str) -> Option<VersionSetting> {
        VersionSetting::ALL.into_iter().find(|s| s.name() == name)
    }
}

/// The command a refusal names for `setting`.
pub(super) fn command_of(setting: &str) -> &'static str {
    VersionSetting::from_name(setting)
        .unwrap_or(VersionSetting::NewTenant)
        .command()
}

/// The three settings as stored. `Default` is every one unset.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VersionSettings {
    pub policy: ServedPolicy,
    pub new_tenant: Option<String>,
    /// `versions.min_residency` as stored, `None` for the default.
    pub min_residency: Option<String>,
    /// `versions.idle_evict_after` as stored, `None` for the default.
    pub idle_evict_after: Option<String>,
    /// `versions.restore_window` as stored, `None` when unset.
    pub restore_window: Option<String>,
    /// `versions.max_loaded`, `versions.memory_budget`,
    /// `versions.max_concurrent_loads`, `versions.at_capacity` and
    /// `versions.wake_wait` as stored, `None` for the default.
    pub max_loaded: Option<String>,
    pub memory_budget: Option<String>,
    pub max_concurrent_loads: Option<String>,
    pub at_capacity: Option<String>,
    pub wake_wait: Option<String>,
}

impl VersionSettings {
    /// The value of one, as it is stored: `None` when unset.
    pub fn value(&self, s: VersionSetting) -> Option<String> {
        match s {
            VersionSetting::Served => self.policy.served.as_ref().map(|l| l.join(",")),
            VersionSetting::Minimum => self.policy.minimum.clone(),
            VersionSetting::NewTenant => self.new_tenant.clone(),
            VersionSetting::MinResidency => self.min_residency.clone(),
            VersionSetting::IdleEvictAfter => self.idle_evict_after.clone(),
            VersionSetting::RestoreWindow => self.restore_window.clone(),
            VersionSetting::MaxLoaded => self.max_loaded.clone(),
            VersionSetting::MemoryBudget => self.memory_budget.clone(),
            VersionSetting::MaxConcurrentLoads => self.max_concurrent_loads.clone(),
            VersionSetting::AtCapacity => self.at_capacity.clone(),
            VersionSetting::WakeWait => self.wake_wait.clone(),
        }
    }

    /// The stored value of `s` checked again, `None` when unset or when it
    /// would be refused now (written by hand): the default then holds.
    fn checked(&self, s: VersionSetting) -> Option<String> {
        self.value(s).and_then(|v| check_guard(s, &v))
    }

    /// `versions.max_loaded`: the stored value or 8.
    pub fn max_loaded(&self) -> usize {
        self.checked(VersionSetting::MaxLoaded)
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_MAX_LOADED)
    }

    /// `versions.memory_budget` in bytes: the stored value or 512 MB.
    pub fn memory_budget(&self) -> u64 {
        self.checked(VersionSetting::MemoryBudget)
            .and_then(|v| parse_bytes(&v))
            .unwrap_or(DEFAULT_MEMORY_BUDGET)
    }

    /// `versions.max_concurrent_loads`: the stored value or 1.
    pub fn max_concurrent_loads(&self) -> usize {
        self.checked(VersionSetting::MaxConcurrentLoads)
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_MAX_CONCURRENT_LOADS)
    }

    /// `versions.at_capacity`: the stored value or `evict-idle`.
    pub fn at_capacity(&self) -> AtCapacity {
        self.checked(VersionSetting::AtCapacity)
            .and_then(|v| AtCapacity::parse(&v))
            .unwrap_or_default()
    }

    /// `versions.wake_wait` in seconds: the stored value or 5.
    pub fn wake_wait_secs(&self) -> u64 {
        self.checked(VersionSetting::WakeWait)
            .and_then(|v| guard_secs(VersionSetting::WakeWait, &v).flatten())
            .unwrap_or(DEFAULT_WAKE_WAIT_SECS)
    }

    /// `versions.restore_window` in seconds, as set. `None` when unset.
    pub fn restore_window_set_secs(&self) -> Option<u64> {
        self.restore_window
            .as_deref()
            .and_then(|v| guard_secs(VersionSetting::RestoreWindow, v))
            .flatten()
    }

    /// `versions.restore_window` in seconds: the stored value, or when
    /// unset the deployment's backup retention (`backup_retention`, which
    /// Ordo does not learn from any setting today), or 30 days.
    pub fn restore_window_secs(&self, backup_retention: Option<u64>) -> u64 {
        self.restore_window_set_secs()
            .or(backup_retention)
            .unwrap_or(DEFAULT_RESTORE_WINDOW_SECS)
    }

    /// `versions.min_residency` in seconds: the stored value, or the
    /// default when unset or unreadable.
    pub fn min_residency_secs(&self) -> u64 {
        self.min_residency
            .as_deref()
            .and_then(|v| guard_secs(VersionSetting::MinResidency, v))
            .flatten()
            .unwrap_or(DEFAULT_MIN_RESIDENCY_SECS)
    }

    /// `versions.idle_evict_after` in seconds, `None` when it is `off`.
    pub fn idle_evict_secs(&self) -> Option<u64> {
        match self.idle_evict_after.as_deref() {
            None => Some(DEFAULT_IDLE_EVICT_SECS),
            Some(v) => guard_secs(VersionSetting::IdleEvictAfter, v)
                .unwrap_or(Some(DEFAULT_IDLE_EVICT_SECS)),
        }
    }

    /// The census line.
    pub fn describe(&self) -> String {
        format!(
            "{}   new tenants: {}",
            self.policy.describe(),
            self.new_tenant.as_deref().unwrap_or("the active version")
        )
    }

    fn with(&self, s: VersionSetting, value: Option<String>) -> VersionSettings {
        let mut out = self.clone();
        match s {
            VersionSetting::Served => {
                out.policy.served = value.map(|v| {
                    v.split(',')
                        .map(str::trim)
                        .filter(|x| !x.is_empty())
                        .map(str::to_string)
                        .collect()
                })
            }
            VersionSetting::Minimum => out.policy.minimum = value,
            VersionSetting::NewTenant => out.new_tenant = value,
            VersionSetting::MinResidency => out.min_residency = value,
            VersionSetting::IdleEvictAfter => out.idle_evict_after = value,
            VersionSetting::RestoreWindow => out.restore_window = value,
            VersionSetting::MaxLoaded => out.max_loaded = value,
            VersionSetting::MemoryBudget => out.memory_budget = value,
            VersionSetting::MaxConcurrentLoads => out.max_concurrent_loads = value,
            VersionSetting::AtCapacity => out.at_capacity = value,
            VersionSetting::WakeWait => out.wake_wait = value,
        }
        out
    }
}

/// One change to a version setting, as `$version_settings` holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingChange {
    pub seq: i64,
    pub setting: String,
    /// `None`: cleared, back to the default.
    pub value: Option<String>,
    pub actor: String,
    pub reason: String,
    pub at: u64,
}

/// What a setting change did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingSet {
    /// Recorded; the settings now.
    Changed(VersionSettings),
    /// The setting already held that value; nothing was written.
    Unchanged(VersionSettings),
}

impl SettingSet {
    pub fn settings(&self) -> &VersionSettings {
        match self {
            SettingSet::Changed(s) | SettingSet::Unchanged(s) => s,
        }
    }
}

/// The most history rows one read answers.
pub const MAX_SETTING_HISTORY: usize = 200;

/// **Which versions stay served** (`plan-versions.md` §1.6; ruled
/// 2026-10-01 and 2026-11-02, D15: the app developer decides).
///
/// - `served`: `None` is `in-use`, every version some tenant is pinned to.
///   A list names the only versions a tenant may be pinned to beside the
///   active one.
/// - `minimum`: tenants on a version stored before it move in their
///   maintenance window, as off a revoked version, and nothing is pinned
///   below it.
///
/// A change that would strand a tenant is refused when it is made, naming
/// the setting and the value to add ([`Versions::check_policy`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServedPolicy {
    pub served: Option<Vec<String>>,
    pub minimum: Option<String>,
}

impl ServedPolicy {
    /// From the two settings' text. Empty is unset.
    pub fn parse(served: Option<&str>, minimum: Option<&str>) -> ServedPolicy {
        let served = served.map(str::trim).filter(|s| !s.is_empty());
        ServedPolicy {
            served: match served {
                None | Some("in-use") => None,
                Some(list) => Some(
                    list.split(',')
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_string)
                        .collect(),
                ),
            },
            minimum: minimum
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .map(str::to_string),
        }
    }

    /// The census line.
    pub fn describe(&self) -> String {
        format!(
            "served: {}   minimum: {}",
            self.served
                .as_ref()
                .map(|l| l.join(","))
                .unwrap_or_else(|| "in-use".into()),
            self.minimum.as_deref().unwrap_or("none")
        )
    }
}

/// `$version_settings`, beside `$revocations`: every change to the three
/// version settings ([`VersionSetting`]), append-only, with who, why and
/// when. A setting's value is its newest row's; `value` NULL is unset.
pub(crate) const SETTINGS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$version_settings\" ( \
  \"seq\" bigserial PRIMARY KEY, \
  \"setting\" text NOT NULL, \
  \"value\" text NULL, \
  \"actor\" text NOT NULL, \
  \"reason\" text NOT NULL, \
  \"at\" bigint NOT NULL \
); \
CREATE INDEX IF NOT EXISTS \"$version_settings_setting\" \
  ON \"$version_settings\" (\"setting\", \"seq\")";

/// **One named setting's stored value** in `$version_settings`, for the
/// settings stored beside the version settings by other modules (the
/// window caps, `soak.length`). `None` when unset, cleared, or the table
/// is not there yet.
pub(crate) async fn stored_named(pool: &Pool, name: &str) -> Result<Option<String>, PoolError> {
    match pool
        .rows(&format!(
            "SELECT \"value\" FROM \"$version_settings\" WHERE \"setting\" = {} \
             ORDER BY \"seq\" DESC LIMIT 1",
            sql_lit(name)
        ))
        .await
    {
        Ok(rows) => Ok(rows.first().and_then(|r| r.first().cloned().flatten())),
        Err(e) if e.is_missing_table() => Ok(None),
        Err(e) => Err(e),
    }
}

/// **Write one named setting's row**, checked by the caller, under the pin
/// lock with the pin stream's nudge, with who and why. `false` when it
/// already held that value (or clearing what was never set): nothing is
/// written.
pub(crate) async fn record_named(
    pool: &Pool,
    name: &str,
    value: Option<&str>,
    actor: &str,
    reason: &str,
    at: u64,
) -> Result<bool, PoolError> {
    if pool.rows(SETTINGS_DDL).await.is_err() {
        pool.rows(SETTINGS_DDL).await?;
    }
    let tx = pool.begin().await?;
    tx.rows(&pin_lock_sql()).await?;
    let now = tx
        .rows(&format!(
            "SELECT \"value\" FROM \"$version_settings\" WHERE \"setting\" = {} \
             ORDER BY \"seq\" DESC LIMIT 1",
            sql_lit(name)
        ))
        .await?;
    let current = now.first().and_then(|r| r.first().cloned().flatten());
    if current.as_deref() == value {
        tx.rollback().await?;
        return Ok(false);
    }
    tx.rows(&format!(
        "INSERT INTO \"$version_settings\" (\"setting\", \"value\", \"actor\", \"reason\", \"at\") \
         VALUES ({}, {}, {}, {}, {at})",
        sql_lit(name),
        value.map(sql_lit).unwrap_or_else(|| "NULL".into()),
        sql_lit(actor),
        sql_lit(reason),
    ))
    .await?;
    tx.notify(PINS_CHANNEL, "").await?;
    tx.commit().await?;
    Ok(true)
}

/// The newest row of each setting.
const SETTINGS_NOW_SQL: &str = "SELECT DISTINCT ON (\"setting\") \"setting\", \"value\" \
     FROM \"$version_settings\" ORDER BY \"setting\", \"seq\" DESC";

fn settings_of(rows: &[Vec<Option<String>>]) -> VersionSettings {
    let mut out = VersionSettings::default();
    for r in rows {
        let Some(s) = r
            .first()
            .cloned()
            .flatten()
            .and_then(|n| VersionSetting::from_name(&n))
        else {
            continue;
        };
        let value = r.get(1).cloned().flatten().filter(|v| !v.is_empty());
        out = out.with(s, value);
    }
    out
}

/// The settings, read inside `tx`. The table exists: every transaction that
/// reads it ran [`ensure_revocations`] first.
pub(super) async fn settings_in(tx: &ordo_exec::TxConn) -> Result<VersionSettings, PoolError> {
    Ok(settings_of(&tx.rows(SETTINGS_NOW_SQL).await?))
}

/// `versions.new_tenant` as the environment sets it. Empty is unset.
pub fn new_tenant_from_env() -> Option<String> {
    std::env::var(NEW_TENANT_ENV)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn change_row(r: &[Option<String>]) -> Option<SettingChange> {
    Some(SettingChange {
        seq: r.first()?.clone()?.parse().ok()?,
        setting: r.get(1)?.clone()?,
        value: r.get(2).cloned().flatten(),
        actor: r.get(3)?.clone()?,
        reason: r.get(4)?.clone()?,
        at: r.get(5)?.clone()?.parse().ok()?,
    })
}

// ── the version settings (owner, 2026-11-05) ───────────────────────────

impl<'a> Versions<'a> {
    /// The served policy in force, read inside `tx` after its pin lock: the
    /// caller's, or the stored one. A setting change writes under the same
    /// lock, so a pin never decides on settings a change just replaced.
    pub(super) async fn policy_in(
        &self,
        tx: &ordo_exec::TxConn,
    ) -> Result<ServedPolicy, VersionRefusal> {
        match self.policy {
            Some(p) => Ok(p.clone()),
            None => Ok(settings_in(tx).await?.policy),
        }
    }

    /// The served policy in force: the caller's, or the stored one.
    async fn policy_now(&self) -> Result<ServedPolicy, VersionRefusal> {
        match self.policy {
            Some(p) => Ok(p.clone()),
            None => Ok(self.settings().await?.policy),
        }
    }

    /// **May a tenant be pinned to `version`** under `versions.served` and
    /// `versions.minimum`? The active version is always served.
    pub async fn check_served(&self, version: &str) -> Result<(), VersionRefusal> {
        let p = &self.policy_now().await?;
        if p.served.is_none() && p.minimum.is_none() {
            return Ok(());
        }
        if let Some(list) = &p.served {
            let active = registry::active_version(self.pool).await?;
            if active.as_deref() != Some(version) && !list.iter().any(|v| v == version) {
                return Err(VersionRefusal::NotServed {
                    named: self.named(version).await?,
                    version: version.to_string(),
                    list: list.clone(),
                });
            }
        }
        if let Some(min) = &p.minimum {
            let ords = registry::ordinals(self.pool).await?;
            if let (Some(v), Some(m)) = (ords.get(version), ords.get(min)) {
                if v < m {
                    return Err(VersionRefusal::BelowMinimum {
                        named: self.named(version).await?,
                        minimum: self.named(min).await?,
                    });
                }
            }
        }
        Ok(())
    }

    /// Refuse `version` when it is below `versions.minimum`.
    async fn refuse_below_minimum(&self, version: &str) -> Result<(), VersionRefusal> {
        let policy = self.policy_now().await?;
        if self
            .with_policy(&policy)
            .below_minimum()
            .await?
            .iter()
            .any(|v| v == version)
        {
            return Err(VersionRefusal::BelowMinimum {
                named: self.named(version).await?,
                minimum: self
                    .named(policy.minimum.as_deref().unwrap_or_default())
                    .await?,
            });
        }
        Ok(())
    }

    /// [`Versions::refuse_below_minimum`] on the policy read inside `tx`,
    /// after its pin lock: every route to "active" and every rollout pin
    /// calls this, so none decides on a minimum a change just replaced.
    pub(super) async fn refuse_below_minimum_in(
        &self,
        tx: &ordo_exec::TxConn,
        version: &str,
    ) -> Result<(), VersionRefusal> {
        let policy = self.policy_in(tx).await?;
        self.with_policy(&policy)
            .refuse_below_minimum(version)
            .await
    }

    /// The stored versions below `versions.minimum`. Empty with none.
    pub async fn below_minimum(&self) -> Result<Vec<String>, VersionRefusal> {
        let p = self.policy_now().await?;
        let Some(min) = &p.minimum else {
            return Ok(vec![]);
        };
        let ords = registry::ordinals(self.pool).await?;
        let Some(m) = ords.get(min) else {
            return Ok(vec![]);
        };
        Ok(ords
            .iter()
            .filter(|(_, n)| *n < m)
            .map(|(v, _)| v.clone())
            .collect())
    }

    /// **Check `versions.served` and `versions.minimum`** before a change
    /// to either is stored, and answer them resolved: each `#n` named as
    /// its version. Boot runs it on the stored ones and only logs. Refused: a
    /// version not stored (naming the setting and the versions stored), and
    /// a served list that leaves out a version tenants are pinned to
    /// (naming the value to add). A deployment with nothing applied passes.
    pub async fn check_policy(&self, p: &ServedPolicy) -> Result<ServedPolicy, VersionRefusal> {
        if p.served.is_none() && p.minimum.is_none() {
            return Ok(p.clone());
        }
        let stored = match registry::stored(self.pool).await {
            Ok(s) => s.into_iter().map(|(v, _, _)| v).collect::<Vec<_>>(),
            Err(e) if e.is_missing_table() => return Ok(p.clone()),
            Err(e) => return Err(e.into()),
        };
        let resolve = |name: &str, setting: &'static str| {
            let name = name.to_string();
            let stored = stored.clone();
            async move {
                match self.resolve(&name).await {
                    Ok(v) => Ok(v),
                    Err(VersionRefusal::NotStored { .. })
                    | Err(VersionRefusal::UnknownVersion(_)) => Err(VersionRefusal::Setting {
                        setting,
                        value: name,
                        stored,
                        hint: "or `--clear` it",
                    }),
                    Err(e) => Err(e),
                }
            }
        };
        let mut out = ServedPolicy::default();
        if let Some(list) = &p.served {
            let mut resolved = Vec::new();
            for name in list {
                resolved.push(resolve(name, SERVED_SETTING).await?);
            }
            let active = registry::active_version(self.pool).await?;
            for (version, tenants) in self.tenants_per_version().await? {
                if active.as_deref() != Some(version.as_str()) && !resolved.contains(&version) {
                    return Err(VersionRefusal::Stranded {
                        version,
                        tenants,
                        list: resolved,
                    });
                }
            }
            out.served = Some(resolved);
        }
        if let Some(min) = &p.minimum {
            let minimum = resolve(min, MINIMUM_SETTING).await?;
            // A minimum above the active version puts every tenant on the
            // active version below it, and every move to it is refused.
            if let Some(active) = registry::active_version(self.pool).await? {
                let ords = registry::ordinals(self.pool).await?;
                if let (Some(m), Some(a)) = (ords.get(&minimum), ords.get(&active)) {
                    if m > a {
                        return Err(VersionRefusal::MinimumAboveActive { minimum, active });
                    }
                }
            }
            out.minimum = Some(minimum);
        }
        Ok(out)
    }

    /// **The three version settings as stored.** A database with no table
    /// yet answers each unset.
    pub async fn settings(&self) -> Result<VersionSettings, VersionRefusal> {
        match self.pool.rows(SETTINGS_NOW_SQL).await {
            Ok(rows) => Ok(settings_of(&rows)),
            Err(e) if e.is_missing_table() => Ok(VersionSettings::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// Every change to them, newest first, at most `limit`
    /// ([`MAX_SETTING_HISTORY`]).
    pub async fn setting_history(
        &self,
        limit: usize,
    ) -> Result<Vec<SettingChange>, VersionRefusal> {
        let sql = format!(
            "SELECT \"seq\", \"setting\", \"value\", \"actor\", \"reason\", \"at\" \
             FROM \"$version_settings\" ORDER BY \"seq\" DESC LIMIT {}",
            limit.clamp(1, MAX_SETTING_HISTORY)
        );
        match self.pool.rows(&sql).await {
            Ok(rows) => Ok(rows.iter().filter_map(|r| change_row(r)).collect()),
            Err(e) if e.is_missing_table() => Ok(vec![]),
            Err(e) => Err(e.into()),
        }
    }

    /// **Check a value for one setting** against the others as stored, and
    /// answer it resolved: `#n` named as its version, `None` for unset
    /// (`in-use` for served, `none` for minimum, empty for any). The checks
    /// that ran at boot before 2026-11-05:
    ///
    /// - each version named is stored ([`VersionRefusal::Setting`]);
    /// - `versions.served` strands no tenant ([`VersionRefusal::Stranded`]);
    /// - `versions.minimum` is not above the active version
    ///   ([`VersionRefusal::MinimumAboveActive`]);
    /// - `versions.new_tenant` is not revoked, and the served policy serves
    ///   it.
    ///
    /// Each refusal names the setting and the value.
    pub async fn check_setting(
        &self,
        setting: VersionSetting,
        value: Option<&str>,
    ) -> Result<(Option<String>, VersionSettings), VersionRefusal> {
        let value = value.map(str::trim).filter(|v| !v.is_empty());
        // A load guard is a duration, checked alone: it names no version.
        if setting.is_guard() {
            let now = self.settings().await?;
            let value = match value {
                Some(v) => match check_guard(setting, v) {
                    Some(v) => Some(v),
                    None => {
                        return Err(VersionRefusal::Guard {
                            setting: setting.name(),
                            value: v.chars().take(40).collect(),
                        })
                    }
                },
                None => None,
            };
            let resolved = now.with(setting, value);
            return Ok((resolved.value(setting), resolved));
        }
        let value = match (setting, value) {
            (VersionSetting::Served, Some("in-use")) | (VersionSetting::Minimum, Some("none")) => {
                None
            }
            (_, v) => v.map(str::to_string),
        };
        let now = self.settings().await?;
        let candidate = now.with(setting, value);
        let stored_only = Versions {
            policy: None,
            new_tenant: None,
            ..*self
        };
        let policy = match setting {
            // The policy is checked whole, so a change to either half
            // never leaves the pair stranding a tenant.
            VersionSetting::Served | VersionSetting::Minimum => {
                stored_only.check_policy(&candidate.policy).await?
            }
            _ => candidate.policy.clone(),
        };
        let mut resolved = VersionSettings {
            policy,
            new_tenant: None,
            ..candidate.clone()
        };
        if let Some(named) = &candidate.new_tenant {
            let version = match self.resolve(named).await {
                Ok(v) => v,
                Err(VersionRefusal::NotStored { .. }) | Err(VersionRefusal::UnknownVersion(_)) => {
                    return Err(VersionRefusal::Setting {
                        setting: NEW_TENANT_SETTING,
                        value: named.clone(),
                        stored: self.unrevoked().await?,
                        hint: "or `--clear` it to start new tenants on the active version",
                    })
                }
                Err(e) => return Err(e),
            };
            stored_only
                .with_policy(&resolved.policy)
                .with_new_tenant(Some(&version))
                .check_new_tenant()
                .await?;
            resolved.new_tenant = Some(version);
        }
        Ok((resolved.value(setting), resolved))
    }

    /// **Change one version setting**, or clear it with `None`, with who
    /// and why. Checked first ([`Versions::check_setting`]), then written
    /// under the pin lock with the pin stream's nudge, so every node reads
    /// it again at once (`crate::pin_stream`) and at the latest on its
    /// reconcile tick. A value the setting already holds writes nothing.
    pub async fn set_setting(
        &self,
        setting: VersionSetting,
        value: Option<&str>,
        actor: &str,
        reason: &str,
        at: u64,
    ) -> Result<SettingSet, VersionRefusal> {
        let reason = check_reason(reason)?;
        self.ensure().await?;
        let (value, _) = self.check_setting(setting, value).await?;
        self.record_setting(setting, value, actor, &reason, at, false)
            .await
            .map(|s| s.expect("an unconditional write answers"))
    }

    /// Write one setting's row. `only_if_never_set`: write nothing, and
    /// answer `None`, when the setting has any row at all.
    async fn record_setting(
        &self,
        setting: VersionSetting,
        value: Option<String>,
        actor: &str,
        reason: &str,
        at: u64,
        only_if_never_set: bool,
    ) -> Result<Option<SettingSet>, VersionRefusal> {
        ensure_revocations(self.pool).await?;
        let tx = self.pool.begin().await?;
        tx.rows(&pin_lock_sql()).await?;
        if only_if_never_set {
            let any = tx
                .rows(&format!(
                    "SELECT 1 FROM \"$version_settings\" WHERE \"setting\" = {} LIMIT 1",
                    sql_lit(setting.name())
                ))
                .await?;
            if !any.is_empty() {
                tx.rollback().await?;
                return Ok(None);
            }
        }
        let now = settings_in(&tx).await?;
        if now.value(setting) == value {
            tx.rollback().await?;
            return Ok(Some(SettingSet::Unchanged(now)));
        }
        tx.rows(&format!(
            "INSERT INTO \"$version_settings\" (\"setting\", \"value\", \"actor\", \"reason\", \"at\") \
             VALUES ({}, {}, {}, {}, {at})",
            sql_lit(setting.name()),
            value.as_deref().map(sql_lit).unwrap_or_else(|| "NULL".into()),
            sql_lit(actor),
            sql_lit(reason),
        ))
        .await?;
        tx.notify(PINS_CHANNEL, "").await?;
        tx.commit().await?;
        Ok(Some(SettingSet::Changed(now.with(setting, value))))
    }

    /// **Adopt a version setting still set in the environment**, once
    /// (owner, 2026-11-05). For each of the three:
    ///
    /// - not in the environment: nothing;
    /// - set, and the setting was never stored: stored as [`SYSTEM_ACTOR`]
    ///   with the checks a change has, and a line says the variable is now
    ///   ignored and can be removed;
    /// - set, and the setting is stored: a line, on every boot, that it is
    ///   ignored.
    ///
    /// A value the checks refuse is not stored, and its line says why. It
    /// never refuses: an upgrade never stops a running deployment (owner,
    /// 2026-11-02). The lines, for the node's log.
    pub async fn adopt_env(&self, at: u64) -> Vec<String> {
        self.adopt_from(|var| std::env::var(var).ok(), at).await
    }

    /// [`Versions::adopt_env`], reading the environment through `read`.
    pub async fn adopt_from(&self, read: impl Fn(&str) -> Option<String>, at: u64) -> Vec<String> {
        let mut out = Vec::new();
        if let Err(e) = self.ensure().await {
            out.push(format!(
                "versions: the version settings were not read, so no environment value was \
                 adopted ({e})"
            ));
            return out;
        }
        for s in VersionSetting::ALL {
            if s.env().is_empty() {
                continue;
            }
            // Empty was unset before 2026-11-05 too.
            let Some(raw) = read(s.env())
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
            else {
                continue;
            };
            let checked = self.check_setting(s, Some(raw.as_str())).await;
            let written = match checked {
                Ok((value, _)) => {
                    self.record_setting(
                        s,
                        value,
                        SYSTEM_ACTOR,
                        &format!("adopted from {} at boot", s.env()),
                        at,
                        true,
                    )
                    .await
                }
                Err(e) => {
                    // Refused, unless something is stored already: then
                    // the variable is only ignored.
                    match self.record_setting_exists(s).await {
                        Ok(true) => Ok(None),
                        Ok(false) => {
                            out.push(format!(
                                "versions: {} is `{raw}` and was not stored, so it is ignored: \
                                 {e}. Set {} with `{} <value> --reason \"...\"`, then remove {}",
                                s.env(),
                                s.name(),
                                s.command(),
                                s.env()
                            ));
                            continue;
                        }
                        Err(e) => Err(e),
                    }
                }
            };
            match written {
                Ok(Some(SettingSet::Changed(_))) => out.push(format!(
                    "versions: {} was set from {} (`{raw}`) and is now stored in Ordo. {} is \
                     ignored from now on and can be removed; `{} <value> --reason \"...\"` changes the setting",
                    s.name(),
                    s.env(),
                    s.env(),
                    s.command()
                )),
                Ok(Some(SettingSet::Unchanged(_))) | Ok(None) => {
                    let stored = self
                        .settings()
                        .await
                        .ok()
                        .and_then(|now| now.value(s))
                        .unwrap_or_else(|| s.unset_reads().to_string());
                    out.push(format!(
                        "versions: {} is set and ignored: {} is stored in Ordo as `{stored}`. \
                         Remove the variable; `{} <value> --reason \"...\"` changes the setting",
                        s.env(),
                        s.name(),
                        s.command()
                    ));
                }
                Err(e) => out.push(format!(
                    "versions: {} was not adopted ({e}); the next boot tries again",
                    s.env()
                )),
            }
        }
        out
    }

    /// Has `setting` ever been stored, cleared included?
    async fn record_setting_exists(&self, setting: VersionSetting) -> Result<bool, VersionRefusal> {
        match self
            .pool
            .rows(&format!(
                "SELECT 1 FROM \"$version_settings\" WHERE \"setting\" = {} LIMIT 1",
                sql_lit(setting.name())
            ))
            .await
        {
            Ok(rows) => Ok(!rows.is_empty()),
            Err(e) if e.is_missing_table() => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// **The stored settings, checked at boot.** One line per problem, for
    /// the log; nothing is refused, because an upgrade never stops a
    /// running deployment (owner, 2026-11-02). A problem here also refuses
    /// the pins it touches, naming the setting.
    pub async fn settings_problems(&self) -> Vec<String> {
        let stored = match self.settings().await {
            Ok(s) => s,
            Err(e) => {
                return vec![format!(
                    "versions: the version settings were not read ({e})"
                )]
            }
        };
        let mut out = Vec::new();
        if let Err(e) = self.check_policy(&stored.policy).await {
            out.push(format!("versions: a stored setting needs a look: {e}"));
        }
        if let Err(e) = self.check_new_tenant().await {
            out.push(format!("versions: a stored setting needs a look: {e}"));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_setting_is_named_three_ways() {
        for (text, want) in [
            ("served", VersionSetting::Served),
            ("versions.served", VersionSetting::Served),
            ("minimum", VersionSetting::Minimum),
            ("new-tenant", VersionSetting::NewTenant),
            ("versions.new_tenant", VersionSetting::NewTenant),
            ("newTenant", VersionSetting::NewTenant),
        ] {
            assert_eq!(VersionSetting::parse(text), Some(want), "{text}");
        }
        assert_eq!(VersionSetting::parse("versions.max"), None);
        let s = VersionSettings::default().with(VersionSetting::Served, Some("a, b".into()));
        assert_eq!(s.policy.served, Some(vec!["a".into(), "b".into()]));
        assert_eq!(s.value(VersionSetting::Served).as_deref(), Some("a,b"));
        assert_eq!(s.value(VersionSetting::NewTenant), None);
    }
}
