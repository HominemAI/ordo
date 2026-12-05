//! The deployment's setting for linking by claim, `ORDO_AUTH_LINKING` and
//! its window ([`super::claim`] is the routes).
//!
//! A leaf of `auth`: it names no route, so the state that holds it does not
//! reach one.

/// The setting that switches linking by claim on or off.
pub const SETTING: &str = "ORDO_AUTH_LINKING";
/// The setting for the window between the two ceremonies.
pub const SECS_SETTING: &str = "ORDO_AUTH_LINKING_SECS";
/// The window when [`SECS_SETTING`] is unset (`plan-auth-federated.md` §2.5).
pub const DEFAULT_SECS: u64 = 300;
/// The shortest and longest window the setting takes.
pub const MIN_SECS: u64 = 60;
pub const MAX_SECS: u64 = 900;

/// The deployment's linking setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Linking {
    /// `ORDO_AUTH_LINKING`: `on` (the default) or `off`. Off restores the
    /// rule before step 7: a second sign-in is added only with a passkey's
    /// fresh presence.
    pub on: bool,
    /// `ORDO_AUTH_LINKING_SECS`: how long after the first ceremony the
    /// second may land.
    pub window_secs: u64,
}

impl Default for Linking {
    fn default() -> Linking {
        Linking {
            on: true,
            window_secs: DEFAULT_SECS,
        }
    }
}

/// Read `ORDO_AUTH_LINKING` and `ORDO_AUTH_LINKING_SECS`. A refusal names
/// the variable and says what it takes.
pub fn from_vars(env: &dyn Fn(&str) -> Option<String>) -> Result<Linking, (&'static str, String)> {
    let set = |k: &str| env(k).filter(|v| !v.trim().is_empty());
    // The one on/off reader (AGENTS.md rule 9).
    let on = ordo_env::switch_from(set(SETTING).as_deref(), true).map_err(|e| (SETTING, e))?;
    let window_secs = match set(SECS_SETTING) {
        None => DEFAULT_SECS,
        Some(raw) => match raw.trim().parse::<u64>() {
            Ok(n) if (MIN_SECS..=MAX_SECS).contains(&n) => n,
            _ => {
                return Err((
                    SECS_SETTING,
                    format!(
                        "`{raw}` is not {MIN_SECS} to {MAX_SECS} seconds; unset it for the \
                         default, {DEFAULT_SECS}"
                    ),
                ))
            }
        },
    };
    Ok(Linking { on, window_secs })
}
