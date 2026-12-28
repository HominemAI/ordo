//! Why the binary refused to start. A leaf: the settings an upgrade
//! tightened build a refusal without naming the configuration reader.

use crate::deploy::LoadRefusal;
use crate::settings_needed::Needed;

/// Why the binary refused to start.
#[derive(Debug)]
#[non_exhaustive]
pub enum BootRefusal {
    /// A required variable is unset. Carries the setting, which has a value
    /// to set, and the one-line reason: a refusal that names only the
    /// variable makes the deployment owner read the source for the rest.
    Missing {
        setting: Needed,
        why: String,
    },
    Invalid {
        var: &'static str,
        detail: String,
    },
    /// The pool would not dial. Carries the remedy for the one failure the
    /// server's own text does not name (see [`assemble`]).
    Database(String),
    Custody(ordo_crypto::KeyError),
    /// The platform's own home could not be brought into existence. A
    /// refusal rather than a warning: a deployment with no system space has
    /// nowhere to keep what it knows about itself, and serving anyway would
    /// make that absence a discovery for whoever writes the first
    /// configuration row.
    SystemSpace(crate::provision::ProvisionRefusal),
    Load(LoadRefusal),
    /// The access engine could not be built. The store's fault keeps its
    /// class, which the refresh worker reads.
    Engine(ordo_fault::StoreFault),
    /// §0.3's second `TestProvider` check. Not reachable while
    /// `verify_candidate` asserts the same thing — which is the point of
    /// two independent mechanisms.
    CustodyMismatch,
    Serve(String),
}

impl std::fmt::Display for BootRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BootRefusal::Missing { setting, why } => write!(
                f,
                "{} is not set: {why}. Example: {}",
                setting.name(),
                setting.example()
            ),
            BootRefusal::Invalid { var, detail } => write!(f, "{var}: {detail}"),
            BootRefusal::Database(m) => write!(f, "database: {m}"),
            BootRefusal::Custody(e) => write!(f, "custody: {e}"),
            BootRefusal::SystemSpace(e) => write!(
                f,
                "the system space `{}` could not be created: {e}",
                crate::provision::SYSTEM_SPACE
            ),
            BootRefusal::Load(e) => write!(f, "{e}"),
            BootRefusal::Engine(m) => write!(f, "access engine: {m}"),
            BootRefusal::CustodyMismatch => f.write_str(
                "the loaded program does not seal through this deployment's KeyProvider",
            ),
            BootRefusal::Serve(m) => write!(f, "serve: {m}"),
        }
    }
}

impl std::error::Error for BootRefusal {}

impl BootRefusal {
    /// This refusal as a store's fault, for a caller that is not booting:
    /// the class is kept where the store is what failed.
    pub fn into_fault(self) -> ordo_fault::StoreFault {
        match self {
            BootRefusal::Engine(f) => f.within("access engine"),
            other => ordo_fault::StoreFault::unavailable(other.to_string()),
        }
    }
}

impl From<ordo_env::BadSetting> for BootRefusal {
    fn from(e: ordo_env::BadSetting) -> BootRefusal {
        BootRefusal::Invalid {
            var: e.name,
            detail: e.detail,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings_needed::ALL;

    #[test]
    fn every_missing_setting_is_refused_with_its_name_and_a_value() {
        for &setting in ALL {
            let text = BootRefusal::Missing {
                setting,
                why: "why".into(),
            }
            .to_string();
            assert!(text.starts_with(&format!("{} is not set: why. ", setting.name())));
            assert!(text.ends_with(&format!("Example: {}", setting.example())));
            // The example assigns the setting, or the file form of it.
            assert!(
                setting
                    .example()
                    .starts_with(&format!("{}=", setting.name()))
                    || setting
                        .example()
                        .starts_with(&format!("{}_FILE=", setting.name())),
                "{text}"
            );
            assert!(!text.contains('\u{2014}'), "{text}");
        }
    }
}
