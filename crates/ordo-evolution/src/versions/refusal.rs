//! The one error of [`Versions`], [`VersionRefusal`], and what a caller can do
//! about it ([`Remedy`]).

use ordo_api::{ErrorCode, ExecError};
use ordo_exec::registry::RegistryRefusal;
use ordo_exec::PoolError;
use ordo_fault::FaultClass;

use super::settings::command_of;
use super::*;
use crate::tree_places::PlacesRefusal;

/// What a caller can do about a [`VersionRefusal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Remedy {
    /// Try again later; nothing about the request was wrong.
    Retry,
    /// Refused, and refused again until the stored versions change.
    Refuse,
    /// The input named something wrong; fix it and send again.
    FixInput,
}

/// The one error of [`Versions`] (rule 9). Each variant keeps its cause
/// and says what the caller can do ([`VersionRefusal::remedy`]).
#[derive(Debug)]
#[non_exhaustive]
pub enum VersionRefusal {
    /// Nothing is stored under this version. Fix the input: the stored
    /// versions are listed by `std.deployment.versions`.
    UnknownVersion(String),
    /// This version is stored with different bytes. Refused, for
    /// [`RegistryRefusal::VersionCollision`]'s reason.
    Collision { version: String },
    /// A setting names a version that is not stored. The deployment owner
    /// fixes the setting; the refusal names it and the value.
    Setting {
        setting: &'static str,
        value: String,
        stored: Vec<String>,
        /// What else the deployment owner may do, after "Set it to one of
        /// them, ".
        hint: &'static str,
    },
    /// No version is stored under the name or `#n` a person gave. Fix the
    /// input; `stored` names every version there is, `#n · name`.
    NotStored { asked: String, stored: Vec<String> },
    /// A label that is empty, longer than `limits.label_chars`, or more than
    /// one line. Fix the input.
    Label(String),
    /// A git commit that is not one. Fix the input.
    GitCommit(String),
    /// The version is revoked (D8), so it is not activated, rolled back
    /// to, pinned or given to new tenants. `setting` is set when
    /// `versions.new_tenant` named it.
    Revoked {
        named: String,
        mark: Box<Revocation>,
        setting: Option<&'static str>,
    },
    /// The active version, revoked with no `--move-to` (ask 18).
    /// `candidates` names every stored version that is not revoked.
    RevokeActive {
        named: String,
        candidates: Vec<String>,
    },
    /// `--move-to` that cannot be used: the version itself, or a version
    /// that is not active. Fix the input.
    MoveTo(String),
    /// A revoke of a version already revoked. The mark there stays.
    AlreadyRevoked {
        named: String,
        mark: Box<Revocation>,
    },
    /// An unrevoke of a version that is not revoked.
    NotRevoked { named: String },
    /// A revoke of the version `versions.new_tenant` names. Revoked, it
    /// would leave new tenants unpinned, so the setting changes first.
    NamedBySetting {
        named: String,
        setting: &'static str,
    },
    /// A reason that is empty or longer than `limits.reason_chars`. Fix the
    /// input.
    Reason(String),
    /// A pin of a tenant there is none of, or one that serves nothing
    /// (`failed`, `reaped`). Fix the input.
    NoTenant { space: String },
    /// A move off a revoked version for a tenant whose version is not
    /// revoked. Nothing to move.
    NotOnRevoked {
        space: String,
        version: Option<String>,
    },
    /// The target a move off a revoked version would take is revoked
    /// itself. Ordo never picks another (ruled 2026-11-05); the deployment
    /// owner names one, or lifts the mark.
    TargetRevoked {
        space: String,
        named: String,
        source: TargetSource,
        mark: Box<Revocation>,
    },
    /// A pin target `versions.served` leaves out. Fix the input, or add
    /// it to the setting.
    NotServed {
        named: String,
        version: String,
        list: Vec<String>,
    },
    /// A pin target stored before `versions.minimum`.
    BelowMinimum { named: String, minimum: String },
    /// `versions.served` leaves out a version tenants are pinned to: the
    /// change is refused, naming the value to add.
    Stranded {
        version: String,
        tenants: u64,
        list: Vec<String>,
    },
    /// `versions.minimum` names a version stored after the active one, so
    /// every tenant on the active version would count as below it and no
    /// move could land: the change is refused, naming the active version.
    MinimumAboveActive { minimum: String, active: String },
    /// A production deployment pins only a version that arrived through the
    /// promotion gate (`crate::promotion`). The text says which, and the
    /// command that promotes it.
    NotPromoted(String),
    /// **One deployment-wide rollout at a time** (ruled 2026-11-23, Q3):
    /// an activation while rollout `id` to `target` is open is refused,
    /// naming `ordo rollout status` and `ordo rollout abort`. Moving one
    /// tenant on its own is never refused for this.
    RolloutOpen { id: i64, target: String },
    /// A restored database is at a version this deployment does not store
    /// (§2.9, increment 17). `newer` when it is newer than every stored
    /// version. Refused until the version is stored here.
    RestoreNotStored {
        version: String,
        newer: bool,
        stored: Vec<String>,
    },
    /// A load guard's value that is not a duration. Fix the input.
    Guard {
        setting: &'static str,
        value: String,
    },
    /// A tenant in a move with dual writes (increment 11a): its pin moves
    /// only through the move's own commands, which keep both shapes
    /// current. The text names them.
    Moving {
        space: String,
        from: String,
        to: String,
        phase: String,
    },
    /// A revert or a soak's close for a tenant with no move with dual
    /// writes open. Fix the input.
    NoMove { space: String },
    /// **A tenant a build holds** (increment 16): only the build moves it.
    /// The text names `ordo tenant-builds leave`.
    InBuild {
        space: String,
        build: String,
        version: String,
    },
    /// The pin would take a space onto a tree whose rows could not be
    /// placed with its writes held (`crate::tree_places`): a broken tree,
    /// a hold past its bound, a database not reached. No pin moved.
    Places(Box<PlacesRefusal>),
    /// The database. Its class says whether a retry can help.
    Store(PoolError),
}

/// A database fault on the way stays the client's own.
impl From<PlacesRefusal> for VersionRefusal {
    fn from(e: PlacesRefusal) -> VersionRefusal {
        match e {
            PlacesRefusal::Store(e) => VersionRefusal::Store(e),
            PlacesRefusal::Registry(e) => e.into(),
            other => VersionRefusal::Places(Box::new(other)),
        }
    }
}

impl VersionRefusal {
    pub fn remedy(&self) -> Remedy {
        match self {
            VersionRefusal::UnknownVersion(_)
            | VersionRefusal::Setting { .. }
            | VersionRefusal::NotStored { .. }
            | VersionRefusal::Label(_)
            | VersionRefusal::GitCommit(_)
            | VersionRefusal::RevokeActive { .. }
            | VersionRefusal::MoveTo(_)
            | VersionRefusal::Reason(_)
            | VersionRefusal::NamedBySetting { .. }
            | VersionRefusal::NoTenant { .. }
            | VersionRefusal::TargetRevoked { .. }
            | VersionRefusal::NotServed { .. }
            | VersionRefusal::BelowMinimum { .. }
            | VersionRefusal::NotPromoted(_)
            | VersionRefusal::Stranded { .. }
            | VersionRefusal::MinimumAboveActive { .. }
            | VersionRefusal::Guard { .. }
            | VersionRefusal::Revoked {
                setting: Some(_), ..
            } => Remedy::FixInput,
            VersionRefusal::Collision { .. }
            | VersionRefusal::Revoked { .. }
            | VersionRefusal::AlreadyRevoked { .. }
            | VersionRefusal::NotOnRevoked { .. }
            | VersionRefusal::NotRevoked { .. }
            | VersionRefusal::RestoreNotStored { .. }
            | VersionRefusal::Moving { .. }
            | VersionRefusal::RolloutOpen { .. }
            | VersionRefusal::InBuild { .. } => Remedy::Refuse,
            VersionRefusal::NoMove { .. } => Remedy::FixInput,
            VersionRefusal::Places(e) if e.transient() => Remedy::Retry,
            VersionRefusal::Places(_) => Remedy::Refuse,
            VersionRefusal::Store(e) => match e.class() {
                // A broken store is the deployment's to mend, and the
                // same call may pass once it is.
                FaultClass::Busy | FaultClass::Retryable | FaultClass::Broken => Remedy::Retry,
                _ => Remedy::Refuse,
            },
        }
    }

    /// The fault class, for a caller that answers a store's typed fault
    /// its own way. Every refusal that is not the database's is `Refused`.
    pub fn class(&self) -> FaultClass {
        match self {
            VersionRefusal::Store(e) => e.class(),
            VersionRefusal::Places(e) if e.transient() => FaultClass::Retryable,
            _ => FaultClass::Refused,
        }
    }

    /// A database that has never had the table asked for: a deployment no
    /// apply has reached, which a reader answers as empty.
    pub fn is_missing_table(&self) -> bool {
        matches!(self, VersionRefusal::Store(e) if e.is_missing_table())
    }

    /// **The one place a `VersionRefusal` becomes a door answer.** `what`
    /// says what was being done, and leads the message.
    pub fn to_exec_error(&self, what: &str) -> ExecError {
        let message = format!("{what}: {self}");
        match self {
            VersionRefusal::UnknownVersion(_) | VersionRefusal::NotStored { .. } => {
                ExecError::new(ErrorCode::NotFound, message)
            }
            // A setting's value that is refused is the caller's input,
            // now that a setting is changed at the door (2026-11-05).
            VersionRefusal::Label(_)
            | VersionRefusal::GitCommit(_)
            | VersionRefusal::MoveTo(_)
            | VersionRefusal::Reason(_)
            | VersionRefusal::Setting { .. }
            | VersionRefusal::Guard { .. }
            | VersionRefusal::Stranded { .. }
            | VersionRefusal::MinimumAboveActive { .. } => {
                ExecError::new(ErrorCode::InvalidParam, message)
            }
            VersionRefusal::Collision { .. } | VersionRefusal::AlreadyRevoked { .. } => {
                ExecError::new(ErrorCode::Duplicate, message)
            }
            // The deployment's program refused, as `apply_refused` is: the
            // same call lands once the mark is lifted or the move named.
            VersionRefusal::Revoked { .. }
            | VersionRefusal::RevokeActive { .. }
            | VersionRefusal::TargetRevoked { .. }
            | VersionRefusal::NotServed { .. }
            | VersionRefusal::BelowMinimum { .. }
            | VersionRefusal::NotPromoted(_)
            | VersionRefusal::RolloutOpen { .. }
            | VersionRefusal::RestoreNotStored { .. }
            | VersionRefusal::InBuild { .. }
            | VersionRefusal::NamedBySetting { .. }
            | VersionRefusal::Moving { .. } => ExecError::new(ErrorCode::ApplyRefused, message),
            VersionRefusal::NotRevoked { .. }
            | VersionRefusal::NoMove { .. }
            | VersionRefusal::NoTenant { .. }
            | VersionRefusal::NotOnRevoked { .. } => ExecError::new(ErrorCode::NotFound, message),
            VersionRefusal::Places(e) => e.to_exec_error(what),
            VersionRefusal::Store(e) => {
                ExecError::of_fault(e.class(), ErrorCode::SpaceUnavailable, message)
            }
        }
    }
}

impl std::fmt::Display for VersionRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VersionRefusal::Places(e) => write!(f, "{e}"),
            VersionRefusal::RestoreNotStored {
                version,
                newer: true,
                stored,
            } => write!(
                f,
                "the restored database is at {version}, newer than every version this \
                 deployment stores ({}). Store {version} first (`ordo apply` its source, or \
                 `ordo promote {version} --reason \"...\"`), then run `ordo restore --record` again",
                stored.join(", ")
            ),
            VersionRefusal::RestoreNotStored {
                version, stored, ..
            } => write!(
                f,
                "the restored database is at {version}, which this deployment does not store \
                 (stored: {}). Bring it here first (`ordo promote {version} --reason \"...\"` from the \
                 environment that holds it, or `ordo apply` its source), then run `ordo \
                 restore --record` again",
                stored.join(", ")
            ),
            VersionRefusal::Guard { setting, value } => write!(
                f,
                "`{setting}` is {}, not `{value}`. Set it with `{} <value> --reason \"...\"`",
                guard_form(setting),
                command_of(setting)
            ),
            // The registry's own words, so a refusal reads the same moved.
            VersionRefusal::UnknownVersion(v) => {
                write!(f, "{}", RegistryRefusal::UnknownVersion(v.clone()))
            }
            VersionRefusal::Collision { version } => write!(
                f,
                "{}",
                RegistryRefusal::VersionCollision {
                    version: version.clone()
                }
            ),
            VersionRefusal::Setting {
                setting,
                value,
                stored,
                hint,
            } => write!(
                f,
                "{setting} `{value}` names no stored version. Stored: {}. Set it to one of \
                 them with `{} <version>`, {hint}",
                if stored.is_empty() {
                    "none".to_string()
                } else {
                    stored.join(", ")
                },
                command_of(setting)
            ),
            VersionRefusal::NotStored { asked, stored } => write!(
                f,
                "no version is stored under `{asked}`. Stored: {}",
                if stored.is_empty() {
                    "none".to_string()
                } else {
                    stored.join(", ")
                }
            ),
            VersionRefusal::Label(why) => write!(f, "label refused: {why}"),
            VersionRefusal::GitCommit(why) => write!(f, "git commit refused: {why}"),
            VersionRefusal::Revoked {
                named,
                mark,
                setting,
            } => {
                write!(
                    f,
                    "version_revoked: {named} was revoked by {} at {}: \"{}\". \
                     `ordo versions unrevoke {} --reason \"...\"` lifts the mark",
                    mark.actor,
                    utc_minute(mark.at),
                    mark.reason,
                    mark.version
                )?;
                if let Some(setting) = setting {
                    write!(
                        f,
                        ". {setting} names it: `{} <version> --reason \"...\"` names one that is not \
                         revoked, or `--clear` in place of the version starts new tenants on the active version",
                        command_of(setting)
                    )?;
                }
                Ok(())
            }
            VersionRefusal::RevokeActive { named, candidates } => write!(
                f,
                "revoke_needs_move_to: {named} is the active version, and every tenant is \
                 on it. Name where they go with `--move-to <version>` (`moveTo` on \
                 `std.deployment.revoke`); Ordo never picks one. Stored and not revoked: {}",
                if candidates.is_empty() {
                    "none".to_string()
                } else {
                    candidates.join(", ")
                }
            ),
            VersionRefusal::MoveTo(why) => write!(f, "--move-to refused: {why}"),
            VersionRefusal::AlreadyRevoked { named, mark } => write!(
                f,
                "already_revoked: {named} was revoked by {} at {}: \"{}\". The mark stays \
                 as it is",
                mark.actor,
                utc_minute(mark.at),
                mark.reason
            ),
            VersionRefusal::NotRevoked { named } => write!(
                f,
                "not_revoked: {named} carries no revoke mark; `ordo versions revoked` lists \
                 the versions that do"
            ),
            VersionRefusal::Reason(why) => write!(f, "reason refused: {why}"),
            VersionRefusal::NamedBySetting { named, setting } => write!(
                f,
                "revoke_named_by_setting: {setting} names {named}, so new tenants start on \
                 it. Set another with `{cmd} <version> --reason \"...\"`, or `{cmd} --clear --reason \"...\"` to start them on \
                 the active version, then revoke",
                cmd = command_of(setting)
            ),
            VersionRefusal::Moving {
                space,
                from,
                to,
                phase,
            } => write!(
                f,
                "tenant_moving: tenant `{space}` is moving from {from} to {to} with dual writes \
                 ({phase}), and its pin moves only through the move. Finish it with `ordo \
                 evolve --tenant {space}`, revert it in its soak with `ordo evolve --tenant \
                 {space} --revert`, or close the soak with `ordo evolve --tenant {space} \
                 --close-soak`"
            ),
            VersionRefusal::NoMove { space } => write!(
                f,
                "no_move: tenant `{space}` has no move with dual writes open, so there is no \
                 soak to revert or close. `ordo fleet --host <h>` shows each tenant's move; \
                 `ordo evolve --tenant {space} --to <version>` starts one"
            ),
            VersionRefusal::NoTenant { space } => write!(
                f,
                "no_tenant: no tenant `{space}` is provisioning, active or paused here, so \
                 there is no pin to move. `ordo fleet --host <h>` names them"
            ),
            VersionRefusal::NotOnRevoked { space, version } => write!(
                f,
                "not_on_revoked: tenant `{space}` is on {}, which is not revoked or below \
                 {MINIMUM_SETTING}, so there is nothing to move it off. `ordo versions pin \
                 {space} <version>` moves it anyway",
                version.as_deref().unwrap_or("no version")
            ),
            VersionRefusal::TargetRevoked {
                space,
                named,
                source,
                mark,
            } => {
                write!(
                    f,
                    "move_target_revoked: tenant `{space}` would move to {named}, which was \
                     revoked by {} at {}: \"{}\". Ordo picks no other. ",
                    mark.actor,
                    utc_minute(mark.at),
                    mark.reason
                )?;
                match source {
                    TargetSource::Tenant => write!(
                        f,
                        "It is the tenant's own target: `ordo versions target {space} \
                         <version>` names another, or `--clear` falls back to the revoke's"
                    ),
                    TargetSource::Revoke => write!(
                        f,
                        "It is the revoke's `--move-to`: `ordo versions target {space} \
                         <version>` names one for this tenant"
                    ),
                    TargetSource::Active => write!(
                        f,
                        "`ordo versions target {space} <version>` names one for this tenant"
                    ),
                }
            }
            VersionRefusal::NotServed {
                named,
                version,
                list,
            } => write!(
                f,
                "not_served: {named} is not a version this deployment serves: \
                 {SERVED_SETTING} is `{}`. Add it: `ordo versions set served {},{version} --reason \"...\"`, \
                 or `ordo versions set served in-use --reason \"...\"`",
                list.join(","),
                list.join(",")
            ),
            VersionRefusal::NotPromoted(why) => write!(f, "not_promoted: {why}"),
            VersionRefusal::InBuild {
                space,
                build,
                version,
            } => write!(
                f,
                "in_tenant_build: tenant {space} is in tenant build `{build}` on {version}, and \
                 only the build moves it. `ordo tenant-builds set {build} <version> --reason \"...\"` moves the \
                 whole build; `ordo tenant-builds leave {space}` returns it to the active \
                 version"
            ),
            VersionRefusal::RolloutOpen { id, target } => write!(
                f,
                "rollout_open: rollout {id} to {target} is open, and one deployment-wide \
                 rollout runs at a time. `ordo rollout status` shows where it stands; `ordo \
                 rollout finish` or `ordo rollout abort --reason \"...\"` closes it. One tenant may still move \
                 on its own: `ordo versions pin <tenant> <version>`"
            ),
            VersionRefusal::BelowMinimum { named, minimum } => write!(
                f,
                "below_minimum: {named} is older than {MINIMUM_SETTING}, {minimum}. Name a \
                 version at or above it, or lower it: `ordo versions set minimum <version> --reason \"...\"` \
                 or `--clear`"
            ),
            VersionRefusal::Stranded {
                version,
                tenants,
                list,
            } => write!(
                f,
                "{SERVED_SETTING} `{}` leaves out {version}, which {tenants} tenant(s) are \
                 pinned to. Add it: `ordo versions set served {},{version} --reason \"...\"`, or move them \
                 first (`ordo versions pin <tenant> <version>`)",
                list.join(","),
                list.join(",")
            ),
            VersionRefusal::MinimumAboveActive { minimum, active } => write!(
                f,
                "{MINIMUM_SETTING} `{minimum}` is stored after the active version {active}, \
                 so every tenant on {active} would be below it. Name {active} or older \
                 (`ordo versions set minimum {active} --reason \"...\"`), activate {minimum} first, or \
                 `--clear` it"
            ),
            VersionRefusal::Store(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for VersionRefusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            VersionRefusal::Store(e) => Some(e),
            _ => None,
        }
    }
}

impl From<PoolError> for VersionRefusal {
    fn from(e: PoolError) -> VersionRefusal {
        VersionRefusal::Store(e)
    }
}

/// A stored version that could not be read, as a store fault: the
/// registry's own pool error keeps its class and its cause; any other
/// refusal (a version not stored, a collision) is a broken store, its words
/// kept.
impl From<VersionRefusal> for ordo_fault::StoreFault {
    fn from(e: VersionRefusal) -> ordo_fault::StoreFault {
        match e {
            VersionRefusal::Store(p) => ordo_exec::store_fault(p),
            other => ordo_fault::StoreFault::unavailable(other.to_string()),
        }
    }
}

impl From<RegistryRefusal> for VersionRefusal {
    fn from(e: RegistryRefusal) -> VersionRefusal {
        match e {
            RegistryRefusal::UnknownVersion(v) => VersionRefusal::UnknownVersion(v),
            RegistryRefusal::VersionCollision { version } => VersionRefusal::Collision { version },
            RegistryRefusal::Store(e) => VersionRefusal::Store(e),
            // `RegistryRefusal` is non-exhaustive; a variant added below
            // reads as the database's until it is given its own.
            other => VersionRefusal::Store(PoolError::db(other.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bad_setting_names_the_setting_and_the_value() {
        let e = VersionRefusal::Setting {
            setting: NEW_TENANT_SETTING,
            value: "9.9.9".into(),
            stored: vec!["0.1.0".into()],
            hint: "or `--clear` it",
        };
        let text = e.to_string();
        assert!(text.contains("versions.new_tenant"), "{text}");
        assert!(text.contains("ordo versions set new-tenant"), "{text}");
        assert!(!text.contains(NEW_TENANT_ENV), "{text}");
        assert!(text.contains("9.9.9"), "{text}");
        assert!(text.contains("0.1.0"), "{text}");
        assert_eq!(e.remedy(), Remedy::FixInput);
        assert_eq!(e.to_exec_error("x").code, ErrorCode::InvalidParam);
    }

    #[test]
    fn each_refusal_has_one_door_answer() {
        let unknown = VersionRefusal::UnknownVersion("v9".into());
        assert_eq!(unknown.to_exec_error("x").code, ErrorCode::NotFound);
        let collision = VersionRefusal::Collision {
            version: "v1".into(),
        };
        assert_eq!(collision.to_exec_error("x").code, ErrorCode::Duplicate);
        assert_eq!(collision.remedy(), Remedy::Refuse);
    }

    #[test]
    fn a_missing_name_lists_what_is_stored() {
        let e = VersionRefusal::NotStored {
            asked: "#9".into(),
            stored: vec!["#1 · 0.1.0".into(), "#2 · 0.2.0".into()],
        };
        let text = e.to_string();
        assert!(text.contains("#9") && text.contains("#2 · 0.2.0"), "{text}");
        assert_eq!(e.to_exec_error("x").code, ErrorCode::NotFound);
    }

    #[test]
    fn a_moved_refusal_reads_as_the_registry_wrote_it() {
        let v = VersionRefusal::from(RegistryRefusal::UnknownVersion("v9".into()));
        assert_eq!(
            v.to_string(),
            RegistryRefusal::UnknownVersion("v9".into()).to_string()
        );
    }
}
