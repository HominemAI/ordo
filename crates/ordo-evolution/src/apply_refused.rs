//! **Why an apply did not happen.** The refusal every route that stores
//! or activates a version answers with: the apply, a promotion, a branch
//! apply, a rollback. It was `ApplyRefused` in `apply_op`; it is plain data
//! and lives below every caller, so the evolution code that carries a
//! refusal does not name the apply (`docs/plan-host-split.md`).

use ordo_api::{ErrorCode, SERVER_BUSY_MESSAGE};
use ordo_exec::PoolError;
use ordo_fault::FaultClass;

use crate::change_lock::LOCK_WAIT_MS;
use crate::name_refusal::NameRefusal;

/// Why an apply did not happen.
///
/// Each variant carries the **class** the direct path prints, so the two
/// paths name a refusal identically; [`ApplyRefused::class`] is that name
/// and [`ApplyRefused::code`] is the wire code it travels as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyRefused {
    /// The registry names a serving version and none of its tables exist.
    Ghost { serving: String },
    /// Ops in this program do not compile, so no node could load the
    /// artifact.
    Broken { ops: Vec<String> },
    /// The program text does not compile at all: a parse error, a
    /// semantic one, a DDL that cannot be rendered.
    ///
    /// Distinct from `Internal`, and the distinction is who can fix it.
    /// This is the caller's text; `Internal` is the deployment's own
    /// failure. Over the wire that is the difference between a 409 the
    /// operator acts on and a 500 that pages somebody.
    DoesNotCompile(String),
    /// The load gate would refuse this artifact over this database.
    /// Stored, not activated.
    NotActivated {
        version: String,
        changes: Vec<(String, String)>,
    },
    /// Another apply holds the deployment.
    InProgress,
    /// An activation named a version the registry does not hold
    /// (`std.deployment.activate`, `ordo rollback`).
    UnknownVersion(String),
    /// A function's code is missing from the apply, does not match the
    /// hash the caller read, or is over the size limit. The caller's to fix.
    Code(String),
    /// A step before the decision failed: a count, a DDL rendering, the
    /// registry.
    Internal(String),
    /// The database was busy (a full pool, a full or starting server).
    /// Nothing was applied and the same request can be sent again; the
    /// door answers `server_busy` with `Retry-After`. Holds the cause, for
    /// the log; the answer is the one every `server_busy` carries.
    Busy(String),
    /// The declared `@` version is already applied with different content.
    /// The developer raises the number; `next` is the one to use (owner,
    /// 2026-11-03, ask 13). `ordo apply --bump` writes it into the file.
    VersionTaken {
        version: String,
        next: Option<String>,
    },
    /// The declared `@` version is lower than one already applied (owner,
    /// 2026-11-03, ask 9). `next` is the number to use.
    VersionBehind {
        version: String,
        highest: String,
        next: Option<String>,
    },
    /// The label or git commit sent with the apply is not one: a label is
    /// one line of at most 80 characters. The caller's to fix; nothing was
    /// applied.
    Provenance(String),
    /// The version is revoked (D8, `plan-versions.md` §1.11), so it is not
    /// activated or rolled back to. The text names the revoke and the
    /// command that lifts it.
    Revoked(String),
    /// A production deployment takes only a version that arrived through
    /// the promotion gate (`crate::promotion`). The text names the command.
    NotPromoted(String),
    /// A rollout is open, and one deployment-wide rollout runs at a time
    /// (ruled 2026-11-23, Q3). The text names `ordo rollout status` and
    /// `ordo rollout abort`.
    RolloutOpen(String),
    /// An external entity's table is gone, changed or unreadable in this
    /// database (slice C, `external-entities`). One line per entity, each
    /// leading with its class (`external_missing`, `external_changed`,
    /// `external_no_grant`) and ending with the fix. Nothing was applied.
    External(Vec<String>),
    /// A `grant` block cannot be expanded as written
    /// (`plan-federation-grants.md` §3): a pattern that matches nothing, a
    /// pattern that is not a regex, or a `grant provider` that is not
    /// Ordo's identity service. One line each,
    /// leading with its class and ending with the fix. Nothing was applied.
    Grant(Vec<String>),
    /// A `peer` block the granter does not back (`plan-federation-grants.md`
    /// §4, step G4): an op its grant does not open to this deployment, or a
    /// granter that could not be asked or could not record the use. One line
    /// each, leading with its class and ending with the fix. Nothing was
    /// applied.
    Peer(Vec<String>),
    /// Staging comes before this deployment, and the version renames a
    /// field or an entity: a change only a stored plan staging rehearsed
    /// makes here (`crate::rehearsals`, §3.2). The text names the commands.
    NotRehearsed(String),
}

impl ApplyRefused {
    /// The greppable class, identical on both paths.
    pub fn class(&self) -> &'static str {
        match self {
            ApplyRefused::Ghost { .. } => "serving_schema_drifted",
            ApplyRefused::Broken { .. } => "ops_do_not_compile",
            ApplyRefused::DoesNotCompile(_) => "program_does_not_compile",
            ApplyRefused::NotActivated { .. } => "not_activated",
            ApplyRefused::InProgress => "apply_in_progress",
            ApplyRefused::UnknownVersion(_) => "unknown_version",
            ApplyRefused::Code(_) => "function_code_refused",
            ApplyRefused::Internal(_) => "internal",
            ApplyRefused::Busy(_) => "server_busy",
            ApplyRefused::VersionTaken { .. } => "version_taken",
            ApplyRefused::VersionBehind { .. } => "version_behind",
            ApplyRefused::Provenance(_) => "provenance_refused",
            ApplyRefused::Revoked(_) => "version_revoked",
            ApplyRefused::NotPromoted(_) => "not_promoted",
            ApplyRefused::RolloutOpen(_) => "rollout_open",
            ApplyRefused::External(_) => "external_refused",
            ApplyRefused::Grant(_) => "grant_refused",
            ApplyRefused::Peer(_) => "peer_refused",
            ApplyRefused::NotRehearsed(_) => "plan_not_rehearsed",
        }
    }

    /// The wire code this refusal travels as.
    pub fn code(&self) -> ErrorCode {
        match self {
            // The class the registry-over-no-tables case already had a
            // name for on the wire. Same fact, reached from the deploy
            // path rather than from the export.
            ApplyRefused::Ghost { .. } => ErrorCode::SchemaDrift,
            ApplyRefused::Broken { .. }
            | ApplyRefused::DoesNotCompile(_)
            | ApplyRefused::Code(_)
            | ApplyRefused::VersionTaken { .. }
            | ApplyRefused::VersionBehind { .. }
            | ApplyRefused::Revoked(_)
            | ApplyRefused::NotPromoted(_)
            | ApplyRefused::RolloutOpen(_)
            | ApplyRefused::External(_)
            | ApplyRefused::Grant(_)
            | ApplyRefused::Peer(_)
            | ApplyRefused::NotRehearsed(_) => ErrorCode::ApplyRefused,
            ApplyRefused::NotActivated { .. } => ErrorCode::NotActivated,
            ApplyRefused::InProgress => ErrorCode::ApplyInProgress,
            // A version that is not there is the same fact a missing row
            // is anywhere else, and the executor may say it.
            ApplyRefused::UnknownVersion(_) => ErrorCode::NotFound,
            ApplyRefused::Internal(_) => ErrorCode::Internal,
            ApplyRefused::Busy(_) => ErrorCode::ServerBusy,
            ApplyRefused::Provenance(_) => ErrorCode::InvalidParam,
        }
    }
}

impl ApplyRefused {
    /// **The one place a store's fault becomes an apply refusal.** A busy
    /// class is [`ApplyRefused::Busy`], the class the door answers
    /// `server_busy` for ([`ordo_api::ExecError::of_fault`]); every other
    /// class is [`ApplyRefused::Internal`] with `what`. A refusal that
    /// wraps a `PoolError` and keeps its class (`VersionRefusal::class`)
    /// passes it here; one that has already become text cannot.
    pub fn from_fault(class: FaultClass, what: impl std::fmt::Display) -> Self {
        if class.is_busy() {
            ApplyRefused::Busy(what.to_string())
        } else {
            ApplyRefused::Internal(what.to_string())
        }
    }
}

impl From<PoolError> for ApplyRefused {
    fn from(e: PoolError) -> Self {
        ApplyRefused::from_fault(e.class(), e)
    }
}

impl std::fmt::Display for ApplyRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApplyRefused::Ghost { serving } => write!(
                f,
                "serving_schema_drifted — the registry says {serving} is serving, and none \
                 of its tables exist. This is not an empty target: restore the database, or \
                 clear `$artifacts` and `$activations` if the registry is what is wrong."
            ),
            ApplyRefused::Broken { ops } => write!(
                f,
                "{} op(s) in this program do not compile, so no node could load the \
                 artifact:\n{}",
                ops.len(),
                ops.join("\n")
            ),
            ApplyRefused::NotActivated { version, changes } => {
                write!(
                    f,
                    "not activated: no node could load {version} over this database. \
                     {} change(s) the load gate would refuse on:",
                    changes.len()
                )?;
                for (code, text) in changes {
                    write!(f, "\n  {code:<3} {text}")?;
                }
                write!(
                    f,
                    "\nFix: `ordo plan` shows what each change asks of the rows (a value set \
                     that loses a value rows still hold lists them, to be mapped through the \
                     app's own ops first); store the version with `ordo apply --no-activate` \
                     and run the step with `ordo evolve --from <serving> --to {version} --run`."
                )
            }
            ApplyRefused::DoesNotCompile(e) => {
                write!(f, "program_does_not_compile — {e}")
            }
            ApplyRefused::InProgress => write!(
                f,
                "apply_in_progress — another apply holds this deployment. Applies serialize \
                 on `$migrations`, so two of them queue rather than interleave; this one \
                 waited {}ms and gave the connection back. Retry.",
                LOCK_WAIT_MS
            ),
            ApplyRefused::UnknownVersion(v) => write!(
                f,
                "unknown_version: no program is stored under version `{v}`. The stored \
                 versions are listed by `std.deployment.versions` (`ordo deploys`); apply \
                 the program to store it first."
            ),
            ApplyRefused::Code(e) => write!(f, "function_code_refused: {e}"),
            ApplyRefused::Provenance(e) => write!(f, "provenance_refused: {e}"),
            // Its text leads with the class already.
            ApplyRefused::Revoked(e)
            | ApplyRefused::NotPromoted(e)
            | ApplyRefused::RolloutOpen(e) => write!(f, "{e}"),
            ApplyRefused::NotRehearsed(e) => write!(f, "plan_not_rehearsed: {e}"),
            ApplyRefused::External(lines) => write!(
                f,
                "external_refused: {} external entit{} cannot be read, so nothing was \
                 applied:\n{}",
                lines.len(),
                if lines.len() == 1 { "y" } else { "ies" },
                lines.join("\n")
            ),
            ApplyRefused::Grant(lines) => write!(
                f,
                "grant_refused: {} problem{} in the program's `grant` blocks, so nothing was \
                 applied:\n{}",
                lines.len(),
                if lines.len() == 1 { "" } else { "s" },
                lines.join("\n")
            ),
            ApplyRefused::Peer(lines) => write!(
                f,
                "peer_refused: {} problem{} with the program's `peer` blocks, so nothing was \
                 applied:\n{}",
                lines.len(),
                if lines.len() == 1 { "" } else { "s" },
                lines.join("\n")
            ),
            ApplyRefused::Internal(e) => write!(f, "{e}"),
            ApplyRefused::Busy(_) => write!(f, "{SERVER_BUSY_MESSAGE}"),
            ApplyRefused::VersionTaken { version, next } => write!(
                f,
                "{}",
                NameRefusal::Taken {
                    version: version.clone(),
                    next: next.clone(),
                }
            ),
            ApplyRefused::VersionBehind {
                version,
                highest,
                next,
            } => write!(
                f,
                "{}",
                NameRefusal::Behind {
                    version: version.clone(),
                    highest: highest.clone(),
                    next: next.clone(),
                }
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evolve::EvolveRefusal;
    use ordo_fault::{FaultClass, Faulty, StoreFault};

    /// A rollback step that met a busy database answers `server_busy`, not
    /// `internal` (rule 9): the refusal keeps the store's class.
    #[test]
    fn a_busy_store_in_a_rollback_step_is_busy() {
        let busy = EvolveRefusal::Store(StoreFault::of_class(FaultClass::Busy, "pool is full"));
        let r = ApplyRefused::from_fault(
            busy.fault_class(),
            format!("nothing was rolled back: {busy}"),
        );
        assert_eq!(r.code(), ErrorCode::ServerBusy);
        let broken = EvolveRefusal::Store(StoreFault::of_class(FaultClass::Broken, "gone"));
        let r = ApplyRefused::from_fault(broken.fault_class(), "x");
        assert_eq!(r.code(), ErrorCode::Internal);
        // A refusal that is not the store's is not busy.
        assert_eq!(EvolveRefusal::Busy.fault_class(), FaultClass::Broken);
    }

    #[test]
    fn every_refusal_names_a_class_and_a_code() {
        let all = [
            ApplyRefused::Ghost {
                serving: "v".into(),
            },
            ApplyRefused::Broken { ops: vec![] },
            ApplyRefused::DoesNotCompile("parse_error".into()),
            ApplyRefused::NotActivated {
                version: "v".into(),
                changes: vec![],
            },
            ApplyRefused::InProgress,
            ApplyRefused::Internal("x".into()),
            ApplyRefused::VersionTaken {
                version: "0.2.0".into(),
                next: None,
            },
            ApplyRefused::VersionBehind {
                version: "0.1.0".into(),
                highest: "0.2.0".into(),
                next: Some("0.2.1".into()),
            },
            ApplyRefused::Provenance("label".into()),
            ApplyRefused::Grant(vec!["grant_matches_nothing in `grant v`".into()]),
            ApplyRefused::Peer(vec!["peer_op_not_granted in `peer notes`".into()]),
        ];
        for r in &all {
            assert!(!r.class().is_empty());
            assert!(!r.to_string().is_empty());
        }
        // The two the direct path prints by name must survive the wire as
        // themselves rather than collapsing into `internal`.
        assert_eq!(ApplyRefused::Busy("x".into()).code(), ErrorCode::ServerBusy);
        assert_eq!(ApplyRefused::InProgress.code(), ErrorCode::ApplyInProgress);
        assert_eq!(
            ApplyRefused::NotActivated {
                version: "v".into(),
                changes: vec![]
            }
            .code(),
            ErrorCode::NotActivated
        );
    }

    #[test]
    fn a_busy_store_is_busy_and_any_other_fault_is_internal() {
        let busy = ApplyRefused::from(PoolError::Saturated);
        assert!(matches!(busy, ApplyRefused::Busy(_)), "{busy:?}");
        assert_eq!(busy.class(), "server_busy");
        assert_eq!(busy.code(), ErrorCode::ServerBusy);
        assert_eq!(busy.to_string(), SERVER_BUSY_MESSAGE);
        let broken = ApplyRefused::from(PoolError::db("boom"));
        assert!(matches!(broken, ApplyRefused::Internal(_)), "{broken:?}");
        assert_eq!(broken.code(), ErrorCode::Internal);
        let other = ApplyRefused::from_fault(FaultClass::Refused, "no");
        assert_eq!(other, ApplyRefused::Internal("no".into()));
    }
}
