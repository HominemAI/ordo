//! **Stored plans** (`plan-versions.md` §2.3, increment 8): `ordo evolve`,
//! the door op `std.deployment.evolve`, `$plans`, the plan digest, the
//! receipt and replay.
//!
//! # What a stored plan is
//!
//! One step from a stored version X to a stored version Y (D5). Its parts:
//!
//! - **The edge**: X and Y, each with its source identity. The stored plans
//!   are the version graph: each one names its parent (X). A tenant on 6
//!   reaches 9 by the stored path 6 to 7, 7 to 8, 8 to 9, never by a diff of
//!   6 against 9 ([`path`]).
//! - **The options**: what the developer chose for each change that needs a
//!   choice. Today that is a change of places (`--places`). Option
//!   expressions are Ordo expressions, never SQL.
//! - **The receipt**: each change, its class, the option chosen, and its
//!   reverse, then the forward statements. A record, never an input
//!   ([`Rendered::receipt`]).
//! - **The digest**: SHA-256 over the receipt's canonical bytes.
//!
//! # Rendering is the same in every environment (D3)
//!
//! [`render`] reads only X's and Y's stored sources and the options. The
//! change list is Y's schema diffed against an **empty database built from
//! X's DDL**, in a shadow namespace of its own, never against the live
//! tables. The statements are the triage's for that empty database
//! ([`crate::schema_apply::triage_counted`] with no rows). So staging,
//! re-rendering what dev rendered, gets the same digest, and a difference
//! refuses ([`EvolveRefusal::DigestMismatch`]).
//!
//! What an instance binds stays out of the digest (review 2026-11-23): an
//! external's resolved schema and its live shape, the live rows, settings.
//! An external entity never appears in a step; its check runs per database
//! at run time, in `plan_with`. The translation in the source is inside,
//! through the source identities.
//!
//! **System SQL is rendered at run time.** A statement on one of Ordo's own
//! tables (`$places`, `$migrations`) is left out of the receipt and the
//! digest ([`is_system_statement`]). Each run renders its step again on the
//! database it runs on, with the stored options, so a stored plan never
//! freezes Ordo's own tables.
//!
//! # A plan with errors is never stored
//!
//! A change the step cannot make (a class B change the menu does not offer
//! yet, a change of places with no choice) refuses the render, naming each
//! one and its fix, and nothing is stored.
//!
//! A removed field or entity is **orphaned**, not an error (ruled
//! 2026-10-01, 27y): no statement, the column is kept, and the reverse is
//! serving it again. Pruning is `ordo evolve --prune` (increment 14).
//!
//! # The stale check runs per database, at run time
//!
//! The plan stores the from-version it expects. [`run_step`] reads what the
//! database records ([`ordo_exec::spacedb::recorded_version`]) and refuses
//! a database at any other version ([`EvolveRefusal::Stale`]), and the
//! apply refuses a database that lacks part of X ([`EvolveRefusal::Drifted`]).
//! Render-time probes are advisory; the per-database probes run in the run.
//!
//! # Pre-checks (increment 9)
//!
//! After a plan is stored, `std.deployment.evolve` runs its pre-checks on
//! every database ([`crate::precheck`]) and lists every issue with its fix.
//! `--run` refuses while any is open ([`EvolveRefusal::PreChecks`]), and
//! [`run_step`] refuses a database whose own data breaks the step the same
//! way. A step that removes a sign-in method some people rely on is not
//! stored until the deployment owner approves that count
//! ([`evolve_approved`], ruled 2026-11-23, Q6).
//!
//! # Readers (`plan-evolution-federation.md` F1)
//!
//! A step that retypes, renames, seals or removes a field of a table another
//! deployment reads through this one's door lists each `grant` that opens
//! the table (`ordo_schema::grant_reach::tables_read`). A warning: it refuses
//! nothing. Outside the digest: who reads is a fact of the grants, not of
//! the step.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use ordo_api::{ErrorCode, ExecError};
use ordo_exec::{sql_lit, Pool, PoolError};
use ordo_schema::diff::{Change, Class, PlacesChoice};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::creator_lineage::{entity_renames, with_origins};
use crate::schema_apply::{self as sa, Choices, Program};
pub use crate::step_context::StepContext;
pub use crate::stored_plans::StoredPlan;
use crate::stored_plans::{self, plan_row, PLAN_COLUMNS};
use crate::versions::{Artifact, VersionRefusal, Versions};

/// The receipt's format. A release that changes what a receipt holds moves
/// this, and with it every digest, so a plan rendered by the older release
/// refuses rather than running under a different meaning.
pub const RECEIPT_FORMAT: u64 = 1;

/// The soak's default length in days (`soak.length`, §2.2). Soaks are
/// increment 11a; until then the readers' notice dates from this default.
pub const SOAK_DEFAULT_DAYS: u64 = 7;

/// The op string a run writes into `$migrations` and the security stream.
pub const OP: &str = "std.deployment.evolve";

/// `$plans`, beside `$artifacts`: one row per stored plan, append-only. Both
/// ends must be stored versions, so a plan never names a version the
/// deployment does not hold.
pub const PLANS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$plans\" ( \
  \"seq\" bigserial PRIMARY KEY, \
  \"from_version\" text NOT NULL REFERENCES \"$artifacts\" (\"version\"), \
  \"to_version\" text NOT NULL REFERENCES \"$artifacts\" (\"version\"), \
  \"digest\" text NOT NULL, \
  \"options\" text NOT NULL, \
  \"receipt\" text NOT NULL, \
  \"actor\" text NOT NULL, \
  \"at\" bigint NOT NULL, \
  UNIQUE (\"from_version\", \"to_version\", \"digest\") \
); \
CREATE INDEX IF NOT EXISTS \"$plans_edge\" ON \"$plans\" (\"from_version\", \"to_version\", \"seq\")";

// ── the typed error ─────────────────────────────────────────────────────

/// One change a render cannot make, and how to make it possible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanError {
    /// The taxonomy code, `B3`.
    pub code: String,
    /// The change in words.
    pub change: String,
    /// The greppable class from the triage: `not_class_a`,
    /// `places_choice_required`, ...
    pub class: String,
    pub why: String,
    /// What the developer can do.
    pub fix: String,
}

/// Why a plan was not rendered, stored or run. One typed error for every
/// caller (rule 9); [`EvolveRefusal::to_exec_error`] is the one place it
/// becomes a door answer.
#[derive(Debug)]
pub enum EvolveRefusal {
    /// The version store refused: an unknown version, a database fault.
    Version(VersionRefusal),
    /// A stored version's source does not compile under this release.
    Uncompilable { version: String, why: String },
    /// `--from` and `--to` name the same version.
    SameVersion(String),
    /// `--places` could not be read.
    Options(String),
    /// The render found changes it cannot make. Nothing was stored.
    Errors {
        from: String,
        to: String,
        errors: Vec<PlanError>,
    },
    /// The digest the caller expected is not the one this deployment
    /// renders (D3). Nothing was stored or run.
    DigestMismatch {
        from: String,
        to: String,
        expected: String,
        rendered: String,
    },
    /// No stored plan, or no stored path, leads from one version to the
    /// other.
    NoPath { from: String, to: String },
    /// The database records another version than the step expects.
    Stale {
        database: String,
        recorded: Option<String>,
        expected: String,
    },
    /// The database lacks part of the version the step starts from.
    Drifted {
        database: String,
        version: String,
        drift: Vec<String>,
    },
    /// The step was refused on the database, or failed there.
    Run {
        database: String,
        from: String,
        to: String,
        class: &'static str,
        why: String,
        transient: bool,
    },
    /// The version removes a sign-in method some people rely on, and the
    /// deployment owner has not approved it for this count (ruled
    /// 2026-11-23, Q6). Nothing was stored.
    SignInRemoval {
        removal: Box<crate::precheck::SignInRemoval>,
        /// The count an approval named, when one was given.
        approved: Option<u64>,
    },
    /// The pre-checks found data the step's new shape would refuse
    /// (27w). Every issue, from every database asked.
    PreChecks {
        from: String,
        to: String,
        issues: Vec<crate::precheck::Issue>,
    },
    /// The step converted the stored values and then stopped. `now` says
    /// where that leaves the space and what to run.
    Stopped {
        cause: Box<EvolveRefusal>,
        now: String,
    },
    /// Another apply holds the deployment.
    Busy,
    /// A database fault outside the version store. Its class and the
    /// pool's error as its cause are kept (`ordo_exec::store_fault_in`); a
    /// stored row that does not read is unclassed (`StoreFault::from`).
    Store(ordo_fault::StoreFault),
    /// Staging comes before this deployment, and it accepted no rehearsal
    /// of this step with this digest (§3.2, increment 12b). Rehearse it on
    /// staging and accept it here.
    NotRehearsed {
        from: String,
        to: String,
        digest: String,
        /// The digests accepted here for the same step.
        signed: Vec<String>,
    },
}

impl From<VersionRefusal> for EvolveRefusal {
    fn from(e: VersionRefusal) -> EvolveRefusal {
        EvolveRefusal::Version(e)
    }
}

impl From<PoolError> for EvolveRefusal {
    fn from(e: PoolError) -> EvolveRefusal {
        EvolveRefusal::Version(VersionRefusal::Store(e))
    }
}

impl EvolveRefusal {
    /// A greppable class.
    pub fn class(&self) -> &'static str {
        match self {
            EvolveRefusal::Version(_) => "version_refused",
            EvolveRefusal::Uncompilable { .. } => "version_uncompilable",
            EvolveRefusal::SameVersion(_) => "same_version",
            EvolveRefusal::Options(_) => "options_invalid",
            EvolveRefusal::Errors { .. } => "plan_has_errors",
            EvolveRefusal::DigestMismatch { .. } => "plan_digest_mismatch",
            EvolveRefusal::NoPath { .. } => "no_stored_path",
            EvolveRefusal::Stale { .. } => "plan_stale",
            EvolveRefusal::Drifted { .. } => "database_drifted",
            EvolveRefusal::Run { class, .. } => class,
            EvolveRefusal::Stopped { cause, .. } => cause.class(),
            EvolveRefusal::SignInRemoval { .. } => "sign_in_removal_unapproved",
            EvolveRefusal::PreChecks { .. } => "precheck_failed",
            EvolveRefusal::Busy => "apply_in_progress",
            EvolveRefusal::Store(_) => "store_failed",
            EvolveRefusal::NotRehearsed { .. } => "plan_not_rehearsed",
        }
    }

    /// Asking again unchanged may succeed.
    pub fn transient(&self) -> bool {
        match self {
            EvolveRefusal::Version(e) => {
                matches!(
                    e.class(),
                    ordo_fault::FaultClass::Busy | ordo_fault::FaultClass::Retryable
                )
            }
            EvolveRefusal::Run { transient, .. } => *transient,
            EvolveRefusal::Stopped { cause, .. } => cause.transient(),
            EvolveRefusal::Busy | EvolveRefusal::Store(_) => true,
            _ => false,
        }
    }

    /// **The one place an `EvolveRefusal` becomes a door answer.**
    pub fn to_exec_error(&self, what: &str) -> ExecError {
        let message = format!("{what}: {self}");
        match self {
            EvolveRefusal::Version(e) => e.to_exec_error(what),
            EvolveRefusal::SameVersion(_) | EvolveRefusal::Options(_) => {
                ExecError::new(ErrorCode::InvalidParam, message)
            }
            EvolveRefusal::NoPath { .. } => ExecError::new(ErrorCode::NotFound, message),
            EvolveRefusal::Busy => ExecError::new(ErrorCode::ApplyRefused, message),
            EvolveRefusal::Store(f) => {
                ExecError::of_fault(f.class(), ErrorCode::SpaceUnavailable, message)
            }
            EvolveRefusal::Run {
                transient: true, ..
            } => ExecError::of_fault(
                ordo_fault::FaultClass::Retryable,
                ErrorCode::SpaceUnavailable,
                message,
            ),
            EvolveRefusal::Stopped { cause, .. } => {
                let mut e = cause.to_exec_error(what);
                e.message = message;
                e
            }
            _ => ExecError::new(ErrorCode::ApplyRefused, message),
        }
    }
}

impl ordo_fault::Faulty for EvolveRefusal {
    /// The store's class when the refusal is the store's (a busy pool is
    /// `Busy`); every other refusal is the caller's or the program's.
    fn fault_class(&self) -> ordo_fault::FaultClass {
        match self {
            EvolveRefusal::Store(f) => f.class(),
            EvolveRefusal::Version(e) => e.class(),
            EvolveRefusal::Stopped { cause, .. } => cause.fault_class(),
            _ => ordo_fault::FaultClass::Broken,
        }
    }
}

impl std::fmt::Display for EvolveRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EvolveRefusal::Version(e) => write!(f, "{e}"),
            EvolveRefusal::Stopped { cause, now } => write!(f, "{cause}. {now}"),
            EvolveRefusal::Uncompilable { version, why } => write!(
                f,
                "version_uncompilable: version `{version}`'s stored source does not compile \
                 under this Ordo release: {why}. Run `ordo fix` on its source, or render from \
                 another version"
            ),
            EvolveRefusal::SameVersion(v) => write!(
                f,
                "same_version: `--from` and `--to` both name `{v}`. A plan is one step \
                 between two stored versions"
            ),
            EvolveRefusal::Options(e) => write!(f, "options_invalid: {e}"),
            EvolveRefusal::Errors { from, to, errors } => {
                write!(
                    f,
                    "plan_has_errors: the step from `{from}` to `{to}` has {} change(s) it \
                     cannot make, and nothing was stored:",
                    errors.len()
                )?;
                for e in errors {
                    write!(
                        f,
                        "\n  {} {}: {} ({}). Fix: {}",
                        e.code, e.change, e.why, e.class, e.fix
                    )?;
                }
                Ok(())
            }
            EvolveRefusal::DigestMismatch {
                from,
                to,
                expected,
                rendered,
            } => write!(
                f,
                "plan_digest_mismatch: the step from `{from}` to `{to}` renders here as \
                 {rendered}, and {expected} was expected. The sources, the options or the \
                 Ordo release differ from where it was rendered. Compare the receipts, or \
                 render it again with `ordo evolve --from {from} --to {to}` where it was \
                 rehearsed"
            ),
            EvolveRefusal::NoPath { from, to } => write!(
                f,
                "no_stored_path: no stored plan leads from `{from}` to `{to}`. Render each \
                 missing step with `ordo evolve --from <version> --to <next>`; `ordo evolve \
                 --list` shows the stored ones"
            ),
            EvolveRefusal::Stale {
                database,
                recorded,
                expected,
            } => write!(
                f,
                "plan_stale: database `{database}` records version `{}`, and this step starts \
                 from `{expected}`. Replay the stored path from the version it records with \
                 `ordo evolve --tenant <tenant>`",
                recorded.as_deref().unwrap_or("none")
            ),
            EvolveRefusal::Drifted {
                database,
                version,
                drift,
            } => write!(
                f,
                "database_drifted: database `{database}` lacks {} thing(s) version `{version}` \
                 declares ({}). Bring it to `{version}` first; nothing was run",
                drift.len(),
                drift.join("; ")
            ),
            EvolveRefusal::Run {
                database,
                from,
                to,
                class,
                why,
                ..
            } => write!(
                f,
                "{class}: the step from `{from}` to `{to}` did not end on database \
                 `{database}`: {why}"
            ),
            EvolveRefusal::SignInRemoval { removal, approved } => {
                write!(
                    f,
                    "sign_in_removal_unapproved: version `{}` removes the sign-in method(s) {}, \
                     and {} person(s) would be left with no method. Nothing was stored.",
                    removal.to,
                    removal
                        .removed
                        .iter()
                        .map(|m| format!("`{m}`"))
                        .collect::<Vec<_>>()
                        .join(", "),
                    removal.people
                )?;
                if let Some(n) = approved {
                    write!(
                        f,
                        " The approval named {n} person(s); the count is now {}.",
                        removal.people
                    )?;
                }
                write!(f, " Migration steps:")?;
                for s in removal.steps() {
                    write!(f, "\n  {s}")?;
                }
                Ok(())
            }
            EvolveRefusal::PreChecks { from, to, issues } => {
                write!(
                    f,
                    "precheck_failed: the step from `{from}` to `{to}` meets {} issue(s) in the \
                     data, and nothing was run. Fix each, then run it again:",
                    issues.len()
                )?;
                for i in issues {
                    write!(f, "\n  {}", i.line())?;
                }
                Ok(())
            }
            EvolveRefusal::Busy => write!(
                f,
                "apply_in_progress: another apply or move holds the deployment. Try again \
                 when it ends"
            ),
            EvolveRefusal::Store(e) => write!(f, "store_failed: {e}"),
            EvolveRefusal::NotRehearsed {
                from,
                to,
                digest,
                signed,
            } => write!(
                f,
                "plan_not_rehearsed: staging comes before this deployment, and it runs only a \
                 plan staging rehearsed on a clone and signed. No rehearsal of the step from \
                 `{from}` to `{to}` with digest {digest} was accepted here{}. Rehearse it on \
                 staging: `ordo rehearsals rehearse --from {from} --to {to} --clone <clone> \
                 --reason \"...\" --host <staging>`; then accept it here: `ordo rehearsals \
                 accept --from {from} --to {to}`. When staging is down, the deployment owner \
                 may break glass for this step, for {bg} seconds (`{bg_setting}`): `ordo \
                 rehearsals break-glass --from {from} --to {to} --reason \"...\"`. To promote \
                 from dev with no staging, set promotion.skip_staging: `ordo environments set \
                 skip-staging on --reason \"...\"`",
                if signed.is_empty() {
                    String::new()
                } else {
                    format!(" (accepted: {})", signed.join(", "))
                },
                bg = crate::evolve_settings::EvolveSettings::current().break_glass_secs,
                bg_setting = crate::evolve_settings::BREAK_GLASS_SETTING,
            ),
        }
    }
}

// ── the options ─────────────────────────────────────────────────────────

/// The options as the plan stores them: `entity.field=choice`, sorted,
/// comma-separated. Empty when there are none. Each fill (10b) follows on a
/// line of its own, `fill <audit> <entity>.<field>=<mapping>`, so a plan
/// with no fill stores exactly what it stored before fills existed.
pub fn options_text(c: &Choices) -> String {
    let mut out = c
        .places
        .iter()
        .map(|((e, f), ch)| format!("{e}.{f}={}", ch.as_str()))
        .collect::<Vec<_>>()
        .join(",");
    for ((e, f), fill) in &c.fills {
        out.push_str(&format!(
            "\nfill {} {e}.{f}={}",
            fill.audit.as_str(),
            fill.mapping.text()
        ));
    }
    // `seal.keep_plaintext` (D9): present only when stated, so every plan
    // stored before it keeps its digest.
    for (e, f) in &c.keep_plaintext {
        out.push_str(&format!("\nkeep-plaintext {e}.{f}"));
    }
    // A split's or a merge's reverses and its one way acceptance (15b):
    // present only when stated.
    for ((e, f), mapping) in &c.reverses {
        out.push_str(&format!("\nreverse {e}.{f}={mapping}"));
    }
    if c.one_way {
        out.push_str("\none-way");
    }
    // An entity split's rule: present only when stated.
    // A named rule (`forward-gaps` ask 7) is written whole, one per line,
    // in the order given: a row is in the first rule it meets.
    for (part, link) in &c.correspond {
        let rules = c.rules_for(part);
        if rules.is_empty() {
            out.push_str(&format!("\ncorrespond {part}.{link}"));
        }
        for r in rules {
            out.push_str(&format!("\ncorrespond {}", r.text()));
        }
    }
    out
}

/// Read stored or typed options back.
pub fn parse_options(text: &str) -> Result<Choices, EvolveRefusal> {
    let mut lines = text.split('\n');
    let places = lines.next().unwrap_or_default();
    let mut c = if places.trim().is_empty() {
        Choices::default()
    } else {
        Choices::parse_places(places)
            .map_err(|e| EvolveRefusal::Options(format!("--places {e}")))?
    };
    // A stored plan's options: a field that becomes sealed is sealed by
    // the step (increment 13).
    c.stored = true;
    for line in lines.map(str::trim).filter(|l| !l.is_empty()) {
        let bad = || EvolveRefusal::Options(format!("a stored fill does not read back: `{line}`"));
        if line == "one-way" {
            c.one_way = true;
            continue;
        }
        if let Some(spec) = line.strip_prefix("correspond ") {
            // One rule per line; a list of plain rules reads as one too.
            if spec.trim().contains(char::is_whitespace) {
                c.add_correspond_rule(spec)
            } else {
                c.parse_correspond(spec)
            }
            .map_err(|e| EvolveRefusal::Options(format!("--correspond {e}")))?;
            continue;
        }
        if let Some(spec) = line.strip_prefix("reverse ") {
            c.parse_reverses(spec)
                .map_err(|e| EvolveRefusal::Options(format!("--reverse {e}")))?;
            continue;
        }
        if let Some(target) = line.strip_prefix("keep-plaintext ") {
            c.parse_keep_plaintext(target)
                .map_err(|e| EvolveRefusal::Options(format!("--keep-plaintext {e}")))?;
            continue;
        }
        let rest = line.strip_prefix("fill ").ok_or_else(bad)?;
        let (audit, spec) = rest.split_once(' ').ok_or_else(bad)?;
        let images = match audit {
            "summarised" => "",
            "images" => spec.split_once('=').map(|(t, _)| t).ok_or_else(bad)?,
            _ => return Err(bad()),
        };
        c.parse_fills(spec, images)
            .map_err(|e| EvolveRefusal::Options(format!("--fill {e}")))?;
    }
    Ok(c)
}

/// The options a caller types: `--places`, `--fill`, `--audit-images` and
/// `--keep-plaintext`.
pub fn typed_options(
    places: &str,
    fill: &str,
    images: &str,
    keep_plaintext: &str,
) -> Result<Choices, EvolveRefusal> {
    let mut c = parse_options(places)?;
    c.parse_fills(fill, images)
        .map_err(|e| EvolveRefusal::Options(format!("--fill {e}")))?;
    c.parse_keep_plaintext(keep_plaintext)
        .map_err(|e| EvolveRefusal::Options(format!("--keep-plaintext {e}")))?;
    Ok(c)
}

/// [`typed_options`], with a split's or a merge's `--reverse` (`;`
/// separated, `<entity>.<old field>=<expression>`) and `--one-way`
/// (increment 15b).
pub fn typed_options_with(
    places: &str,
    fill: &str,
    images: &str,
    keep_plaintext: &str,
    reverse: &str,
    one_way: bool,
) -> Result<Choices, EvolveRefusal> {
    let mut c = typed_options(places, fill, images, keep_plaintext)?;
    c.parse_reverses(reverse)
        .map_err(|e| EvolveRefusal::Options(format!("--reverse {e}")))?;
    c.one_way = one_way;
    Ok(c)
}

// ── the render ──────────────────────────────────────────────────────────

/// One grant that opens a table a step changes to another deployment (F1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReaderNotice {
    /// The grant's header: `grant note_viewer`, `grant provider hominem`.
    pub grant: String,
    pub table: String,
    /// The field, or `None` when the whole entity goes.
    pub field: Option<String>,
    /// The change in words.
    pub change: String,
}

impl ReaderNotice {
    pub fn line(&self) -> String {
        format!(
            "`{}` opens `{}` to another deployment{}: {}. A read through this door that \
             names the old shape is refused once this version serves it; the grantee \
             changes its `external` first.",
            self.grant,
            self.table,
            self.field
                .as_deref()
                .map(|f| format!(", field `{f}`"))
                .unwrap_or_default(),
            self.change,
        )
    }
}

/// What a render made.
#[derive(Debug, Clone)]
pub struct Rendered {
    pub from: String,
    pub to: String,
    /// The options, as stored.
    pub options: String,
    /// The receipt: what the digest is taken over.
    pub receipt: Value,
    pub digest: String,
    /// F1: the readers of each table the step changes. Outside the digest.
    pub readers: Vec<ReaderNotice>,
    /// `prev_stale`: marks whose rename X already has. Warnings, never
    /// refusals, and outside the digest.
    pub warnings: Vec<String>,
    /// The ops and routines the step removes, adds and renames
    /// ([`crate::op_changes`]). Never a refusal, and outside the digest, so
    /// a plan stored before they were listed keeps its digest.
    pub ops: crate::op_changes::OpChanges,
}

/// The digest of a receipt: SHA-256 of its canonical bytes, as
/// `sha256:<hex>`.
pub fn digest_of(receipt: &Value) -> String {
    let bytes = ordo_plan::artifact::to_bytes(receipt);
    let d = Sha256::digest(bytes.as_bytes());
    format!(
        "sha256:{}",
        d.iter().map(|b| format!("{b:02x}")).collect::<String>()
    )
}

/// Whether a rendered statement writes one of Ordo's own tables. Those are
/// rendered at run time on the database the step runs on, never stored.
pub fn is_system_statement(sql: &str) -> bool {
    let s = sql.trim_start();
    s.contains("\"$places\"")
        || s.contains("\"$migrations\"")
        || s.starts_with("CREATE TABLE IF NOT EXISTS \"$")
        || crate::schema_apply::is_rename_record(s)
}

/// A removed field or entity: kept as an orphan, never dropped by a step.
fn orphaned(c: &Change) -> bool {
    matches!(c, Change::DropField { .. } | Change::DropEntity { .. })
}

/// **Render the step from `from` to `to`**, each a stored version's name or
/// `#n`. Reads only the two stored sources and `options`; changes nothing
/// but a shadow namespace it drops again.
pub async fn render(
    pool: &Pool,
    from: &str,
    to: &str,
    options: &Choices,
) -> Result<Rendered, EvolveRefusal> {
    let v = Versions::on(pool);
    let from = v.resolve(from).await?;
    let to = v.resolve(to).await?;
    if from == to {
        return Err(EvolveRefusal::SameVersion(from));
    }
    let (Some(a), Some(b)) = (v.get(&from).await?, v.get(&to).await?) else {
        return Err(VersionRefusal::UnknownVersion(from).into());
    };
    render_stored(pool, &a, &b, options).await
}

pub(crate) fn compiled(a: &Artifact) -> Result<Program, EvolveRefusal> {
    Program::from_artifact(a).map_err(|why| EvolveRefusal::Uncompilable {
        version: a.version.clone(),
        why,
    })
}

/// [`render`], given the two stored artifacts.
pub async fn render_stored(
    pool: &Pool,
    a: &Artifact,
    b: &Artifact,
    options: &Choices,
) -> Result<Rendered, EvolveRefusal> {
    let x = compiled(a)?;
    let y = compiled(b)?;
    // A stored step seals a field that becomes sealed (increment 13).
    let stored = Choices {
        stored: true,
        ..options.clone()
    };
    let options = &stored;
    let warnings = prev_warnings(a, b, &x, &y)?;
    let live = x_shape(pool, &a.ddl).await?;
    let changes = ordo_schema::diff_with(&live, Some(&x.schema), Some(&x.schema), &y.schema);
    refuse_stray_options(a, b, &changes, options)?;
    let triaged = triage_step(a, b, &y, &live, &changes, options)?;
    refuse_stray_places(a, b, &changes, options)?;
    let pair = Pair { a, b, x: &x, y: &y };
    refuse_places_beside_live_writes(&pair, &changes, options, &triaged)?;
    let functions = render_errors(pool, &pair, &triaged).await?;
    let receipt = receipt_of(&pair, options, &changes, &triaged, &functions);
    let digest = digest_of(&receipt);
    let readers = reader_notices(&x, &y, &changes);
    let ops =
        crate::op_changes::OpChanges::between(Some(&x.doc), Some(&x.schema), &y.doc, &y.schema);
    Ok(Rendered {
        from: a.version.clone(),
        to: b.version.clone(),
        options: options_text(options),
        receipt,
        digest,
        readers,
        warnings,
        ops,
    })
}

/// The two versions of a stored step, as stored and as compiled.
struct Pair<'a> {
    a: &'a Artifact,
    b: &'a Artifact,
    x: &'a Program,
    y: &'a Program,
}

/// The `prev` marks against X (`plan-syntax-additions.md` §5): a mark the
/// step cannot make refuses the render; a landed one is a warning.
fn prev_warnings(
    a: &Artifact,
    b: &Artifact,
    x: &Program,
    y: &Program,
) -> Result<Vec<String>, EvolveRefusal> {
    let prev = ordo_schema::prev::check(Some(&x.schema), &y.schema);
    if !prev.errors.is_empty() {
        return Err(EvolveRefusal::Errors {
            from: a.version.clone(),
            to: b.version.clone(),
            errors: prev
                .errors
                .iter()
                .map(|i| PlanError {
                    code: "B4".into(),
                    change: format!("`{}`", i.mark.text()),
                    class: i.class.to_string(),
                    why: i.message.clone(),
                    fix: i.fix.clone(),
                })
                .collect(),
        });
    }
    let warnings: Vec<String> = prev
        .stale
        .iter()
        .map(|i| format!("{}: {}; {}", i.class, i.message, i.fix))
        .collect();
    Ok(warnings)
}

/// A `--fill`, `--reverse`, `--correspond` or `--one-way` the step has no
/// change for is refused.
fn refuse_stray_options(
    a: &Artifact,
    b: &Artifact,
    changes: &[Change],
    options: &Choices,
) -> Result<(), EvolveRefusal> {
    // A fill for a field the step neither adds required nor makes required
    // is refused, as a stray `--places` is.
    for (entity, field) in options.fills.keys() {
        let named = changes.iter().any(|c| match c {
            Change::AddRequiredField {
                entity: e,
                field: f,
            }
            | Change::AddExecutionTimeField {
                entity: e,
                field: f,
                ..
            }
            | Change::RequireField {
                entity: e,
                field: f,
            } => e == entity && f == field,
            Change::MapFields { entity: e, to, .. } => e == entity && to.contains(field),
            _ => false,
        });
        if !named {
            return Err(EvolveRefusal::Options(format!(
                "`{entity}.{field}` is not a field the step from `{}` to `{}` makes required, \
                 splits or merges into; drop it from `--fill`",
                a.version, b.version
            )));
        }
    }
    // A reverse for a field the step does not split or merge is refused
    // the same way (15b).
    for (entity, field) in options.reverses.keys() {
        let named = changes.iter().any(|c| {
            matches!(c, Change::MapFields { entity: e, from, .. }
                if e == entity && from.iter().any(|f| &f.name == field))
        });
        if !named {
            return Err(EvolveRefusal::Options(format!(
                "`{entity}.{field}` is not a field the step from `{}` to `{}` splits or merges; \
                 drop it from `--reverse`",
                a.version, b.version
            )));
        }
    }
    // A rule for an entity the step does not split off another is refused
    // the same way.
    for part in options.correspond.keys() {
        if !changes.iter().any(|c| match c {
            Change::SplitEntity { entity, .. } => entity == part,
            // A move or a merge: the rule names the entity the fields
            // come from, by its link; or, into the many side of a link
            // that is not unique, the entity they move into.
            Change::MoveFields { from, entity, .. } => from == part || entity == part,
            _ => false,
        }) {
            return Err(EvolveRefusal::Options(format!(
                "`{part}` is not an entity the step from `{}` to `{}` splits off another, or \
                 moves fields out of; drop it from `--correspond`",
                a.version, b.version
            )));
        }
    }
    if options.one_way
        && !changes.iter().any(|c| match c {
            Change::MapFields { .. } | Change::MoveFields { merge: false, .. } => true,
            // A merge through a link that is not unique is one way: its
            // rule names a pick.
            Change::MoveFields {
                from, merge: true, ..
            } => !options.rules_for(from).is_empty(),
            _ => false,
        })
    {
        return Err(EvolveRefusal::Options(format!(
            "the step from `{}` to `{}` splits, merges and moves nothing one way; drop \
             `--one-way`",
            a.version, b.version
        )));
    }
    Ok(())
}

/// Every change of the step assessed and triaged against an empty
/// database of X; a change the triage refuses refuses the render.
fn triage_step(
    a: &Artifact,
    b: &Artifact,
    y: &Program,
    live: &ordo_schema::LiveShape,
    changes: &[Change],
    options: &Choices,
) -> Result<sa::Triaged, EvolveRefusal> {
    // Every change, assessed by the rulings alone: probes are the run's,
    // per database.
    let assessed: Vec<sa::Assessed> = changes
        .iter()
        .filter(|c| !orphaned(c))
        .map(|c| sa::Assessed {
            change: c.clone(),
            refused: c.refusal().map(|r| vec![r.to_string()]).unwrap_or_default(),
            readers: Vec::new(),
            probe: None,
            extent: None,
        })
        .collect();
    // A declared rename is copied by the backfill worker (increment 11a),
    // so a tenant keeps writing while it moves.
    let moving = Choices {
        renames_backfill: true,
        ..options.clone()
    };
    let triaged = sa::triage_counted(
        &y.schema,
        live,
        &assessed,
        &moving,
        &b.version,
        &BTreeMap::new(),
    )
    .map_err(|why| EvolveRefusal::Run {
        database: "render".into(),
        from: a.version.clone(),
        to: b.version.clone(),
        class: "render_failed",
        why,
        transient: false,
    })?;
    if !triaged.refused.is_empty() {
        return Err(EvolveRefusal::Errors {
            from: a.version.clone(),
            to: b.version.clone(),
            errors: triaged
                .refused
                .iter()
                .map(|r| PlanError {
                    code: r.change.code().to_string(),
                    change: r.change.to_string(),
                    class: r.class.to_string(),
                    why: r.why.clone(),
                    fix: fix_for(&r.change, r.class, &r.why),
                })
                .collect(),
        });
    }
    Ok(triaged)
}

/// An option for a change the step does not have is refused: it would be
/// stored and mean nothing.
fn refuse_stray_places(
    a: &Artifact,
    b: &Artifact,
    changes: &[Change],
    options: &Choices,
) -> Result<(), EvolveRefusal> {
    for (entity, field) in options.places.keys() {
        let named = changes.iter().any(|c| {
            matches!(c, Change::ChangePlaces { entity: e, field: f, .. } if e == entity && f == field)
        });
        if !named {
            return Err(EvolveRefusal::Options(format!(
                "`{entity}.{field}` has no change of places in the step from `{}` to `{}`; \
                 drop it from `--places`",
                a.version, b.version
            )));
        }
    }
    Ok(())
}

/// Whether a change of places converts stored values so that a write by
/// the version before is wrong after it: a money rescale, or a decimal at
/// fewer places, whose column would round what it is given.
fn converts_places(money: bool, from: u8, to: u8, choice: Option<PlacesChoice>) -> bool {
    if money {
        from != to && choice == Some(PlacesChoice::Rescale)
    } else {
        to < from
    }
}

/// **Amounts are converted in a step of their own.** The conversion fences
/// the version before, and a backfill or an entity change needs that
/// version writing beside it, for as long as a soak.
fn refuse_places_beside_live_writes(
    pair: &Pair<'_>,
    changes: &[Change],
    options: &Choices,
    triaged: &sa::Triaged,
) -> Result<(), EvolveRefusal> {
    let beside = !triaged.backfills.is_empty()
        || !triaged.maps.is_empty()
        || changes.iter().any(|c| {
            matches!(
                c,
                Change::RenameEntity { .. }
                    | Change::SplitEntity { .. }
                    | Change::MoveFields { .. }
            )
        });
    if !beside {
        return Ok(());
    }
    let errors: Vec<PlanError> = changes
        .iter()
        .filter_map(|c| match c {
            Change::ChangePlaces {
                entity,
                field,
                money,
                from,
                to,
            } if converts_places(*money, *from, *to, options.places_for(entity, field)) => {
                Some(PlanError {
                    code: c.code().to_string(),
                    change: c.to_string(),
                    class: "places_need_own_step".into(),
                    why: format!(
                        "every stored `{entity}.{field}` is converted at once, after which \
                         `{}` may write no more. The same step copies or fills rows while `{}` \
                         goes on writing",
                        pair.a.version, pair.a.version
                    ),
                    fix: format!(
                        "make 2 versions: change the places of `{entity}.{field}` in the first, \
                         and the rest of this step in the second. Then run one step after the \
                         other: `ordo evolve --from {} --to <first> --run`, and for each tenant \
                         `ordo evolve --tenant <id> --to <first>`, then the same to the second",
                        pair.a.version
                    ),
                })
            }
            _ => None,
        })
        .collect();
    if errors.is_empty() {
        return Ok(());
    }
    Err(EvolveRefusal::Errors {
        from: pair.a.version.clone(),
        to: pair.b.version.clone(),
        errors,
    })
}

/// The mappings, reverses and backend functions of the step's
/// backfills checked, every error named at once. On success, the backend
/// functions that fill and that reverse.
async fn render_errors(
    pool: &Pool,
    pair: &Pair<'_>,
    triaged: &sa::Triaged,
) -> Result<(Vec<FnFill>, Vec<FnFill>), EvolveRefusal> {
    let (a, b, y) = (pair.a, pair.b, pair.y);
    let mut errors = mapping_errors(pool, &a.ddl, &triaged.backfills).await?;
    errors.extend(reverse_errors(pool, &a.ddl, &triaged.backfills, &triaged.maps).await?);
    let mut functions = Vec::new();
    for bf in &triaged.backfills {
        match function_of(bf, y, b) {
            Ok(Some(f)) => functions.push(f),
            Ok(None) => {}
            Err(e) => errors.push(e),
        }
    }
    // A reverse by a backend function (D16): checked as a fill's function
    // is, against the version the step goes to.
    let mut reverse_functions = Vec::new();
    for m in &triaged.maps {
        for r in &m.reverse {
            let Some(bf) = r.fill(&m.entity, "") else {
                continue;
            };
            match function_of(&bf, y, b) {
                Ok(Some(f)) => reverse_functions.push(f),
                Ok(None) => {}
                Err(mut e) => {
                    e.change = format!("the reverse of `{}.{}`", m.entity, r.field);
                    e.fix = e
                        .fix
                        .replace("fill with an expression", "reverse with an expression");
                    errors.push(e);
                }
            }
        }
    }
    if !errors.is_empty() {
        return Err(EvolveRefusal::Errors {
            from: a.version.clone(),
            to: b.version.clone(),
            errors,
        });
    }
    Ok((functions, reverse_functions))
}

/// The step's receipt: what its digest is taken over and what a run
/// reads back.
fn receipt_of(
    pair: &Pair<'_>,
    options: &Choices,
    changes: &[Change],
    triaged: &sa::Triaged,
    (functions, reverse_functions): &(Vec<FnFill>, Vec<FnFill>),
) -> Value {
    let (a, b, x, y) = (pair.a, pair.b, pair.x, pair.y);
    let forward: Vec<String> = triaged
        .steps
        .iter()
        .map(|s| s.sql.trim_end().to_string())
        .filter(|s| !is_system_statement(s))
        .collect();
    let mut receipt = json!({
        "format": RECEIPT_FORMAT,
        "from": { "version": a.version, "sourceId": x.source_id },
        "to": { "version": b.version, "sourceId": y.source_id },
        "options": options_text(options),
        "changes": changes.iter().map(|c| change_json(c, x, y, options)).collect::<Vec<_>>(),
        "forward": forward,
    });
    // Present only when the step backfills, so every plan stored before
    // backfills existed keeps its digest.
    if !triaged.backfills.is_empty() {
        receipt["backfills"] = Value::Array(
            triaged
                .backfills
                .iter()
                .map(|bf| backfill_receipt(bf, y, functions))
                .collect(),
        );
        receipt["after"] = Value::Array(
            triaged
                .after
                .iter()
                .map(|s| Value::String(s.sql.trim_end().to_string()))
                .collect(),
        );
        // Present only when the step holds a unique or a check to its
        // close (11b part 4), so every plan stored before keeps its digest.
        if !triaged.held.is_empty() {
            receipt["held"] = Value::Array(triaged.held.iter().map(sa::Held::to_json).collect());
        }
        // A split or a merge (15b): its reverses, and whether it is one way.
        if !triaged.maps.is_empty() {
            receipt["maps"] = Value::Array(triaged.maps.iter().map(sa::MapStep::to_json).collect());
            mark_reverse_functions(&mut receipt, reverse_functions);
        }
    }
    entity_changes_receipt(&mut receipt, changes);
    receipt
}

/// One backfill as the receipt records it: its function, and what it
/// does with plaintext, indexes, uniques and old values.
fn backfill_receipt(bf: &sa::BackfillStep, y: &Program, functions: &[FnFill]) -> Value {
    let mut j = bf.to_json();
    let f = functions
        .iter()
        .find(|f| f.field == bf.field && f.entity == bf.entity);
    if let Some(f) = f {
        j["function"] = json!({
            "name": f.name, "codeHash": f.code_hash,
            "secrets": f.secrets, "hosts": f.hosts,
        });
        // Present only with `else`, so every plan stored
        // before keeps its digest (owner ruling 2026-11-30).
        if let Some(e) = &f.fallback {
            j["function"]["fallback"] = json!(e);
        }
    }
    // Q14: a function that reads a secret or calls out may
    // give staging and production different values.
    // So does the migration day, its time or a fresh id.
    j["reproducible"] = json!(
        f.is_none_or(|f| f.secrets.is_empty() && f.hosts.is_empty()) && !bf.is_migration_value()
    );
    // D9: what a sealed backfill does with the plaintext.
    if bf.sealing_from.is_some() {
        j["plaintext"] = json!(match &bf.kept_plaintext {
            None => "no plaintext dual write; the plaintext column is dropped \
                     once every row's seal opens to it and each space's count \
                     and hash verify. Its old values stay in earlier backups and \
                     WAL"
            .to_string(),
            Some(k) => format!(
                "kept (seal.keep_plaintext): the plaintext column is renamed \
                 `{k}` and orphaned, never written again, until `ordo evolve \
                 --prune {}.{k}` removes it. Until then every value stays \
                 readable in the database, and in its WAL and backups for \
                 good, which no later step can undo",
                bf.entity
            ),
        });
    }
    // B8: what the blind index costs and reveals.
    if bf.indexing_from.is_some() {
        j["index"] = json!(
            "every row's sealed value is opened under its space's key, one \
             lease per space per chunk, and its blind index written; the index \
             is required once every row's index verifies. Equal values in one \
             space have equal indexes, which is what makes `==` work"
        );
    }
    // B10: the index computed again, and what a rollback meets.
    if bf.code == "B10" {
        j["index"] = json!(format!(
            "every row's sealed value is opened under its space's key, one \
             lease per space per chunk, and its blind index computed again \
             under the new `normalize` into `{}`; once every row's index \
             verifies, it replaces the old one. The old index is kept as \
             `{}$bidx$prev` and written by every write until `ordo evolve \
             --prune` removes it, so a rollback to the version before trades \
             it back and `==` there finds every row",
            bf.column, bf.field
        ));
    }
    let unique = y
        .schema
        .native(&bf.entity)
        .and_then(|e| e.field(&bf.field))
        .is_some_and(|f| f.unique && !f.implicit);
    if bf.indexing_from.is_some() && unique {
        j["unique"] = json!(
            "the field is `unique`: two rows of one space with one value refuse \
             the end, naming the rows, and the constraint lands at the end over \
             the indexes computed"
        );
    }
    if let Some(g) = bf.creator() {
        j["oldValues"] = json!(format!(
            "none are changed: each `{}` row's creator, read from the tenant's command log, gets \
             `{}` on it. A row the log names no person for, or a person who is not a member, is \
             reached by the tenant's owners only, and is listed",
            g.entity, g.access.level
        ));
        return j;
    }
    if let Some(t) = bf.tree() {
        j["oldValues"] = json!(format!(
            "none are changed: the path and depth are new, and `{}` is kept",
            t.parent
        ));
        return j;
    }
    j["oldValues"] = json!(match bf.audit {
        ordo_commandlog::BackfillAudit::Summarised =>
            "summarised: the rows' old values are not in the command log; \
             they come back only from a backup",
        ordo_commandlog::BackfillAudit::Images =>
            "images: every row's before and after image is in the command log",
    });
    j
}

/// A reverse function's code hash, as a fill's: present only for
/// one, so every plan stored before keeps its digest.
fn mark_reverse_functions(receipt: &mut Value, reverse_functions: &[FnFill]) {
    for m in receipt["maps"].as_array_mut().into_iter().flatten() {
        let entity = m["entity"].as_str().unwrap_or_default().to_string();
        for r in m["reverse"].as_array_mut().into_iter().flatten() {
            let field = r["field"].as_str().unwrap_or_default();
            if let Some(f) = reverse_functions
                .iter()
                .find(|f| f.entity == entity && f.field == field)
            {
                r["function"] = json!({
                    "name": f.name, "codeHash": f.code_hash,
                    "secrets": f.secrets, "hosts": f.hosts,
                });
                r["reproducible"] = json!(f.secrets.is_empty() && f.hosts.is_empty());
            }
        }
    }
}

/// The step's entity renames, splits and moves, each present in the
/// receipt only when the step makes one.
fn entity_changes_receipt(receipt: &mut Value, changes: &[Change]) {
    // An entity rename (`(prev: old)`): the step keeps both tables current
    // and lands the rename at the soak's close. Present only when the step
    // renames an entity, so every plan stored before keeps its digest.
    let renamed: Vec<Value> = changes
        .iter()
        .filter_map(|c| match c {
            Change::RenameEntity { entity, from } => {
                Some(json!({ "entity": entity, "from": from }))
            }
            _ => None,
        })
        .collect();
    if !renamed.is_empty() {
        receipt["entityRenames"] = Value::Array(renamed);
    }
    // An entity split: present only when the step splits one.
    let parts: Vec<Value> = changes
        .iter()
        .filter_map(|c| match c {
            Change::SplitEntity { entity, from, .. } => {
                Some(json!({ "entity": entity, "from": from }))
            }
            _ => None,
        })
        .collect();
    if !parts.is_empty() {
        receipt["entitySplits"] = Value::Array(parts);
    }
    // A move or an entity merge: present only when the step makes one.
    let moves: Vec<Value> = changes
        .iter()
        .filter_map(|c| match c {
            Change::MoveFields {
                entity,
                from,
                merge,
                ..
            } => Some(json!({ "entity": entity, "from": from, "merge": merge })),
            _ => None,
        })
        .collect();
    if !moves.is_empty() {
        receipt["entityMoves"] = Value::Array(moves);
    }
}

/// The live shape of an empty database built from `ddl`, in a shadow
/// namespace drawn for this render and dropped after.
async fn x_shape(pool: &Pool, ddl: &str) -> Result<ordo_schema::LiveShape, EvolveRefusal> {
    Ok(in_shadow(pool, ddl, |ns| async move {
        ordo_exec::migrate::live_shape(pool, &ns).await
    })
    .await??)
}

/// Run `f` against an empty database built from `ddl`, in a shadow
/// namespace drawn for it and dropped after.
async fn in_shadow<T, F, Fut>(
    pool: &Pool,
    ddl: &str,
    f: F,
) -> Result<Result<T, PoolError>, EvolveRefusal>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<T, PoolError>>,
{
    let mut nonce = [0u8; 8];
    getrandom::getrandom(&mut nonce)
        .map_err(|e| EvolveRefusal::Store(format!("random: {e}").into()))?;
    let ns = format!(
        "{}_{}",
        ordo_exec::shape::DIFF_SHADOW,
        nonce.iter().map(|b| format!("{b:02x}")).collect::<String>()
    );
    let out = match pool.build_shadow_in(&ns, ddl).await {
        Ok(()) => f(ns.clone()).await,
        Err(e) => Err(e),
    };
    let _ = pool
        .rows(&format!("DROP SCHEMA IF EXISTS {ns} CASCADE"))
        .await;
    Ok(out)
}

/// Each expression mapping, typed by the database against an empty
/// database of X: a mapping whose value the column's type cannot take, or
/// that reads a field X lacks, is a plan error, not a chunk that fails five
/// times on every tenant.
async fn mapping_errors(
    pool: &Pool,
    ddl: &str,
    backfills: &[sa::BackfillStep],
) -> Result<Vec<PlanError>, EvolveRefusal> {
    // A mapping, or a function's fallback (`else <expression>`).
    let typed: Vec<&sa::BackfillStep> = backfills
        .iter()
        .filter(|b| b.sql.is_some() || b.fallback_sql.is_some())
        .collect();
    if typed.is_empty() {
        return Ok(Vec::new());
    }
    let owned: Vec<(String, String, String, String)> = typed
        .iter()
        .map(|b| {
            (
                b.entity.clone(),
                b.field.clone(),
                b.sql
                    .clone()
                    .or_else(|| b.fallback_sql.clone())
                    .unwrap_or_default(),
                b.column_ty.clone(),
            )
        })
        .collect();
    let found = in_shadow(pool, ddl, |ns| async move {
        let mut errs = Vec::new();
        for (entity, field, sql, ty) in &owned {
            // The column as the expand adds it, then the backfill's own
            // assignment, planned and never run: the database applies the
            // assignment cast an `UPDATE` does.
            let t = format!("{ns}.{}", ordo_schema::ddl::q(entity));
            let c = ordo_schema::ddl::q(&format!("$bf_{field}"));
            let probe = format!(
                "ALTER TABLE {t} ADD COLUMN IF NOT EXISTS {c} {ty}; \
                 EXPLAIN UPDATE {t} SET {c} = ({sql})"
            );
            if let Err(e) = pool.rows(&probe).await {
                errs.push((entity.clone(), field.clone(), ty.clone(), e.to_string()));
            }
        }
        Ok(errs)
    })
    .await??;
    Ok(found
        .into_iter()
        .map(|(entity, field, ty, why)| PlanError {
            code: "B2".into(),
            change: format!("the fill of `{entity}.{field}`"),
            class: "mapping_invalid".into(),
            why: format!("the database refuses the mapping as `{ty}` over the version before the step: {why}"),
            fix: format!(
                "state a mapping over fields the version before declares, of the field's \
                 type: `--fill {entity}.{field}=<expression>`"
            ),
        })
        .collect())
}

/// Each split's or merge's reverse (15b), typed by the database against an
/// empty database of X with the new columns added: a reverse whose value
/// the old column cannot take is a plan error.
async fn reverse_errors(
    pool: &Pool,
    ddl: &str,
    backfills: &[sa::BackfillStep],
    maps: &[sa::MapStep],
) -> Result<Vec<PlanError>, EvolveRefusal> {
    // `(entity, old column, the new columns and their types, reverse SQL)`.
    type Check = (String, String, Vec<(String, String)>, String);
    let mut checks: Vec<Check> = Vec::new();
    for m in maps {
        let added: Vec<(String, String)> = backfills
            .iter()
            .filter(|b| b.code == "B12" && b.entity == m.entity)
            .map(|b| (b.column.clone(), b.column_ty.clone()))
            .collect();
        // A reverse function computes outside the database: checked as a
        // function (`function_of`), not as SQL.
        for r in m.reverse.iter().filter(|r| r.function().is_none()) {
            checks.push((
                m.entity.clone(),
                r.column.clone(),
                added.clone(),
                r.sql.clone(),
            ));
        }
    }
    if checks.is_empty() {
        return Ok(Vec::new());
    }
    let found = in_shadow(pool, ddl, |ns| async move {
        let mut errs = Vec::new();
        for (entity, column, added, sql) in &checks {
            let t = format!("{ns}.{}", ordo_schema::ddl::q(entity));
            let mut probe = String::new();
            for (c, ty) in added {
                probe.push_str(&format!(
                    "ALTER TABLE {t} ADD COLUMN IF NOT EXISTS {} {ty}; ",
                    ordo_schema::ddl::q(c)
                ));
            }
            probe.push_str(&format!(
                "EXPLAIN UPDATE {t} SET {} = ({sql})",
                ordo_schema::ddl::q(column)
            ));
            if let Err(e) = pool.rows(&probe).await {
                errs.push((entity.clone(), column.clone(), e.to_string()));
            }
        }
        Ok(errs)
    })
    .await??;
    Ok(found
        .into_iter()
        .map(|(entity, field, why)| PlanError {
            code: "B12".into(),
            change: format!("the reverse of `{entity}.{field}`"),
            class: "mapping_invalid".into(),
            why: format!("the database refuses the reverse over the new version's fields: {why}"),
            fix: format!(
                "state a reverse over the new version's fields, of the old field's type: \
                 `--reverse {entity}.{field}=<expression>`"
            ),
        })
        .collect())
}

/// A backfill function as the plan names it (D16, Q14).
#[derive(Debug, Clone)]
struct FnFill {
    entity: String,
    field: String,
    name: String,
    code_hash: String,
    secrets: Vec<String>,
    hosts: Vec<String>,
    fallback: Option<String>,
}

/// The function a fill names, checked against the version the step goes
/// to: it is declared there, its code is stored, and what the fill
/// declares it may use is within what the function itself declares.
fn function_of(
    bf: &sa::BackfillStep,
    y: &Program,
    b: &Artifact,
) -> Result<Option<FnFill>, PlanError> {
    let sa::FillMapping::Function {
        name,
        secrets,
        hosts,
        fallback,
    } = &bf.mapping
    else {
        return Ok(None);
    };
    let err = |why: String, fix: String| PlanError {
        code: bf.code.into(),
        change: format!("the fill of `{}.{}`", bf.entity, bf.field),
        class: "backfill_function_invalid".into(),
        why,
        fix,
    };
    let Some(decl) = y.schema.functions.iter().find(|f| f.name.name == *name) else {
        return Err(err(
            format!("version `{}` declares no function `{name}`", b.version),
            format!("declare `function {name}` in the version the step goes to, or fill with an expression"),
        ));
    };
    let doc: Value = serde_json::from_str(&b.artifact).unwrap_or(Value::Null);
    let code_hash = doc["functions"]
        .as_array()
        .and_then(|fs| fs.iter().find(|f| f["name"] == name.as_str()))
        .and_then(|f| f["code_hash"].as_str())
        .map(str::to_string)
        .ok_or_else(|| {
            err(
                format!(
                    "function `{name}` has no stored code in version `{}`",
                    b.version
                ),
                "apply the version with `ordo apply`, which stores each function's code".into(),
            )
        })?;
    let own_secrets: Vec<&str> = decl.secrets.iter().map(|s| s.name.as_str()).collect();
    if let Some(s) = secrets.iter().find(|s| !own_secrets.contains(&s.as_str())) {
        return Err(err(
            format!("the fill declares secret `{s}`, which function `{name}` does not declare"),
            format!("add `secrets {s}` to `function {name}`, or drop it from the fill"),
        ));
    }
    // A fill reaches no host its function could not: each host it names is
    // covered by an `egress` entry (`*.example.com` covers `api.example.com`
    // and `*.eu.example.com`; `*` covers all).
    let own_hosts: Vec<ordo_syntax::HostPattern> = decl
        .egress
        .iter()
        .map(|h| ordo_syntax::HostPattern::lenient(&h.name))
        .collect();
    if let Some(h) = hosts.iter().find(|h| {
        let want = ordo_syntax::HostPattern::lenient(h);
        !own_hosts.iter().any(|o| o.covers(&want))
    }) {
        return Err(err(
            format!("the fill declares host `{h}`, which function `{name}` does not declare"),
            format!("add `egress {h}` to `function {name}`, or drop it from the fill"),
        ));
    }
    Ok(Some(FnFill {
        entity: bf.entity.clone(),
        field: bf.field.clone(),
        name: name.clone(),
        code_hash,
        secrets: secrets.clone(),
        hosts: hosts.iter().map(|h| h.to_ascii_lowercase()).collect(),
        fallback: fallback.clone(),
    }))
}

/// What a developer does about a change a step cannot make.
fn fix_for(c: &Change, class: &str, why: &str) -> String {
    match (c, class) {
        // A fill of a blind-indexed field (owner, 2026-12-06). Each way is
        // proved by `tests/backfill.rs`.
        (_, "sealed_backfill_not_built") if why.contains("blind index") => "do one of: \
             (1) add the field `sealed` without `indexed`, fill it by function in that \
             version, then add `indexed` in the next version, which computes every digest; \
             (2) add the field open, fill it, make it `sealed` in the next version, then \
             add `indexed` in the one after. Adding it `sealed indexed` with no fill is \
             refused on a table that holds rows (`blind_index_backfill_required`)"
            .into(),
        (_, "sealed_backfill_not_built") => "fill the field by expression in a version \
             before the one that seals it, or fill it by function"
            .into(),
        (Change::ChangePlaces { entity, field, .. }, _) => format!(
            "state it: `--places {entity}.{field}=rescale` or `--places {entity}.{field}=keep`"
        ),
        (
            Change::AddRequiredField { entity, field }
            | Change::AddExecutionTimeField { entity, field, .. }
            | Change::RequireField { entity, field },
            "not_class_a" | "mapping_invalid" | "fill_required",
        ) => format!(
            "state how every existing row gets a value: `--fill {entity}.{field}=<expression>` \
             over the row's own fields, or `--fill {entity}.{field}=fn <function>`. The \
             migration's own value is `today` for a date, `now` for a datetime and `newid` for \
             an id"
        ),
        (Change::ChangeType { entity, field, .. }, _) => format!(
            "give the field a new name in `{entity}`, `<new name>: <type> = <value> \
             prev({field})`, and state the conversion: `--fill {entity}.<new \
             name>=<conversion of {field}>`, such as `int({field})` or `text({field})`, with \
             `--reverse {entity}.{field}=<conversion back>` or `--one-way`"
        ),
        (Change::AddEntity { .. }, "acl_with_rename") => "rename the entity in this version, and \
             add `acl` to it in the next"
            .into(),
        (Change::MakeTree { entity }, _) => format!(
            "in a version before this one add the parent ref without `tree`, such as `parent -> \
             {entity}?`, and set it on each row that is not a root; then add `tree`"
        ),
        (Change::RenameEntity { entity, from }, "rename_entity_reshaped") => format!(
            "rename `{from}` to `{entity}` in one version with the same fields, and change its \
             fields in the next"
        ),
        (Change::RenameEntity { from, .. }, "rename_entity_sealed") => format!(
            "keep the name `{from}`, or unseal its sealed fields in a version before the rename"
        ),
        (Change::RenameEntity { entity, from }, "rename_entity_acl") => format!(
            "do it in 2 versions: rename `{from}` to `{entity}` in one, and split the parts off \
             `{entity}` in the next"
        ),
        (Change::SplitEntity { entity, from, .. }, "split_rule_required") => format!(
            "state the rule: `--correspond {entity}.<link>`, one `{entity}` row per `{from}` row"
        ),
        (Change::SplitEntity { entity, from, .. }, "split_entity_link") => {
            format!("declare the link in `{entity}`: `<name> -> {from} owned unique`, required")
        }
        (Change::SplitEntity { from, .. }, "split_entity_reshaped") => format!(
            "move the fields of `{from}` as they are in this version, and change them in the next"
        ),
        (Change::SplitEntity { from, .. }, "split_entity_sealed") => {
            format!("keep sealed and file fields in `{from}`")
        }
        (Change::SplitEntity { from, .. }, "split_default_required") => format!(
            "give the moved fields of `{from}` a default, or make them optional, in a version \
             before this one"
        ),
        (Change::SplitEntity { entity, .. }, "split_entity_acl") => {
            format!("drop `acl` and the tree from `{entity}`: it takes its access from its link")
        }
        (Change::SplitEntity { entity, from, .. }, "split_acl_level") => {
            format!("declare every level of `{from}`'s `acl` on `{entity}`, each at the same place")
        }
        (Change::SplitEntity { .. }, "split_needs_stored_plan")
        | (Change::MoveFields { .. }, "move_needs_stored_plan") => {
            "store the version with `ordo apply --no-activate`, then move tenants with \
             `ordo evolve --tenant <id>`"
                .into()
        }
        (Change::MoveFields { entity, from, .. }, "move_rule_required") => format!(
            "state the rule: `--correspond {from}.<link>`, each `{from}` row into the `{entity}` \
             row its link names; through a link that is not unique, name the pick: \
             `--correspond \"<entity>.<link> latest by <field>\"`, `first by <field>`, or \
             `all` into the many side"
        ),
        (Change::MoveFields { .. } | Change::SplitEntity { .. }, "correspond_rule_invalid") => {
            "write the rule as `<entity>.<link> first|latest|all [by <field>] [where \
             <condition>]`: `first` and `latest` name the field that orders the rows, `all` \
             only into the many side, the condition over the fields of the entity holding the \
             link"
                .into()
        }
        (Change::MoveFields { .. } | Change::SplitEntity { .. }, "correspond_rule_not_built") => {
            "state the plain rule, `--correspond <entity>.<link>`, or keep the old entity and \
             move the fields one way (`--one-way`), removing it in the next version"
                .into()
        }
        (Change::MoveFields { entity, from, .. }, "move_link") => format!(
            "in a version before this one, declare the link in `{from}`: `<name> -> {entity} \
             owned unique`, required"
        ),
        (Change::MoveFields { from, .. }, "move_reshaped") => format!(
            "move the fields of `{from}` as they are, every one of them for a merge, and change \
             them in the next version"
        ),
        (Change::MoveFields { from, .. }, "move_sealed") => format!(
            "keep sealed and file fields in `{from}`; add them to the other entity as new fields \
             and fill them with an op"
        ),
        (Change::MoveFields { from, .. }, "move_ref_owned") => format!(
            "declare the link in `{from}` as not owned in a version before this one, then move \
             it; or keep it in `{from}`"
        ),
        (Change::MoveFields { entity, .. }, "move_default_required") => format!(
            "give each moved field a default in `{entity}`, or make it optional, and give a \
             required field that stays behind a default in a version before this one"
        ),
        (Change::MoveFields { entity, .. }, "move_column_orphaned") => format!(
            "prune the orphaned column of `{entity}` first (`ordo evolve --prune \
             {entity}.<field>`), or move the field under another name"
        ),
        (Change::MoveFields { from, .. }, "move_acl") => {
            format!("drop `acl` and the tree from `{from}` in a version before this one")
        }
        (Change::MoveFields { .. }, "one_way_unconfirmed") => {
            "accept the one way move with `--one-way`, or merge the whole entity".into()
        }
        (_, "plan_refused") => "the change is refused by ruling; declare it another way".into(),
        // A split or a merge (15b): the refusal names the option to give.
        (
            Change::MapFields {
                entity, from, to, ..
            },
            _,
        ) => format!(
            "state each new field's mapping, `--fill {entity}.{}=<expression>`, and each old \
             field's reverse, `--reverse {entity}.{}=<expression>`, or accept a one way change \
             with `--one-way`",
            to.first().map(String::as_str).unwrap_or_default(),
            from.first().map(|f| f.name.as_str()).unwrap_or_default()
        ),
        _ => match c.class() {
            Class::B => "keep the old declaration, and add the new shape beside it: an optional \
                         field, or a new entity, filled through the app's own ops"
                .into(),
            Class::C => {
                "keep the rule in this version, or remove it in a version of its own".into()
            }
            _ => "render the step in two versions".into(),
        },
    }
}

/// One change as the receipt lists it.
fn change_json(c: &Change, x: &Program, y: &Program, options: &Choices) -> Value {
    let option = match c {
        Change::ChangePlaces { entity, field, .. } => options
            .places_for(entity, field)
            .map(|p| Value::String(p.as_str().to_string()))
            .unwrap_or(Value::Null),
        _ => Value::Null,
    };
    let (reverse, why) = reverse_of(c, x, y);
    json!({
        "code": c.code(),
        "class": c.class().to_string(),
        "change": c.to_string(),
        "option": option,
        "orphaned": orphaned(c),
        "reverse": reverse,
        "reverseNote": why,
    })
}

/// A change's reverse: the statements, or none and why.
fn reverse_of(c: &Change, x: &Program, y: &Program) -> (Vec<String>, Option<String>) {
    use ordo_schema::ddl::q;
    let drop_constraint = |entity: &str, object: &str| {
        format!("ALTER TABLE {} DROP CONSTRAINT {};", q(entity), q(object))
    };
    match c {
        // An entity that gains `acl`. A revert in the soak keeps the table
        // and takes back what the step granted (`Backfill::take_back`).
        Change::AddEntity { entity }
            if ordo_schema::acl_link_root(&y.schema, entity)
                .is_some_and(|r| x.schema.native(&r).is_some()) =>
        {
            (
                vec![format!("DROP TABLE {};", q(entity))],
                Some(
                    "drops every access row, those people granted among them. A revert in the \
                     soak takes back only what the step granted and nobody changed since"
                        .into(),
                ),
            )
        }
        Change::AddEntity { entity } => (
            vec![format!("DROP TABLE {};", q(entity))],
            Some("drops the table and every row written to it".into()),
        ),
        Change::AddOptionalField { entity, field } | Change::AddConstantField { entity, field, .. } => {
            let mut out = Vec::new();
            if let Some(f) = y.schema.native(entity).and_then(|e| e.field(field)) {
                out.push(format!(
                    "ALTER TABLE {} DROP COLUMN {};",
                    q(entity),
                    q(&f.column())
                ));
                if f.indexed {
                    out.push(format!(
                        "ALTER TABLE {} DROP COLUMN {};",
                        q(entity),
                        q(&f.index_column())
                    ));
                }
            }
            (out, Some("drops the column and what was written to it".into()))
        }
        Change::AddIndex { object, .. } => {
            (vec![format!("DROP INDEX CONCURRENTLY {};", q(object))], None)
        }
        // A moved set goes back to the old one, not validated: a row the
        // new version wrote with a value outside it is kept.
        Change::AddEnum {
            entity,
            field,
            object,
            from: Some(from),
            ..
        } => {
            let column = x
                .schema
                .native(entity)
                .and_then(|e| e.field(field))
                .map(|f| f.column())
                .unwrap_or_else(|| field.clone());
            let list: Vec<String> = from
                .iter()
                .map(|v| format!("'{}'", v.replace('\'', "''")))
                .collect();
            (
                vec![format!(
                    "ALTER TABLE {t} DROP CONSTRAINT {o}, ADD CONSTRAINT {o} CHECK ({} IN ({})) \
                     NOT VALID;",
                    q(&column),
                    list.join(", "),
                    t = q(entity),
                    o = q(object),
                )],
                Some("a row the new version wrote with a value outside the old set is kept".into()),
            )
        }
        Change::AddUnique { entity, object, .. }
        | Change::AddCompositeUnique { entity, object, .. }
        | Change::AddEnum { entity, object, .. }
        | Change::AddForeignKey { entity, object, .. }
        | Change::AddCheck { entity, object, .. } => (vec![drop_constraint(entity, object)], None),
        Change::DropField { .. } | Change::DropEntity { .. } => (
            Vec::new(),
            Some("orphaned: the column is kept, so the reverse serves it again".into()),
        ),
        Change::AddExecutionTimeField { entity, field, .. } => (
            y.schema
                .native(entity)
                .and_then(|e| e.field(field))
                .map(|f| {
                    format!(
                        "ALTER TABLE {} DROP COLUMN {};",
                        q(entity),
                        q(&f.column())
                    )
                })
                .into_iter()
                .collect(),
            Some("drops the column and what was written to it".into()),
        ),
        // Refused by the database while a row holds none, as the rollback
        // itself is.
        Change::RelaxField { entity, field } => (
            vec![format!(
                "ALTER TABLE {} ALTER COLUMN {} SET NOT NULL;",
                q(entity),
                q(field)
            )],
            Some(format!(
                "going back is refused while a `{entity}` row holds no `{field}`: give each one \
                 a value first. It is asked of each tenant for its own rows"
            )),
        ),
        // The parent ref is kept by both versions, so the reverse loses
        // nothing the rows said.
        Change::MakeTree { entity } => (
            ["$path", "depth"]
                .iter()
                .map(|c| format!("ALTER TABLE {} DROP COLUMN {};", q(entity), q(c)))
                .collect(),
            Some(format!(
                "drops the path and depth; each row keeps its parent. While `{entity}` is a tree, \
                 a change made to its rows before this step can no longer be undone \
                 (`unrevertable_tree`)"
            )),
        ),
        // The rename read backwards: what the new version wrote is copied
        // back into the old column, which was kept, and the new one goes.
        Change::RenameField {
            entity,
            from,
            field,
        } => {
            let t = q(entity);
            let new = y
                .schema
                .native(entity)
                .and_then(|e| e.field(field))
                .map(|f| f.column())
                .unwrap_or_else(|| field.clone());
            // A database a build before increment 11a renamed holds a sync
            // trigger, `<table>$<new column>$prev`: it goes first, so the
            // copy back is not mirrored. On any other database the two
            // statements find nothing.
            let sync = q(&format!("{entity}${new}$prev"));
            // The rename leaves `$renames` first, so writes stop keeping
            // the new column current before it goes.
            let mut out = vec![
                format!("{};", ordo_exec::overlay::RENAMES_DDL),
                format!(
                    "DELETE FROM \"$renames\" WHERE \"entity\" = '{}' AND \"from\" = '{}';",
                    entity.replace('\'', "''"),
                    from.replace('\'', "''")
                ),
                format!("DROP TRIGGER IF EXISTS {sync} ON {t};"),
                format!("DROP FUNCTION IF EXISTS {sync}();"),
                format!("UPDATE {t} SET {} = {};", q(from), q(&new)),
            ];
            let old = x.schema.native(entity).and_then(|e| e.field(from));
            if old.is_some_and(|f| !f.optional) {
                out.push(format!(
                    "ALTER TABLE {t} ALTER COLUMN {} SET NOT NULL;",
                    q(from)
                ));
            }
            // The old column's own default back, or none: a rename gives a
            // required one with no default the new field's.
            match old.and_then(|f| ordo_schema::ddl::column_default(f).ok().flatten()) {
                Some(d) => out.push(format!(
                    "ALTER TABLE {t} ALTER COLUMN {} SET DEFAULT {d};",
                    q(from)
                )),
                None => out.push(format!(
                    "ALTER TABLE {t} ALTER COLUMN {} DROP DEFAULT;",
                    q(from)
                )),
            }
            out.push(format!("ALTER TABLE {t} DROP COLUMN {};", q(&new)));
            (
                out,
                Some("the rename read backwards: the old column was kept, and gets back what was written to the new one".into()),
            )
        }
        // A split or a merge read backwards (15b): the old columns were kept
        // and kept current by the reverses through the soak; the new ones
        // go. With no reverse, the step is one way.
        Change::MapFields { entity, from, to } => {
            let t = q(entity);
            let mut out = Vec::new();
            for f in from {
                out.push(format!(
                    "ALTER TABLE {t} ALTER COLUMN {} DROP DEFAULT;",
                    q(&f.column())
                ));
                if let Some(d) = ordo_schema::ddl::column_default(f).ok().flatten() {
                    out.push(format!(
                        "ALTER TABLE {t} ALTER COLUMN {} SET DEFAULT {d};",
                        q(&f.column())
                    ));
                }
            }
            for n in to {
                let col = y
                    .schema
                    .native(entity)
                    .and_then(|e| e.field(n))
                    .map(|f| f.column())
                    .unwrap_or_else(|| n.clone());
                out.push(format!("ALTER TABLE {t} DROP COLUMN {};", q(&col)));
            }
            let _ = x;
            (
                out,
                Some("the old columns were kept and, with a reverse for each, kept current through the soak; the new columns go. With no reverse it is one way: accept this one way change; revert requires this or manual intervention".into()),
            )
        }
        // The entity rename read backwards: the old table was kept and
        // written by both versions, so the rename leaves `$renames`, the
        // references into the old table are checked at once again, and the
        // new table goes.
        Change::RenameEntity { entity, from } => {
            let mut out = vec![
                format!("{};", ordo_exec::overlay::RENAMES_DDL),
                format!(
                    "DELETE FROM \"$renames\" WHERE \"entity\" = '{}' AND \"from\" = '{}';",
                    entity.replace('\'', "''"),
                    from.replace('\'', "''")
                ),
            ];
            for (table, fk) in sa::references_into(&x.schema, from) {
                out.push(format!(
                    "ALTER TABLE {} ALTER CONSTRAINT {} NOT DEFERRABLE;",
                    q(&table),
                    q(&fk)
                ));
            }
            // An entity with `acl`: its renamed link refers to the new
            // table, so it goes first, with the access rows the new
            // version wrote, which the old link holds too. The link's own
            // change drops it if it is still there.
            let link = ordo_schema::acl_link_root(&y.schema, entity).is_some();
            if y.schema.native(entity).is_some_and(|e| e.acl_levels.is_some()) {
                out.push(format!(
                    "DROP TABLE IF EXISTS {};",
                    q(&ordo_schema::acl_link_names(entity).0)
                ));
            }
            out.push(if link {
                format!("DROP TABLE IF EXISTS {};", q(entity))
            } else {
                format!("DROP TABLE {};", q(entity))
            });
            (
                out,
                Some("the rename read backwards: the old table was kept and written by both versions, and the new one goes".into()),
            )
        }
        // A move or a merge read backwards: the entity the fields came from
        // kept them, kept current while the version before wrote, so the
        // move leaves `$renames` and the new columns go.
        Change::MoveFields {
            entity,
            from,
            fields,
            ..
        } => {
            let mut out = vec![
                format!("{};", ordo_exec::overlay::RENAMES_DDL),
                format!(
                    "DELETE FROM \"$renames\" WHERE \"entity\" = '{}' AND \"from\" = '{}';",
                    from.replace('\'', "''"),
                    entity.replace('\'', "''")
                ),
            ];
            for f in fields {
                out.push(format!(
                    "ALTER TABLE {} DROP COLUMN {};",
                    q(entity),
                    q(&f.column())
                ));
            }
            (
                out,
                Some("the move read backwards: the old fields were kept, and the new columns go".into()),
            )
        }
        // An entity split read backwards: the whole kept the moved columns,
        // kept current by both versions, so the split leaves `$renames` and
        // the part goes.
        // A part with `acl` of its own: its access rows, the grants copied
        // to it among them, go with it.
        Change::SplitEntity { entity, from, .. } => {
            let mut out = vec![
                format!("{};", ordo_exec::overlay::RENAMES_DDL),
                format!(
                    "DELETE FROM \"$renames\" WHERE \"entity\" = '{}' AND \"from\" = '{}';",
                    entity.replace('\'', "''"),
                    from.replace('\'', "''")
                ),
            ];
            let mut note = "the split read backwards: the whole kept the moved columns and both \
                            versions kept them current, and the part goes"
                .to_string();
            if y.schema.native(entity).is_some_and(|e| e.acl_levels.is_some()) {
                out.push(format!(
                    "DROP TABLE IF EXISTS {};",
                    q(&format!("{entity}Access"))
                ));
                note.push_str(", with its access rows");
            }
            out.push(format!("DROP TABLE {};", q(entity)));
            (out, Some(note))
        }
        Change::ChangePlaces { .. } | Change::ChangeType { .. } => (
            Vec::new(),
            Some("the reverse is the stored plan from the later version back, with the same option".into()),
        ),
        _ => (
            Vec::new(),
            Some("no reverse is generated: accept this one way change; revert requires this or manual intervention".into()),
        ),
    }
}

/// F1: each grant that opens a table the step retypes, renames, seals or
/// removes a field of, or removes whole. The granter cannot see the
/// grantee's file, so every grant that opens the table is listed, whether
/// or not its grantee maps the field.
fn reader_notices(x: &Program, y: &Program, changes: &[Change]) -> Vec<ReaderNotice> {
    let mut read = ordo_schema::grant_reach::tables_read(&x.schema);
    for (g, t) in ordo_schema::grant_reach::tables_read(&y.schema) {
        read.entry(g).or_default().extend(t);
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for c in changes {
        let (table, field) = match c {
            Change::DropField { entity, field }
            | Change::RenameField {
                entity,
                from: field,
                ..
            }
            | Change::ChangeType { entity, field, .. }
            | Change::SealField { entity, field }
            | Change::UnsealField { entity, field } => (entity, Some(field.clone())),
            Change::DropEntity { entity } => (entity, None),
            Change::RenameEntity { from, .. } => (from, None),
            Change::SplitEntity { from, fields, .. } => (
                from,
                Some(
                    fields
                        .iter()
                        .map(|f| f.name.clone())
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
            ),
            // A merge orphans the whole entity at its close; a move only
            // its fields.
            Change::MoveFields {
                from, merge: true, ..
            } => (from, None),
            Change::MoveFields { from, fields, .. } => (
                from,
                Some(
                    fields
                        .iter()
                        .map(|f| f.name.clone())
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
            ),
            Change::MapFields { entity, from, .. } => (
                entity,
                Some(
                    from.iter()
                        .map(|f| f.name.clone())
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
            ),
            _ => continue,
        };
        for (grant, tables) in &read {
            if !tables.contains(table) {
                continue;
            }
            if !seen.insert((grant.clone(), table.clone(), field.clone())) {
                continue;
            }
            out.push(ReaderNotice {
                grant: grant.clone(),
                table: table.clone(),
                field: field.clone(),
                change: c.to_string(),
            });
        }
    }
    out
}

// ── the store ───────────────────────────────────────────────────────────

/// `$plans`' client. The one reader and writer of the table.
pub struct Plans<'a> {
    pool: &'a Pool,
}

impl<'a> Plans<'a> {
    pub fn on(pool: &'a Pool) -> Plans<'a> {
        Plans { pool }
    }

    pub async fn ensure(&self) -> Result<(), EvolveRefusal> {
        Versions::on(self.pool).ensure().await?;
        self.pool.rows(PLANS_DDL).await?;
        Ok(())
    }

    /// Store a rendered plan. The same plan stored again answers the row it
    /// already has, and `false`.
    pub async fn store(
        &self,
        r: &Rendered,
        actor: &str,
        at: u64,
    ) -> Result<(StoredPlan, bool), EvolveRefusal> {
        self.ensure().await?;
        if let Some(p) = self.with_digest(&r.from, &r.to, &r.digest).await? {
            return Ok((p, false));
        }
        let rows = self
            .pool
            .rows(&format!(
                "INSERT INTO \"$plans\" (\"from_version\", \"to_version\", \"digest\", \
                 \"options\", \"receipt\", \"actor\", \"at\") VALUES ({}, {}, {}, {}, {}, {}, {at}) \
                 ON CONFLICT (\"from_version\", \"to_version\", \"digest\") DO NOTHING \
                 RETURNING {PLAN_COLUMNS}",
                sql_lit(&r.from),
                sql_lit(&r.to),
                sql_lit(&r.digest),
                sql_lit(&r.options),
                sql_lit(&ordo_plan::artifact::to_bytes(&r.receipt)),
                sql_lit(actor),
            ))
            .await?;
        match rows.first().and_then(|r| plan_row(r)) {
            Some(p) => Ok((p, true)),
            // Stored by a racing call a moment ago.
            None => self
                .with_digest(&r.from, &r.to, &r.digest)
                .await?
                .map(|p| (p, false))
                .ok_or_else(|| {
                    EvolveRefusal::Store("the plan was neither stored nor found".into())
                }),
        }
    }

    async fn with_digest(
        &self,
        from: &str,
        to: &str,
        digest: &str,
    ) -> Result<Option<StoredPlan>, EvolveRefusal> {
        let rows = self
            .pool
            .rows(&format!(
                "SELECT {PLAN_COLUMNS} FROM \"$plans\" WHERE \"from_version\" = {} \
                 AND \"to_version\" = {} AND \"digest\" = {}",
                sql_lit(from),
                sql_lit(to),
                sql_lit(digest)
            ))
            .await?;
        Ok(rows.first().and_then(|r| plan_row(r)))
    }

    /// Every stored plan, oldest first. A database with no `$plans` has
    /// none.
    pub async fn all(&self) -> Result<Vec<StoredPlan>, EvolveRefusal> {
        Ok(stored_plans::all(self.pool).await?)
    }

    /// The plan an edge runs: the newest stored for it.
    pub async fn latest(&self, from: &str, to: &str) -> Result<Option<StoredPlan>, EvolveRefusal> {
        Ok(self
            .all()
            .await?
            .into_iter()
            .rfind(|p| p.from == from && p.to == to))
    }
}

// ── evolve: render, check, store ────────────────────────────────────────

/// What [`evolve`] did.
#[derive(Debug, Clone)]
pub struct Evolved {
    pub rendered: Rendered,
    pub plan: StoredPlan,
    /// `false` when the same plan was stored already.
    pub stored: bool,
    /// The sign-in methods the step removes, when it removes any: approved,
    /// or leaving nobody without a method.
    pub sign_in: Option<crate::precheck::SignInRemoval>,
}

impl Evolved {
    /// The op's answer.
    pub fn to_json(&self) -> Value {
        json!({
            "from": self.rendered.from,
            "to": self.rendered.to,
            "digest": self.rendered.digest,
            "stored": self.stored,
            "seq": self.plan.seq,
            "options": self.rendered.options,
            "receipt": self.rendered.receipt,
            "readers": self.rendered.readers.iter().map(|r| json!({
                "grant": r.grant, "table": r.table, "field": r.field,
                "change": r.change,
                "line": r.line(),
            })).collect::<Vec<_>>(),
            "warnings": self.rendered.warnings,
            "ops": self.rendered.ops.to_json(),
            "signIn": self.sign_in.as_ref().map(crate::precheck::SignInRemoval::to_json),
        })
    }
}

/// **`ordo evolve --from X --to Y`**: render the step, refuse it if it has
/// errors or if `expect` names another digest, and store it. A step that
/// removes a sign-in method some people rely on is refused: see
/// [`evolve_approved`].
pub async fn evolve(
    pool: &Pool,
    from: &str,
    to: &str,
    options: &Choices,
    expect: Option<&str>,
    actor: &str,
    at: u64,
) -> Result<Evolved, EvolveRefusal> {
    evolve_approved(pool, from, to, options, expect, None, actor, at).await
}

/// [`evolve`], with the deployment owner's approval of a sign-in method
/// removal (ruled 2026-11-23, Q6). `approved` names how many people the
/// owner accepts leaving with no method. It must be the count the check
/// finds now, so an approval never covers more people than it named.
#[allow(clippy::too_many_arguments)]
pub async fn evolve_approved(
    pool: &Pool,
    from: &str,
    to: &str,
    options: &Choices,
    expect: Option<&str>,
    approved: Option<u64>,
    actor: &str,
    at: u64,
) -> Result<Evolved, EvolveRefusal> {
    let mut rendered = render(pool, from, to, options).await?;
    // The live guest shares naming a removed op, per space. Informational:
    // a registry that cannot be read leaves the op listed with no count.
    if let Err(e) = rendered.ops.count_shares(pool, at).await {
        rendered.warnings.push(format!(
            "the shares naming a removed op were not counted: {e}"
        ));
    }
    if let Some(expected) = expect.map(str::trim).filter(|e| !e.is_empty()) {
        if expected != rendered.digest {
            return Err(EvolveRefusal::DigestMismatch {
                from: rendered.from,
                to: rendered.to,
                expected: expected.to_string(),
                rendered: rendered.digest,
            });
        }
    }
    let v = Versions::on(pool);
    let (Some(a), Some(b)) = (v.get(&rendered.from).await?, v.get(&rendered.to).await?) else {
        return Err(VersionRefusal::UnknownVersion(rendered.from.clone()).into());
    };
    let sign_in = crate::precheck::sign_in_removal(
        pool,
        &compiled(&a)?,
        &compiled(&b)?,
        &rendered.from,
        &rendered.to,
    )
    .await?;
    if let Some(removal) = &sign_in {
        if removal.people > 0 && approved != Some(removal.people) {
            return Err(EvolveRefusal::SignInRemoval {
                removal: Box::new(removal.clone()),
                approved,
            });
        }
    }
    let (plan, stored) = Plans::on(pool).store(&rendered, actor, at).await?;
    Ok(Evolved {
        rendered,
        plan,
        stored,
        sign_in,
    })
}

// ── the path ────────────────────────────────────────────────────────────

/// **The stored path from `from` to `to`**: the fewest stored steps, each
/// edge's newest plan. Never a diff of the two ends. Empty when they are
/// the same version.
pub async fn path(pool: &Pool, from: &str, to: &str) -> Result<Vec<StoredPlan>, EvolveRefusal> {
    path_with(pool, from, to, true).await
}

/// [`path`], and without `direct` the shortest one that is not the single
/// step from `from` to `to`.
async fn path_with(
    pool: &Pool,
    from: &str,
    to: &str,
    direct: bool,
) -> Result<Vec<StoredPlan>, EvolveRefusal> {
    if from == to {
        return Ok(Vec::new());
    }
    let mut edges: BTreeMap<String, BTreeMap<String, StoredPlan>> = BTreeMap::new();
    for p in Plans::on(pool).all().await? {
        if !direct && p.from == from && p.to == to {
            continue;
        }
        // Newest wins: `all` is oldest first.
        edges
            .entry(p.from.clone())
            .or_default()
            .insert(p.to.clone(), p);
    }
    let mut came: BTreeMap<String, StoredPlan> = BTreeMap::new();
    let mut queue = VecDeque::from([from.to_string()]);
    let mut seen = BTreeSet::from([from.to_string()]);
    while let Some(at) = queue.pop_front() {
        if at == to {
            break;
        }
        // Each version's next steps in stored order, so the path chosen
        // between two of equal length is the same every time.
        let mut next: Vec<&StoredPlan> = edges
            .get(&at)
            .map(|m| m.values().collect())
            .unwrap_or_default();
        next.sort_by_key(|p| p.seq);
        for p in next {
            if seen.insert(p.to.clone()) {
                came.insert(p.to.clone(), p.clone());
                queue.push_back(p.to.clone());
            }
        }
    }
    let mut steps = Vec::new();
    let mut at = to.to_string();
    while at != from {
        let Some(p) = came.get(&at) else {
            return Err(EvolveRefusal::NoPath {
                from: from.to_string(),
                to: to.to_string(),
            });
        };
        steps.push(p.clone());
        at = p.from.clone();
    }
    steps.reverse();
    Ok(steps)
}

// ── the run ─────────────────────────────────────────────────────────────

/// What one step did on one database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepRun {
    /// The database already recorded the step's to-version.
    Current,
    /// The step ran: how many statements were sent, and each backfill's
    /// report (10b).
    Ran {
        statements: usize,
        backfills: Vec<Value>,
    },
    /// A backfill stopped at its budget (`backfill.budget`). The database
    /// still records the version before the step; running the step again
    /// resumes from the cursor.
    Backfilling {
        statements: usize,
        backfills: Vec<Value>,
    },
}

impl StepRun {
    pub fn statements(&self) -> usize {
        match self {
            StepRun::Current => 0,
            StepRun::Ran { statements, .. } | StepRun::Backfilling { statements, .. } => {
                *statements
            }
        }
    }

    pub fn backfills(&self) -> &[Value] {
        match self {
            StepRun::Current => &[],
            StepRun::Ran { backfills, .. } | StepRun::Backfilling { backfills, .. } => backfills,
        }
    }
}

/// The database's recorded version.
async fn recorded(target: &Pool) -> Result<Option<String>, EvolveRefusal> {
    match ordo_exec::spacedb::recorded_version(target).await {
        Ok(ordo_exec::spacedb::TargetVersion::At(v)) => Ok(Some(v)),
        Ok(ordo_exec::spacedb::TargetVersion::Unknown) => Ok(None),
        Err(e) => Err(EvolveRefusal::Run {
            database: String::new(),
            from: String::new(),
            to: String::new(),
            class: "unreachable",
            why: e.to_string(),
            transient: true,
        }),
    }
}

/// **Run one stored step on one database.** `registry` is the deployment's
/// own database, where the stored versions and plans are; `target` is the
/// database the step runs on, which may be the same. `label` names the
/// target in a refusal. The caller holds the apply lock.
///
/// In order: the stale check (the target records the step's from-version),
/// the plan digest re-rendered here against the stored one, then the step
/// rendered again on the target with the stored options and run. The
/// target's live shape must hold all of the from-version (the drift check
/// in the apply). Ordo's own tables are written as the run renders them.
pub async fn run_step(
    registry: &Pool,
    target: &Pool,
    label: &str,
    plan: &StoredPlan,
    actor: &str,
) -> Result<StepRun, EvolveRefusal> {
    run_step_with(
        registry,
        target,
        label,
        plan,
        actor,
        &StepContext::default(),
    )
    .await
}

/// **A step stored before `places_need_own_step` was refused** is still the
/// shortest path. With another stored path beside it, the refusal's fix
/// names that path's commands, in order.
async fn way_round(
    control: &Pool,
    label: &str,
    fences: &[(String, i64)],
    plan: &StoredPlan,
    mut e: EvolveRefusal,
) -> EvolveRefusal {
    let EvolveRefusal::Errors { errors, .. } = &mut e else {
        return e;
    };
    let Ok(round) = path_with(control, &plan.from, &plan.to, false).await else {
        return e;
    };
    let tenant = fences.first().map_or(label, |(space, _)| space);
    let commands: Vec<String> = round
        .iter()
        .map(|p| match label {
            "default" => format!("`{}`", run_command(p)),
            _ => format!("`ordo evolve --tenant {tenant} --to {}`", p.to),
        })
        .collect();
    for error in errors
        .iter_mut()
        .filter(|x| x.class == "places_need_own_step")
    {
        error.fix = format!(
            "go through the steps stored beside it: {}",
            commands.join(", then ")
        );
    }
    e
}

/// The command that runs a stored step on the deployment's own database.
fn run_command(p: &StoredPlan) -> String {
    let flags = match parse_options(&p.options) {
        Ok(c) => typed_flags(&c),
        // Every stored plan's options were read back when it was stored.
        Err(_) => String::new(),
    };
    format!("ordo evolve --from {} --to {}{flags} --run", p.from, p.to)
}

/// The options of a step as `ordo evolve` takes them: every flag that was
/// typed when the step was stored, each value quoted for a shell.
fn typed_flags(c: &Choices) -> String {
    let field = |(e, f): &(String, String)| format!("{e}.{f}");
    let places: Vec<String> = c
        .places
        .iter()
        .map(|(k, ch)| format!("{}={}", field(k), ch.as_str()))
        .collect();
    let fills: Vec<String> = c
        .fills
        .iter()
        .map(|(k, fill)| format!("{}={}", field(k), fill.mapping.text()))
        .collect();
    let images: Vec<String> = c
        .fills
        .iter()
        .filter(|(_, fill)| fill.audit == ordo_commandlog::BackfillAudit::Images)
        .map(|(k, _)| field(k))
        .collect();
    let plaintext: Vec<String> = c.keep_plaintext.iter().map(field).collect();
    let reverses: Vec<String> = c
        .reverses
        .iter()
        .map(|(k, mapping)| format!("{}={mapping}", field(k)))
        .collect();
    let rules: Vec<String> = c
        .correspond
        .iter()
        .flat_map(|(part, link)| {
            let named = c.rules_for(part);
            if named.is_empty() {
                return vec![format!("{part}.{link}")];
            }
            named.iter().map(|r| r.text()).collect()
        })
        .collect();
    let mut out = String::new();
    for (flag, value) in [
        ("--places", places.join(",")),
        ("--fill", fills.join("; ")),
        ("--audit-images", images.join(",")),
        ("--keep-plaintext", plaintext.join(",")),
        ("--reverse", reverses.join("; ")),
        ("--correspond", rules.join("; ")),
    ] {
        if !value.is_empty() {
            out.push_str(&format!(" {flag} {}", shell_word(&value)));
        }
    }
    if c.one_way {
        out.push_str(" --one-way");
    }
    out
}

/// `value` as one word of a POSIX shell: as it is when nothing in it is
/// special there, in single quotes otherwise.
fn shell_word(value: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "._-=,/:@%+".contains(c);
    if !value.is_empty() && value.chars().all(plain) {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Whether `space`'s pin fence on `target` is at `epoch` or past it: a step
/// that raises it to `epoch` has converted the values there.
pub(crate) async fn fence_raised(
    target: &Pool,
    space: &str,
    epoch: i64,
) -> Result<bool, PoolError> {
    Ok(target.pin_fence(space).await?.is_some_and(|f| f >= epoch))
}

/// **Finish the step that brought `target` to `at`**, when it stopped after
/// its own transaction. That transaction records the version, and the
/// indexes are built after it, one by one. So a database may record `at`
/// and lack only indexes: they are built here, or the refusal says why not.
/// Whether any was. A database that lacks anything else drifted, which is
/// the drift check's to refuse.
pub(crate) async fn finish_started(
    registry: &Pool,
    target: &Pool,
    label: &str,
    at: &str,
    actor: &str,
) -> Result<bool, EvolveRefusal> {
    match sa::holds(target, registry, at).await {
        Err(sa::NotHeld::Behind(missing)) if missing.iter().all(built_after) => {}
        _ => return Ok(false),
    }
    let Some(stored) = Versions::on(registry).get(at).await? else {
        return Ok(false);
    };
    let program = compiled(&stored)?;
    let run_err = |class: &'static str, why: String, transient: bool| EvolveRefusal::Run {
        database: label.to_string(),
        from: at.to_string(),
        to: at.to_string(),
        class,
        why,
        transient,
    };
    let mut plan = sa::plan_with(target, &program, &Choices::default(), None)
        .await
        .map_err(|e| run_err("internal", e.to_string(), true))?;
    plan.assessed.retain(|a| built_after(&a.change));
    match Box::pin(sa::apply_planned(target, &plan, actor, OP)).await {
        Ok(_) => Ok(true),
        Err(sa::ApplyRefusal::ExecFailed(f)) => {
            Err(run_err("execute_failed", f.failure.to_string(), false))
        }
        Err(e) => Err(run_err(e.class(), format!("{e:?}"), false)),
    }
}

/// An index, which a step builds outside its transaction.
fn built_after(c: &Change) -> bool {
    matches!(
        c,
        Change::AddIndex { .. } | Change::AddUnique { .. } | Change::AddCompositeUnique { .. }
    )
}

/// **The first part of a stored step** on one database: the stale check,
/// the digest re-rendered, the pre-checks, and the expand. `None` when the
/// database already records the step's to-version. A step that converts
/// amounts raises `fences` in the conversion's transaction.
pub(crate) async fn expand_step(
    registry: &Pool,
    target: &Pool,
    label: &str,
    plan: &StoredPlan,
    actor: &str,
    fences: &[(String, i64)],
) -> Result<Option<Expanded>, EvolveRefusal> {
    let with_label = |mut e: EvolveRefusal| {
        if let EvolveRefusal::Run {
            database, from, to, ..
        } = &mut e
        {
            *database = label.to_string();
            *from = plan.from.clone();
            *to = plan.to.clone();
        }
        e
    };
    let now = recorded(target).await.map_err(with_label)?;
    if now.as_deref() == Some(plan.to.as_str()) {
        finish_started(registry, target, label, &plan.to, actor).await?;
        return Ok(None);
    }
    if now.as_deref() != Some(plan.from.as_str()) {
        return Err(EvolveRefusal::Stale {
            database: label.to_string(),
            recorded: now,
            expected: plan.from.clone(),
        });
    }
    let v = Versions::on(registry);
    let (Some(a), Some(b)) = (v.get(&plan.from).await?, v.get(&plan.to).await?) else {
        return Err(VersionRefusal::UnknownVersion(plan.from.clone()).into());
    };
    let mut options = parse_options(&plan.options)?;
    // A rename is copied by the worker (increment 11a), as `render_stored`
    // renders it.
    options.renames_backfill = true;
    // The stored digest against this release's rendering (D3).
    let again = match Box::pin(render_stored(registry, &a, &b, &options)).await {
        Ok(r) => r,
        Err(e) => return Err(way_round(registry, label, fences, plan, e).await),
    };
    if again.digest != plan.digest {
        return Err(EvolveRefusal::DigestMismatch {
            from: plan.from.clone(),
            to: plan.to.clone(),
            expected: plan.digest.clone(),
            rendered: again.digest,
        });
    }
    // Past staging, only a digest staging signed runs (§3.2, 12b).
    crate::rehearsals::require_rehearsed(registry, plan).await?;
    // The step's digest, for what its run records outside the digest.
    options.step = Some(plan.digest.clone());
    if places_step(registry, plan).await? {
        options.fences = fences.to_vec();
    }
    // A unique or a check the step holds to its close stays held on a run
    // again, which finds the new columns there and no backfill (11b part 4).
    options.held = held_of(&again.receipt)
        .into_iter()
        .map(|h| h.name)
        .collect();
    let x = compiled(&a)?;
    let y = compiled(&b)?;
    let run_err = |class: &'static str, why: String, transient: bool| EvolveRefusal::Run {
        database: label.to_string(),
        from: plan.from.clone(),
        to: plan.to.clone(),
        class,
        why,
        transient,
    };
    // A blind index this database is in the middle of computing (B8,
    // B10): run again after the expand, the triage no longer sees it
    // arrive, and a `unique` over it still waits for its end.
    options.indexing_live = indexing_in(target)
        .await
        .map_err(|e| run_err("internal", e.to_string(), true))?;
    // **Forward again across B10** (increment 13): a blind index this
    // database keeps under `y`'s normalization is whole, so the step's
    // reindex of that field is not run. The node trades the index in before
    // it serves `y` (`crate::spaces::Spaces::resolve`); on the deployment's
    // own database, the activation does.
    // Asked only of a step that reindexes: no other step reads them.
    let reindexes = again.receipt["backfills"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|b| b["code"] == "B10");
    let held = if reindexes {
        sa::kept_indexes(target)
            .await
            .map_err(|e| run_err("internal", e.to_string(), true))?
    } else {
        Vec::new()
    };
    let kept = sa::kept_due_in(&held, &y.schema);
    // **A second B10 on a field whose first one is still kept** is
    // refused: the end would keep the index it replaces under the name the
    // first one's kept index holds. The close prunes it.
    for b in again.receipt["backfills"].as_array().into_iter().flatten() {
        let (Some(entity), Some(field)) = (b["entity"].as_str(), b["field"].as_str()) else {
            continue;
        };
        if b["code"] != "B10" || kept.iter().any(|k| k.entity == entity && k.field == field) {
            continue;
        }
        if let Some((k, norm)) = held
            .iter()
            .find(|(k, _)| k.entity == entity && k.field == field)
        {
            return Err(run_err(
                "reindex_kept_index",
                format!(
                    "`{entity}.{field}` still keeps the blind index its last normalize change \
                     replaced (`{}`, under `{}`), so a rollback across that change reads a \
                     whole index. A second change of its `normalize` would replace it. Close \
                     the first one with `ordo evolve --prune`, then run this step again",
                    k.target,
                    if norm.is_empty() {
                        "no normalization"
                    } else {
                        norm
                    },
                ),
                false,
            ));
        }
    }
    let mut p = sa::plan_with(
        target,
        &y,
        &options,
        Some(&sa::as_kept(&x.schema, &y.schema, &kept)),
    )
    .await
    .map_err(|e| run_err("internal", e.to_string(), true))?;
    // The step starts from X on every database: X is the baseline its
    // drift is measured against and the version its record says it left.
    p.prior = Some(x.schema.clone());
    p.prior_doc = serde_json::from_str(&a.artifact).ok();
    p.deployed = Some(a.clone());
    // A removed field or entity is orphaned, never dropped.
    p.assessed.retain(|a| !orphaned(&a.change));
    let mut refusals = p.external.refusals();
    for a in &mut p.assessed {
        a.readers.clear();
        a.refused.retain(|r| r != "drop_read_by_active_op");
        release_held(a, &options.held);
        for r in &a.refused {
            let class = r.split(" — ").next().unwrap_or(r);
            refusals.push(format!("{class} on `{}`", a.change.entity()));
        }
    }
    p.refusals = refusals;
    // The pre-checks on this database (27w): every issue, each with its
    // fix, rather than the first refusal the apply meets.
    let issues = crate::precheck::issues_of(label, &p, &plan.to);
    if !issues.is_empty() {
        return Err(EvolveRefusal::PreChecks {
            from: plan.from.clone(),
            to: plan.to.clone(),
            issues,
        });
    }
    let (statements, backfills, after) =
        match Box::pin(sa::apply_planned(target, &p, actor, OP)).await {
            Ok(sa::Applied::Additive {
                steps,
                backfills,
                after,
                ..
            }) => (steps.len(), backfills, after),
            Ok(sa::Applied::Nothing) => (0, Vec::new(), Vec::new()),
            Ok(sa::Applied::Created(c)) => (c.tables, Vec::new(), Vec::new()),
            Err(sa::ApplyRefusal::ServingDrifted { serving, drift }) => {
                return Err(EvolveRefusal::Drifted {
                    database: label.to_string(),
                    version: serving,
                    drift: drift.iter().map(|c| format!("{} {c}", c.code())).collect(),
                })
            }
            Err(sa::ApplyRefusal::Ghost { serving }) => {
                return Err(EvolveRefusal::Drifted {
                    database: label.to_string(),
                    version: serving,
                    drift: vec!["none of its tables exist".into()],
                })
            }
            Err(sa::ApplyRefusal::Plan) => {
                return Err(run_err(
                    "plan_refused",
                    p.refusals.join("; "),
                    p.probe_busy(),
                ))
            }
            Err(sa::ApplyRefusal::NotApplied(t)) => {
                return Err(run_err(
                    "not_applied",
                    t.refused
                        .iter()
                        .map(|r| format!("{} ({}): {}", r.class, r.change, r.why))
                        .collect::<Vec<_>>()
                        .join("; "),
                    false,
                ))
            }
            Err(sa::ApplyRefusal::ExecFailed(f)) => {
                return Err(run_err("execute_failed", f.failure.to_string(), false))
            }
            Err(other) => return Err(run_err(other.class(), format!("{other:?}"), true)),
        };
    // A step run again after its expand finds its new columns there, so
    // the triage on this database no longer names their backfills or what
    // lands after them. The stored receipt does (increment 11a).
    // A reindex a kept index covers stays out of it too.
    let covered =
        |entity: &str, field: &str| kept.iter().any(|k| k.entity == entity && k.field == field);
    let reindexing: Vec<String> = kept
        .iter()
        .filter_map(|k| y.schema.native(&k.entity)?.field(&k.field))
        .map(|f| ordo_schema::ddl::q(&sa::reindex_column(f)))
        .collect();
    let mut backfills = backfills;
    for r in again.receipt["backfills"].as_array().into_iter().flatten() {
        if let Some(bf) = sa::BackfillStep::from_json(r) {
            if !covered(&bf.entity, &bf.field)
                && !backfills
                    .iter()
                    .any(|b| b.entity == bf.entity && b.field == bf.field)
            {
                backfills.push(bf);
            }
        }
    }
    let mut after = after;
    for r in again.receipt["after"].as_array().into_iter().flatten() {
        let Some(sql) = r.as_str() else { continue };
        if reindexing.iter().any(|c| sql.contains(c.as_str())) {
            continue;
        }
        if !after.iter().any(|s| s.sql.trim_end() == sql) {
            after.push(sa::after_step(sql));
        }
    }
    // **B10 on the deployment's own database** keeps the active version's
    // index the field's own until the activation, so every space there
    // keeps serving the active version through the step; the new index is
    // kept beside it, and the activation trades it in for all of them
    // (`sa::reindex_end`).
    if crate::dual_writes::same_database(target, registry) {
        for b in again.receipt["backfills"].as_array().into_iter().flatten() {
            let (Some(entity), Some(field)) = (b["entity"].as_str(), b["field"].as_str()) else {
                continue;
            };
            if b["code"] != "B10" || covered(entity, field) {
                continue;
            }
            let (Some(e), Some(f)) = (
                y.schema.native(entity),
                y.schema.native(entity).and_then(|e| e.field(field)),
            ) else {
                continue;
            };
            let from = x
                .schema
                .native(entity)
                .and_then(|e| e.field(field))
                .and_then(|f| f.normalize.clone());
            let column = ordo_schema::ddl::q(&sa::reindex_column(f));
            after.retain(|s| !s.sql.contains(column.as_str()));
            after.push(sa::Step {
                code: "B10",
                phase: sa::Phase::Alter,
                sql: sa::reindex_end(e, f, &plan.to, from.as_deref(), true),
                index: None,
                constraint: None,
                table: e.name.clone(),
            });
        }
    }
    Ok(Some(Expanded {
        statements,
        backfills,
        after,
        x,
        y,
        receipt: again.receipt,
    }))
}

/// The blind-index backfills `pool` is in the middle of, from its
/// `$seals` (kinds `index` and `reindex`). None when it has no `$seals`.
async fn indexing_in(pool: &Pool) -> Result<BTreeSet<(String, String)>, PoolError> {
    match pool
        .rows(
            "SELECT \"entity\", \"field\" FROM \"$seals\" \
             WHERE \"kind\" IN ('index', 'reindex')",
        )
        .await
    {
        Ok(rows) => Ok(rows
            .into_iter()
            .filter_map(|r| Some((r.first()?.clone()?, r.get(1)?.clone()?)))
            .collect()),
        Err(e) if e.is_missing_table() => Ok(BTreeSet::new()),
        Err(e) => Err(e),
    }
}

/// What a step's expand left to do (`expand_step`): the backfills, what
/// lands after them, and both programs.
pub(crate) struct Expanded {
    pub statements: usize,
    pub backfills: Vec<sa::BackfillStep>,
    pub after: Vec<sa::Step>,
    pub x: Program,
    pub y: Program,
    /// The stored step's receipt, as this release renders it.
    pub receipt: Value,
}

/// [`run_step`], with the backfills' settings and function runner.
///
/// A step that fills a field (10b) runs in three parts: the expand with the
/// rest of the step, each backfill to its end and verified, then the
/// `NOT NULL` each filled field declares. A kill at any point leaves the
/// database recording the version before the step, and running the step
/// again resumes each backfill from its cursor.
pub async fn run_step_with(
    registry: &Pool,
    target: &Pool,
    label: &str,
    plan: &StoredPlan,
    actor: &str,
    ctx: &StepContext,
) -> Result<StepRun, EvolveRefusal> {
    let sr = StepRunCx {
        registry,
        target,
        label,
        plan,
        actor,
        ctx,
    };
    sr.refuse_move_only()?;
    sr.refuse_open_moves().await?;
    let Some(Expanded {
        statements,
        backfills,
        after,
        x,
        y,
        receipt,
    }) = Box::pin(expand_step(
        registry,
        target,
        label,
        plan,
        actor,
        &ctx.all_fences(),
    ))
    .await?
    else {
        return Ok(StepRun::Current);
    };
    // The backfills (10b), each to its end and verified, then what lands
    // after them. A budget that stops one leaves the step for a run again.
    let mut reports = Vec::new();
    for bf in &backfills {
        let (report, ended) = sr.run_backfill(bf, &y, &receipt).await?;
        reports.push(report);
        if !ended {
            return Ok(StepRun::Backfilling {
                statements,
                backfills: reports,
            });
        }
    }
    sr.refuse_sealed_duplicates(&backfills, &y).await?;
    let after = sr.fenced(after, &backfills);
    sr.finish(&receipt, &after, &backfills, &x, &y).await?;
    Ok(StepRun::Ran {
        statements,
        backfills: reports,
    })
}

/// What every stage of [`run_step_with`] reads: the registry, the
/// database the step runs on and its label, the step, and its context.
struct StepRunCx<'a> {
    registry: &'a Pool,
    target: &'a Pool,
    label: &'a str,
    plan: &'a StoredPlan,
    actor: &'a str,
    ctx: &'a StepContext,
}

impl StepRunCx<'_> {
    /// A refusal of this step on this database.
    fn run_err(&self, class: &'static str, why: String, transient: bool) -> EvolveRefusal {
        EvolveRefusal::Run {
            database: self.label.to_string(),
            from: self.plan.from.clone(),
            to: self.plan.to.clone(),
            class,
            why,
            transient,
        }
    }

    /// A split or a merge (15b) keeps both shapes current only in a move,
    /// whose overlays and soak it needs.
    fn refuse_move_only(&self) -> Result<(), EvolveRefusal> {
        let (label, plan) = (self.label, self.plan);
        let with_label = |mut e: EvolveRefusal| {
            if let EvolveRefusal::Run {
                database, from, to, ..
            } = &mut e
            {
                *database = label.to_string();
                *from = plan.from.clone();
                *to = plan.to.clone();
            }
            e
        };
        // A split or a merge (15b) keeps both shapes current only in a move,
        // whose overlays and soak it needs.
        let receipt_maps: Value = serde_json::from_str(&plan.receipt).unwrap_or_default();
        if !entity_moves(&receipt_maps).is_empty() {
            return Err(with_label(EvolveRefusal::Run {
                database: String::new(),
                from: String::new(),
                to: String::new(),
                class: "move_needs_move",
                why: "the step moves fields from another entity, or merges one, which keeps both \
                      shapes current only in a move: run it per tenant with `ordo evolve --tenant \
                      <id> --to <version>`, or roll it out with `ordo rollout`"
                    .into(),
                transient: false,
            }));
        }
        if !entity_splits(&receipt_maps).is_empty() {
            return Err(with_label(EvolveRefusal::Run {
                database: String::new(),
                from: String::new(),
                to: String::new(),
                class: "split_needs_move",
                why: "the step splits an entity, which keeps both shapes current only in a move: \
                      run it per tenant with `ordo evolve --tenant <id> --to <version>`, or roll it \
                      out with `ordo rollout`"
                    .into(),
                transient: false,
            }));
        }
        if !sa::MapStep::all_of(&receipt_maps).is_empty() {
            return Err(with_label(EvolveRefusal::Run {
                database: String::new(),
                from: String::new(),
                to: String::new(),
                class: "map_needs_move",
                why:
                    "the step splits or merges a field, which keeps both shapes current only in a \
                      move: run it per tenant with `ordo evolve --tenant <id> --to <version>`, or \
                      roll it out with `ordo rollout`"
                        .into(),
                transient: false,
            }));
        }
        Ok(())
    }

    /// On the deployment's own database, a tenant there in a move through
    /// this step holds its constraints until the soaks close together
    /// (increment 11b part 2): the step is not run over it.
    async fn refuse_open_moves(&self) -> Result<(), EvolveRefusal> {
        let (registry, target, label, plan) = (self.registry, self.target, self.label, self.plan);
        if crate::dual_writes::same_database(target, registry) {
            let shared: std::collections::BTreeSet<String> =
                crate::dual_writes::shared_spaces(registry)
                    .await?
                    .into_iter()
                    .map(|(s, _)| s)
                    .collect();
            let moving: Vec<String> = match Versions::on(registry).dual_moves().await {
                Ok(m) => m
                    .into_iter()
                    .filter(|m| m.step == plan.digest && shared.contains(&m.space))
                    .map(|m| m.space)
                    .collect(),
                Err(e) if e.is_missing_table() => Vec::new(),
                Err(e) => return Err(e.into()),
            };
            if !moving.is_empty() {
                return Err(EvolveRefusal::Run {
                    database: label.to_string(),
                    from: plan.from.clone(),
                    to: plan.to.clone(),
                    class: "moves_open",
                    why: format!(
                        "{} on this database {} in a move with dual writes through this step ({}). \
                         The step's constraints land when their soaks close together: `ordo evolve \
                         --tenant <id> --close-soak`, or each soak's end",
                        if moving.len() == 1 {
                            "1 tenant".to_string()
                        } else {
                            format!("{} tenants", moving.len())
                        },
                        if moving.len() == 1 { "is" } else { "are" },
                        moving.join(", ")
                    ),
                    transient: false,
                });
            }
        }
        Ok(())
    }

    /// One backfill, to its end and verified. Answers its report, and
    /// `false` when its budget stopped it with rows still after the cursor.
    async fn run_backfill(
        &self,
        bf: &sa::BackfillStep,
        y: &Program,
        receipt: &Value,
    ) -> Result<(Value, bool), EvolveRefusal> {
        let (target, plan, ctx) = (self.target, self.plan, self.ctx);
        let run_err =
            |class: &'static str, why: String, transient: bool| self.run_err(class, why, transient);
        // Whether the column is new is the step's fact, not this run's: a
        // run again after the expand sees the column there (B5), and the
        // step still added it (B2), so verify still checks every row holds
        // the mapping.
        let mut bf = bf.clone();
        let rendered_new = receipt["backfills"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(sa::BackfillStep::from_json)
            .find(|r| {
                r.entity == bf.entity && r.field == bf.field && matches!(r.code, "B1" | "B2")
            });
        if let Some(r) = rendered_new {
            bf.code = r.code;
        }
        if bf.creator().is_some() {
            let v = crate::versions::Versions::on(self.registry);
            let x = v.get(&plan.from).await?.ok_or_else(|| {
                crate::versions::VersionRefusal::UnknownVersion(plan.from.clone())
            })?;
            let given = with_origins(self.registry, &compiled(&x)?, vec![bf]).await?;
            bf = given.into_iter().next().expect("one in, one out");
        }
        let bf = &bf;
        let Some(entity) = y.schema.native(&bf.entity) else {
            return Err(run_err(
                "internal",
                format!("`{}` is not an entity of `{}`", bf.entity, plan.to),
                false,
            ));
        };
        let worker = crate::backfill::Backfill {
            pool: target,
            step: &plan.digest,
            version: &plan.to,
            fill: bf,
            entity,
            settings: &ctx.settings,
            functions: ctx.functions.clone(),
            keys: ctx.keys.clone(),
            space: None,
        };
        let bf_err =
            |e: crate::backfill::BackfillRefusal| run_err(e.class(), e.to_string(), e.transient());
        let progress = Box::pin(worker.run_with(&ctx.creators))
            .await
            .map_err(bf_err)?;
        let mut report = json!({
            "entity": bf.entity, "field": bf.field, "mapping": bf.mapping.text(),
            "audit": bf.audit.as_str(), "progress": progress.to_json(),
        });
        if !progress.ended {
            // Stopped at its budget, with rows still after the cursor.
            return Ok((report, false));
        }
        // A rename's copy runs beside its versions' dual writes (the rename
        // overlays, increment 11a), so rows change under it by design and
        // verify checks the mapping on every row. So do a seal and a blind
        // index (increment 13): every write seals what it wrote (`$seals`),
        // and verify opens every row. A fill has no overlay outside a move,
        // and verify checks the chunks too.
        let live = matches!(bf.code, "B4" | "B12")
            || bf.sealing_from.is_some()
            || bf.indexing_from.is_some();
        let verified = if live {
            Box::pin(worker.verify_live_and_close()).await
        } else {
            Box::pin(worker.verify_and_close()).await
        }
        .map_err(bf_err)?;
        report["verified"] = json!({
            "rows": verified.rows,
            "already": verified.already,
            "spaces": verified.spaces.iter().map(|s| json!({
                "space": s.space, "rows": s.rows, "content": s.content,
            })).collect::<Vec<_>>(),
        });
        Ok((report, true))
    }

    /// **`sealed unique` by backfill** (C1 over blind indexes, §7.3): equal
    /// values in one space have equal indexes, so the duplicates are read
    /// over the indexes just verified, and named, before the end. The end
    /// asks again under its lock, for a write between this read and it.
    async fn refuse_sealed_duplicates(
        &self,
        backfills: &[sa::BackfillStep],
        y: &Program,
    ) -> Result<(), EvolveRefusal> {
        let target = self.target;
        let run_err =
            |class: &'static str, why: String, transient: bool| self.run_err(class, why, transient);
        for bf in backfills.iter().filter(|b| b.indexing_from.is_some()) {
            let unique = y
                .schema
                .native(&bf.entity)
                .and_then(|e| e.field(&bf.field))
                .is_some_and(|f| f.unique && !f.implicit);
            if !unique {
                continue;
            }
            let found = target
                .rows(&format!(
                    "SELECT \"$space\", string_agg(\"id\"::text, ', ' ORDER BY \"id\"), count(*) \
                     FROM {t} GROUP BY \"$space\", {c} HAVING count(*) > 1 ORDER BY 1, 2 LIMIT 5",
                    t = ordo_schema::ddl::q(&bf.entity),
                    c = ordo_schema::ddl::q(&bf.column),
                ))
                .await
                .map_err(|e| run_err("internal", e.to_string(), true))?;
            if !found.is_empty() {
                let lines: Vec<String> = found
                    .iter()
                    .map(|r| {
                        format!(
                            "space `{}`: rows {}",
                            r.first().cloned().flatten().unwrap_or_default(),
                            r.get(1).cloned().flatten().unwrap_or_default()
                        )
                    })
                    .collect();
                return Err(run_err(
                    "sealed_unique_duplicates",
                    format!(
                        "`{}.{}` is `unique`, and rows of one space hold the same value{}: {}. \
                         Change or remove all but one of each, then run the step again; the \
                         indexes stay computed, and every write keeps them current",
                        bf.entity,
                        bf.field,
                        if bf.code == "B10" {
                            " under its new `normalize`"
                        } else {
                            ""
                        },
                        lines.join("; ")
                    ),
                    false,
                ));
            }
        }
        Ok(())
    }

    /// `after`, with each fence the context names raised in the end's own
    /// transaction, when the step seals or indexes and has an end.
    fn fenced(&self, after: Vec<sa::Step>, backfills: &[sa::BackfillStep]) -> Vec<sa::Step> {
        let ctx = self.ctx;
        let mut after = after;
        let sealing = backfills
            .iter()
            .any(|b| b.sealing_from.is_some() || b.indexing_from.is_some());
        let fence_now = sealing && !after.is_empty();
        if fence_now {
            // In the end's own transaction (it runs after the records' lock).
            after.extend(
                ctx.all_fences()
                    .iter()
                    .map(|(space, epoch)| sa::fence_step("B7", space, *epoch)),
            );
        }
        after
    }

    /// The end: the step landed, its kept columns orphaned, the step
    /// checked and recorded, and what it leaves behind orphaned.
    async fn finish(
        &self,
        receipt: &Value,
        after: &[sa::Step],
        backfills: &[sa::BackfillStep],
        x: &Program,
        y: &Program,
    ) -> Result<(), EvolveRefusal> {
        let (target, plan, actor) = (self.target, self.plan, self.actor);
        let run_err =
            |class: &'static str, why: String, transient: bool| self.run_err(class, why, transient);
        // A unique or a check the step held lands with `after`: the rows are
        // checked first, so one that would not land is named (11b part 4).
        let held = held_of(receipt);
        let what = format!("stored plan {} ({})", plan.seq, plan.digest);
        let sent = || sa::Sent {
            actor,
            op: OP,
            what: &what,
        };
        // The end lands the one way a step finishes (`sa::land_step`): the
        // held rows checked, the statements sent, each fill and held check
        // forgotten.
        sa::land_step(
            target,
            &sa::Landing {
                held: &held,
                after,
                fills: backfills,
                to: &plan.to,
                fix: &format!(
                    "run the step again (`ordo evolve --from {} --to {} --run`)",
                    plan.from, plan.to
                ),
                sent: sent(),
            },
        )
        .await
        .map_err(|e| run_err(e.class(), e.to_string(), e.transient()))?;
        self.orphan_kept(backfills).await?;
        // What was applied is checked rather than assumed, then recorded.
        sa::record_step(target, &y.schema, &plan.from, &plan.to, &sent())
            .await
            .map_err(|e| match e {
                sa::NotRecorded::StillBehind(other) => run_err(
                    "still_behind",
                    format!(
                        "the database still lacks part of `{}` after the step: {other:?}",
                        plan.to
                    ),
                    false,
                ),
                sa::NotRecorded::Internal(e) => run_err("internal", e, true),
            })?;
        // What the step leaves behind (§2.7): a removed field or entity is
        // orphaned, and `$orphans` records it for erasure, export and pruning.
        sa::record_orphans(target, &x.schema, y, Some(&plan.from), actor)
            .await
            .map_err(|e| run_err("internal", e.to_string(), true))?;
        Ok(())
    }

    /// `seal.keep_plaintext`: the kept plaintext column is an orphan, for
    /// erasure, export and pruning (increment 14's table).
    /// B10's old blind index too: kept and written until it is pruned, so a
    /// rollback in the meantime reads a whole index.
    async fn orphan_kept(&self, backfills: &[sa::BackfillStep]) -> Result<(), EvolveRefusal> {
        let (target, plan, actor) = (self.target, self.plan, self.actor);
        let kept: Vec<ordo_exec::orphans::Left> = backfills
            .iter()
            .filter_map(|b| {
                let column = match (&b.kept_plaintext, b.code) {
                    (Some(k), _) => k.clone(),
                    (None, "B10") => format!("{}$bidx$prev", b.field),
                    _ => return None,
                };
                Some(ordo_exec::orphans::Left {
                    entity: b.entity.clone(),
                    field: Some(column.clone()),
                    columns: vec![column],
                    sealed: false,
                })
            })
            .collect();
        if !kept.is_empty() {
            ordo_exec::orphans::record(
                target,
                &kept,
                Some(&plan.from),
                &plan.to,
                actor,
                ordo_exec::clock::now_secs(),
            )
            .await
            .map_err(|e| self.run_err("internal", e.to_string(), true))?;
        }
        Ok(())
    }
}

/// What [`replay`] did on one database.
#[derive(Debug, Clone)]
pub struct Replayed {
    /// The version the database recorded before.
    pub from: String,
    pub to: String,
    /// Each step run, in order, with what it did.
    pub steps: Vec<(StoredPlan, StepRun)>,
    /// Where the path left its tenants when it stopped after values were
    /// converted, and what to run ([`crate::every_tenant::walk`]). Empty
    /// otherwise.
    pub note: String,
}

impl Replayed {
    pub fn to_json(&self) -> Value {
        json!({
            "from": self.from,
            "to": self.to,
            "steps": self.steps.iter().map(|(p, r)| json!({
                "from": p.from, "to": p.to, "seq": p.seq, "digest": p.digest,
                "statements": r.statements() as i64,
                "ran": matches!(r, StepRun::Ran { .. }),
                "backfilling": matches!(r, StepRun::Backfilling { .. }),
                "backfills": r.backfills(),
            })).collect::<Vec<_>>(),
            "note": self.note,
        })
    }

    /// A backfill stopped at its budget: the database is still on the
    /// step's from-version.
    pub fn backfilling(&self) -> bool {
        self.steps
            .last()
            .is_some_and(|(_, r)| matches!(r, StepRun::Backfilling { .. }))
    }
}

/// **Replay the stored path on one database**, from the version it records
/// to `to`, one stored step at a time. Stops at the first refusal; the
/// steps before it stay run, and the database records the last one.
pub async fn replay(
    registry: &Pool,
    target: &Pool,
    label: &str,
    to: &str,
    actor: &str,
) -> Result<Replayed, EvolveRefusal> {
    replay_with(registry, target, label, to, actor, &StepContext::default()).await
}

/// [`replay`], with the backfills' settings and function runner. A step
/// whose backfill stops at its budget ends the replay there.
pub async fn replay_with(
    registry: &Pool,
    target: &Pool,
    label: &str,
    to: &str,
    actor: &str,
    ctx: &StepContext,
) -> Result<Replayed, EvolveRefusal> {
    let to = Versions::on(registry).resolve(to).await?;
    let Some(from) = recorded(target).await? else {
        return Err(EvolveRefusal::Stale {
            database: label.to_string(),
            recorded: None,
            expected: "a stored version".into(),
        });
    };
    finish_started(registry, target, label, &from, actor).await?;
    let steps = path(registry, &from, &to).await?;
    let mut out = Vec::with_capacity(steps.len());
    for p in steps {
        let r = run_step_with(registry, target, label, &p, actor, ctx).await?;
        let stop = matches!(r, StepRun::Backfilling { .. });
        out.push((p, r));
        if stop {
            break;
        }
    }
    Ok(Replayed {
        from,
        to,
        steps: out,
        note: String::new(),
    })
}

/// The receipt's changes, each as one line, for a person.
pub fn receipt_lines(receipt: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for c in receipt["changes"].as_array().into_iter().flatten() {
        let mut line = format!(
            "{} [{}] {}",
            c["code"].as_str().unwrap_or("?"),
            c["class"].as_str().unwrap_or("?"),
            c["change"].as_str().unwrap_or("?")
        );
        if let Some(o) = c["option"].as_str() {
            line.push_str(&format!(" · option: {o}"));
        }
        if c["orphaned"].as_bool() == Some(true) {
            line.push_str(" · orphaned, kept");
        }
        out.push(line);
        for r in c["reverse"].as_array().into_iter().flatten() {
            out.push(format!("    reverse: {}", r.as_str().unwrap_or_default()));
        }
        if let Some(n) = c["reverseNote"].as_str() {
            out.push(format!("    reverse note: {n}"));
        }
    }
    for s in receipt["forward"].as_array().into_iter().flatten() {
        out.push(format!("forward: {}", s.as_str().unwrap_or_default()));
    }
    for b in receipt["backfills"].as_array().into_iter().flatten() {
        let target = match b["field"].as_str() {
            Some("") => b["entity"].as_str().unwrap_or("?").to_string(),
            f => format!(
                "{}.{}",
                b["entity"].as_str().unwrap_or("?"),
                f.unwrap_or("?")
            ),
        };
        let mut line = format!(
            "backfill: {target} = {} · audit: {}",
            b["mapping"].as_str().unwrap_or("?"),
            b["audit"].as_str().unwrap_or("?"),
        );
        if let Some(f) = b["function"].as_object() {
            let list = |k: &str| {
                f.get(k)
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "none".into())
            };
            line.push_str(&format!(
                " · function code {} · secrets: {} · hosts: {}",
                f.get("codeHash").and_then(|v| v.as_str()).unwrap_or("?"),
                list("secrets"),
                list("hosts")
            ));
        }
        if b["reproducible"].as_bool() == Some(false) {
            line.push_str(" · not reproducible: staging may get other values");
        }
        out.push(line);
        if let Some(n) = b["oldValues"].as_str() {
            out.push(format!("    old values: {n}"));
        }
        if let Some(n) = b["plaintext"].as_str() {
            out.push(format!("    plaintext: {n}"));
        }
        if let Some(n) = b["index"].as_str() {
            out.push(format!("    index: {n}"));
        }
        if let Some(n) = b["unique"].as_str() {
            out.push(format!("    unique: {n}"));
        }
    }
    for s in receipt["after"].as_array().into_iter().flatten() {
        out.push(format!(
            "after backfill: {}",
            s.as_str().unwrap_or_default()
        ));
    }
    out
}

// ── the door ────────────────────────────────────────────────────────────

/// `ordo evolve --from X --to Y`: render, check and store a plan; with
/// `run`, run it on the deployment's own database too.
pub const EVOLVE: &str = "std.deployment.evolve";
/// The stored plans; with `from` and `to`, that edge's.
pub const PLANS: &str = "std.deployment.plans";
/// `ordo evolve --tenant T`: replay the stored path on the tenant's
/// database, then pin the tenant.
pub const REPLAY: &str = "std.deployment.replay";
/// `ordo evolve --failures [--tenant T]`: **the list** (owner ruling
/// 2026-11-30): the rows a backfill function failed on, and those that took
/// the plan's fallback, in the deployment's database or the tenant's.
pub const FAILURES: &str = "std.deployment.backfillFailures";
/// The most list rows one read answers.
pub const FAILURES_LIMIT: i64 = 1000;
/// `ordo rollback --dry-run`: whether the version a rollback would return
/// to can still read its externals and peers here (F4).
pub const ROLLBACK_CHECK: &str = "std.deployment.rollbackCheck";
/// `ordo evolve --tenant T --revert`: a tenant in its soak back on the
/// version it moved from, every write kept (increment 11a).
pub const REVERT_SOAK: &str = "std.deployment.revertSoak";
/// `ordo evolve --tenant T --close-soak`: end a tenant's soak now
/// (increment 11a). The old columns are orphaned.
pub const CLOSE_SOAK: &str = "std.deployment.closeSoak";

ordo_api::op_enum! {
    /// The stored-step ops. [`execute`] matches on it with no catch-all, so
    /// an op with no arm does not compile. `deploy_ops::execute_boxed` asks
    /// it which ops take the short boxed path, so a new one takes it too.
    pub enum EvolveOp {
        Evolve => EVOLVE,
        Plans => PLANS,
        Replay => REPLAY,
        RollbackCheck => ROLLBACK_CHECK,
        Failures => FAILURES,
        RevertSoak => REVERT_SOAK,
        CloseSoak => CLOSE_SOAK,
    }
}

/// A stored step a tenant moves through with dual writes (increment 11a):
/// one that backfills, each by a per-row mapping.
pub(crate) fn dual_writes_step(p: &StoredPlan) -> bool {
    let Ok(receipt) = serde_json::from_str::<Value>(&p.receipt) else {
        return false;
    };
    let fills = receipt["backfills"].as_array().cloned().unwrap_or_default();
    let entities = !entity_renames(&receipt).is_empty()
        || !entity_splits(&receipt).is_empty()
        || !entity_moves(&receipt).is_empty();
    (!fills.is_empty() || entities)
        && fills.iter().all(|b| {
            b["sql"].is_string()
                || b["copyFrom"].is_string()
                || b["partOf"].is_object()
                || b["mergeFrom"].is_object()
                // A backend function: the move's catch-up computes what the
                // version before writes (owner ruling 2026-11-30, ask 1).
                || waits_for_catch_up(b)
        })
}

/// A stored backfill no per-row rule keeps current
/// ([`sa::FillMapping::by_catch_up`]): a backend function's, a tree's, or
/// the creators of an entity that gains `acl`.
fn waits_for_catch_up(b: &Value) -> bool {
    b["function"].is_object() || b["treeOf"].is_string() || b["creatorOf"].is_object()
}

/// Whether a stored step makes an entity a tree, or gives one `acl`: what
/// the version before writes after it is brought up at the activation.
fn tree_step(p: &StoredPlan) -> bool {
    serde_json::from_str::<Value>(&p.receipt).is_ok_and(|r| {
        r["backfills"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|b| b["treeOf"].is_string() || b["creatorOf"].is_object())
    })
}

/// Whether a stored step fills a field with a backend function, gives a
/// split's old field back by one, makes an entity a tree, or gives an
/// entity `acl`. On the deployment's own database such
/// a move walks one tenant's rows (`crate::dual_writes`), and a rollout
/// does not drive it there.
pub(crate) fn function_step(p: &StoredPlan) -> bool {
    let Ok(receipt) = serde_json::from_str::<Value>(&p.receipt) else {
        return false;
    };
    receipt["backfills"]
        .as_array()
        .into_iter()
        .flatten()
        .any(waits_for_catch_up)
        || sa::MapStep::all_of(&receipt)
            .iter()
            .any(|m| m.reverse.iter().any(|r| r.function().is_some()))
}

/// Each move or entity merge a stored step makes, `(entity, from)`, as its
/// receipt records it.
pub(crate) fn entity_moves(receipt: &Value) -> Vec<(String, String)> {
    receipt["entityMoves"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            Some((
                r["entity"].as_str()?.to_string(),
                r["from"].as_str()?.to_string(),
            ))
        })
        .collect()
}

/// Each entity a stored step splits off another, `(part, whole)`, as its
/// receipt records it.
pub(crate) fn entity_splits(receipt: &Value) -> Vec<(String, String)> {
    receipt["entitySplits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            Some((
                r["entity"].as_str()?.to_string(),
                r["from"].as_str()?.to_string(),
            ))
        })
        .collect()
}

/// **A unique or a check a step holds is not probed before its copy**
/// (11b part 4): its probe would read a column the expand has not made,
/// and the copied rows are checked against it instead ([`sa::check_held`]).
pub(crate) fn release_held(a: &mut sa::Assessed, held: &std::collections::BTreeSet<String>) {
    let is_held = match &a.change {
        Change::AddUnique { object, .. }
        | Change::AddCompositeUnique { object, .. }
        | Change::AddCheck { object, .. } => held.contains(object),
        _ => false,
    };
    if is_held {
        a.probe = None;
        a.refused
            .retain(|r| r != "probe_not_empty" && !r.starts_with("probe_unavailable"));
    }
}

/// The uniques and checks a stored step holds to its close (increment 11b
/// part 4), from its receipt.
pub(crate) fn held_of(receipt: &Value) -> Vec<sa::Held> {
    receipt["held"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(sa::Held::from_json)
        .collect()
}

/// A stored step that seals a field (increment 13). Its end drops the
/// plaintext and raises the tenant's pin fence, so it is the last step of
/// a replay before the pin.
pub(crate) fn sealing_step(p: &StoredPlan) -> bool {
    serde_json::from_str::<Value>(&p.receipt).is_ok_and(|r| {
        r["backfills"].as_array().is_some_and(|b| {
            b.iter()
                .any(|x| x["sealFrom"].is_string() || x["indexFrom"].is_string())
        })
    })
}

/// **A stored step that converts amounts in place** ([`converts_places`]).
/// The version before would write at the old places, and nothing in a row
/// says which places it is at. So the conversion raises the pin fence in
/// its own transaction. More steps may follow it before the pin
/// ([`crate::every_tenant::walk`]).
pub(crate) async fn places_step(control: &Pool, p: &StoredPlan) -> Result<bool, EvolveRefusal> {
    let options = parse_options(&p.options)?;
    if options.places.is_empty() {
        return Ok(false);
    }
    let v = Versions::on(control);
    let (Some(a), Some(b)) = (v.get(&p.from).await?, v.get(&p.to).await?) else {
        return Err(VersionRefusal::UnknownVersion(p.from.clone()).into());
    };
    let (x, y) = (compiled(&a)?, compiled(&b)?);
    let places = |p: &Program, entity: &str, field: &str| {
        ordo_schema::diff::declared_places(p.schema.native(entity)?.field(field)?)
    };
    Ok(options.places.iter().any(|((entity, field), choice)| {
        match (places(&x, entity, field), places(&y, entity, field)) {
            (Some((money, from)), Some((_, to))) => converts_places(money, from, to, Some(*choice)),
            _ => false,
        }
    }))
}

/// A stored step whose every backfill is B10, a blind index computed again
/// under a new `normalize`.
pub fn reindex_only(p: &StoredPlan) -> bool {
    serde_json::from_str::<Value>(&p.receipt).is_ok_and(|r| {
        r["backfills"]
            .as_array()
            .is_some_and(|b| !b.is_empty() && b.iter().all(|x| x["code"] == "B10"))
    })
}

/// What a move command runs its backfills with: the step's settings, with
/// the caller's `budget` and `chunkRows` when given.
async fn move_context(
    ops: &crate::deployment_ops::DeploymentOps,
    bound: &ordo_api::BoundParams,
) -> Result<StepContext, ExecError> {
    const WHAT: &str = "the move was not run";
    let mut ctx = ops.step_context().await?;
    let count = |k: &str| -> Result<Option<u32>, EvolveRefusal> {
        match bound.0.get(k).and_then(|v| v.as_str()).map(str::trim) {
            None | Some("") => Ok(None),
            Some(n) => n
                .parse::<u32>()
                .ok()
                .filter(|n| *n > 0)
                .map(Some)
                .ok_or_else(|| {
                    EvolveRefusal::Options(format!("`{k}` is a count above 0, not `{n}`"))
                }),
        }
    };
    if let Some(b) = count("budget").map_err(|e| e.to_exec_error(WHAT))? {
        ctx.settings.budget = Some(b);
    }
    if let Some(n) = count("chunkRows").map_err(|e| e.to_exec_error(WHAT))? {
        ctx.settings.chunk_rows = n;
    }
    Ok(ctx)
}

/// What [`rollback_check`] found.
#[derive(Debug, Clone)]
pub struct RollbackCheck {
    pub version: String,
    pub active: Option<String>,
    /// One line per external or peer table the version can no longer read.
    pub refusals: Vec<String>,
    pub notes: Vec<String>,
    /// Each tenant not on the version, what the rollback does to it and
    /// whether every write is kept (§2.5, increment 11b).
    pub tenants: Vec<Value>,
}

impl RollbackCheck {
    pub fn to_json(&self) -> Value {
        json!({
            "version": self.version, "active": self.active,
            "refusals": self.refusals, "notes": self.notes,
            "ok": self.refusals.is_empty(), "tenants": self.tenants,
        })
    }
}

/// **F4: the check a rollback runs before it returns to `version`.** A
/// version pin does not cover a foreign table or a peer's columns, so the
/// version a rollback returns to is checked against them as they are now
/// (`plan-evolution-federation.md` §3.4, §4). Reads; changes nothing.
///
/// A row on the deployment's own database with no value in a field the
/// version requires is a refusal too, as the rollback itself refuses it.
pub async fn rollback_check(
    pool: &Pool,
    pools: Option<&dyn ordo_exec::route::PoolResolver>,
    version: &str,
) -> Result<RollbackCheck, EvolveRefusal> {
    let v = Versions::on(pool);
    let version = v.resolve(version).await?;
    let Some(a) = v.get(&version).await? else {
        return Err(VersionRefusal::UnknownVersion(version).into());
    };
    let program = compiled(&a)?;
    let report = crate::external_check::check(pool, &program.schema)
        .await
        .map_err(EvolveRefusal::Store)?;
    let tenants = crate::every_tenant::rollback_tenants(pool, pools, &version).await?;
    let active = v.active_version().await?;
    let mut refusals = report.refusals();
    if active.as_deref() != Some(version.as_str()) {
        let rows = sa::no_value_in(pool, &version, &program.schema, None)
            .await
            .map_err(EvolveRefusal::Store)?;
        refusals.extend(rows.iter().map(|r| r.to_string()));
    }
    Ok(RollbackCheck {
        version,
        active,
        refusals,
        notes: report.notes,
        tenants,
    })
}

/// The three ops' specs.
pub fn specs() -> Vec<ordo_api::OpSpec> {
    use ordo_api::{
        FieldSpec, NotSyncable, OpCost, OpKind, OpSpec, ParamSpec, ParamTy, RefineTier, Syncability,
    };
    let text = |name: &str, max: u32, required: bool| ParamSpec {
        name: name.to_string(),
        ty: ParamTy::Text { max_len: Some(max) },
        required,
        bounds: None,
    };
    let flag = |name: &str| ParamSpec {
        name: name.to_string(),
        ty: ParamTy::Bool,
        required: false,
        bounds: None,
    };
    let spec = |name: &str, kind: OpKind, params: Vec<ParamSpec>, fields: &[&str]| OpSpec {
        name: name.to_string(),
        version_hash: crate::deployment_ops::PLATFORM_VERSION.to_string(),
        kind,
        params,
        output_fields: fields.iter().map(|f| FieldSpec::new(*f)).collect(),
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(if kind == OpKind::Read {
            NotSyncable::NoAnchor
        } else {
            NotSyncable::NotARead
        }),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    };
    vec![
        spec(
            EVOLVE,
            OpKind::Write,
            vec![
                text("from", 128, true),
                text("to", 128, true),
                // `entity.field=rescale|keep`, comma-separated.
                text("places", 4096, false),
                // `entity.field=<expression>` or `entity.field=fn <name>
                // [secrets a,b] [hosts h,i]`, `;`-separated (10b).
                text("fill", 4096, false),
                // `entity.field`, comma-separated: fills audited with full
                // per-row images instead of a summary.
                text("auditImages", 1024, false),
                // `entity.field`, comma-separated: seals that keep the
                // plaintext column, orphaned (`seal.keep_plaintext`, D9).
                text("keepPlaintext", 1024, false),
                // `entity.field=<expression>`, `;`-separated: a split's or a
                // merge's reverse for each old field (15b).
                text("reverse", 4096, false),
                // `part.link`, comma-separated: an entity split's rule.
                text("correspond", 1024, false),
                // Accept a split or a merge with no reverse: one way.
                flag("oneWay"),
                // The digest the step rendered to where it was rehearsed.
                text("expectDigest", 128, false),
                // Run the stored plan on the deployment's own database.
                flag("run"),
                // The deployment owner's approval of a sign-in method
                // removal: the number of people the warning named (Q6).
                text("approveSignInRemoval", 20, false),
            ],
            &[
                "from",
                "to",
                "digest",
                "stored",
                "seq",
                "options",
                "receipt",
                "readers",
                "signIn",
                "prechecks",
                "ran",
            ],
        ),
        spec(
            PLANS,
            OpKind::Read,
            vec![text("from", 128, false), text("to", 128, false)],
            &["plans"],
        ),
        spec(
            FAILURES,
            OpKind::Read,
            // Absent: the deployment's own database.
            vec![text("tenant", 128, false)],
            &["database", "rows", "listed", "fallbacks"],
        ),
        spec(
            ROLLBACK_CHECK,
            OpKind::Read,
            vec![text("version", 128, true)],
            &["version", "active", "refusals", "notes", "ok", "tenants"],
        ),
        spec(
            REPLAY,
            OpKind::Write,
            vec![
                text("tenant", 128, true),
                // Absent: the active version.
                text("to", 128, false),
                // A move with dual writes (increment 11a): chunks this run
                // may take, rows per chunk, and `soak.length` (`7d`, `0`).
                text("budget", 12, false),
                text("chunkRows", 12, false),
                text("soak", 16, false),
            ],
            &["tenant", "from", "to", "steps", "note", "pinned", "move"],
        ),
        spec(
            REVERT_SOAK,
            OpKind::Write,
            vec![text("tenant", 128, true)],
            &["tenant", "from", "to", "phase", "pinned"],
        ),
        spec(
            CLOSE_SOAK,
            OpKind::Write,
            vec![text("tenant", 128, true)],
            &["tenant", "from", "to", "phase", "closed", "orphaned"],
        ),
    ]
}

/// Run one of the [`EvolveOp`]s. The caller is the deployment owner on the home
/// space (`deploy_ops::execute` checked).
/// [`execute`], its future made and boxed in a frame of its own
/// (`crate::deploy_ops::execute_boxed` says why).
pub fn execute_boxed<'a>(
    ops: &'a crate::deployment_ops::DeploymentOps,
    name: &'a str,
    bound: &'a ordo_api::BoundParams,
    caller: &'a str,
) -> futures::future::BoxFuture<'a, Result<Value, ExecError>> {
    Box::pin(execute(ops, name, bound, caller))
}

pub async fn execute(
    ops: &crate::deployment_ops::DeploymentOps,
    name: &str,
    bound: &ordo_api::BoundParams,
    caller: &str,
) -> Result<Value, ExecError> {
    let text = |k: &str| bound_text(bound, k);
    let pool = &ops.pool;
    let op = EvolveOp::named(name)
        .ok_or_else(|| ExecError::internal(format!("`{name}` is not an evolve op")))?;
    match op {
        EvolveOp::Evolve => evolve_op(ops, bound, caller).await,
        EvolveOp::Plans => plans_op(ops, bound).await,
        EvolveOp::Failures => failures_op(ops, bound).await,
        EvolveOp::RevertSoak | EvolveOp::CloseSoak => soak_op(ops, name, bound, caller).await,
        EvolveOp::Replay => replay_op(ops, bound, caller).await,
        EvolveOp::RollbackCheck => Ok(rollback_check(
            pool,
            Some(ops.pools.as_ref()),
            text("version").unwrap_or_default(),
        )
        .await
        .map_err(|e| e.to_exec_error("the version could not be checked"))?
        .to_json()),
    }
}

/// A text parameter of an op, trimmed; `None` when absent or blank.
fn bound_text<'a>(bound: &'a ordo_api::BoundParams, k: &str) -> Option<&'a str> {
    bound
        .0
        .get(k)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// `evolve`: render and store the plan, check it on every database, and
/// run it on the deployment's database when asked.
async fn evolve_op(
    ops: &crate::deployment_ops::DeploymentOps,
    bound: &ordo_api::BoundParams,
    caller: &str,
) -> Result<Value, ExecError> {
    let text = |k: &str| bound_text(bound, k);
    let pool = &ops.pool;
    const WHAT: &str = "the plan was not stored";
    let options = typed_options_with(
        text("places").unwrap_or_default(),
        text("fill").unwrap_or_default(),
        text("auditImages").unwrap_or_default(),
        text("keepPlaintext").unwrap_or_default(),
        text("reverse").unwrap_or_default(),
        bound
            .0
            .get("oneWay")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    )
    .and_then(|mut c| {
        c.parse_correspond(text("correspond").unwrap_or_default())
            .map_err(|e| EvolveRefusal::Options(format!("--correspond {e}")))?;
        Ok(c)
    })
    .map_err(|e| e.to_exec_error(WHAT))?;
    let run = bound
        .0
        .get("run")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let lock = if run {
        Some(take_lock(pool).await.map_err(|e| e.to_exec_error(WHAT))?)
    } else {
        None
    };
    let approved = match text("approveSignInRemoval") {
        None => None,
        Some(n) => Some(n.parse::<u64>().map_err(|_| {
            EvolveRefusal::Options(format!(
                "`--approve-sign-in-removal {n}` is not a count: name the number of \
                 people the warning gave"
            ))
            .to_exec_error(WHAT)
        })?),
    };
    // Boxed, as each large step below is: the door's task runs on a
    // worker's own stack.
    let done = Box::pin(evolve_approved(
        pool,
        text("from").unwrap_or_default(),
        text("to").unwrap_or_default(),
        &options,
        text("expectDigest"),
        approved,
        caller,
        ordo_exec::clock::now_secs(),
    ))
    .await
    .map_err(|e| e.to_exec_error(WHAT))?;
    if let Some(removal) = done.sign_in.as_ref().filter(|r| r.people > 0) {
        // Q6: the deployment owner's approval, on the stream.
        ops.record(
            caller,
            EVOLVE,
            "sign-in-removal-approved",
            format!(
                "from={} to={} removed={} people={} by={caller}",
                done.plan.from,
                done.plan.to,
                removal.removed.join("+"),
                removal.people
            ),
        );
    }
    if done.stored {
        ops.record(
            caller,
            EVOLVE,
            "plan-stored",
            format!(
                "from={} to={} digest={} by={caller}",
                done.plan.from, done.plan.to, done.plan.digest
            ),
        );
    }
    let mut row = done.to_json();
    row["ran"] = Value::Null;
    // The pre-checks on every database (27w). The plan is stored
    // either way: it is the same everywhere, and the data is not.
    let checks = Box::pin(crate::precheck::precheck(
        pool,
        ops.pools.as_ref(),
        &done.plan,
    ))
    .await
    .map_err(|e| e.to_exec_error("the plan was stored and not checked"))?;
    row["prechecks"] = checks.to_json();
    if run && !checks.issues.is_empty() {
        return Err(EvolveRefusal::PreChecks {
            from: done.plan.from.clone(),
            to: done.plan.to.clone(),
            issues: checks.issues,
        }
        .to_exec_error("the plan was stored and not run"));
    }
    if run {
        run_evolved(ops, &done, caller, lock, &mut row).await?;
    }
    Ok(row)
}

/// `evolve --run`: run the stored step on the deployment's database,
/// moving its own space for a seal, then release the change lock.
async fn run_evolved(
    ops: &crate::deployment_ops::DeploymentOps,
    done: &Evolved,
    caller: &str,
    lock: Option<crate::change_lock::ChangeLock>,
    row: &mut Value,
) -> Result<(), ExecError> {
    let pool = &ops.pool;
    let mut ctx = ops.step_context().await?;
    // **A seal on the deployment's database** (increment 13):
    // its end drops the plaintext (or replaces the index) the
    // version before writes. The deployment's own space is
    // served under a pin from here, so its end can fence the
    // version before, and the own space then moves to the
    // version the database holds, first, as a rollout moves it
    // (Q4). Its writes are accepted and sealed by that version.
    // A step that only reindexes (B10) keeps the active
    // version's index on this database until the activation
    // (`sa::reindex_end`): every space here, the own space
    // included, stays on the active version and needs no fence.
    // **A tree** (B9), or an entity that gains `acl` (A6): the version before serves until the activation, and
    // what it writes is placed again there with the writes held
    // (`crate::tree_places`). The own space is served under a pin from
    // here too, so that activation can fence it.
    // **Converted amounts** (B11) end the same way: the version before
    // would write, and read, at the old places.
    let converts = places_step(pool, &done.plan)
        .await
        .map_err(|e| e.to_exec_error("the plan was stored and not run"))?;
    let sealing = converts || (sealing_step(&done.plan) && !reindex_only(&done.plan));
    if sealing || tree_step(&done.plan) {
        let own = Versions::on(pool)
            .own_pin_made(&ops.home, caller, ordo_exec::clock::now_secs())
            .await
            .map_err(|e| e.to_exec_error("the plan was stored and not run"))?;
        if let Some((version, epoch)) = own {
            take_own(ops, &version, epoch, false).await;
            if sealing {
                ctx.fence = Some((ops.home.clone(), epoch + 1));
            }
        }
    }
    let ran = Box::pin(run_step_with(
        pool, pool, "default", &done.plan, caller, &ctx,
    ))
    .await;
    let ran = match ran {
        Ok(ran) => ran,
        Err(e) => return Err(not_ended(pool, &done.plan, &ctx, e).await),
    };
    let own_moved = if sealing && !matches!(ran, StepRun::Backfilling { .. }) {
        let at = ordo_exec::clock::now_secs();
        Versions::on(pool)
            .pin_own_for_step(&ops.home, &done.plan.to, caller, at)
            .await
            .map_err(|e| {
                e.to_exec_error("the step ran and the deployment's own space was not moved")
            })?;
        if let Some((version, epoch)) = Versions::on(pool)
            .own_pin()
            .await
            .map_err(|e| e.to_exec_error("the own space's pin could not be read"))?
            .map(|(_, v, e)| (v, e))
        {
            take_own(ops, &version, epoch, true).await;
        }
        true
    } else {
        false
    };
    drop(lock);
    ops.record(
        caller,
        EVOLVE,
        "plan-run",
        format!(
            "from={} to={} digest={} database=default by={caller}",
            done.plan.from, done.plan.to, done.plan.digest
        ),
    );
    row["ran"] = json!({
        "database": "default",
        "statements": ran.statements() as i64,
        "current": ran == StepRun::Current,
        "backfills": ran.backfills(),
        "ownSpace": if own_moved {
            json!({ "space": ops.home, "version": done.plan.to })
        } else {
            Value::Null
        },
    });
    Ok(())
}

/// A direct run that stopped. Once the values are converted the own space is
/// fenced and not moved, which the answer says with the command that ends it.
async fn not_ended(
    pool: &Pool,
    plan: &StoredPlan,
    ctx: &StepContext,
    cause: EvolveRefusal,
) -> ExecError {
    if let Some((home, epoch)) = &ctx.fence {
        match fence_raised(pool, home, *epoch).await {
            Ok(false) => {}
            Ok(true) => {
                return EvolveRefusal::Stopped {
                    cause: Box::new(cause),
                    now: format!(
                        "The stored values are converted, so `{}` may write no more there, and \
                         every write to the deployment's own space is refused until the step \
                         ends. Fix the cause, then run it again: `{}`",
                        plan.from,
                        run_command(plan)
                    ),
                }
                .to_exec_error("the plan was stored and its step did not end")
            }
            Err(e) => eprintln!("evolve: the pin fence of `{home}` was not read ({e})"),
        }
    }
    cause.to_exec_error("the plan was stored and not run")
}

/// `plans`: the stored plans, narrowed by `from` and `to`.
async fn plans_op(
    ops: &crate::deployment_ops::DeploymentOps,
    bound: &ordo_api::BoundParams,
) -> Result<Value, ExecError> {
    let text = |k: &str| bound_text(bound, k);
    let pool = &ops.pool;
    const WHAT: &str = "the stored plans could not be read";
    let all = Plans::on(pool)
        .all()
        .await
        .map_err(|e| e.to_exec_error(WHAT))?;
    let v = Versions::on(pool);
    let from = match text("from") {
        Some(n) => Some(v.resolve(n).await.map_err(|e| e.to_exec_error(WHAT))?),
        None => None,
    };
    let to = match text("to") {
        Some(n) => Some(v.resolve(n).await.map_err(|e| e.to_exec_error(WHAT))?),
        None => None,
    };
    let plans: Vec<Value> = all
        .iter()
        .filter(|p| from.as_deref().is_none_or(|f| p.from == f))
        .filter(|p| to.as_deref().is_none_or(|t| p.to == t))
        .map(StoredPlan::to_json)
        .collect();
    Ok(json!({ "plans": plans }))
}

/// `failures`: the backfill list of the deployment's database or a
/// tenant's.
async fn failures_op(
    ops: &crate::deployment_ops::DeploymentOps,
    bound: &ordo_api::BoundParams,
) -> Result<Value, ExecError> {
    let text = |k: &str| bound_text(bound, k);
    let pool = &ops.pool;
    const WHAT: &str = "the backfill list could not be read";
    let (database, target) = match text("tenant") {
        Some(tenant) => {
            let space = ordo_crypto::SpaceId(tenant.to_string());
            let target =
                ops.pools.resolve(&space).await.map_err(|e| {
                    ExecError::new(ErrorCode::SpaceUnavailable, format!("{WHAT}: {e}"))
                })?;
            (tenant.to_string(), Some(target))
        }
        None => ("default".to_string(), None),
    };
    let pool = target.as_ref().unwrap_or(pool);
    let rows = crate::backfill::failures(pool, text("tenant"), FAILURES_LIMIT)
        .await
        .map_err(|e| e.to_exec_error(WHAT))?;
    let listed = rows.iter().filter(|r| r.outcome == "listed").count();
    Ok(json!({
        "database": database,
        "rows": rows.iter().map(crate::backfill::ListedRow::to_json).collect::<Vec<_>>(),
        "listed": listed,
        "fallbacks": rows.len() - listed,
    }))
}

/// `revertSoak` and `closeSoak`: a tenant's move reverted or closed in
/// its soak, under the change lock.
async fn soak_op(
    ops: &crate::deployment_ops::DeploymentOps,
    name: &str,
    bound: &ordo_api::BoundParams,
    caller: &str,
) -> Result<Value, ExecError> {
    let text = |k: &str| bound_text(bound, k);
    let pool = &ops.pool;
    let what = if name == REVERT_SOAK {
        "the tenant was not reverted"
    } else {
        "the soak was not closed"
    };
    let tenant = text("tenant").unwrap_or_default();
    let lock = take_lock(pool).await.map_err(|e| e.to_exec_error(what))?;
    let cx = crate::dual_writes::MoveContext {
        control: pool,
        pools: ops.pools.as_ref(),
        spaces: ops.spaces.get().map(|s| s.as_ref()),
    };
    // A reverse function's fill, or a function fill's catch-up,
    // runs with this node's functions and key custody.
    let ctx = ops.step_context().await.ok();
    let done = if name == REVERT_SOAK {
        crate::dual_writes::revert_with(&cx, tenant, caller, ctx.as_ref()).await
    } else {
        crate::dual_writes::close_with(&cx, tenant, caller, ctx.as_ref()).await
    }
    .map_err(|e| e.to_exec_error(what))?;
    drop(lock);
    ops.record(
        caller,
        name,
        if name == REVERT_SOAK {
            "soak-reverted"
        } else {
            "soak-closed"
        },
        format!(
            "tenant={tenant} from={} to={} by={caller}",
            done.from, done.to
        ),
    );
    Ok(done.to_json())
}

/// What a refused `replay` did not do.
const REPLAY_WHAT: &str = "the tenant was not replayed";

/// `replay`: a tenant's move with dual writes, continued or started, or
/// its database replayed through the stored path and its pin moved.
async fn replay_op(
    ops: &crate::deployment_ops::DeploymentOps,
    bound: &ordo_api::BoundParams,
    caller: &str,
) -> Result<Value, ExecError> {
    let text = |k: &str| bound_text(bound, k);
    let tenant = text("tenant").unwrap_or_default();
    if let Some(plan) = dual_move_step(ops, bound, tenant).await? {
        return replay_move(ops, bound, caller, tenant, &plan).await;
    }
    replay_pinned(ops, bound, caller, tenant).await
}

/// **A move with dual writes** (increment 11a): a tenant with one open
/// continues it; a tenant whose next stored step rewrites data starts
/// one. `None`: neither.
async fn dual_move_step(
    ops: &crate::deployment_ops::DeploymentOps,
    bound: &ordo_api::BoundParams,
    tenant: &str,
) -> Result<Option<StoredPlan>, ExecError> {
    let text = |k: &str| bound_text(bound, k);
    let pool = &ops.pool;
    const WHAT: &str = REPLAY_WHAT;
    let v = Versions::on(pool);
    // **A move with dual writes** (increment 11a): a tenant with
    // one open continues it; a tenant whose next stored step
    // rewrites data starts one.
    let open = v
        .dual_move(tenant)
        .await
        .map_err(|e| e.to_exec_error(WHAT))?;
    let step = match &open {
        Some(m) => Some(
            Plans::on(pool)
                .all()
                .await
                .map_err(|e| e.to_exec_error(WHAT))?
                .into_iter()
                .find(|p| p.digest == m.step)
                .ok_or_else(|| {
                    EvolveRefusal::Store(
                        format!(
                            "the stored plan {} of tenant `{tenant}`'s move is gone",
                            m.step
                        )
                        .into(),
                    )
                    .to_exec_error(WHAT)
                })?,
        ),
        None => {
            let from = v
                .pin_of(tenant)
                .await
                .map_err(|e| e.to_exec_error(WHAT))?
                .and_then(|p| p.version);
            let to = match text("to") {
                Some(t) => Some(v.resolve(t).await.map_err(|e| e.to_exec_error(WHAT))?),
                None => v
                    .active_version()
                    .await
                    .map_err(|e| e.to_exec_error(WHAT))?,
            };
            match (from, to) {
                (Some(from), Some(to)) if from != to => {
                    let steps = path(pool, &from, &to)
                        .await
                        .map_err(|e| e.to_exec_error(WHAT))?;
                    match steps.iter().position(dual_writes_step) {
                        Some(0) if steps.len() == 1 => steps.into_iter().next(),
                        Some(i) => {
                            return Err(crate::every_tenant::runs_alone(
                                tenant, &from, &to, &steps, i,
                            )
                            .to_exec_error(WHAT));
                        }
                        None => None,
                    }
                }
                _ => None,
            }
        }
    };
    Ok(step)
}

/// The tenant's move with dual writes through `plan`, under the change
/// lock.
async fn replay_move(
    ops: &crate::deployment_ops::DeploymentOps,
    bound: &ordo_api::BoundParams,
    caller: &str,
    tenant: &str,
    plan: &StoredPlan,
) -> Result<Value, ExecError> {
    let text = |k: &str| bound_text(bound, k);
    let pool = &ops.pool;
    const WHAT: &str = REPLAY_WHAT;
    let soak = match text("soak") {
        Some(s) => crate::dual_writes::soak_secs(s).map_err(|e| e.to_exec_error(WHAT))?,
        None => crate::dual_writes::stored_soak_secs(pool)
            .await
            .map_err(|e| e.to_exec_error(WHAT))?,
    };
    let ctx = move_context(ops, bound).await?;
    let lock = take_lock(pool).await.map_err(|e| e.to_exec_error(WHAT))?;
    let cx = crate::dual_writes::MoveContext {
        control: pool,
        pools: ops.pools.as_ref(),
        spaces: ops.spaces.get().map(|s| s.as_ref()),
    };
    // Boxed: the move's future is large, and the door's task
    // stack is not.
    let moved = Box::pin(crate::dual_writes::run(
        &cx, tenant, plan, &ctx, soak, caller,
    ))
    .await
    .map_err(|e| e.to_exec_error(WHAT))?;
    drop(lock);
    ops.record(
        caller,
        REPLAY,
        "moved",
        format!(
            "tenant={tenant} from={} to={} phase={} by={caller}",
            moved.from,
            moved.to,
            moved.to_json()["phase"].as_str().unwrap_or("")
        ),
    );
    let mv = moved.to_json();
    Ok(json!({
        "tenant": tenant,
        "from": moved.from,
        "to": moved.to,
        "steps": [{
            "from": plan.from, "to": plan.to, "seq": plan.seq, "digest": plan.digest,
            "statements": moved.statements as i64,
            "ran": moved.phase != crate::versions::MovePhase::Backfilling,
            "backfilling": moved.phase == crate::versions::MovePhase::Backfilling,
            "backfills": moved.backfills,
        }],
        "pinned": mv["pinned"],
        "move": mv,
    }))
}

/// The tenant's database replayed through the stored path under the
/// change lock, checked against the version, and its pin moved.
async fn replay_pinned(
    ops: &crate::deployment_ops::DeploymentOps,
    bound: &ordo_api::BoundParams,
    caller: &str,
    tenant: &str,
) -> Result<Value, ExecError> {
    let text = |k: &str| bound_text(bound, k);
    let pool = &ops.pool;
    const WHAT: &str = REPLAY_WHAT;
    let v = Versions::on(pool);
    let Some(pin) = v.pin_of(tenant).await.map_err(|e| e.to_exec_error(WHAT))? else {
        return Err(VersionRefusal::NoTenant {
            space: tenant.to_string(),
        }
        .to_exec_error(WHAT));
    };
    let to = match text("to") {
        Some(t) => v.resolve(t).await.map_err(|e| e.to_exec_error(WHAT))?,
        None => v
            .active_version()
            .await
            .map_err(|e| e.to_exec_error(WHAT))?
            .ok_or_else(|| {
                ExecError::new(
                    ErrorCode::NotFound,
                    format!("{WHAT}: no version is active; name one with `--to`"),
                )
            })?,
    };
    let space = ordo_crypto::SpaceId(tenant.to_string());
    let target = ops.pools.resolve(&space).await.map_err(|e| {
        EvolveRefusal::Run {
            database: tenant.to_string(),
            from: pin.version.clone().unwrap_or_default(),
            to: to.clone(),
            class: "unreachable",
            why: e.to_string(),
            transient: true,
        }
        .to_exec_error(WHAT)
    })?;
    let lock = take_lock(pool).await.map_err(|e| e.to_exec_error(WHAT))?;
    // `--budget` and `--chunk-rows` reach a step run here too.
    let ctx = move_context(ops, bound).await?;
    // **A seal, or converted amounts, under live writes**: the version
    // before may write no more, so the step raises the tenant's pin fence
    // to the epoch of the pin below. A node still on that version is told
    // the pin moved.
    let tenants = [tenant.to_string()];
    let done = Box::pin(crate::every_tenant::walk(
        pool, &target, tenant, &tenants, &to, caller, &ctx,
    ))
    .await
    .map_err(|e| e.to_exec_error(WHAT))?;
    if done.backfilling() {
        // A backfill stopped at its budget: the tenant stays on its
        // version, or on the one its converted values are at, and the next
        // replay resumes from the cursor.
        drop(lock);
        let now = v.pin_of(tenant).await.map_err(|e| e.to_exec_error(WHAT))?;
        let mut row = done.to_json();
        row["tenant"] = json!(tenant);
        row["pinned"] = match now.filter(|p| p.epoch != pin.epoch) {
            Some(p) => json!({ "from": pin.version, "to": p.version, "epoch": p.epoch }),
            None => Value::Null,
        };
        return Ok(row);
    }
    let pinned = async {
        holds_version(pool, &target, tenant, &done, &to).await?;
        v.reaching(ops.pools.as_ref())
            .pin(tenant, &to, caller, ordo_exec::clock::now_secs())
            .await
            .map_err(|e| {
                e.to_exec_error("the tenant's database was replayed and the tenant was not pinned")
            })
    };
    let moved = match pinned.await {
        Ok(moved) => moved,
        Err(mut e) => {
            if crate::every_tenant::left_behind(&v, &target, tenant)
                .await
                .is_ok_and(|p| p.is_some())
            {
                e.message.push_str(&format!(
                    ". {} Fix that, then run {}, which opens it",
                    crate::every_tenant::closed(tenant),
                    crate::every_tenant::replay_command(tenant, &to),
                ));
            }
            return Err(e);
        }
    };
    drop(lock);
    // This node takes the new pin now and serves the tenant on it
    // before answering, as a move's switch does: the pin stream
    // alone left the space closed on a version first served here.
    crate::dual_writes::MoveContext {
        control: pool,
        pools: ops.pools.as_ref(),
        spaces: ops.spaces.get().map(|s| s.as_ref()),
    }
    .take(tenant)
    .await;
    ops.record(
        caller,
        REPLAY,
        "replayed",
        format!(
            "tenant={tenant} from={} to={} steps={} by={caller}",
            done.from,
            done.to,
            done.steps.len()
        ),
    );
    let mut row = done.to_json();
    row["tenant"] = json!(tenant);
    row["pinned"] = json!({ "from": moved.from, "to": moved.to, "epoch": moved.epoch });
    Ok(row)
}

/// The move's own check before the pin: the tenant's database holds
/// all of the version it is about to serve.
async fn holds_version(
    control: &Pool,
    target: &Pool,
    tenant: &str,
    done: &Replayed,
    to: &str,
) -> Result<(), ExecError> {
    const WHAT: &str = REPLAY_WHAT;
    // The move's own check before the pin: the tenant's database
    // holds all of the version it is about to serve.
    let stored = Versions::on(control).get(to).await;
    let program = match stored.map_err(|e| e.to_exec_error(WHAT))? {
        Some(a) => compiled(&a).map_err(|e| e.to_exec_error(WHAT))?,
        None => return Err(VersionRefusal::UnknownVersion(to.to_string()).to_exec_error(WHAT)),
    };
    match sa::state_of(target, control, to, None, &program.schema).await {
        Ok(sa::SchemaState::Matches { .. }) => {}
        Ok(other) => {
            return Err(EvolveRefusal::Run {
                database: tenant.to_string(),
                from: done.from.clone(),
                to: to.to_string(),
                class: "still_behind",
                why: format!("the tenant's database lacks part of `{to}`: {other:?}"),
                transient: false,
            }
            .to_exec_error(WHAT))
        }
        Err(e) => return Err(EvolveRefusal::Store(e).to_exec_error(WHAT)),
    }
    Ok(())
}

async fn take_lock(pool: &Pool) -> Result<crate::change_lock::ChangeLock, EvolveRefusal> {
    match crate::change_lock::ChangeLock::take(pool).await {
        Ok(Some(l)) => Ok(l),
        Ok(None) => Err(EvolveRefusal::Busy),
        // The pool's typed error, answered by its class.
        Err(e) => Err(EvolveRefusal::from(e)),
    }
}

/// Take the deployment's own space's pin on this node now, rather than on
/// the pin stream's next read (other nodes take it from the nudge). With
/// `wait`, wait up to 60 seconds for this node to serve the version it
/// names, so the command answers once the own space is served again.
async fn take_own(
    ops: &crate::deployment_ops::DeploymentOps,
    version: &str,
    epoch: i64,
    wait: bool,
) {
    let Some(s) = ops.spaces.get() else {
        return;
    };
    s.note_pin(&ops.home, version, epoch, 0);
    if !wait {
        return;
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !s.serves(&ops.home) && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The words a POSIX shell makes of `line`, for what [`shell_word`]
    /// writes: bare words, single quotes and `\\'`.
    fn words(line: &str) -> Vec<String> {
        let (mut out, mut word, mut quoted) = (Vec::new(), String::new(), false);
        let mut it = line.chars();
        while let Some(c) = it.next() {
            match c {
                '\'' => quoted = !quoted,
                '\\' if !quoted => word.extend(it.next()),
                ' ' if !quoted => out.push(std::mem::take(&mut word)),
                c => word.push(c),
            }
        }
        out.push(word);
        out
    }

    /// **A stored step's command types every option it was stored with**: a
    /// step run without its `--fill` is another step, or is refused.
    #[test]
    fn a_steps_command_carries_every_option() {
        let mut typed = typed_options_with(
            "invoice.total=rescale,fee.rate=keep",
            "invoice.code=label + \" it's\"; note.body=fn tidy",
            "invoice.code",
            "note.secret",
            "person.name=first + \" \" + last",
            true,
        )
        .expect("typed");
        typed
            .parse_correspond("address.person latest by at where kind == \"home\"")
            .expect("a rule");
        let plan = StoredPlan {
            options: options_text(&typed),
            seq: 1,
            from: "1".into(),
            to: "2".into(),
            digest: String::new(),
            receipt: String::new(),
            actor: String::new(),
            at: 0,
        };
        let line = run_command(&plan);
        let words = words(&line);
        assert_eq!(words[..6], ["ordo", "evolve", "--from", "1", "--to", "2"]);
        assert_eq!(words.last().map(String::as_str), Some("--run"));
        let flag = |f: &str| {
            words
                .iter()
                .position(|w| w == f)
                .map(|i| words[i + 1].as_str())
                .unwrap_or_else(|| panic!("{f} is missing: {line}"))
        };
        let mut again = typed_options_with(
            flag("--places"),
            flag("--fill"),
            flag("--audit-images"),
            flag("--keep-plaintext"),
            flag("--reverse"),
            words.iter().any(|w| w == "--one-way"),
        )
        .expect("the command types");
        again
            .parse_correspond(flag("--correspond"))
            .expect("the rule types");
        assert_eq!(options_text(&again), plan.options, "{line}");
    }
}
