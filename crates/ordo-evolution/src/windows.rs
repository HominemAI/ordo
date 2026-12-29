//! **`Windows`: the one client for maintenance windows** (AGENTS.md rule
//! 9; owner 2026-11-04, board `program-versions-the-core-under-schema`
//! asks 19, 21, 22 and 24).
//!
//! A maintenance window is a block of time the app developer has agreed
//! with a tenant. Ordo stores and lists it, and it changes nothing by
//! itself (ask 24: "It's just a window - a maintenance block - that is
//! all"). Other features read it later. Nothing here knows about versions.
//!
//! Everything that reads or writes `$windows`, `$window_tenants` or
//! `$window_skips` goes through [`Windows`]. Its one error is
//! [`WindowRefusal`], and [`WindowRefusal::to_exec_error`] is the one place
//! it becomes an answer at the door.
//!
//! # What a window is
//!
//! - **When** ([`Schedule`]): a range with a start and an end, or a cron
//!   (standard 5 fields, UTC) with a length, which repeats it. UTC as
//!   every Ordo schedule is; a time zone is a later extension.
//! - **Who** ([`Target`]): every tenant, only the tenants listed, or every
//!   tenant except those listed. The rule is stored, not a list it
//!   expands to, so `except` covers a tenant created later.
//! - **A message**: any text, never rendered, at most
//!   [`MAX_MESSAGE_CHARS`] characters.
//! - **Skips**: a time range during which a cron window's times are
//!   suppressed, with an optional reason.
//!
//! The deployment owner sets them. The tenant has no say through Ordo: the
//! window is the app developer's contract with the tenant.
//!
//! # The list
//!
//! [`Windows::list`] answers every time from `windows.list_months` (12)
//! back to as many ahead. A cron window is listed as each time the cron
//! gives. A skipped time is kept and marked with the skip that covers it,
//! so a console can show it struck through. A time is skipped when it
//! starts inside a skip. The list holds at most `windows.max_times`
//! (100,000) times and says when it was cut; one cron window gives at most
//! `windows.max_times_per_window` (20,000) in the list's span, which
//! [`Windows::set`] checks.
//!
//! # The caps are settings
//!
//! Owner, 2026-11-25 (`versions-increment-3-three-defaults-for` ask 3):
//! *"add the knob. Keep default as is. Not number should be hard coded"*.
//! Each cap is a setting stored in `$version_settings` beside the version
//! settings ([`WindowLimits`], [`SETTINGS`]), set with `ordo versions set
//! windows.<name> <value> --reason "..."` or
//! `std.deployment.setVersionSetting`. Each refusal a cap makes names it.
//!
//! # Tenants
//!
//! A tenant named in a target, or as the list's filter, must exist and not
//! be reaped. `$window_tenants` has a `space` column, so erasing a tenant
//! deletes its rows there (`ordo_exec::erase`). An `only` window whose last
//! tenant was erased covers nobody and stays listed until it is deleted.

use std::collections::{BTreeMap, BTreeSet};

use ordo_api::{ErrorCode, ExecError};
use ordo_exec::{sql_lit, Pool, PoolError};
use ordo_fault::FaultClass;

/// `windows.max_message_chars`: the longest message a window may carry.
pub const MESSAGE_CHARS_SETTING: &str = "windows.max_message_chars";
/// `windows.max_reason_chars`: the longest reason a skip may carry.
pub const REASON_CHARS_SETTING: &str = "windows.max_reason_chars";
/// `windows.max_id_chars`: the longest window or skip id a person gives.
pub const ID_CHARS_SETTING: &str = "windows.max_id_chars";
/// `windows.max_tenants`: the most tenants one window may list.
pub const TENANTS_SETTING: &str = "windows.max_tenants";
/// `windows.list_months`: how far back and ahead the list reaches.
pub const LIST_MONTHS_SETTING: &str = "windows.list_months";
/// `windows.max_times_per_window`: the most times one cron window may give
/// in the list's span. A cron that gives more is refused when it is set.
pub const TIMES_PER_WINDOW_SETTING: &str = "windows.max_times_per_window";
/// `windows.max_times`: the most times one list answers. Past it the list
/// is cut and says so.
pub const TIMES_SETTING: &str = "windows.max_times";

/// Every window setting, with its default and the range a value may take.
pub const SETTINGS: [(&str, i64, i64, i64); 7] = [
    (MESSAGE_CHARS_SETTING, 2_000, 1, 100_000),
    (REASON_CHARS_SETTING, 500, 1, 10_000),
    (ID_CHARS_SETTING, 64, 8, 200),
    (TENANTS_SETTING, 1_000, 1, 100_000),
    (LIST_MONTHS_SETTING, 12, 1, 120),
    (TIMES_PER_WINDOW_SETTING, 20_000, 1, 1_000_000),
    (TIMES_SETTING, 100_000, 1, 10_000_000),
];

/// The longest id any window or skip has, whatever `windows.max_id_chars`
/// says now: a delete or an unskip reads up to this, so an id set under a
/// larger cap can still be removed.
pub const ID_CHARS_CEILING: usize = 200;

/// **The window caps in force** (owner, 2026-11-25: no number is hard
/// coded). Read from `$version_settings` ([`Windows::limits`]); each unset
/// one is its default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowLimits {
    pub max_message_chars: usize,
    pub max_reason_chars: usize,
    pub max_id_chars: usize,
    pub max_tenants: usize,
    pub list_months: i64,
    pub max_times_per_window: usize,
    pub max_times: usize,
}

impl Default for WindowLimits {
    fn default() -> WindowLimits {
        let mut out = WindowLimits {
            max_message_chars: 0,
            max_reason_chars: 0,
            max_id_chars: 0,
            max_tenants: 0,
            list_months: 0,
            max_times_per_window: 0,
            max_times: 0,
        };
        for (name, default, _, _) in SETTINGS {
            out.put(name, default);
        }
        out
    }
}

impl WindowLimits {
    fn put(&mut self, name: &str, n: i64) {
        let u = usize::try_from(n).unwrap_or(0);
        match name {
            MESSAGE_CHARS_SETTING => self.max_message_chars = u,
            REASON_CHARS_SETTING => self.max_reason_chars = u,
            ID_CHARS_SETTING => self.max_id_chars = u,
            TENANTS_SETTING => self.max_tenants = u,
            LIST_MONTHS_SETTING => self.list_months = n,
            TIMES_PER_WINDOW_SETTING => self.max_times_per_window = u,
            TIMES_SETTING => self.max_times = u,
            _ => {}
        }
    }

    /// As the settings op answers them.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "maxMessageChars": self.max_message_chars,
            "maxReasonChars": self.max_reason_chars,
            "maxIdChars": self.max_id_chars,
            "maxTenants": self.max_tenants,
            "listMonths": self.list_months,
            "maxTimesPerWindow": self.max_times_per_window,
            "maxTimes": self.max_times,
        })
    }

    /// The JSON key of one setting.
    pub fn json_key(name: &str) -> &'static str {
        match name {
            MESSAGE_CHARS_SETTING => "maxMessageChars",
            REASON_CHARS_SETTING => "maxReasonChars",
            ID_CHARS_SETTING => "maxIdChars",
            TENANTS_SETTING => "maxTenants",
            LIST_MONTHS_SETTING => "listMonths",
            TIMES_PER_WINDOW_SETTING => "maxTimesPerWindow",
            _ => "maxTimes",
        }
    }
}

/// The full name of a window setting from what a person typed:
/// `windows.list_months`, `list_months` or `list-months`.
pub fn setting_name(text: &str) -> Option<&'static str> {
    let t = text.trim();
    let t = t.strip_prefix("windows.").unwrap_or(t).replace('-', "_");
    SETTINGS
        .into_iter()
        .map(|(n, ..)| n)
        .find(|n| n.strip_prefix("windows.") == Some(t.as_str()))
}

/// Check a value for a window setting, and answer it as stored. `None`
/// clears it, back to the default. A refusal names the setting, the range
/// and the command.
pub fn check_setting(name: &str, value: Option<&str>) -> Result<Option<String>, WindowRefusal> {
    let Some((name, _, lo, hi)) = SETTINGS.into_iter().find(|(n, ..)| *n == name) else {
        return Err(WindowRefusal::Input(format!(
            "`{}` is not a window setting; there are {}",
            name.chars().take(60).collect::<String>(),
            SETTINGS.map(|(n, ..)| n).join(", ")
        )));
    };
    let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    match v.parse::<i64>() {
        Ok(n) if (lo..=hi).contains(&n) => Ok(Some(n.to_string())),
        _ => Err(WindowRefusal::Input(format!(
            "`{name}` is a whole number from {lo} to {hi}, not `{}`. Set it with `ordo \
             versions set {name} <n> --reason \"...\"`, or `--clear` for its default",
            v.chars().take(40).collect::<String>()
        ))),
    }
}

const DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$windows\" ( \
  \"id\" text PRIMARY KEY, \
  \"target\" text NOT NULL, \
  \"kind\" text NOT NULL, \
  \"starts_at\" bigint NULL, \
  \"ends_at\" bigint NULL, \
  \"cron\" text NULL, \
  \"length_secs\" bigint NULL, \
  \"message\" text NOT NULL, \
  \"set_by\" text NOT NULL, \
  \"set_at\" bigint NOT NULL \
); \
CREATE TABLE IF NOT EXISTS \"$window_tenants\" ( \
  \"window_id\" text NOT NULL, \
  \"space\" text NOT NULL, \
  PRIMARY KEY (\"window_id\", \"space\") \
); \
CREATE INDEX IF NOT EXISTS \"$window_tenants_space\" ON \"$window_tenants\" (\"space\"); \
CREATE TABLE IF NOT EXISTS \"$window_skips\" ( \
  \"id\" text PRIMARY KEY, \
  \"window_id\" text NOT NULL, \
  \"starts_at\" bigint NOT NULL, \
  \"ends_at\" bigint NOT NULL, \
  \"reason\" text NULL, \
  \"set_by\" text NOT NULL, \
  \"set_at\" bigint NOT NULL \
)";

// ── the shapes ─────────────────────────────────────────────────────────

/// Which tenants a window covers.
///
/// The rule is stored, so `All` and `Except` cover tenants created after
/// the window was set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Every tenant in the deployment.
    All,
    /// Only these tenants.
    Only(BTreeSet<String>),
    /// Every tenant but these.
    Except(BTreeSet<String>),
}

impl Target {
    /// `all`, `only` or `except`: the rule's name on the wire and in
    /// `$windows.target`.
    pub fn kind(&self) -> &'static str {
        match self {
            Target::All => "all",
            Target::Only(_) => "only",
            Target::Except(_) => "except",
        }
    }

    /// The tenants listed, empty for `All`.
    pub fn tenants(&self) -> Vec<&str> {
        match self {
            Target::All => vec![],
            Target::Only(t) | Target::Except(t) => t.iter().map(String::as_str).collect(),
        }
    }

    /// At most `max` tenants listed (`windows.max_tenants`).
    pub fn check_count(&self, max: usize) -> Result<(), WindowRefusal> {
        let n = self.tenants().len();
        if n > max {
            return Err(WindowRefusal::Input(format!(
                "a window lists at most {max} tenants (windows.max_tenants); this one lists \
                 {n}. Use `except` with the tenants left out, or `all`, or raise it with \
                 `ordo versions set windows.max_tenants <n> --reason \"...\"`"
            )));
        }
        Ok(())
    }

    /// Whether the window covers `space`.
    pub fn covers(&self, space: &str) -> bool {
        match self {
            Target::All => true,
            Target::Only(t) => t.contains(space),
            Target::Except(t) => !t.contains(space),
        }
    }

    /// A target from its rule's name and the tenants listed. Checked:
    /// `all` lists none, `only` and `except` at least 1. The most it may
    /// list, `windows.max_tenants`, is checked when it is set
    /// ([`Target::check_count`]).
    pub fn parse(kind: &str, tenants: &[String]) -> Result<Target, WindowRefusal> {
        let set: BTreeSet<String> = tenants
            .iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        match kind.trim() {
            "all" if set.is_empty() => Ok(Target::All),
            "all" => Err(WindowRefusal::Input(
                "target `all` covers every tenant and lists none; use `only` or `except` to \
                 list tenants"
                    .into(),
            )),
            "only" | "except" if set.is_empty() => Err(WindowRefusal::Input(format!(
                "target `{}` needs at least 1 tenant (`--only <tenant>` or `--except <tenant>`, `tenants` on the door)",
                kind.trim()
            ))),
            "only" => Ok(Target::Only(set)),
            "except" => Ok(Target::Except(set)),
            other => Err(WindowRefusal::Input(format!(
                "target `{other}` is not one; it is `all`, `only` or `except`"
            ))),
        }
    }
}

/// When a window is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Schedule {
    /// Once, from `start` to `end`, in seconds since 1970 UTC.
    Range { start: i64, end: i64 },
    /// Each time `cron` gives, for `length` seconds.
    Cron { cron: String, length: i64 },
}

/// One window, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub id: String,
    pub target: Target,
    pub schedule: Schedule,
    pub message: String,
    pub set_by: String,
    pub set_at: u64,
}

/// What [`Windows::set`] is given: a window without who set it and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowSpec {
    /// `None` mints one. A given id replaces the window stored under it.
    pub id: Option<String>,
    pub target: Target,
    pub schedule: Schedule,
    pub message: String,
}

/// A time range during which a cron window's times are suppressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skip {
    pub id: String,
    pub window: String,
    pub start: i64,
    pub end: i64,
    pub reason: Option<String>,
    pub set_by: String,
    pub set_at: u64,
}

/// One time a window is in force.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Occurrence {
    pub window: String,
    pub start: i64,
    pub end: i64,
    /// The window's rule: `all`, `only` or `except`.
    pub target: &'static str,
    /// The skip that suppresses it, when one does.
    pub skipped_by: Option<String>,
}

/// What [`Windows::list`] answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    /// The span listed: `windows.list_months` back to as many ahead.
    pub from: i64,
    pub to: i64,
    /// The tenant asked about, when one was.
    pub tenant: Option<String>,
    /// Every window listed, by id.
    pub windows: Vec<Window>,
    /// Every skip of those windows.
    pub skips: Vec<Skip>,
    /// Each time in the span, by start.
    pub occurrences: Vec<Occurrence>,
    /// The list reached `windows.max_times` and stopped there.
    pub truncated: bool,
}

// ── the error ──────────────────────────────────────────────────────────

/// The one error of [`Windows`] (rule 9). Each variant keeps its cause and
/// says what the caller can do ([`WindowRefusal::remedy`]).
#[derive(Debug)]
#[non_exhaustive]
pub enum WindowRefusal {
    /// A value that is not one: a target, a time, a cron, a length, a
    /// message or reason over its cap. Fix the input.
    Input(String),
    /// Tenants named that do not exist or were reaped. Fix the input.
    UnknownTenants(Vec<String>),
    /// No window, or no skip, under this id. Fix the input.
    NotFound { what: &'static str, id: String },
    /// The database. Its class says whether a retry can help.
    Store(PoolError),
}

/// What a caller can do about a [`WindowRefusal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Remedy {
    Retry,
    Refuse,
    FixInput,
}

impl WindowRefusal {
    pub fn remedy(&self) -> Remedy {
        match self {
            WindowRefusal::Input(_)
            | WindowRefusal::UnknownTenants(_)
            | WindowRefusal::NotFound { .. } => Remedy::FixInput,
            WindowRefusal::Store(e) => match e.class() {
                FaultClass::Busy | FaultClass::Retryable | FaultClass::Broken => Remedy::Retry,
                _ => Remedy::Refuse,
            },
        }
    }

    /// **The one place a `WindowRefusal` becomes a door answer.** `what`
    /// says what was being done, and leads the message.
    pub fn to_exec_error(&self, what: &str) -> ExecError {
        let message = format!("{what}: {self}");
        match self {
            WindowRefusal::Input(_) => ExecError::new(ErrorCode::InvalidParam, message),
            WindowRefusal::UnknownTenants(_) | WindowRefusal::NotFound { .. } => {
                ExecError::new(ErrorCode::NotFound, message)
            }
            WindowRefusal::Store(e) => {
                ExecError::of_fault(e.class(), ErrorCode::SpaceUnavailable, message)
            }
        }
    }
}

impl std::fmt::Display for WindowRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WindowRefusal::Input(why) => write!(f, "window refused: {why}"),
            WindowRefusal::UnknownTenants(ids) => write!(
                f,
                "no tenant {}: {}. `ordo fleet` names the tenants there are",
                if ids.len() == 1 { "is" } else { "are" },
                ids.join(", ")
            ),
            WindowRefusal::NotFound { what, id } => write!(
                f,
                "no {what} is stored under `{id}`; `ordo windows list` names them"
            ),
            WindowRefusal::Store(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for WindowRefusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            WindowRefusal::Store(e) => Some(e),
            _ => None,
        }
    }
}

impl From<PoolError> for WindowRefusal {
    fn from(e: PoolError) -> WindowRefusal {
        WindowRefusal::Store(e)
    }
}

// ── the checks ─────────────────────────────────────────────────────────

/// A message as stored: any text, at most `max` characters
/// (`windows.max_message_chars`), not blank. Kept as written, never
/// rendered.
pub fn check_message(text: &str, max: usize) -> Result<String, WindowRefusal> {
    let n = text.chars().count();
    if text.trim().is_empty() {
        return Err(WindowRefusal::Input(format!(
            "a window carries a message of 1 to {max} characters; this one is empty \
             (`--message \"...\"`)"
        )));
    }
    if n > max {
        return Err(WindowRefusal::Input(format!(
            "a message is at most {max} characters (windows.max_message_chars); this one is \
             {n}. `ordo versions set windows.max_message_chars <n> --reason \"...\"` raises it"
        )));
    }
    Ok(text.to_string())
}

/// An id a person gave: 1 to `max` (`windows.max_id_chars`) of `a-z`,
/// `0-9`, `_`, `-`.
pub fn check_id(text: &str, max: usize) -> Result<String, WindowRefusal> {
    let id = text.trim();
    if id.is_empty()
        || id.chars().count() > max
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        return Err(WindowRefusal::Input(format!(
            "`{}` is not an id: 1 to {max} (windows.max_id_chars) of a-z, 0-9, `_` and `-`",
            id.chars()
                .take(max.min(ID_CHARS_CEILING))
                .collect::<String>()
        )));
    }
    Ok(id.to_string())
}

fn mint(prefix: &str) -> String {
    let mut bytes = [0u8; 8];
    ordo_crypto::fill_random(&mut bytes);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("{prefix}_{hex}")
}

/// Check a schedule: an end after its start; a cron that parses and fires;
/// a length that is positive and shorter than the cron's shortest gap, so
/// two times never overlap; and no more than `windows.max_times_per_window`
/// times in the list's span.
pub fn check_schedule(s: &Schedule, now: i64, limits: &WindowLimits) -> Result<(), WindowRefusal> {
    match s {
        Schedule::Range { start, end } => {
            if end <= start {
                return Err(WindowRefusal::Input(format!(
                    "a window ends after it starts; this one starts {} and ends {}",
                    format_utc(*start),
                    format_utc(*end)
                )));
            }
            Ok(())
        }
        Schedule::Cron { cron, length } => {
            let c = Cron::parse(cron)?;
            if *length <= 0 {
                return Err(WindowRefusal::Input(format!(
                    "a cron window's length is more than 0; this one is {length} seconds \
                     (`--length 2h`, `lengthSecs` on the door)"
                )));
            }
            let Some(gap) = c.shortest_gap() else {
                return Err(WindowRefusal::Input(format!(
                    "the cron `{cron}` gives no time in 8 years; check its day and month"
                )));
            };
            if *length >= gap {
                return Err(WindowRefusal::Input(format!(
                    "a cron window's length is shorter than the shortest gap between its \
                     times, so two never overlap. `{cron}` is {} apart at the closest; this \
                     length is {}",
                    format_length(gap),
                    format_length(*length)
                )));
            }
            let (from, to) = span(now, limits.list_months);
            let n = c.count(from, to);
            let max = limits.max_times_per_window;
            if n > max {
                return Err(WindowRefusal::Input(format!(
                    "a cron window gives at most {max} times (windows.max_times_per_window) in \
                     the {} months the list covers (windows.list_months back and ahead); \
                     `{cron}` gives {n}. `ordo versions set windows.max_times_per_window <n> --reason \"...\"` \
                     raises it",
                    limits.list_months * 2
                )));
            }
            Ok(())
        }
    }
}

// ── the client ─────────────────────────────────────────────────────────

/// The client. Borrowed over the control database's pool, where `$spaces`
/// is.
#[derive(Clone, Copy)]
pub struct Windows<'a> {
    pool: &'a Pool,
}

impl<'a> Windows<'a> {
    pub fn on(pool: &'a Pool) -> Windows<'a> {
        Windows { pool }
    }

    /// **The window caps in force**, from `$version_settings`. A database
    /// with no settings table yet, and each unset or unreadable value,
    /// answers its default.
    pub async fn limits(&self) -> Result<WindowLimits, WindowRefusal> {
        let rows = match self
            .pool
            .rows(
                "SELECT DISTINCT ON (\"setting\") \"setting\", \"value\" \
                 FROM \"$version_settings\" WHERE \"setting\" LIKE 'windows.%' \
                 ORDER BY \"setting\", \"seq\" DESC",
            )
            .await
        {
            Ok(r) => r,
            Err(e) if e.is_missing_table() => return Ok(WindowLimits::default()),
            Err(e) => return Err(e.into()),
        };
        let mut out = WindowLimits::default();
        for r in rows {
            let (Some(Some(name)), Some(Some(value))) = (r.first().cloned(), r.get(1).cloned())
            else {
                continue;
            };
            if let Ok(Some(v)) = check_setting(&name, Some(&value)) {
                if let Ok(n) = v.parse::<i64>() {
                    out.put(&name, n);
                }
            }
        }
        Ok(out)
    }

    /// **Change one window cap**, or clear it with `None`, with who and
    /// why. Checked first ([`check_setting`]); written beside the version
    /// settings. `true` when it changed.
    pub async fn set_setting(
        &self,
        setting: &str,
        value: Option<&str>,
        actor: &str,
        reason: &str,
        at: u64,
    ) -> Result<(bool, WindowLimits), WindowRefusal> {
        let reason = crate::versions::check_reason(reason)
            .map_err(|e| WindowRefusal::Input(e.to_string()))?;
        let Some(name) = setting_name(setting) else {
            return Err(check_setting(setting, value).expect_err("not a window setting"));
        };
        let value = check_setting(name, value)?;
        let changed =
            crate::versions::record_named(self.pool, name, value.as_deref(), actor, &reason, at)
                .await?;
        Ok((changed, self.limits().await?))
    }

    /// Create the three tables. Idempotent; retried once, because `IF NOT
    /// EXISTS` is not race-free between two callers.
    pub async fn ensure(&self) -> Result<(), WindowRefusal> {
        if self.pool.rows(DDL).await.is_err() {
            self.pool.rows(DDL).await?;
        }
        Ok(())
    }

    /// **Set a window**: create it, or replace the one stored under its id.
    /// Checked first. Replacing a cron window with a range drops its skips,
    /// which a range has no use for. Answers the window as stored.
    pub async fn set(
        &self,
        spec: &WindowSpec,
        actor: &str,
        now: i64,
    ) -> Result<Window, WindowRefusal> {
        let limits = self.limits().await?;
        let id = match &spec.id {
            Some(id) => check_id(id, limits.max_id_chars)?,
            None => mint("win"),
        };
        let message = check_message(&spec.message, limits.max_message_chars)?;
        spec.target.check_count(limits.max_tenants)?;
        check_schedule(&spec.schedule, now, &limits)?;
        self.ensure().await?;
        self.refuse_unknown(&spec.target.tenants()).await?;
        let (kind, start, end, cron, length) = match &spec.schedule {
            Schedule::Range { start, end } => (
                "range",
                start.to_string(),
                end.to_string(),
                "NULL".into(),
                "NULL".into(),
            ),
            Schedule::Cron { cron, length } => (
                "cron",
                "NULL".to_string(),
                "NULL".to_string(),
                sql_lit(cron.trim()),
                length.to_string(),
            ),
        };
        let tx = self.pool.begin().await?;
        tx.rows(&format!(
            "INSERT INTO \"$windows\" (\"id\", \"target\", \"kind\", \"starts_at\", \"ends_at\", \
               \"cron\", \"length_secs\", \"message\", \"set_by\", \"set_at\") \
             VALUES ({id_lit}, {target}, '{kind}', {start}, {end}, {cron}, {length}, {msg}, \
               {by}, {now}) \
             ON CONFLICT (\"id\") DO UPDATE SET \"target\" = EXCLUDED.\"target\", \
               \"kind\" = EXCLUDED.\"kind\", \"starts_at\" = EXCLUDED.\"starts_at\", \
               \"ends_at\" = EXCLUDED.\"ends_at\", \"cron\" = EXCLUDED.\"cron\", \
               \"length_secs\" = EXCLUDED.\"length_secs\", \"message\" = EXCLUDED.\"message\", \
               \"set_by\" = EXCLUDED.\"set_by\", \"set_at\" = EXCLUDED.\"set_at\"",
            id_lit = sql_lit(&id),
            target = sql_lit(spec.target.kind()),
            msg = sql_lit(&message),
            by = sql_lit(actor),
        ))
        .await?;
        tx.rows(&format!(
            "DELETE FROM \"$window_tenants\" WHERE \"window_id\" = {}",
            sql_lit(&id)
        ))
        .await?;
        let tenants = spec.target.tenants();
        if !tenants.is_empty() {
            tx.rows(&format!(
                "INSERT INTO \"$window_tenants\" (\"window_id\", \"space\") VALUES {}",
                tenants
                    .iter()
                    .map(|t| format!("({}, {})", sql_lit(&id), sql_lit(t)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
            .await?;
        }
        if kind == "range" {
            tx.rows(&format!(
                "DELETE FROM \"$window_skips\" WHERE \"window_id\" = {}",
                sql_lit(&id)
            ))
            .await?;
        }
        tx.commit().await?;
        self.get(&id)
            .await?
            .ok_or(WindowRefusal::NotFound { what: "window", id })
    }

    /// **Delete a window** and its skips. Refused for an id not stored.
    pub async fn delete(&self, id: &str) -> Result<(), WindowRefusal> {
        let id = id.trim();
        self.ensure().await?;
        let tx = self.pool.begin().await?;
        let gone = tx
            .rows(&format!(
                "DELETE FROM \"$windows\" WHERE \"id\" = {} RETURNING \"id\"",
                sql_lit(id)
            ))
            .await?;
        if gone.is_empty() {
            tx.rollback().await?;
            return Err(WindowRefusal::NotFound {
                what: "window",
                id: id.to_string(),
            });
        }
        for table in ["$window_tenants", "$window_skips"] {
            tx.rows(&format!(
                "DELETE FROM \"{table}\" WHERE \"window_id\" = {}",
                sql_lit(id)
            ))
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// **Skip a cron window's times** from `start` to `end`: create the
    /// skip, or replace the one stored under its id. A range window is
    /// refused: it is deleted or set again instead.
    #[allow(clippy::too_many_arguments)]
    pub async fn skip(
        &self,
        window: &str,
        id: Option<&str>,
        start: i64,
        end: i64,
        reason: Option<&str>,
        actor: &str,
        now: i64,
    ) -> Result<Skip, WindowRefusal> {
        let limits = self.limits().await?;
        let id = match id {
            Some(id) => check_id(id, limits.max_id_chars)?,
            None => mint("skp"),
        };
        let reason = match reason.map(str::trim).filter(|r| !r.is_empty()) {
            Some(r) if r.chars().count() > limits.max_reason_chars => {
                return Err(WindowRefusal::Input(format!(
                    "a skip's reason is at most {} characters (windows.max_reason_chars); this \
                     one is {}. `ordo versions set windows.max_reason_chars <n> --reason \"...\"` raises it",
                    limits.max_reason_chars,
                    r.chars().count()
                )))
            }
            other => other.map(str::to_string),
        };
        if end <= start {
            return Err(WindowRefusal::Input(format!(
                "a skip ends after it starts; this one starts {} and ends {}",
                format_utc(start),
                format_utc(end)
            )));
        }
        let Some(w) = self.get(window.trim()).await? else {
            return Err(WindowRefusal::NotFound {
                what: "window",
                id: window.trim().to_string(),
            });
        };
        if matches!(w.schedule, Schedule::Range { .. }) {
            return Err(WindowRefusal::Input(format!(
                "`{}` is a range, not a cron, so it has no times to skip. `ordo windows \
                 delete {}` removes it, and `ordo windows set --id {}` changes it",
                w.id, w.id, w.id
            )));
        }
        self.pool
            .rows(&format!(
                "INSERT INTO \"$window_skips\" (\"id\", \"window_id\", \"starts_at\", \"ends_at\", \
                   \"reason\", \"set_by\", \"set_at\") \
                 VALUES ({}, {}, {start}, {end}, {}, {}, {now}) \
                 ON CONFLICT (\"id\") DO UPDATE SET \"window_id\" = EXCLUDED.\"window_id\", \
                   \"starts_at\" = EXCLUDED.\"starts_at\", \"ends_at\" = EXCLUDED.\"ends_at\", \
                   \"reason\" = EXCLUDED.\"reason\", \"set_by\" = EXCLUDED.\"set_by\", \
                   \"set_at\" = EXCLUDED.\"set_at\"",
                sql_lit(&id),
                sql_lit(&w.id),
                reason.as_deref().map(sql_lit).unwrap_or_else(|| "NULL".into()),
                sql_lit(actor),
            ))
            .await?;
        Ok(Skip {
            id,
            window: w.id,
            start,
            end,
            reason,
            set_by: actor.to_string(),
            set_at: u64::try_from(now).unwrap_or(0),
        })
    }

    /// **Delete a skip.** Refused for an id not stored.
    pub async fn delete_skip(&self, id: &str) -> Result<(), WindowRefusal> {
        let id = id.trim();
        self.ensure().await?;
        let gone = self
            .pool
            .rows(&format!(
                "DELETE FROM \"$window_skips\" WHERE \"id\" = {} RETURNING \"id\"",
                sql_lit(id)
            ))
            .await?;
        if gone.is_empty() {
            return Err(WindowRefusal::NotFound {
                what: "skip",
                id: id.to_string(),
            });
        }
        Ok(())
    }

    /// One window. `None` when none is stored under `id`.
    pub async fn get(&self, id: &str) -> Result<Option<Window>, WindowRefusal> {
        Ok(self.read(Some(id)).await?.into_iter().next())
    }

    /// **Every time from `windows.list_months` back to as many ahead**, for one
    /// tenant (the windows that cover it) or for the whole deployment.
    /// See the module doc for what is listed and the caps.
    pub async fn list(&self, tenant: Option<&str>, now: i64) -> Result<Listing, WindowRefusal> {
        let tenant = tenant.map(str::trim).filter(|t| !t.is_empty());
        if let Some(t) = tenant {
            self.refuse_unknown(&[t]).await?;
        }
        let limits = self.limits().await?;
        let (from, to) = span(now, limits.list_months);
        let windows: Vec<Window> = self
            .read(None)
            .await?
            .into_iter()
            .filter(|w| tenant.is_none_or(|t| w.target.covers(t)))
            .collect();
        let skips = self.skips().await?;
        let mut by_window: BTreeMap<&str, Vec<&Skip>> = BTreeMap::new();
        for s in &skips {
            by_window.entry(s.window.as_str()).or_default().push(s);
        }
        let mut occurrences = Vec::new();
        let mut truncated = false;
        for w in &windows {
            let starts: Vec<(i64, i64)> = match &w.schedule {
                Schedule::Range { start, end } => {
                    if *start < to && *end > from {
                        vec![(*start, *end)]
                    } else {
                        vec![]
                    }
                }
                Schedule::Cron { cron, length } => match Cron::parse(cron) {
                    // Times that started before the span and run into it
                    // are listed too.
                    Ok(c) => c
                        .expand(from - length, to, limits.max_times_per_window)
                        .into_iter()
                        .map(|s| (s, s + length))
                        .collect(),
                    // Checked when it was set; a cron this build reads
                    // differently lists nothing rather than failing the list.
                    Err(_) => vec![],
                },
            };
            let mine = by_window.get(w.id.as_str());
            for (start, end) in starts {
                if occurrences.len() >= limits.max_times {
                    truncated = true;
                    break;
                }
                let skipped_by = mine.and_then(|ss| {
                    ss.iter()
                        .find(|s| start >= s.start && start < s.end)
                        .map(|s| s.id.clone())
                });
                occurrences.push(Occurrence {
                    window: w.id.clone(),
                    start,
                    end,
                    target: w.target.kind(),
                    skipped_by,
                });
            }
        }
        occurrences.sort_by(|a, b| (a.start, &a.window).cmp(&(b.start, &b.window)));
        let ids: BTreeSet<&str> = windows.iter().map(|w| w.id.as_str()).collect();
        let skips = skips
            .iter()
            .filter(|s| ids.contains(s.window.as_str()))
            .cloned()
            .collect();
        Ok(Listing {
            from,
            to,
            tenant: tenant.map(str::to_string),
            windows,
            skips,
            occurrences,
            truncated,
        })
    }

    /// Every window stored, oldest first. A deployment with none answers
    /// empty. Read by a rollout to tell a tenant no window covers from one
    /// outside its window (`crate::rollouts`).
    pub async fn all(&self) -> Result<Vec<Window>, WindowRefusal> {
        self.read(None).await
    }

    /// **The windows in force at `now`**: each whose range, or one of
    /// whose cron times, holds `now`, and that no skip suppresses. Each with
    /// the time it is in force, `(start, end)`. Read by the moves off a
    /// revoked version (`crate::revoked_moves`); a window itself still does
    /// nothing (ask 24).
    pub async fn open_at(&self, now: i64) -> Result<Vec<(Window, i64, i64)>, WindowRefusal> {
        let windows = self.read(None).await?;
        if windows.is_empty() {
            return Ok(vec![]);
        }
        let skips = self.skips().await?;
        let cap = self.limits().await?.max_times_per_window;
        let mut out = Vec::new();
        for w in windows {
            let held = match &w.schedule {
                Schedule::Range { start, end } => {
                    (*start <= now && now < *end).then_some((*start, *end))
                }
                Schedule::Cron { cron, length } => match Cron::parse(cron) {
                    Ok(c) => c
                        .expand(now - length + 1, now + 1, cap)
                        .into_iter()
                        .map(|s| (s, s + length))
                        .find(|(s, e)| *s <= now && now < *e),
                    Err(_) => None,
                },
            };
            let Some((start, end)) = held else { continue };
            let skipped = skips
                .iter()
                .any(|s| s.window == w.id && start >= s.start && start < s.end);
            if !skipped {
                out.push((w, start, end));
            }
        }
        Ok(out)
    }

    /// For each of `spaces`, the start of the next unskipped time a window
    /// covering it gives, after `now` and within the list's
    /// `windows.list_months` ahead. A tenant no window covers is absent.
    pub async fn next_for(
        &self,
        spaces: &[&str],
        now: i64,
    ) -> Result<BTreeMap<String, i64>, WindowRefusal> {
        let windows = self.read(None).await?;
        if windows.is_empty() || spaces.is_empty() {
            return Ok(BTreeMap::new());
        }
        let skips = self.skips().await?;
        let limits = self.limits().await?;
        let (_, to) = span(now, limits.list_months);
        // Each window's first time after `now`, once.
        let firsts: Vec<(&Window, i64)> = windows
            .iter()
            .filter_map(|w| {
                let starts: Vec<i64> = match &w.schedule {
                    Schedule::Range { start, .. } => vec![*start],
                    Schedule::Cron { cron, .. } => match Cron::parse(cron) {
                        Ok(c) => c.expand(now + 1, to, limits.max_times_per_window),
                        Err(_) => vec![],
                    },
                };
                starts
                    .into_iter()
                    .find(|t| {
                        *t > now
                            && !skips
                                .iter()
                                .any(|s| s.window == w.id && *t >= s.start && *t < s.end)
                    })
                    .map(|t| (w, t))
            })
            .collect();
        let mut out = BTreeMap::new();
        for space in spaces {
            if let Some(t) = firsts
                .iter()
                .filter(|(w, _)| w.target.covers(space))
                .map(|(_, t)| *t)
                .min()
            {
                out.insert(space.to_string(), t);
            }
        }
        Ok(out)
    }

    /// Refuse tenants that do not exist or were reaped, naming each.
    async fn refuse_unknown(&self, ids: &[&str]) -> Result<(), WindowRefusal> {
        if ids.is_empty() {
            return Ok(());
        }
        let list = ids
            .iter()
            .map(|t| sql_lit(t))
            .collect::<Vec<_>>()
            .join(", ");
        let found: BTreeSet<String> = match self
            .pool
            .rows(&format!(
                "SELECT \"$space\" FROM \"$spaces\" WHERE \"$space\" IN ({list}) \
                 AND \"state\" <> 'reaped'"
            ))
            .await
        {
            Ok(rows) => rows
                .into_iter()
                .filter_map(|r| r.into_iter().next().flatten())
                .collect(),
            // No tenant registry: no tenant exists.
            Err(e) if e.is_missing_table() => BTreeSet::new(),
            Err(e) => return Err(e.into()),
        };
        let missing: Vec<String> = ids
            .iter()
            .filter(|t| !found.contains(**t))
            .map(|t| t.to_string())
            .collect();
        if missing.is_empty() {
            Ok(())
        } else {
            Err(WindowRefusal::UnknownTenants(missing))
        }
    }

    async fn read(&self, id: Option<&str>) -> Result<Vec<Window>, WindowRefusal> {
        let filter = id
            .map(|i| format!("WHERE w.\"id\" = {}", sql_lit(i)))
            .unwrap_or_default();
        let rows = match self
            .pool
            .rows(&format!(
                "SELECT w.\"id\", w.\"target\", w.\"kind\", w.\"starts_at\", w.\"ends_at\", \
                   w.\"cron\", w.\"length_secs\", w.\"message\", w.\"set_by\", w.\"set_at\", \
                   coalesce((SELECT string_agg(t.\"space\", ',' ORDER BY t.\"space\") \
                     FROM \"$window_tenants\" t WHERE t.\"window_id\" = w.\"id\"), '') \
                 FROM \"$windows\" w {filter} ORDER BY w.\"id\""
            ))
            .await
        {
            Ok(rows) => rows,
            Err(e) if e.is_missing_table() => return Ok(vec![]),
            Err(e) => return Err(e.into()),
        };
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let get = |i: usize| r.get(i).cloned().flatten();
                let num = |i: usize| get(i).and_then(|v| v.parse::<i64>().ok());
                let tenants: BTreeSet<String> = get(10)
                    .unwrap_or_default()
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                let target = match get(1)?.as_str() {
                    "only" => Target::Only(tenants),
                    "except" => Target::Except(tenants),
                    _ => Target::All,
                };
                let schedule = match get(2)?.as_str() {
                    "cron" => Schedule::Cron {
                        cron: get(5)?,
                        length: num(6)?,
                    },
                    _ => Schedule::Range {
                        start: num(3)?,
                        end: num(4)?,
                    },
                };
                Some(Window {
                    id: get(0)?,
                    target,
                    schedule,
                    message: get(7)?,
                    set_by: get(8)?,
                    set_at: get(9)?.parse().ok()?,
                })
            })
            .collect())
    }

    async fn skips(&self) -> Result<Vec<Skip>, WindowRefusal> {
        let rows = match self
            .pool
            .rows(
                "SELECT \"id\", \"window_id\", \"starts_at\", \"ends_at\", \"reason\", \
                   \"set_by\", \"set_at\" FROM \"$window_skips\" ORDER BY \"starts_at\", \"id\"",
            )
            .await
        {
            Ok(rows) => rows,
            Err(e) if e.is_missing_table() => return Ok(vec![]),
            Err(e) => return Err(e.into()),
        };
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let get = |i: usize| r.get(i).cloned().flatten();
                Some(Skip {
                    id: get(0)?,
                    window: get(1)?,
                    start: get(2)?.parse().ok()?,
                    end: get(3)?.parse().ok()?,
                    reason: get(4),
                    set_by: get(5)?,
                    set_at: get(6)?.parse().ok()?,
                })
            })
            .collect())
    }
}

// ── the wire shape ─────────────────────────────────────────────────────

impl Window {
    pub fn to_json(&self) -> serde_json::Value {
        let mut v = serde_json::json!({
            "id": self.id,
            "target": self.target.kind(),
            "tenants": self.target.tenants(),
            "message": self.message,
            "setBy": self.set_by,
            "setAt": self.set_at,
        });
        match &self.schedule {
            Schedule::Range { start, end } => {
                v["starts"] = format_utc(*start).into();
                v["ends"] = format_utc(*end).into();
            }
            Schedule::Cron { cron, length } => {
                v["cron"] = cron.clone().into();
                v["lengthSecs"] = (*length).into();
            }
        }
        v
    }

    pub fn from_json(v: &serde_json::Value) -> Option<Window> {
        let tenants: Vec<String> = v["tenants"]
            .as_array()?
            .iter()
            .filter_map(|t| t.as_str().map(str::to_string))
            .collect();
        let schedule = match v["cron"].as_str() {
            Some(cron) => Schedule::Cron {
                cron: cron.to_string(),
                length: v["lengthSecs"].as_i64()?,
            },
            None => Schedule::Range {
                start: parse_utc(v["starts"].as_str()?).ok()?,
                end: parse_utc(v["ends"].as_str()?).ok()?,
            },
        };
        Some(Window {
            id: v["id"].as_str()?.to_string(),
            target: match v["target"].as_str()? {
                "only" => Target::Only(tenants.into_iter().collect()),
                "except" => Target::Except(tenants.into_iter().collect()),
                _ => Target::All,
            },
            schedule,
            message: v["message"].as_str()?.to_string(),
            set_by: v["setBy"].as_str()?.to_string(),
            set_at: v["setAt"].as_u64()?,
        })
    }
}

impl Skip {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "window": self.window,
            "starts": format_utc(self.start),
            "ends": format_utc(self.end),
            "reason": self.reason,
            "setBy": self.set_by,
            "setAt": self.set_at,
        })
    }

    pub fn from_json(v: &serde_json::Value) -> Option<Skip> {
        Some(Skip {
            id: v["id"].as_str()?.to_string(),
            window: v["window"].as_str()?.to_string(),
            start: parse_utc(v["starts"].as_str()?).ok()?,
            end: parse_utc(v["ends"].as_str()?).ok()?,
            reason: v["reason"].as_str().map(str::to_string),
            set_by: v["setBy"].as_str()?.to_string(),
            set_at: v["setAt"].as_u64()?,
        })
    }
}

impl Listing {
    /// `std.deployment.windows`' result row.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "from": format_utc(self.from),
            "to": format_utc(self.to),
            "tenant": self.tenant,
            "windows": self.windows.iter().map(Window::to_json).collect::<Vec<_>>(),
            "skips": self.skips.iter().map(Skip::to_json).collect::<Vec<_>>(),
            "occurrences": self.occurrences.iter().map(|o| serde_json::json!({
                "window": o.window,
                "starts": format_utc(o.start),
                "ends": format_utc(o.end),
                "target": o.target,
                "skippedBy": o.skipped_by,
            })).collect::<Vec<_>>(),
            "truncated": self.truncated,
        })
    }

    /// The row read back, so `ordo windows list --host` prints what the
    /// direct path prints.
    pub fn from_json(v: &serde_json::Value) -> Result<Listing, String> {
        let bad = |what: &str| format!("the door's windows list has no readable `{what}`");
        let time = |k: &str, o: &serde_json::Value| {
            o[k].as_str()
                .and_then(|s| parse_utc(s).ok())
                .ok_or_else(|| bad(k))
        };
        let occurrences = v["occurrences"]
            .as_array()
            .ok_or_else(|| bad("occurrences"))?
            .iter()
            .map(|o| {
                Ok(Occurrence {
                    window: o["window"]
                        .as_str()
                        .ok_or_else(|| bad("window"))?
                        .to_string(),
                    start: time("starts", o)?,
                    end: time("ends", o)?,
                    target: match o["target"].as_str() {
                        Some("only") => "only",
                        Some("except") => "except",
                        _ => "all",
                    },
                    skipped_by: o["skippedBy"].as_str().map(str::to_string),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Listing {
            from: time("from", v)?,
            to: time("to", v)?,
            tenant: v["tenant"].as_str().map(str::to_string),
            windows: v["windows"]
                .as_array()
                .ok_or_else(|| bad("windows"))?
                .iter()
                .map(|w| Window::from_json(w).ok_or_else(|| bad("windows")))
                .collect::<Result<_, _>>()?,
            skips: v["skips"]
                .as_array()
                .ok_or_else(|| bad("skips"))?
                .iter()
                .map(|s| Skip::from_json(s).ok_or_else(|| bad("skips")))
                .collect::<Result<_, _>>()?,
            occurrences,
            truncated: v["truncated"].as_bool().unwrap_or(false),
        })
    }

    /// What `ordo windows list` prints, on both paths.
    pub fn render(&self) -> String {
        let mut out = format!(
            "WINDOWS{}  ({} to {}, UTC)\n",
            self.tenant
                .as_deref()
                .map(|t| format!(" covering {t}"))
                .unwrap_or_default(),
            format_utc(self.from),
            format_utc(self.to)
        );
        if self.windows.is_empty() {
            out.push_str("  none\n");
        }
        for w in &self.windows {
            let who = match &w.target {
                Target::All => "all tenants".to_string(),
                Target::Only(t) => format!("only {}", join_or_none(t)),
                Target::Except(t) => format!("all except {}", join_or_none(t)),
            };
            let when = match &w.schedule {
                Schedule::Range { start, end } => {
                    format!("{} to {}", format_utc(*start), format_utc(*end))
                }
                Schedule::Cron { cron, length } => {
                    format!("cron `{cron}` for {}", format_length(*length))
                }
            };
            out.push_str(&format!("  {}  {when}  {who}  set by {}\n", w.id, w.set_by));
            for line in w.message.lines().take(1) {
                let line: String = line.chars().take(80).collect();
                out.push_str(&format!("      \"{line}\"\n"));
            }
        }
        if !self.skips.is_empty() {
            out.push_str("\nSKIPS\n");
            for s in &self.skips {
                out.push_str(&format!(
                    "  {}  {}  {} to {}{}\n",
                    s.id,
                    s.window,
                    format_utc(s.start),
                    format_utc(s.end),
                    s.reason
                        .as_deref()
                        .map(|r| format!("  \"{r}\""))
                        .unwrap_or_default()
                ));
            }
        }
        out.push_str(&format!(
            "\nTIMES ({}{})\n",
            self.occurrences.len(),
            if self.truncated {
                format!(", cut at {} (windows.max_times)", self.occurrences.len())
            } else {
                String::new()
            }
        ));
        for o in &self.occurrences {
            out.push_str(&format!(
                "  {} to {}  {}  {}{}\n",
                format_utc(o.start),
                format_utc(o.end),
                o.window,
                o.target,
                o.skipped_by
                    .as_deref()
                    .map(|s| format!("  skipped by {s}"))
                    .unwrap_or_default()
            ));
        }
        out
    }
}

fn join_or_none(t: &BTreeSet<String>) -> String {
    if t.is_empty() {
        "nobody".into()
    } else {
        t.iter().cloned().collect::<Vec<_>>().join(", ")
    }
}

// ── time ───────────────────────────────────────────────────────────────

/// The list's span around `now`: the same moment `months` back and
/// `months` ahead (`windows.list_months`, default 12), the day clamped to
/// the month's last.
pub fn span(now: i64, months: i64) -> (i64, i64) {
    (add_months(now, -months), add_months(now, months))
}

fn add_months(t: i64, months: i64) -> i64 {
    let day = t.div_euclid(86_400);
    let secs = t.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(day);
    let total = y * 12 + (m as i64 - 1) + months;
    let (ny, nm) = (total.div_euclid(12), total.rem_euclid(12) as u32 + 1);
    let nd = d.min(days_in_month(ny, nm));
    days_from_civil(ny, nm, nd) * 86_400 + secs
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        2 if is_leap(y) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Howard Hinnant's `days_from_civil`. The workspace has no date library,
/// and `ordo-blob` and `ordo-sema` carry the same few lines.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's `civil_from_days`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Seconds as `YYYY-MM-DDTHH:MM:SSZ`, the door's datetime.
pub fn format_utc(t: i64) -> String {
    let (y, m, d) = civil_from_days(t.div_euclid(86_400));
    let s = t.rem_euclid(86_400);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        s / 3600,
        s % 3600 / 60,
        s % 60
    )
}

/// `YYYY-MM-DDTHH:MM[:SS]Z`, UTC with the `Z`, as seconds since 1970.
/// The door sends `:SS`; a person may leave it out.
pub fn parse_utc(text: &str) -> Result<i64, WindowRefusal> {
    let bad = || {
        WindowRefusal::Input(format!(
            "`{}` is not a UTC time: `YYYY-MM-DDTHH:MMZ` or `YYYY-MM-DDTHH:MM:SSZ`",
            text.chars().take(40).collect::<String>()
        ))
    };
    let t = text.trim().strip_suffix('Z').ok_or_else(bad)?;
    let (date, time) = t.split_once('T').ok_or_else(bad)?;
    let num = |s: &str, len: usize| -> Result<i64, WindowRefusal> {
        if s.len() != len || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        s.parse().map_err(|_| bad())
    };
    let mut d = date.split('-');
    let (y, m, day) = match (d.next(), d.next(), d.next(), d.next()) {
        (Some(y), Some(m), Some(day), None) => (num(y, 4)?, num(m, 2)?, num(day, 2)?),
        _ => return Err(bad()),
    };
    let mut c = time.split(':');
    let (h, mi, s) = match (c.next(), c.next(), c.next(), c.next()) {
        (Some(h), Some(mi), None, None) => (num(h, 2)?, num(mi, 2)?, 0),
        (Some(h), Some(mi), Some(s), None) => (num(h, 2)?, num(mi, 2)?, num(s, 2)?),
        _ => return Err(bad()),
    };
    if !(1..=12).contains(&m)
        || day < 1
        || day > days_in_month(y, m as u32) as i64
        || h > 23
        || mi > 59
        || s > 59
    {
        return Err(bad());
    }
    Ok(days_from_civil(y, m as u32, day as u32) * 86_400 + h * 3600 + mi * 60 + s)
}

/// A length a person wrote: whole seconds, or a number then `s`, `m`, `h`
/// or `d`, joined: `90m`, `1h30m`.
pub fn parse_length(text: &str) -> Result<i64, WindowRefusal> {
    let bad = || {
        WindowRefusal::Input(format!(
            "`{}` is not a length: seconds, or like `90m`, `2h`, `1h30m` (units s m h d)",
            text.chars().take(40).collect::<String>()
        ))
    };
    let t = text.trim();
    if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) {
        return t.parse().map_err(|_| bad());
    }
    let (mut total, mut n, mut any) = (0i64, String::new(), false);
    for ch in t.chars() {
        if ch.is_ascii_digit() {
            n.push(ch);
            continue;
        }
        let unit = match ch {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            _ => return Err(bad()),
        };
        let v: i64 = n.parse().map_err(|_| bad())?;
        total = total
            .checked_add(v.checked_mul(unit).ok_or_else(bad)?)
            .ok_or_else(bad)?;
        n.clear();
        any = true;
    }
    if !n.is_empty() || !any {
        return Err(bad());
    }
    Ok(total)
}

/// Seconds as a person reads a length: `1h30m`, `45s`.
pub fn format_length(secs: i64) -> String {
    if secs <= 0 {
        return format!("{secs}s");
    }
    let mut out = String::new();
    let mut rest = secs;
    for (unit, name) in [(86_400, "d"), (3600, "h"), (60, "m"), (1, "s")] {
        if rest >= unit {
            out.push_str(&format!("{}{name}", rest / unit));
            rest %= unit;
        }
    }
    out
}

// ── cron ───────────────────────────────────────────────────────────────

/// A standard 5-field cron, in UTC: minute, hour, day of month, month, day
/// of week. Each field takes `*`, a number, `a-b`, a list joined by `,`,
/// and a step `/n` after `*`, a range or a number. Months take `jan` to
/// `dec`, days of the week `sun` to `sat`, and 7 is Sunday as 0 is. When
/// both day fields are restricted, a day matches either, as cron does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cron {
    minutes: Vec<u32>,
    hours: Vec<u32>,
    dom: u64,
    months: u64,
    dow: u64,
    dom_any: bool,
    dow_any: bool,
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

impl Cron {
    pub fn parse(text: &str) -> Result<Cron, WindowRefusal> {
        let fields: Vec<&str> = text.split_whitespace().collect();
        let [mi, h, dom, mo, dow] = fields.as_slice() else {
            return Err(WindowRefusal::Input(format!(
                "a cron has 5 fields (minute hour day-of-month month day-of-week, UTC); \
                 `{}` has {}",
                text.trim(),
                fields.len()
            )));
        };
        let bits = |f: &str, name: &str, lo: u32, hi: u32, names: &[&str], base: u32| {
            field(f, lo, hi, names, base)
                .map_err(|why| WindowRefusal::Input(format!("the cron's {name} field `{f}` {why}")))
        };
        let list = |b: u64| (0..64).filter(|i| b & (1 << i) != 0).collect::<Vec<u32>>();
        let mut dow_bits = bits(dow, "day-of-week", 0, 7, &DAYS, 0)?;
        if dow_bits & (1 << 7) != 0 {
            dow_bits = (dow_bits & !(1 << 7)) | 1;
        }
        Ok(Cron {
            minutes: list(bits(mi, "minute", 0, 59, &[], 0)?),
            hours: list(bits(h, "hour", 0, 23, &[], 0)?),
            dom: bits(dom, "day-of-month", 1, 31, &[], 0)?,
            months: bits(mo, "month", 1, 12, &MONTHS, 1)?,
            dow: dow_bits,
            dom_any: dom.starts_with('*'),
            dow_any: dow.starts_with('*'),
        })
    }

    fn day_matches(&self, day: i64) -> bool {
        let (_, m, d) = civil_from_days(day);
        if self.months & (1 << m) == 0 {
            return false;
        }
        // 1970-01-01 was a Thursday.
        let wd = (day + 4).rem_euclid(7) as u32;
        let dom = self.dom & (1 << d) != 0;
        let dow = self.dow & (1 << wd) != 0;
        if self.dom_any || self.dow_any {
            dom && dow
        } else {
            dom || dow
        }
    }

    /// The minutes of a matching day it fires at, in order.
    fn day_minutes(&self) -> Vec<i64> {
        let mut out = Vec::with_capacity(self.hours.len() * self.minutes.len());
        for h in &self.hours {
            for m in &self.minutes {
                out.push(i64::from(*h) * 60 + i64::from(*m));
            }
        }
        out
    }

    /// Each time from `from` (inclusive) to `to` (exclusive), at most
    /// `cap` of them.
    pub fn expand(&self, from: i64, to: i64, cap: usize) -> Vec<i64> {
        let mut out = Vec::new();
        let minutes = self.day_minutes();
        let mut day = from.div_euclid(86_400);
        let last = to.div_euclid(86_400);
        while day <= last {
            if self.day_matches(day) {
                for m in &minutes {
                    let t = day * 86_400 + m * 60;
                    if t >= from && t < to {
                        if out.len() >= cap {
                            return out;
                        }
                        out.push(t);
                    }
                }
            }
            day += 1;
        }
        out
    }

    /// How many times from `from` to `to`, counted by day.
    pub fn count(&self, from: i64, to: i64) -> usize {
        let per_day = self.day_minutes().len();
        let (first, last) = (from.div_euclid(86_400), to.div_euclid(86_400));
        (first..=last).filter(|d| self.day_matches(*d)).count() * per_day
    }

    /// The shortest gap between two of its times, in seconds, over 8 years
    /// from 2024, which hold two leap days. `None` when it gives no time
    /// there.
    ///
    /// Every matching day has the same minutes, so the gap is the shorter
    /// of the closest two minutes in a day, and the closest two matching
    /// days less the day's span.
    pub fn shortest_gap(&self) -> Option<i64> {
        let minutes = self.day_minutes();
        let (first, last) = (*minutes.first()?, *minutes.last()?);
        let within = minutes.windows(2).map(|w| w[1] - w[0]).min();
        let start = days_from_civil(2024, 1, 1);
        let mut prev: Option<i64> = None;
        let mut closest: Option<i64> = None;
        for day in start..start + 8 * 366 {
            if self.day_matches(day) {
                if let Some(p) = prev {
                    let g = day - p;
                    closest = Some(closest.map_or(g, |c| c.min(g)));
                }
                prev = Some(day);
            }
        }
        prev?;
        let across = closest.map(|d| d * 1440 - last + first);
        [within, across].into_iter().flatten().min().map(|m| m * 60)
    }
}

/// One cron field as a bit set over `lo..=hi`.
fn field(f: &str, lo: u32, hi: u32, names: &[&str], base: u32) -> Result<u64, String> {
    let value = |s: &str| -> Result<u32, String> {
        let lower = s.to_ascii_lowercase();
        if let Some(i) = names.iter().position(|n| *n == lower) {
            return Ok(i as u32 + base);
        }
        let n: u32 = s
            .parse()
            .map_err(|_| format!("has `{s}`, which is not a number from {lo} to {hi}"))?;
        if n < lo || n > hi {
            return Err(format!("has {n}, outside {lo} to {hi}"));
        }
        Ok(n)
    };
    let mut bits = 0u64;
    for item in f.split(',') {
        let (range, step) = match item.split_once('/') {
            Some((r, s)) => {
                let s: u32 =
                    s.parse().ok().filter(|s| *s > 0).ok_or_else(|| {
                        format!("has the step `/{s}`, which is not a number above 0")
                    })?;
                (r, s)
            }
            None => (item, 1),
        };
        let (a, b) = if range == "*" {
            (lo, hi)
        } else if let Some((a, b)) = range.split_once('-') {
            (value(a)?, value(b)?)
        } else if item.contains('/') {
            (value(range)?, hi)
        } else {
            let v = value(range)?;
            (v, v)
        };
        if a > b {
            return Err(format!("has the range {a}-{b}, which runs backwards"));
        }
        let mut v = a;
        while v <= b {
            bits |= 1 << v;
            v += step;
        }
    }
    if bits == 0 {
        return Err("is empty".into());
    }
    Ok(bits)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_schedule_d(s: &Schedule, now: i64) -> Result<(), WindowRefusal> {
        check_schedule(s, now, &WindowLimits::default())
    }

    fn check_message_d(text: &str) -> Result<String, WindowRefusal> {
        check_message(text, WindowLimits::default().max_message_chars)
    }

    #[test]
    fn the_window_caps_are_settings_with_their_old_defaults() {
        let d = WindowLimits::default();
        assert_eq!(
            (
                d.max_message_chars,
                d.max_reason_chars,
                d.max_id_chars,
                d.max_tenants
            ),
            (2_000, 500, 64, 1_000)
        );
        assert_eq!(
            (d.list_months, d.max_times_per_window, d.max_times),
            (12, 20_000, 100_000)
        );
        assert_eq!(setting_name("list-months"), Some(LIST_MONTHS_SETTING));
        assert_eq!(
            check_setting(LIST_MONTHS_SETTING, Some("18")).unwrap(),
            Some("18".into())
        );
        let e = check_setting(LIST_MONTHS_SETTING, Some("0"))
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("windows.list_months") && e.contains("ordo versions set"),
            "{e}"
        );
        assert!(check_setting("windows.nope", Some("1")).is_err());
    }

    #[test]
    fn utc_times_read_and_print_back() {
        let t = parse_utc("2026-11-04T02:00Z").unwrap();
        assert_eq!(format_utc(t), "2026-11-04T02:00:00Z");
        assert_eq!(parse_utc("2026-11-04T02:00:00Z").unwrap(), t);
        assert_eq!(parse_utc("1970-01-01T00:00:00Z").unwrap(), 0);
        assert!(parse_utc("2026-02-30T00:00Z").is_err());
        assert!(parse_utc("2026-11-04 02:00").is_err());
        assert!(parse_utc("2026-11-04T02:00+01:00").is_err());
    }

    #[test]
    fn lengths_read_and_print_back() {
        assert_eq!(parse_length("90m").unwrap(), 5400);
        assert_eq!(parse_length("1h30m").unwrap(), 5400);
        assert_eq!(parse_length("7200").unwrap(), 7200);
        assert!(parse_length("2 hours").is_err());
        assert!(parse_length("h").is_err());
        assert_eq!(format_length(5400), "1h30m");
    }

    #[test]
    fn the_span_is_twelve_months_each_way() {
        let now = parse_utc("2028-02-29T12:00Z").unwrap();
        let (from, to) = span(now, 12);
        assert_eq!(format_utc(from), "2027-02-28T12:00:00Z");
        assert_eq!(format_utc(to), "2029-02-28T12:00:00Z");
    }

    #[test]
    fn a_cron_expands_in_utc() {
        // Sundays at 02:00.
        let c = Cron::parse("0 2 * * sun").unwrap();
        let from = parse_utc("2026-11-01T00:00Z").unwrap();
        let to = parse_utc("2026-11-16T00:00Z").unwrap();
        let times: Vec<String> = c
            .expand(from, to, 100)
            .into_iter()
            .map(format_utc)
            .collect();
        assert_eq!(
            times,
            vec![
                "2026-11-01T02:00:00Z",
                "2026-11-08T02:00:00Z",
                "2026-11-15T02:00:00Z"
            ]
        );
        assert_eq!(c.count(from, to), 3);
        assert_eq!(c.shortest_gap(), Some(7 * 86_400));
        // 7 is Sunday too.
        assert_eq!(Cron::parse("0 2 * * 7").unwrap(), c);
    }

    #[test]
    fn steps_lists_and_both_day_fields() {
        let c = Cron::parse("*/15 1-2 * * *").unwrap();
        assert_eq!(c.day_minutes().len(), 8);
        assert_eq!(c.shortest_gap(), Some(15 * 60));
        // The 1st or any Monday, as cron reads two restricted day fields.
        let c = Cron::parse("0 0 1 * mon").unwrap();
        let from = parse_utc("2026-06-01T00:00Z").unwrap();
        let to = parse_utc("2026-07-01T00:00Z").unwrap();
        // June 2026: the 1st is a Monday, then the 8th, 15th, 22nd, 29th.
        assert_eq!(c.expand(from, to, 100).len(), 5);
        // Across days: 23:00 and 01:00 are 2 hours apart.
        assert_eq!(
            Cron::parse("0 1,23 * * *").unwrap().shortest_gap(),
            Some(7200)
        );
    }

    #[test]
    fn a_bad_cron_says_which_field() {
        let e = Cron::parse("0 25 * * *").unwrap_err().to_string();
        assert!(e.contains("hour") && e.contains("25"), "{e}");
        let e = Cron::parse("0 2 * *").unwrap_err().to_string();
        assert!(e.contains("5 fields"), "{e}");
        let e = Cron::parse("*/0 * * * *").unwrap_err().to_string();
        assert!(e.contains("step"), "{e}");
        assert!(Cron::parse("0 0 31 apr *")
            .unwrap()
            .shortest_gap()
            .is_none());
    }

    #[test]
    fn a_schedule_is_checked() {
        let now = parse_utc("2026-11-04T00:00Z").unwrap();
        let range = |a: &str, b: &str| Schedule::Range {
            start: parse_utc(a).unwrap(),
            end: parse_utc(b).unwrap(),
        };
        assert!(check_schedule_d(&range("2026-11-20T02:00Z", "2026-11-20T04:00Z"), now).is_ok());
        let e = check_schedule_d(&range("2026-11-20T04:00Z", "2026-11-20T02:00Z"), now)
            .unwrap_err()
            .to_string();
        assert!(e.contains("ends after it starts"), "{e}");
        let cron = |c: &str, l: i64| Schedule::Cron {
            cron: c.into(),
            length: l,
        };
        assert!(check_schedule_d(&cron("0 2 * * sun", 7200), now).is_ok());
        let e = check_schedule_d(&cron("0 2 * * *", 86_400), now)
            .unwrap_err()
            .to_string();
        assert!(e.contains("shortest gap"), "{e}");
        let e = check_schedule_d(&cron("0 2 * * *", 0), now)
            .unwrap_err()
            .to_string();
        assert!(e.contains("more than 0"), "{e}");
        let e = check_schedule_d(&cron("*/5 * * * *", 60), now)
            .unwrap_err()
            .to_string();
        assert!(e.contains("20000"), "{e}");
        let e = check_schedule_d(&cron("0 0 31 apr *", 60), now)
            .unwrap_err()
            .to_string();
        assert!(e.contains("no time"), "{e}");
    }

    #[test]
    fn a_target_is_one_of_three_rules() {
        let t = |k: &str, ids: &[&str]| {
            Target::parse(k, &ids.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(t("all", &[]).unwrap(), Target::All);
        assert!(t("all", &["spc_a"]).is_err());
        assert!(t("only", &[]).is_err());
        let except = t("except", &["spc_a"]).unwrap();
        assert!(!except.covers("spc_a"));
        // A tenant made later is covered: the rule is stored.
        assert!(except.covers("spc_later"));
        assert!(t("only", &["spc_a"]).unwrap().covers("spc_a"));
        assert!(!t("only", &["spc_a"]).unwrap().covers("spc_b"));
        let e = t("whitelist", &[]).unwrap_err().to_string();
        assert!(e.contains("`all`, `only` or `except`"), "{e}");
    }

    #[test]
    fn a_message_is_capped_and_kept_as_written() {
        assert_eq!(
            check_message_d("**Upgrade**\nback at 4").unwrap(),
            "**Upgrade**\nback at 4"
        );
        let e = check_message_d(&"x".repeat(2_001)).unwrap_err().to_string();
        assert!(e.contains("at most 2000"), "{e}");
        assert!(check_message_d("  ").is_err());
    }
}
