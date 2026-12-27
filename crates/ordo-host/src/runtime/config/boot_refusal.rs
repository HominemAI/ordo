//! Why the binary refused to start. A leaf: the settings an upgrade
//! tightened build a refusal without naming the configuration reader.

use crate::deploy::LoadRefusal;

/// Why the binary refused to start.
#[derive(Debug)]
#[non_exhaustive]
pub enum BootRefusal {
    /// A required variable is unset. Carries the name and the one-line
    /// reason, because a refusal that names only the variable makes the
    /// operator go and read the source for the *why*.
    Missing {
        var: &'static str,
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
    Engine(String),
    /// §0.3's second `TestProvider` check. Not reachable while
    /// `verify_candidate` asserts the same thing — which is the point of
    /// two independent mechanisms.
    CustodyMismatch,
    Serve(String),
}

impl std::fmt::Display for BootRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BootRefusal::Missing { var, why } => write!(f, "{var} is not set — {why}"),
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

impl From<ordo_env::BadSetting> for BootRefusal {
    fn from(e: ordo_env::BadSetting) -> BootRefusal {
        BootRefusal::Invalid {
            var: e.name,
            detail: e.detail,
        }
    }
}
