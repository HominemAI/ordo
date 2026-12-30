//! The one reader of a setting that is a number.
//!
//! A number setting is declared once, as a [`Number`]: its name, its unit,
//! its default and the values it takes. Every place that needs it reads it
//! through that declaration, and `ordo-host` checks every declaration at
//! boot, before it dials anything.
//!
//! One rule for a value that cannot be used, everywhere: it is refused, and
//! the refusal ([`BadSetting`]) names the setting, the value given, the
//! values it takes and the default. A value is never clamped into range and
//! never quietly replaced by the default. Unset, or empty, is the default.

use std::fmt;
use std::time::Duration;

/// What a setting's number counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// Things: rows, connections, tries.
    Count,
    Bytes,
    Millis,
    Secs,
    Days,
}

impl Unit {
    /// The word a refusal says, with its leading space.
    fn of(self) -> &'static str {
        match self {
            Unit::Count => "",
            Unit::Bytes => " of bytes",
            Unit::Millis => " of milliseconds",
            Unit::Secs => " of seconds",
            Unit::Days => " of days",
        }
    }
}

/// What holds when the setting is unset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unset {
    /// This number.
    Is(u64),
    /// No number: what happens instead, in a few words.
    Means(&'static str),
}

impl fmt::Display for Unset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Unset::Is(n) => write!(f, "{n}"),
            Unset::Means(words) => f.write_str(words),
        }
    }
}

/// The declaration of one number setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Number {
    pub name: &'static str,
    pub unit: Unit,
    pub unset: Unset,
    /// The least it may be.
    pub floor: u64,
    /// The most it may be; `u64::MAX` is no cap.
    pub cap: u64,
    /// 0 is taken too, below the floor: it turns the thing off.
    pub zero: bool,
    /// What else a refusal says: why the range, or what to set instead.
    pub hint: &'static str,
}

impl Number {
    /// A setting taking any number, `default` when unset.
    pub const fn new(name: &'static str, unit: Unit, default: u64) -> Number {
        Number {
            name,
            unit,
            unset: Unset::Is(default),
            floor: 0,
            cap: u64::MAX,
            zero: false,
            hint: "",
        }
    }

    /// A setting with no number of its own when unset; `means` says what
    /// happens then.
    pub const fn optional(name: &'static str, unit: Unit, means: &'static str) -> Number {
        Number {
            unset: Unset::Means(means),
            ..Number::new(name, unit, 0)
        }
    }

    pub const fn at_least(self, floor: u64) -> Number {
        Number { floor, ..self }
    }

    pub const fn at_most(self, cap: u64) -> Number {
        Number { cap, ..self }
    }

    /// 0 is taken as well as the range: it turns the thing off.
    pub const fn or_zero(self) -> Number {
        Number { zero: true, ..self }
    }

    pub const fn hint(self, hint: &'static str) -> Number {
        Number { hint, ..self }
    }

    /// The values it takes, as `docs/settings.md` writes them. `None` when
    /// any whole number is taken.
    pub fn range(&self) -> Option<String> {
        let range = match (self.floor, self.cap) {
            (0, u64::MAX) => return None,
            (floor, u64::MAX) => format!("{floor} or more"),
            (floor, cap) => format!("{floor} to {cap}"),
        };
        Some(if self.zero {
            format!("0 or {range}")
        } else {
            range
        })
    }

    /// The number `raw` gives: `None` when it is unset or empty.
    pub fn given(&self, raw: Option<&str>) -> Result<Option<u64>, BadSetting> {
        let Some(raw) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
            return Ok(None);
        };
        match raw.parse::<u64>() {
            Ok(n) if (self.floor..=self.cap).contains(&n) || (self.zero && n == 0) => Ok(Some(n)),
            _ => Err(BadSetting {
                name: self.name,
                detail: self.refusal(raw),
            }),
        }
    }

    fn refusal(&self, raw: &str) -> String {
        let range = match (self.floor, self.cap) {
            (0, u64::MAX) => String::new(),
            (floor, u64::MAX) => format!(", {floor} or more"),
            (floor, cap) => format!(" from {floor} to {cap}"),
        };
        let zero = if self.zero { ", or 0" } else { "" };
        let unset = match self.unset {
            Unset::Is(n) => format!("the default, {n}"),
            Unset::Means(words) => words.to_string(),
        };
        let hint = if self.hint.is_empty() {
            String::new()
        } else {
            format!(". {}", self.hint)
        };
        format!(
            "`{raw}` is not a whole number{}{range}{zero}; unset it for {unset}{hint}",
            self.unit.of()
        )
    }

    /// The number in force for `raw`, with the default for an unset one.
    /// An [`Number::optional`] setting has no default, so it reads as its
    /// floor here; read it with [`Number::given`].
    pub fn from_raw(&self, raw: Option<&str>) -> Result<u64, BadSetting> {
        Ok(self.given(raw)?.unwrap_or(self.default()))
    }

    /// The number when unset.
    pub const fn default(&self) -> u64 {
        match self.unset {
            Unset::Is(n) => n,
            Unset::Means(_) => self.floor,
        }
    }

    /// [`Number::given`] from this process's environment.
    pub fn read_given(&self) -> Result<Option<u64>, BadSetting> {
        self.given(std::env::var(self.name).ok().as_deref())
    }

    /// The number in force, from this process's environment.
    pub fn read(&self) -> Result<u64, BadSetting> {
        self.from_raw(std::env::var(self.name).ok().as_deref())
    }

    /// [`Number::read`] as a time, by its unit. A count or a size is taken
    /// as seconds, which no declaration should ask for.
    pub fn read_duration(&self) -> Result<Duration, BadSetting> {
        self.read().map(|n| self.duration(n))
    }

    /// `n` of this setting's unit, as a time.
    pub const fn duration(&self, n: u64) -> Duration {
        match self.unit {
            Unit::Millis => Duration::from_millis(n),
            Unit::Days => Duration::from_secs(n.saturating_mul(86_400)),
            _ => Duration::from_secs(n),
        }
    }

    /// The number in force where no refusal can be answered: a value the
    /// boot has already checked. A server never meets a bad one here, since
    /// it does not start with one. A tool that skipped the check says so on
    /// stderr and runs on the default.
    pub fn checked(&self) -> u64 {
        self.read().unwrap_or_else(|e| {
            eprintln!("  {e}. The default is used here");
            self.default()
        })
    }

    /// [`Number::checked`] as a time, by its unit.
    pub fn checked_duration(&self) -> Duration {
        self.duration(self.checked())
    }

    /// [`Number::checked`] for a setting with no number when unset.
    pub fn checked_given(&self) -> Option<u64> {
        self.read_given().unwrap_or_else(|e| {
            eprintln!("  {e}. It is taken as unset here");
            None
        })
    }
}

/// A setting whose value cannot be used. `Display` names the setting, the
/// value given and what it takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadSetting {
    /// The variable the deployment owner changes.
    pub name: &'static str,
    /// The value given, what is allowed, and what unsetting it does.
    pub detail: String,
}

impl fmt::Display for BadSetting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.name, self.detail)
    }
}

impl std::error::Error for BadSetting {}

/// For the many readers that answer `(setting, why)`.
impl From<BadSetting> for (&'static str, String) {
    fn from(e: BadSetting) -> Self {
        (e.name, e.detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERIOD: Number = Number::new("ORDO_X_SECS", Unit::Secs, 3600)
        .at_least(1)
        .at_most(86_400);

    #[test]
    fn unset_or_empty_is_the_default_and_spaces_are_trimmed() {
        assert_eq!(PERIOD.from_raw(None), Ok(3600));
        assert_eq!(PERIOD.from_raw(Some(" ")), Ok(3600));
        assert_eq!(PERIOD.from_raw(Some(" 60 ")), Ok(60));
        assert_eq!(PERIOD.given(None), Ok(None));
    }

    #[test]
    fn a_bad_or_out_of_range_value_is_refused_naming_setting_value_range_and_default() {
        for raw in ["abc", "0", "86401", "-1", "1.5", "60s"] {
            let e = PERIOD.from_raw(Some(raw)).unwrap_err();
            assert_eq!(
                e.to_string(),
                format!(
                    "ORDO_X_SECS: `{raw}` is not a whole number of seconds from 1 to 86400; \
                     unset it for the default, 3600"
                )
            );
        }
    }

    #[test]
    fn a_setting_with_no_number_says_what_unset_means_and_its_hint() {
        const MAX: Number = Number::optional("ORDO_X_MAX", Unit::Count, "no ceiling")
            .at_least(1)
            .hint("0 would refuse everything");
        assert_eq!(MAX.given(None), Ok(None));
        assert_eq!(
            MAX.given(Some("0")).unwrap_err().detail,
            "`0` is not a whole number, 1 or more; unset it for no ceiling. 0 would refuse \
             everything"
        );
    }

    #[test]
    fn the_range_reads_as_the_settings_doc_writes_it() {
        assert_eq!(PERIOD.range().as_deref(), Some("1 to 86400"));
        assert_eq!(
            PERIOD.at_most(u64::MAX).range().as_deref(),
            Some("1 or more")
        );
        assert_eq!(Number::new("ORDO_X", Unit::Count, 5).range(), None);
    }

    #[test]
    fn a_setting_that_0_turns_off_takes_0_and_still_refuses_what_is_under_its_floor() {
        let max = Number::new("ORDO_X_SECS", Unit::Secs, 900)
            .at_least(5)
            .at_most(86_400)
            .or_zero();
        assert_eq!(max.from_raw(Some("0")), Ok(0));
        assert_eq!(max.from_raw(Some("5")), Ok(5));
        assert_eq!(max.range().as_deref(), Some("0 or 5 to 86400"));
        assert_eq!(
            max.from_raw(Some("4")).unwrap_err().detail,
            "`4` is not a whole number of seconds from 5 to 86400, or 0; unset it for the \
             default, 900"
        );
    }

    #[test]
    fn a_time_is_read_by_its_unit() {
        let ms = Number::new("ORDO_X_MS", Unit::Millis, 250);
        assert_eq!(ms.duration(250), Duration::from_millis(250));
        let days = Number::new("ORDO_X_DAYS", Unit::Days, 2);
        assert_eq!(days.duration(2), Duration::from_secs(172_800));
    }
}
