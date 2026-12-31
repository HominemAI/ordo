//! 18l — the door in front of the apply: `std.deployment.apply`.
//!
//! # What this module is, stated
//!
//! `schema_apply` (13b) is the apply itself: plan, assess, triage, execute,
//! record, over a pool and a compiled program, returning structured
//! outcomes. The owner's constraint on it was that the apply belongs to the
//! service, and the consequence named at the time was that 18l is a
//! **wrapper rather than a second implementation** — a hosted control plane
//! and a self-hoster's CLI cannot drift into two different migrators.
//!
//! So this module adds exactly three things `schema_apply` deliberately
//! does not have, and nothing else:
//!
//! - **The sequence one `ordo apply` is.** `schema_apply` exposes the
//!   pieces; the order they go in (the target's state, then the artifact,
//!   then the activation) was written out inside `ordo-cli`'s `apply`
//!   command and lived nowhere a server could call it. [`run`] is that
//!   sequence, moved here, and `ordo apply` now calls it. One body, two
//!   front doors.
//! - **A structured outcome.** [`Report`] is what the sequence did, as
//!   data: the version, the schema line, whether the artifact was stored,
//!   and what activation happened. It renders to the text an operator
//!   reads and serialises to the rows the op returns, so the direct path
//!   and the wire print the same thing because they print the same value.
//! - **Serialization.** Two applies at once must queue, not interleave.
//!   See [`ChangeLock`].
//!
//! # Who may call it
//!
//! A **deployment owner**, and the distinction from a space owner is the
//! whole gate. Three mechanisms stack, and each one is refusing something
//! the others do not:
//!
//! 1. `platform_ops::owner_only` lists this op, so
//!    `engine_from_members` grants it to [`Role::Owner`] alone. That
//!    refuses every manager, editor and viewer.
//! 2. `require_step_up` covers every platform op, which is what makes this
//!    one structurally human-only: `security-logging-design.md` §5 pins
//!    that a capability token can never satisfy step-up, so no delegated
//!    agent and no third-party client can apply a schema however its
//!    allowlist reads.
//! 3. [`DeploymentOps::apply`] refuses unless the bound space is the
//!    deployment's **own** — [`DeploymentOps::home`], the space the binary was
//!    configured with (`ORDO_SPACE`), which is the platform's home rather
//!    than a tenant a customer was given. That is the half neither of the
//!    others can express: the access profile is deployment-wide policy
//!    installed in *every* space, so an owner of a tenant space passes
//!    checks 1 and 2 and is still a space member.
//!
//! Stated the other way, because it is the sentence that matters: **being
//! the owner of a space you were given is not being the owner of the
//! deployment that serves it**, and without check 3 every tenant owner on
//! a shared deployment could replace its program.
//!
//! ## Why check 3 compares a name and does not ask `is_system_space`
//!
//! 17v gives the platform's own space a reserved `$` prefix and
//! `ordo_exec::erase::is_system_space` is the one answer to "is this space
//! the platform's own", so asking it here is the obvious spelling. It does
//! not work yet, and the reason is worth recording rather than
//! rediscovering: **`ordo_api::router::well_formed_space` refuses a `$`**.
//! Its alphabet is ASCII alphanumerics, `_` and `-`, so a `$`-prefixed
//! space id cannot be bound at the door at all — `missing_space`, 400,
//! before any op is reached. Until that alphabet admits the prefix, an op
//! gated on `is_system_space` would be an op nobody could call.
//!
//! So the check is `space == home`, which is exact today and is the
//! narrower statement in any case: one deployment has one home, and the
//! prefix question would admit any system space on a deployment that grows
//! a second one. When the door learns to bind a `$` id, this comparison
//! keeps working unchanged, because the configured space is the one that
//! gets the name.
//!
//! # What the caller is recorded as
//!
//! `schema_apply::Record::actor` is written into `$migrations` and into the
//! deployment's security stream. `ordo apply --as <actor>` asserts that
//! string: the module doc on `ordo-cli`'s operator surface says so plainly,
//! because the CLI holds database credentials and checks authorization
//! rather than identity.
//!
//! Over this door there is no `--as`, and refusing to take one is the
//! point. The actor is `$caller` — the principal `IdentityAccess::check`
//! proved from the bearer token, router-inserted, a reserved key no op
//! parameter can shadow (R-G13). An **attested** actor rather than an
//! asserted one, which is the difference between a `$migrations` row that
//! records who someone said they were and one that records who the door
//! decided they were.

use ordo_api::{
    BoundParams, ExecError, ExecResult, FieldSpec, NotSyncable, OpCost, OpKind, OpSpec, ParamSpec,
    ParamTy, RefineTier, Syncability, PLATFORM_VERSION,
};
use ordo_exec::Pool;
use ordo_schema::diff::Change;
use serde_json::{json, Value};

use crate::schema_apply::{self as sa, Program, SchemaState};
use crate::versions::{self, Versions};
use ordo_fault::Faulty;

/// `std.deployment.apply` — apply a program to this deployment.
///
/// `std.deployment.*` rather than `std.space.*`, and the namespace is the
/// gate restated in the name. Every other platform op acts on the space it
/// is bound to; this one acts on the deployment that holds every space, and
/// a name that read as a space's would invite exactly the reading check 3
/// above exists to refuse.
pub const APPLY: &str = "std.deployment.apply";

/// The op string recorded in `$migrations` and on the security stream for
/// an apply that came through this door.
///
/// Distinct from `ordo apply`'s, deliberately: the two paths are the same
/// code and different acts, and an auditor reading the table must be able
/// to tell an attested apply from one made by whoever held the database
/// password.
pub const APPLY_OP_LABEL: &str = "std.deployment.apply";

// ── function code over the door ─────────────────────────────────────────

/// The most characters the door's apply takes as function code, all files
/// together. The op route's body is capped at 2 MB
/// (`ordo_api::OP_BODY_LIMIT`) and the program text may take half of it.
/// A larger bundle is applied with `ordo apply --db`, which reads the files
/// itself and takes each up to [`crate::functions::MAX_CODE_BYTES`].
pub const MAX_DOOR_CODE: usize = 1024 * 1024;

/// One function's code as the door's apply carries it: the hash the caller
/// read and the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeFile {
    pub hash: String,
    pub text: String,
}

/// The `code` parameter of `std.deployment.apply`: each `code "..."` path
/// the program names, to its file.
pub type CodeFiles = std::collections::BTreeMap<String, CodeFile>;

/// The `code` parameter's text for `files`, as `ordo apply --host` sends it.
pub fn code_text(files: &CodeFiles) -> String {
    let map: serde_json::Map<String, Value> = files
        .iter()
        .map(|(path, f)| (path.clone(), json!({ "hash": f.hash, "text": f.text })))
        .collect();
    Value::Object(map).to_string()
}

/// Reads the `code` parameter. Absent is no code, which is right for a
/// program with no functions.
pub fn parse_code(raw: Option<&str>) -> Result<CodeFiles, ApplyRefused> {
    let Some(raw) = raw else {
        return Ok(CodeFiles::new());
    };
    let shape = || {
        ApplyRefused::Code(
            "`code` is not a JSON object from each code path to {\"hash\", \"text\"}".into(),
        )
    };
    let value: Value = serde_json::from_str(raw).map_err(|_| shape())?;
    let map = value.as_object().ok_or_else(shape)?;
    let mut out = CodeFiles::new();
    for (path, f) in map {
        let (Some(hash), Some(text)) = (f["hash"].as_str(), f["text"].as_str()) else {
            return Err(shape());
        };
        out.insert(
            path.clone(),
            CodeFile {
                hash: hash.to_string(),
                text: text.to_string(),
            },
        );
    }
    Ok(out)
}

/// Binds each function's code into `program`, as the local apply does:
/// every declared `code` path must be carried, and each text must hash to
/// the hash the caller read. Answers the texts to store, by hash.
pub(crate) fn bind_code(
    program: &mut Program,
    code: &CodeFiles,
) -> Result<std::collections::BTreeMap<String, Vec<u8>>, ApplyRefused> {
    let mut hashes = std::collections::BTreeMap::new();
    let mut store = std::collections::BTreeMap::new();
    for f in &program.schema.functions {
        let Some(file) = code.get(&f.code) else {
            return Err(ApplyRefused::Code(format!(
                "function `{}`: its code `{}` was not sent. `ordo apply --host` reads it \
                 from beside the program; check the file is there",
                f.name.name, f.code
            )));
        };
        let bytes = file.text.as_bytes();
        if bytes.len() > crate::functions::MAX_CODE_BYTES {
            return Err(ApplyRefused::Code(format!(
                "function `{}`: `{}` is {} bytes, over the limit of {}",
                f.name.name,
                f.code,
                bytes.len(),
                crate::functions::MAX_CODE_BYTES
            )));
        }
        let hash = ordo_plan::artifact::code_hash(bytes);
        if hash != file.hash {
            return Err(ApplyRefused::Code(format!(
                "function `{}`: `{}` hashes to {hash} at the door and the caller read {}. \
                 The file changed or was cut short on the way; apply again",
                f.name.name, f.code, file.hash
            )));
        }
        hashes.insert(f.code.clone(), hash.clone());
        store.insert(hash, bytes.to_vec());
    }
    program.bind_code(&hashes).map_err(ApplyRefused::Code)?;
    Ok(store)
}

// ── the lock ────────────────────────────────────────────────────────────

pub use crate::change_lock::{ChangeLock, APPLY_LOCK, LOCK_WAIT_MS};

// ── the outcome ─────────────────────────────────────────────────────────

/// What the schema half of an apply did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaOutcome {
    /// An empty target: the whole schema was created.
    Created {
        tables: usize,
        migration: i64,
        event: String,
    },
    /// The live schema already holds everything the program asserts.
    /// `pending` counts the drops the gate tolerates.
    Matches { pending: usize },
    /// The database was behind by safe additive changes only, and the apply
    /// made them itself (`ORDO_APPLY_SAFE_CHANGES`, on by default), the way
    /// `ordo evolve --run` does, with the same `$migrations` record.
    Migrated {
        changes: Vec<(String, String)>,
        migration: i64,
        event: String,
    },
    /// The live schema lacks something the program asserts. The artifact is
    /// stored; nothing is activated over it.
    Behind { changes: Vec<(String, String)> },
    /// A dev branch's apply (`crate::branches`): the deployment's own
    /// database was not read or changed. The branch's tables are in its
    /// tenant's own database.
    Untouched,
}

/// What the activation half did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Activation {
    Switched {
        from: Option<String>,
        to: String,
    },
    AlreadyActive {
        version: String,
    },
    /// `--no-activate`: stored, and the deployment still points where it
    /// did.
    Staged,
    /// The deployment is not dev, or `rollout.strategy` is set, so the
    /// apply stored the version and started a rollout to it (`plan-versions.md` §3.7, increment 10). The
    /// deployment points where it did until the rollout moves its own
    /// space.
    RolloutStarted {
        id: i64,
        strategy: String,
        from: Option<String>,
        to: String,
    },
}

/// Whether the artifact was written, was already there byte-identical, or
/// was there and this Ordo release built it differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stored {
    Written,
    AlreadyPresent,
    /// The same source as the stored version, a new build of it. No
    /// version moved (`plan-versions.md` §1.1).
    Rebuilt,
    /// The same program as the stored version, from a source at a newer
    /// language edition, which the version now holds (`ordo fix`,
    /// `plan-versions.md` §2.8). No version moved.
    EditionMoved,
}

/// What one apply did, as data.
///
/// The value both front doors render, which is what makes "the CLI over the
/// wire prints what the direct path prints" a property of the code rather
/// than of two format strings somebody keeps in step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub version: String,
    /// The version's order number in this deployment, `#4`: which came
    /// first, whatever the versions are named (owner, 2026-11-03, ask 8).
    /// `None` from a host older than that.
    pub ordinal: Option<u64>,
    /// The version's label and git commit as stored after this apply
    /// (`plan-versions.md` §1.2). Empty from a host older than them.
    pub provenance: versions::Provenance,
    /// Ops the artifact records an error for that bind correctly when a
    /// caller is supplied. Not a reason to refuse; said out loud anyway.
    pub notes: Vec<String>,
    pub schema: SchemaOutcome,
    pub stored: Stored,
    pub activation: Activation,
    /// What the apply did to each tenant's own database.
    pub tenants: TenantsReport,
    /// The program's `prev` marks whose rename has landed in every
    /// environment (`crate::prev_offer`), as written: the CLI offers to
    /// remove them. Empty from an older host.
    pub landed_prev: Vec<String>,
}

/// What an apply did to the databases tenants are served from, apart from
/// the deployment's own.
///
/// A count for each outcome and a line for each database that was not
/// brought forward, so the answer stays short however many people have a
/// tenant. A database named under `held` keeps its tenant closed. The
/// catch-up retries it when the reason may pass (the database was
/// unreachable, or slow), and leaves it when the change was refused by name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TenantsReport {
    /// Databases that were behind and now record this version.
    pub advanced: usize,
    /// Databases that already recorded it.
    pub current: usize,
    /// `(target, reason)` for each database that was not brought forward.
    pub held: Vec<(String, String)>,
}

pub use crate::apply_refused::ApplyRefused;

fn refused(e: sa::NameRefusal) -> ApplyRefused {
    match e {
        sa::NameRefusal::Taken { version, next } => ApplyRefused::VersionTaken { version, next },
        sa::NameRefusal::Behind {
            version,
            highest,
            next,
        } => ApplyRefused::VersionBehind {
            version,
            highest,
            next,
        },
        sa::NameRefusal::Registry(e) => {
            ApplyRefused::from_fault(e.class(), format!("registry: {e}"))
        }
    }
}

// ── the sequence ────────────────────────────────────────────────────────

/// Compile `source`, then apply it: the whole of one `ordo apply`.
///
/// `activate: false` is `--no-activate` — store the artifact and leave the
/// deployment pointing where it does.
///
/// `code` is each function's code (see [`CodeFiles`]). It is checked and
/// bound into the manifest before the version is taken, and stored by hash
/// before the version that names it, so a node that loads the version
/// always finds its code. A secret with no value does not block this: the
/// function answers `secret_not_set` until `ordo secret set` runs.
pub async fn run(
    pool: &Pool,
    pools: &dyn ordo_exec::route::PoolResolver,
    source: &str,
    code: &CodeFiles,
    actor: &str,
    op: &str,
    activate: bool,
) -> Result<Report, ApplyRefused> {
    let none = versions::Provenance::default();
    run_with(pool, pools, source, code, actor, op, activate, &none, None).await
}

/// [`run`], storing a label and a git commit with the version
/// ([`versions::Provenance`]), and checking the program's `peer` blocks
/// through `peers` (see [`run_program_with`]).
#[allow(clippy::too_many_arguments)]
pub async fn run_with(
    pool: &Pool,
    pools: &dyn ordo_exec::route::PoolResolver,
    source: &str,
    code: &CodeFiles,
    actor: &str,
    op: &str,
    activate: bool,
    provenance: &versions::Provenance,
    peers: Option<&crate::peer_client::PeerClient>,
) -> Result<Report, ApplyRefused> {
    let _ = crate::input_caps::refresh(pool).await;
    checked(provenance)?;
    let (mut program, broken, notes) = compile_checked(source)?;
    if !broken.is_empty() {
        return Err(ApplyRefused::Broken { ops: broken });
    }
    let store = bind_code(&mut program, code)?;
    for bytes in store.values() {
        crate::functions::store_code(pool, bytes)
            .await
            .map_err(|e| {
                ApplyRefused::from_fault(e.class(), format!("storing function code: {e}"))
            })?;
    }
    run_program_with(
        pool, pools, &program, notes, actor, op, activate, provenance, peers,
    )
    .await
}

/// Refuse a label or commit that is not one, before anything is applied.
fn checked(p: &versions::Provenance) -> Result<(), ApplyRefused> {
    let refused = |e: versions::VersionRefusal| ApplyRefused::Provenance(e.to_string());
    if let Some(l) = &p.label {
        versions::check_label(l).map_err(refused)?;
    }
    if let Some(c) = &p.git_commit {
        versions::check_git_commit(c).map_err(refused)?;
    }
    Ok(())
}

/// Compile `source` and split the artifact's op errors (see
/// [`triage_errors`]): the program, the ops that refuse an apply, and the
/// notes that do not. One body for [`run`] and [`preview`], so a preview
/// refuses exactly what an apply would.
pub(crate) fn compile_checked(
    source: &str,
) -> Result<(Program, Vec<String>, Vec<String>), ApplyRefused> {
    // `DoesNotCompile`, never `Internal`: this is the caller's text, and a
    // 500 for a program with a typo in it is a page for somebody who can
    // do nothing about it.
    let program = Program::compile(source).map_err(ApplyRefused::DoesNotCompile)?;
    let registry = crate::Fixture::from_source(source, "")
        .map_err(ApplyRefused::DoesNotCompile)?
        .registry;
    let (broken, notes) = triage_errors(&program.doc, &program.schema, &registry);
    Ok((program, broken, notes))
}

/// The same sequence over an already-compiled program, for a caller that
/// compiled it for other reasons too (which `ordo apply` does: it builds
/// the artifact it stores from the same document).
pub async fn run_program(
    pool: &Pool,
    pools: &dyn ordo_exec::route::PoolResolver,
    program: &Program,
    notes: Vec<String>,
    actor: &str,
    op: &str,
    activate: bool,
) -> Result<Report, ApplyRefused> {
    let none = versions::Provenance::default();
    run_program_with(
        pool, pools, program, notes, actor, op, activate, &none, None,
    )
    .await
}

/// [`run_program`], storing a label and a git commit with the version.
///
/// `peers` is the deployment's client to other deployments' doors. The
/// program's `peer` blocks are checked against each granter through it here,
/// in the one sequence that stores a version, so no way a version arrives
/// skips the check (owner, 2026-11-30, ask 26). With no client, a program
/// with a `peer` block is refused naming the settings; one with none is
/// not affected.
#[allow(clippy::too_many_arguments)]
pub async fn run_program_with(
    pool: &Pool,
    pools: &dyn ordo_exec::route::PoolResolver,
    program: &Program,
    notes: Vec<String>,
    actor: &str,
    op: &str,
    activate: bool,
    provenance: &versions::Provenance,
    peers: Option<&crate::peer_client::PeerClient>,
) -> Result<Report, ApplyRefused> {
    let _ = crate::input_caps::refresh(pool).await;
    checked(provenance)?;
    // **The lock, before anything reads the schema.** Taken here rather
    // than around the DDL alone, because what must not interleave is the
    // *decision*: two applies that both read an empty target and then both
    // create it are two correct executions of a sequence that raced at its
    // first read.
    let lock = match ChangeLock::take(pool).await {
        Ok(Some(lock)) => lock,
        Ok(None) => return Err(ApplyRefused::InProgress),
        Err(e) => {
            return Err(ApplyRefused::from_fault(
                e.class(),
                format!("taking the apply lock: {e}"),
            ))
        }
    };
    let out = sequence(
        &lock, pool, pools, program, notes, actor, op, activate, provenance, peers,
    )
    .await;
    lock.release().await;
    out
}

#[allow(clippy::too_many_arguments)]
async fn sequence(
    // **Proof this runs under the apply lock** (18d R-S5). Taken by the
    // caller one line before this, and passed rather than re-taken: it is
    // `pg_advisory_xact_lock` on a dedicated connection, so a second take
    // here would block on the first forever.
    lock: &ChangeLock,
    pool: &Pool,
    pools: &dyn ordo_exec::route::PoolResolver,
    program: &Program,
    notes: Vec<String>,
    actor: &str,
    op: &str,
    activate: bool,
    provenance: &versions::Provenance,
    peers: Option<&crate::peer_client::PeerClient>,
) -> Result<Report, ApplyRefused> {
    Versions::on(pool)
        .ensure()
        .await
        .map_err(|e| ApplyRefused::from_fault(e.class(), format!("registry tables: {e}")))?;

    // **The name, before anything records it.** The declared `@` version
    // names the program, settled by comparing it with what is stored under
    // that number (`sa::name_version`, owner 2026-11-03). The schema step
    // below writes the name into `$migrations`, so an unchanged program
    // must keep the name it has, a 16-hex one included (ask 7), or every
    // tenant would read as behind it.
    // A version that arrives with a staging clone keeps the number it was
    // applied under, lower than this deployment's highest or not.
    // A dev branch's version is named the same way, with one difference:
    // a number lower than the highest stored is taken, so 2 branches that
    // number their versions apart do not refuse each other
    // (`crate::branches`). A used number with other content is still
    // refused.
    let branch = op == crate::branches::BRANCH_OP_LABEL;
    let naming = if op == crate::promotion::CLONE_OP_LABEL || branch {
        sa::name_arrival(pool, program).await
    } else {
        sa::name_version(pool, program).await
    }
    .map_err(refused)?;
    // **A production deployment takes only what arrived through the gate**,
    // refused before anything is stored (`crate::promotion`).
    if activate {
        Versions::on(pool)
            .require_arrival(&naming.version)
            .await
            .map_err(|e| match e {
                versions::VersionRefusal::NotPromoted(_) => {
                    ApplyRefused::NotPromoted(e.to_string())
                }
                other => ApplyRefused::from_fault(other.class(), other),
            })?;
    }
    let mut notes = notes;
    notes.extend(naming.note.clone());
    // **A dev branch's apply leaves the deployment's own database alone**
    // (`crate::branches`): no schema step, no orphans. The branch's
    // tables are made in its tenant's own database.
    let renamed;
    let program = if naming.version != program.version {
        let mut p = program.clone();
        p.version = naming.version.clone();
        renamed = p;
        &renamed
    } else {
        program
    };

    // **The external entities, before anything is written.** Each declared
    // `external` is compared with its table in this database. A table that is
    // gone, a mapped column that is gone or retyped, or a role that cannot
    // read it refuses the apply, naming the fix. What is taken (columns the
    // translation does not read) and what is present and not Ordo's come back
    // as notes.
    let external = crate::external_check::check(pool, &program.schema)
        .await
        .map_err(|e| ApplyRefused::from_fault(e.class(), e))?;
    if !external.problems.is_empty() {
        return Err(ApplyRefused::External(external.refusals()));
    }
    notes.extend(external.display_notes());

    // **The grants to other deployments, before anything is written**
    // (`plan-federation-grants.md` §3): each block expanded against this
    // program's ops, refused by name when a line is wrong, and its list and
    // its changes against the serving version shown.
    let grants = crate::grantee_grants::plan(pool, &program.schema, &program.doc)
        .await
        .map_err(ApplyRefused::from)?;
    if !grants.refusals.is_empty() {
        return Err(ApplyRefused::Grant(grants.refusal_lines()));
    }
    notes.extend(grants.notes.iter().cloned());

    // **The granters this program calls, before anything is written**
    // (`plan-federation-grants.md` §4, step G4): each `peer` block's ops
    // checked against the granter's grant and refused by name. Here, in the
    // one sequence every stored version passes through (an apply,
    // `--direct`, a branch, a promotion, a staging clone, a removed version
    // applied again), so no way a version arrives skips it (owner,
    // 2026-11-30, ask 26). The granter records nothing (ask 29); what each
    // answered is kept here, with what it breaks in the versions served
    // now (ask 30).
    let granters = check_peer_blocks(peers, program).await?;
    notes.extend(granters.notes.iter().cloned());
    notes.extend(granter_notes(pool, &granters, true).await);

    // The schema, before the artifact: a first apply creates it, a match
    // proceeds, and a database that is behind stores but does not activate.
    let mut behind: Vec<(String, String)> = Vec::new();
    // The version serving before this apply: what an orphan is read against.
    let prior = if branch {
        None
    } else {
        sa::active_schema(pool).await
    };
    let state = if branch {
        None
    } else {
        Some(
            sa::state_of(pool, pool, &program.version, None, &program.schema)
                .await
                .map_err(|e| ApplyRefused::from_fault(e.class(), e))?,
        )
    };
    let schema = match state {
        None => SchemaOutcome::Untouched,
        Some(state) => {
            match state {
                SchemaState::Ghost { serving } => return Err(ApplyRefused::Ghost { serving }),
                SchemaState::Empty => {
                    let c = sa::create_schema(pool, program, actor, op)
                        .await
                        .map_err(|e| ApplyRefused::from_fault(e.fault_class(), e))?;
                    SchemaOutcome::Created {
                        tables: c.tables,
                        migration: c.migration,
                        event: c.event,
                    }
                }
                SchemaState::Matches { pending } => {
                    // A program that only stops declaring a field applies no DDL,
                    // so no `$migrations` row says this database is at the new
                    // version. Recorded here, on the same terms a tenant's
                    // database gets it, or a space routed to this database would
                    // read as behind the version it is serving.
                    if let Err(e) = sa::record_version_if_behind(pool, program, actor, op).await {
                        eprintln!("apply: the deployment's own database could not record its version: {e}");
                    }
                    SchemaOutcome::Matches { pending }
                }
                SchemaState::Behind(changes) => {
                    // **Past staging, an apply makes no rename** (§3.2, 12b): the
                    // one change the safe apply makes that a stored step makes too.
                    // It is stored and left behind, and an activation is refused,
                    // naming the rehearsal.
                    let renames: Vec<String> = changes
                        .iter()
                        .filter(|c| {
                            matches!(c, Change::RenameField { .. } | Change::RenameEntity { .. })
                        })
                        .map(|c| c.to_string())
                        .collect();
                    let unrehearsed = !renames.is_empty()
                        && crate::rehearsals::required(pool)
                            .await
                            .map_err(|e| ApplyRefused::from_fault(e.fault_class(), e))?;
                    if unrehearsed && activate {
                        return Err(ApplyRefused::NotRehearsed(format!(
                        "staging comes before this deployment, and {} renames {}: a change this \
                         deployment makes only through a stored plan staging rehearsed. Store it \
                         without activating (`--no-activate`), render the step (`ordo evolve \
                         --from <serving> --to {}`), rehearse it on staging (`ordo rehearsals \
                         rehearse`), accept it here (`ordo rehearsals accept`), then run it",
                        program.version,
                        renames.join(", "),
                        program.version
                    )));
                    }
                    let safe = if unrehearsed {
                        sa::SafeApply::NotSafe
                    } else {
                        sa::apply_safe(pool, program, actor, op, Some(external.clone()))
                            .await
                            .map_err(|e| ApplyRefused::from_fault(e.fault_class(), e))?
                    };
                    match safe {
                        sa::SafeApply::Applied {
                            changes,
                            migration,
                            event,
                        } => SchemaOutcome::Migrated {
                            changes,
                            migration,
                            event,
                        },
                        sa::SafeApply::NotSafe => {
                            behind = changes.iter().map(named).collect();
                            SchemaOutcome::Behind {
                                changes: behind.clone(),
                            }
                        }
                    }
                }
            }
        }
    };

    // What this version leaves behind on the deployment's own database
    // (`$orphans`, `plan-versions.md` §2.7): kept, never written, and still
    // reached by erasure and export. A database still behind recorded
    // nothing new, so it is read only once the schema step matched.
    if let (Some(prior), true) = (&prior, behind.is_empty()) {
        let from = sa::deployed_artifact(pool).await.map(|a| a.version);
        match sa::record_orphans(pool, prior, program, from.as_deref(), actor).await {
            Ok(names) => {
                for n in names {
                    notes.push(format!(
                        "orphaned    `{n}`: kept with what was written to it, never written \
                         again; erasure and export still reach it. `ordo evolve --prune {n}` \
                         removes it"
                    ));
                }
            }
            Err(e) => return Err(ApplyRefused::from_fault(e.fault_class(), e)),
        }
    }

    let artifact = versions::Artifact {
        version: program.version.clone(),
        artifact: ordo_plan::artifact::to_bytes(&program.doc),
        source: program.source.clone(),
        ddl: program.ddl.clone(),
        applied_at: ordo_commandlog::Timestamp(now_secs()),
        actor: actor.to_string(),
    };
    let stored = if naming.existing {
        Versions::on(pool).rebuild(&artifact).await
    } else {
        Versions::on(pool).store(&artifact).await
    };
    let stored = match stored {
        Ok(versions::Applied::Stored(_)) => Stored::Written,
        Ok(versions::Applied::AlreadyStored(_)) => Stored::AlreadyPresent,
        Ok(versions::Applied::Rebuilt(_)) => Stored::Rebuilt,
        Ok(versions::Applied::EditionMoved(_)) => Stored::EditionMoved,
        Err(e) => return Err(ApplyRefused::from_fault(e.class(), e)),
    };
    // The expanded grants, with the version they were expanded for. The door
    // reads the active version's (step G3).
    crate::grantee_grants::store(pool, &program.version, &grants.expanded)
        .await
        .map_err(|e| {
            ApplyRefused::from_fault(e.class(), format!("storing the expanded grants: {e}"))
        })?;
    let ordinal = Versions::on(pool)
        .ordinal_of(&program.version)
        .await
        .map_err(|e| ApplyRefused::from_fault(e.class(), e))?;
    // The label and commit, on the version just stored or found. A label
    // given replaces the one a version already stored had.
    Versions::on(pool)
        .record_provenance(&program.version, provenance)
        .await
        .map_err(|e| ApplyRefused::from_fault(e.class(), e))?;
    let provenance = Versions::on(pool)
        .provenance(&program.version)
        .await
        .map_err(|e| ApplyRefused::from_fault(e.class(), e))?;

    // **Every tenant's own database** (R-S3, and 25i).
    //
    // The deployment's own database was applied above, by the schema step.
    // What follows brings each other database to the same version, once the
    // deployment's own has accepted it and the version is about to serve:
    // a staged apply (`--no-activate`) leaves them alone, because a
    // database that records a version nothing serves is a tenant held
    // closed for nothing.
    //
    // **A tenant that could not be brought forward does not hold back the
    // activation**, which is the change 25i makes to R-S3's gate. With one
    // tenant per person, one unreachable or refused database would stop
    // every deploy for everybody. Since increment 7 (`plan-versions.md`
    // §2.1) the tenant keeps its pin and serves the version it was on, with
    // a move open in `$moves` carrying the reason, shown in this report and
    // by `std.deployment.tenants`. The catch-up (`tenant_forward`) retries
    // a database that could not be reached. An activation is still gated on the
    // deployment's own database, which is refused above when it is behind.
    //
    // A deployment with no attached target walks a one-element list and
    // this costs a `targets()` call, which is why it is unconditional.
    let fleet = if behind.is_empty() && activate {
        sa::apply_everywhere_except_default(pools, pool, program, actor, op, lock)
            .await
            .map_err(|e| ApplyRefused::from_fault(e.fault_class(), e))?
    } else {
        sa::Forwarded::default()
    };
    // **The fleet view** (R-S2), written from what each target reported
    // about itself. A write failure here does not fail the apply. This is a
    // cache and never the authority (R-S2).
    if let Err(e) = ordo_exec::fleet::ensure_table(pool).await {
        eprintln!("apply: the fleet view's table could not be ensured: {e}");
    } else {
        let at = crate::runtime::now_secs() as i64;

        // **The control database is one of the targets** (R-S3), and the
        // walk above deliberately excludes it: `sequence` applies it
        // through the schema step further up rather than through
        // `apply_everywhere`. So it is confirmed here, from its own
        // `$migrations` like every other target.
        let mut confirmations: Vec<(String, String)> = Vec::new();
        match ordo_exec::spacedb::recorded_version(pool).await {
            Ok(ordo_exec::spacedb::TargetVersion::At(v)) => {
                confirmations.push((ordo_exec::route::DEFAULT_LABEL.to_string(), v))
            }
            Ok(ordo_exec::spacedb::TargetVersion::Unknown) => confirmations.push((
                ordo_exec::route::DEFAULT_LABEL.to_string(),
                ordo_exec::fleet::UNKNOWN.to_string(),
            )),
            Err(e) => eprintln!("apply: the control database's own version could not be read: {e}"),
        }
        confirmations.extend(
            fleet
                .applied
                .iter()
                .filter_map(|t| t.confirmed.clone().map(|v| (t.label.clone(), v))),
        );

        for (label, version) in confirmations {
            if let Err(e) = ordo_exec::fleet::confirm(pool, &label, &version, at).await {
                eprintln!("apply: the fleet view did not record `{label}`: {e}");
            }
        }
    }
    let tenants = TenantsReport {
        advanced: fleet.advanced(),
        current: fleet.current(),
        held: fleet
            .failures()
            .iter()
            .filter_map(|t| {
                t.outcome
                    .as_ref()
                    .err()
                    .map(|e| (t.label.clone(), e.to_string()))
            })
            .collect(),
    };
    for (target, why) in &tenants.held {
        eprintln!(
            "apply {}: tenant database {target} was not brought forward, and its tenants stay \
             on the version they serve: {why}",
            program.version
        );
    }
    // **What the activation needs to know about each tenant's database**
    // (`plan-versions.md` §2.1, increment 7): the tenants whose database the
    // walk brought to this version are pinned with the activation, and the
    // rest keep their version with a move open saying why.
    let plan = if activate {
        move_plan(pool, &fleet).await
    } else {
        versions::MovePlan::default()
    };

    // Behind and asked to activate is the refusal. Behind and staged is a
    // report — that is what `--no-activate` is for.
    if !behind.is_empty() && activate {
        return Err(ApplyRefused::NotActivated {
            version: program.version.clone(),
            changes: behind,
        });
    }
    // **A rollout instead of an activation** (`plan-versions.md` §3.7,
    // increment 10). With `rollout.strategy` unset, a deployment that is not
    // dev rolls out `rolling`, and dev activates every tenant at once
    // (ruled 2026-11-25).
    let strategy = if activate {
        match crate::rollouts::Rollouts::on(pool).settings().await {
            Ok(s) => s.apply_strategy(),
            Err(e) => return Err(ApplyRefused::from_fault(e.fault_class(), e)),
        }
    } else {
        None
    };
    let active_now = if strategy.is_some() {
        Versions::on(pool)
            .active_version()
            .await
            .map_err(|e| ApplyRefused::from_fault(e.class(), e))?
    } else {
        None
    };
    let activation = if !activate {
        Activation::Staged
    } else if let Some(strategy) = strategy
        .filter(|_| active_now.is_some() && active_now.as_deref() != Some(program.version.as_str()))
    {
        let opts = crate::rollouts::StartOptions {
            strategy: Some(strategy),
            ..Default::default()
        };
        match crate::rollouts::Rollouts::on(pool)
            .reaching(pools)
            .start(&program.version, &opts, actor, now_secs())
            .await
        {
            Ok(r) => Activation::RolloutStarted {
                id: r.id,
                strategy: r.strategy.as_str().to_string(),
                from: r.from,
                to: r.target,
            },
            Err(e @ crate::rollouts::RolloutRefusal::Open { .. }) => {
                return Err(ApplyRefused::RolloutOpen(e.to_string()))
            }
            Err(crate::rollouts::RolloutRefusal::Version(
                e @ versions::VersionRefusal::Revoked { .. },
            )) => return Err(ApplyRefused::Revoked(e.to_string())),
            Err(crate::rollouts::RolloutRefusal::Version(
                e @ versions::VersionRefusal::NotPromoted(_),
            )) => return Err(ApplyRefused::NotPromoted(e.to_string())),
            Err(e) => return Err(ApplyRefused::from_fault(e.fault_class(), e)),
        }
    } else {
        // The trade every activation makes: an apply back to a stored
        // program across B10 reads a whole index too.
        restore_kept_indexes(pool, &program.version).await?;
        // Every tenant whose database holds it is re-pinned to it in the
        // same transaction (`plan-versions.md` §1.3, §2.1).
        match Versions::on(pool)
            .activate_with(
                &program.version,
                actor,
                ordo_commandlog::Timestamp(now_secs()),
                &plan,
            )
            .await
        {
            Ok(versions::Activated::Switched { from, to }) => Activation::Switched { from, to },
            Ok(versions::Activated::AlreadyActive(version)) => {
                Activation::AlreadyActive { version }
            }
            Err(e @ versions::VersionRefusal::Revoked { .. }) => {
                return Err(ApplyRefused::Revoked(e.to_string()))
            }
            Err(e @ versions::VersionRefusal::NotPromoted(_)) => {
                return Err(ApplyRefused::NotPromoted(e.to_string()))
            }
            Err(e @ versions::VersionRefusal::RolloutOpen { .. }) => {
                return Err(ApplyRefused::RolloutOpen(e.to_string()))
            }
            Err(e) => return Err(ApplyRefused::from_fault(e.class(), e)),
        }
    };

    // A clean apply ends by offering to remove the `prev` marks that have
    // landed in every environment (ruled 2026-10-04).
    let landed_prev = if activate {
        crate::prev_offer::landed(pool, program)
            .await
            .iter()
            .map(|m| m.text())
            .collect()
    } else {
        Vec::new()
    };
    Ok(Report {
        version: program.version.clone(),
        ordinal,
        provenance,
        notes,
        schema,
        stored,
        activation,
        tenants,
        landed_prev,
    })
}

/// The walk's outcome per tenant: each tenant database it reached is named
/// by its label, and every tenant attached to it shares its outcome. A
/// database that could not be read for its tenants gives an empty plan, so
/// every attached tenant starts its move `expanding` and the catch-up tries
/// it.
async fn move_plan(pool: &Pool, fleet: &sa::Forwarded) -> versions::MovePlan {
    let mut plan = versions::MovePlan::default();
    if fleet.applied.is_empty() {
        return plan;
    }
    let attached = match ordo_exec::spacedb::all(pool).await {
        Ok(a) => a,
        Err(e) => {
            eprintln!("apply: the tenants' databases could not be read for their moves: {e}");
            return plan;
        }
    };
    let by_label: std::collections::HashMap<&str, &sa::TenantApply> = fleet
        .applied
        .iter()
        .map(|t| (t.label.as_str(), t))
        .collect();
    for (space, a) in &attached {
        let label = ordo_exec::route::target_label(&a.host, a.port, &a.db);
        let Some(t) = by_label.get(label.as_str()) else {
            continue;
        };
        match &t.outcome {
            Ok(_) => {
                plan.ready.insert(space.0.clone());
            }
            Err(r) => {
                let phase = if r.transient {
                    versions::MovePhase::Waiting
                } else {
                    versions::MovePhase::Refused
                };
                plan.held.insert(space.0.clone(), (phase, r.to_string()));
            }
        }
    }
    plan
}

fn named(c: &Change) -> (String, String) {
    (c.code().to_string(), c.to_string())
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The caller the describer did not have.
///
/// A real string, so a guard or a filter comparing against it lowers to
/// real SQL and the bind is the same shape a request's would be; it matches
/// no member, and nothing is executed here. Deliberately the same value
/// `crate::shape`'s load gate poses, because the two must not disagree
/// about which ops are usable.
const APPLY_PROBE_CALLER: &str = "$shape-probe";

/// Split the artifact's recorded errors into the ones that refuse an apply
/// and the ones that are only the describer's blind spot.
///
/// The test is the second bind: an op that fails `bind_op_generic` and
/// succeeds under a supplied caller was never broken.
pub fn triage_errors(
    doc: &Value,
    schema: &ordo_schema::Schema,
    registry: &ordo_sema::Registry,
) -> (Vec<String>, Vec<String>) {
    let mut broken = Vec::new();
    let mut describer_only = Vec::new();
    for op in doc["ops"].as_array().into_iter().flatten() {
        let Some(e) = op["error"].as_object() else {
            continue;
        };
        let name = op["op"].as_str().unwrap_or("");
        let code = e["code"].as_str().unwrap_or("");
        let message = e["message"].as_str().unwrap_or("");
        let binds_with_a_caller = registry
            .get(name)
            .and_then(|o| o.read_pipeline().cloned())
            .is_some_and(|pl| {
                ordo_sema::bind_as(
                    schema,
                    registry,
                    &pl,
                    &[],
                    Some(APPLY_PROBE_CALLER),
                    ordo_sema::Clock::CORPUS,
                )
                .is_ok()
            });
        if binds_with_a_caller {
            describer_only.push(format!(
                "`{name}` is recorded as [{code}] in the artifact and binds correctly when a \
                 caller is supplied — the describer binds without one, so its `plan.sql` is \
                 absent rather than wrong. Not a reason to refuse this deploy."
            ));
        } else {
            broken.push(format!("  {name} [{code}] {message}"));
        }
    }
    (broken, describer_only)
}

// ── activation, history and preview (G1, G2, G3) ────────────────────────

/// Point the deployment at a version it already stores: a program
/// rollback, or the activation of a staged apply. `std.deployment.activate`
/// and `ordo rollback` both call this.
///
/// The same registry act as [`run`]'s activation, under the same lock, so
/// an activation and an apply queue rather than interleave. And the same
/// gate: a version whose tables the database does not hold is refused
/// rather than activated, because no node could load it. A rollback to a
/// version that only lacks something the newer one added passes, since
/// the gate tolerates extra columns.
pub async fn activate(pool: &Pool, version: &str, actor: &str) -> Result<Activation, ApplyRefused> {
    activate_reverting(pool, None, None, None, version, actor)
        .await
        .map(|(a, _)| a)
}

/// The tenants a rollback put back besides the activation itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reverted {
    /// Soaking on a move from the version: back in their soak, every write
    /// kept (increment 11b).
    pub soaks: Vec<String>,
    /// Pinned by an aborted rollout with no soak: pinned back, every write
    /// kept (ruled 2026-11-25).
    pub pins: Vec<String>,
    /// Soaking on a move whose step has a reverse function: the rollback
    /// opened for them in `$rollouts`, and its tenants. The rollout
    /// worker's turns revert them; `ordo rollout status` shows how far.
    pub rollback: Option<(i64, Vec<String>)>,
}

/// [`activate`], then **every tenant soaking on a move from `version` goes
/// back to it** (`plan-versions.md` §2.5, increment 11b): a revert in its
/// soak, every write kept. An activation leaves a tenant in a move with
/// dual writes alone, so this is what `ordo rollback` adds, whether or not
/// `version` was already active (an aborted rollout leaves its moved
/// tenants on the target). With `pools`, each tenant database's pin fence
/// rises too.
///
/// **After an aborted rollout** (ruled 2026-11-25), with `version` still
/// active, each tenant that rollout pinned itself with no soak goes back
/// too, when every write is kept
/// ([`crate::every_tenant::rollout_pins_back`]). Pins set by hand stay.
///
/// **A reverse function** (board task `evolution-3-refusals-still-in-place`,
/// ask 3): the tenants soaking on such a step are reverted by a rollback
/// opened in `$rollouts` ([`Reverted::rollback`]). The deployment's own
/// space, moved through such a step at its rollout step, has the function
/// run over its rows with `ctx`'s functions before the activation moves it
/// and once after ([`crate::dual_writes::OwnBack`]); with none, refused by
/// name before anything moves.
pub async fn activate_reverting(
    pool: &Pool,
    pools: Option<&dyn ordo_exec::route::PoolResolver>,
    spaces: Option<&dyn crate::deployment_ops::ServingNode>,
    ctx: Option<&crate::evolve::StepContext>,
    version: &str,
    actor: &str,
) -> Result<(Activation, Reverted), ApplyRefused> {
    let lock = match ChangeLock::take(pool).await {
        Ok(Some(lock)) => lock,
        Ok(None) => return Err(ApplyRefused::InProgress),
        Err(e) => {
            return Err(ApplyRefused::from_fault(
                e.class(),
                format!("taking the apply lock: {e}"),
            ))
        }
    };
    let out = async {
        let own_back = crate::dual_writes::OwnBack::before(pool, version, ctx)
            .await
            .map_err(|e| {
                ApplyRefused::from_fault(e.fault_class(), format!("nothing was rolled back: {e}"))
            })?;
        let a = activate_locked(pool, version, actor).await?;
        let soaks = crate::rollouts::roll_back_soaks(pool, pools, spaces, version, actor)
            .await
            .map_err(|e| {
                ApplyRefused::from_fault(
                    e.fault_class(),
                    format!(
                        "{version} is active, and a tenant soaking on a move from it was not put \
                     back: {e}. `ordo evolve --tenant <id> --revert` puts one back"
                    ),
                )
            })?;
        let pins = crate::every_tenant::rollout_pins_back(pool, pools, version, actor)
            .await
            .map_err(|e| {
                ApplyRefused::from_fault(
                    e.fault_class(),
                    format!(
                        "{version} is active, and a tenant an aborted rollout pinned was not \
                     moved back: {e}. `ordo rollback --version {version} --dry-run` lists \
                     them; `ordo versions pin <tenant> {version}` moves one"
                    ),
                )
            })?;
        // The activation, or the pins back after an aborted rollout, moved
        // the own space: the last walk over its rows.
        if let (Some(own), Some(ctx)) = (own_back, ctx) {
            own.after(pool, ctx).await.map_err(|e| {
                ApplyRefused::from_fault(
                    e.fault_class(),
                    format!(
                        "{version} is active, and the deployment's own space was not put back \
                     whole: {e}"
                    ),
                )
            })?;
        }
        Ok((
            a,
            Reverted {
                soaks: soaks.back,
                pins,
                rollback: soaks.rollback,
            },
        ))
    }
    .await;
    lock.release().await;
    out
}

async fn activate_locked(
    pool: &Pool,
    version: &str,
    actor: &str,
) -> Result<Activation, ApplyRefused> {
    Versions::on(pool)
        .ensure()
        .await
        .map_err(|e| ApplyRefused::from_fault(e.class(), format!("registry tables: {e}")))?;
    restore_kept_indexes(pool, version).await?;
    gate(pool, version).await?;
    // The same re-point as an apply's, pins included.
    match Versions::on(pool)
        .activate(version, actor, ordo_commandlog::Timestamp(now_secs()))
        .await
    {
        Ok(versions::Activated::Switched { from, to }) => Ok(Activation::Switched { from, to }),
        Ok(versions::Activated::AlreadyActive(version)) => {
            Ok(Activation::AlreadyActive { version })
        }
        Err(versions::VersionRefusal::UnknownVersion(v)) => Err(ApplyRefused::UnknownVersion(v)),
        Err(e @ versions::VersionRefusal::Revoked { .. }) => {
            Err(ApplyRefused::Revoked(e.to_string()))
        }
        Err(e @ versions::VersionRefusal::NotPromoted(_)) => {
            Err(ApplyRefused::NotPromoted(e.to_string()))
        }
        Err(e @ versions::VersionRefusal::RolloutOpen { .. }) => {
            Err(ApplyRefused::RolloutOpen(e.to_string()))
        }
        Err(e) => Err(ApplyRefused::from_fault(e.class(), e)),
    }
}

/// **A rollback across B10** (increment 13): a blind index the step kept
/// under the normalization `version` declares is traded back in before the
/// gate, so `==` under `version` finds every row
/// ([`sa::restore_kept_indexes`]). Nothing when no index was kept.
async fn restore_kept_indexes(pool: &Pool, version: &str) -> Result<(), ApplyRefused> {
    sa::trade_kept(pool, pool, version)
        .await
        .map(|_| ())
        .map_err(|e| ApplyRefused::from_fault(e.fault_class(), e))
}

/// The load gate an activation passes ([`sa::holds`]), as this door
/// refuses it.
async fn gate(pool: &Pool, version: &str) -> Result<(), ApplyRefused> {
    let Err(e) = sa::holds(pool, pool, version).await else {
        return Ok(());
    };
    // Rows with no value in a field this version requires (B6) are named
    // with their tenants, the query that lists them and the fix.
    if let sa::NotHeld::Behind(changes) = &e {
        let rows = rows_with_no_value(pool, version, changes).await?;
        if !rows.is_empty() {
            return Err(ApplyRefused::NotActivated {
                version: version.to_string(),
                changes: rows,
            });
        }
    }
    Err(match e {
        sa::NotHeld::Unknown(v) => ApplyRefused::UnknownVersion(v),
        sa::NotHeld::Uncompilable(e) => ApplyRefused::Internal(format!(
            "the stored program {version} no longer compiles with this build: {e}"
        )),
        sa::NotHeld::Ghost { serving } => ApplyRefused::Ghost { serving },
        sa::NotHeld::Behind(changes) => ApplyRefused::NotActivated {
            version: version.to_string(),
            changes: changes.iter().map(named).collect(),
        },
        sa::NotHeld::Empty => ApplyRefused::NotActivated {
            version: version.to_string(),
            changes: vec![(
                String::new(),
                "none of this version's tables exist; apply the program to create them".to_string(),
            )],
        },
        sa::NotHeld::Unread(e) => ApplyRefused::from_fault(e.class(), e),
    })
}

/// Each tenant's rows that keep `version` from being active again, as the
/// refusal lists a change, beside the changes that are not about them.
async fn rows_with_no_value(
    pool: &Pool,
    version: &str,
    changes: &[Change],
) -> Result<Vec<(String, String)>, ApplyRefused> {
    let Some(schema) = Versions::on(pool)
        .get(version)
        .await
        .map_err(|e| ApplyRefused::from_fault(e.class(), e))?
        .and_then(|a| crate::Fixture::from_source(&a.source, "").ok())
        .map(|f| f.schema)
    else {
        return Ok(Vec::new());
    };
    let rows = sa::no_value_in(pool, version, &schema, None)
        .await
        .map_err(|e| ApplyRefused::from_fault(e.class(), e))?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let about = |c: &Change| {
        matches!(c, Change::RequireField { entity, field }
            if rows.iter().any(|r| r.entity == *entity && r.field == *field))
    };
    Ok(rows
        .iter()
        .map(|r| ("B5".to_string(), r.to_string()))
        .chain(changes.iter().filter(|c| !about(c)).map(named))
        .collect())
}

/// Why a revoke did not happen: the apply lock or the load gate the move
/// passes ([`ApplyRefused`]), or the `Versions` client's own refusal.
#[derive(Debug)]
pub enum RevokeRefused {
    Apply(ApplyRefused),
    Version(versions::VersionRefusal),
}

impl RevokeRefused {
    /// The one place it becomes a door answer.
    pub fn to_exec_error(&self, what: &str) -> ExecError {
        match self {
            RevokeRefused::Apply(r) => ExecError::new(r.code(), format!("{what}: {r}")),
            RevokeRefused::Version(e) => e.to_exec_error(what),
        }
    }
}

impl std::fmt::Display for RevokeRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RevokeRefused::Apply(r) => write!(f, "{r}"),
            RevokeRefused::Version(e) => write!(f, "{e}"),
        }
    }
}

/// **Revoke a stored version** (D8, asks 18 and 20): `ordo versions
/// revoke` and `std.deployment.revoke` both call this.
///
/// Under the apply lock, so it queues with applies and activations. When
/// the version is the active one and `move_to` names where tenants go, the
/// move passes [`activate`]'s load gate first, and then
/// [`Versions::revoke`] makes the activation and the revoke one
/// transaction.
pub async fn revoke(
    pool: &Pool,
    version: &str,
    reason: &str,
    move_to: Option<&str>,
    actor: &str,
) -> Result<versions::Revoked, RevokeRefused> {
    let lock = match ChangeLock::take(pool).await {
        Ok(Some(lock)) => lock,
        Ok(None) => return Err(RevokeRefused::Apply(ApplyRefused::InProgress)),
        Err(e) => {
            return Err(RevokeRefused::Apply(ApplyRefused::from_fault(
                e.class(),
                format!("taking the apply lock: {e}"),
            )))
        }
    };
    let out = async {
        let v = Versions::on(pool);
        v.ensure().await.map_err(RevokeRefused::Version)?;
        // The checks `Versions::revoke` repeats in its transaction, made
        // here first so the gate runs only for a move that would happen.
        versions::check_reason(reason).map_err(RevokeRefused::Version)?;
        let named = v.resolve(version).await.map_err(RevokeRefused::Version)?;
        // The stored `versions.new_tenant`: revoking what it names would
        // leave new tenants unpinned.
        let settings = v.settings().await.map_err(RevokeRefused::Version)?;
        if let Some(setting) = settings.new_tenant {
            if v.resolve(&setting).await.ok().as_deref() == Some(named.as_str()) {
                return Err(RevokeRefused::Version(
                    versions::VersionRefusal::NamedBySetting {
                        named: v.named(&named).await.map_err(RevokeRefused::Version)?,
                        setting: versions::NEW_TENANT_SETTING,
                    },
                ));
            }
        }
        let active = v.active_version().await.map_err(RevokeRefused::Version)?;
        if let (Some(to), true) = (move_to, active.as_deref() == Some(named.as_str())) {
            let to = v.resolve(to).await.map_err(RevokeRefused::Version)?;
            if to != named
                && v.revocation_of(&to)
                    .await
                    .map_err(RevokeRefused::Version)?
                    .is_none()
            {
                gate(pool, &to).await.map_err(RevokeRefused::Apply)?;
            }
        }
        v.revoke(version, reason, move_to, actor, now_secs())
            .await
            .map_err(RevokeRefused::Version)
    }
    .await;
    lock.release().await;
    out
}

/// What is stored, what serves, and every re-point, newest first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct History {
    pub active: Option<String>,
    /// Each stored version's order number (ask 8).
    pub ordinals: std::collections::BTreeMap<String, u64>,
    /// Each version's label and git commit, when it has either.
    pub provenance: std::collections::BTreeMap<String, versions::Provenance>,
    /// `(version, applied at, by whom)`, newest first.
    pub stored: Vec<(String, u64, String)>,
    pub activations: Vec<versions::Activation>,
    /// How many tenants are pinned to each version (`plan-versions.md`
    /// §1.3). A version no tenant is pinned to is absent.
    pub tenants: std::collections::BTreeMap<String, u64>,
    /// Each revoked version's mark (§1.11). A version not revoked is
    /// absent.
    pub revoked: std::collections::BTreeMap<String, versions::Revocation>,
    /// The deployments linked to this one (owner, 2026-11-30, ask 30): each
    /// granter it calls, with the version it serves and what that breaks
    /// here, and each grant the active version gives.
    pub linked: crate::peer_ops::Linked,
}

/// The deployment's program history: `std.deployment.versions` and `ordo
/// deploys`. `limit` bounds the activation log. A database no apply has
/// reached has no registry yet, and answers an empty history.
pub async fn history(pool: &Pool, limit: usize) -> Result<History, versions::VersionRefusal> {
    let empty_when_new = |r: Result<History, versions::VersionRefusal>| match r {
        Err(e) if e.is_missing_table() => Ok(History::default()),
        other => other,
    };
    let v = Versions::on(pool);
    empty_when_new(
        async {
            let active = v.active_version().await?;
            let linked =
                crate::peer_ops::Linked::read(pool, active.as_deref(), &|k| std::env::var(k).ok())
                    .await?;
            Ok(History {
                active,
                linked,
                ordinals: v.ordinals().await?,
                provenance: v.provenances().await?,
                stored: v
                    .stored()
                    .await?
                    .into_iter()
                    .map(|(v, at, by)| (v, at.0, by))
                    .collect(),
                activations: v.activations(limit).await?,
                tenants: v.tenants_per_version().await?,
                revoked: v.revocations().await?,
            })
        }
        .await,
    )
}

impl History {
    /// The op's result row.
    pub fn to_json(&self) -> Value {
        json!({
            "active": self.active,
            "stored": self.stored.iter().map(|(v, at, by)| json!({
                "version": v,
                "ordinal": self.ordinals.get(v),
                "label": self.provenance.get(v).and_then(|p| p.label.as_deref()),
                "gitCommit": self.provenance.get(v).and_then(|p| p.git_commit.as_deref()),
                "appliedAt": at,
                "actor": by,
                "serving": Some(v) == self.active.as_ref(),
                "tenants": self.tenants.get(v).copied().unwrap_or(0),
                "revoked": self.revoked.get(v).map(|r| json!({
                    "reason": r.reason,
                    "actor": r.actor,
                    "at": r.at,
                })),
            })).collect::<Vec<_>>(),
            "activations": self.activations.iter().map(|a| json!({
                "seq": a.seq,
                "version": a.version,
                "ordinal": self.ordinals.get(&a.version),
                "at": a.at.0,
                "actor": a.actor,
            })).collect::<Vec<_>>(),
            "linked": self.linked.to_json(),
        })
    }
}

/// What an apply of a program would do, worked out and not done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Would {
    /// The apply would refuse: ops that do not compile, or a registry over
    /// no tables.
    Refuse(ApplyRefused),
    /// An empty target: the schema would be created.
    Create { entities: usize },
    /// The database already holds the program's schema.
    Match { pending: usize },
    /// The database is behind by safe changes only, and the apply would
    /// make them itself (`ORDO_APPLY_SAFE_CHANGES`).
    Migrate,
    /// The database is behind by changes that need the app developer's
    /// say: the apply would store the program and not activate it.
    Hold,
}

/// One change the preview found, with what refuses it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewChange {
    pub code: String,
    pub change: String,
    /// `A` to `D` (`plan-schema-evolution.md` §5).
    pub class: String,
    /// The refusal classes raised against it. A probe that found rows says
    /// so here by class and question; the rows' values are never carried.
    pub refused: Vec<String>,
    /// A class B change's freeze estimate on this database.
    pub freeze: Option<sa::Freeze>,
}

/// A preview of an apply: `std.deployment.plan`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    pub version: String,
    pub serving: Option<String>,
    /// The registry already holds this exact version.
    pub already_stored: bool,
    pub notes: Vec<String>,
    pub would: Would,
    pub changes: Vec<PreviewChange>,
    /// The ops and routines the program removes, adds and renames against
    /// the serving version, with the live guest shares naming each removed
    /// op ([`crate::op_changes`]). Never a refusal.
    pub ops: crate::op_changes::OpChanges,
    /// `ORDO_APPLY_SAFE_CHANGES`, as this node reads it.
    pub safe_changes: bool,
}

/// Compile `source` and work out what [`run`] would do with it over this
/// database, storing nothing and changing nothing: the same compile, the
/// same op triage, the same schema state and the same safe-change test the
/// apply makes. Takes no lock: it writes nothing, and an apply that lands
/// meanwhile is what the next preview reads.
pub async fn preview(pool: &Pool, source: &str) -> Result<Preview, ApplyRefused> {
    let (mut program, broken, notes) = compile_checked(source)?;
    // The name the apply would store it under (see `sequence`). A registry
    // no apply has touched since 2026-11-03 has no `declared` column yet,
    // which reads as "not stored", and the apply then fills it in.
    let mut notes = notes;
    match sa::name_version(pool, &program).await {
        Ok(naming) => {
            program.version = naming.version;
            notes.extend(naming.note);
        }
        Err(sa::NameRefusal::Registry(_)) => {}
        Err(e) => return Err(refused(e)),
    }
    let serving = Versions::on(pool).active_version().await.ok().flatten();
    let already_stored = Versions::on(pool)
        .get(&program.version)
        .await
        .ok()
        .flatten()
        .is_some();
    let plan = sa::plan_with(pool, &program, &sa::Choices::default(), None)
        .await
        .map_err(|e| ApplyRefused::from_fault(e.fault_class(), e))?;
    let changes = plan
        .assessed
        .iter()
        .map(|a| PreviewChange {
            code: a.change.code().to_string(),
            change: a.change.to_string(),
            class: format!("{:?}", a.change.class()),
            refused: a.refused.clone(),
            freeze: sa::Freeze::of(a),
        })
        .collect();
    let safe_changes = sa::safe_changes_enabled();
    let mut ops = crate::op_changes::OpChanges::between(
        plan.prior_doc.as_ref(),
        plan.prior.as_ref(),
        &program.doc,
        &program.schema,
    );
    if let Err(e) = ops.count_shares(pool, ordo_exec::clock::now_secs()).await {
        notes.push(format!(
            "the shares naming a removed op were not counted: {e}"
        ));
    }
    notes.extend(plan.external.display_notes());
    let grants = crate::grantee_grants::plan(pool, &program.schema, &program.doc)
        .await
        .map_err(ApplyRefused::from)?;
    notes.extend(grants.notes.iter().cloned());
    let would = if !broken.is_empty() {
        Would::Refuse(ApplyRefused::Broken { ops: broken })
    } else if !plan.external.problems.is_empty() {
        Would::Refuse(ApplyRefused::External(plan.external.refusals()))
    } else if !grants.refusals.is_empty() {
        Would::Refuse(ApplyRefused::Grant(grants.refusal_lines()))
    } else {
        match sa::state_of(pool, pool, &program.version, None, &program.schema)
            .await
            .map_err(|e| ApplyRefused::from_fault(e.class(), e))?
        {
            SchemaState::Ghost { serving } => Would::Refuse(ApplyRefused::Ghost { serving }),
            SchemaState::Empty => Would::Create {
                entities: program.schema.entities.len(),
            },
            SchemaState::Matches { pending } => Would::Match { pending },
            SchemaState::Behind(_) if safe_changes && sa::all_safe(&plan) => Would::Migrate,
            SchemaState::Behind(_) => Would::Hold,
        }
    };
    Ok(Preview {
        version: program.version,
        serving,
        already_stored,
        notes,
        would,
        changes,
        ops,
        safe_changes,
    })
}

impl Preview {
    /// The op's result row.
    pub fn to_json(&self) -> Value {
        let would = match &self.would {
            Would::Refuse(r) => json!({
                "state": "refused",
                "class": r.class(),
                "code": r.code().as_str(),
                "message": r.to_string(),
            }),
            Would::Create { entities } => json!({ "state": "create", "entities": entities }),
            Would::Match { pending } => json!({ "state": "matches", "pending": pending }),
            Would::Migrate => json!({ "state": "migrate" }),
            Would::Hold => json!({ "state": "held" }),
        };
        json!({
            "version": self.version,
            "serving": self.serving,
            "alreadyStored": self.already_stored,
            "notes": self.notes,
            "would": would,
            "safeChanges": self.safe_changes,
            "safeChangesSetting": sa::SAFE_CHANGES_SETTING,
            "changes": self.changes.iter().map(|c| json!({
                "code": c.code,
                "change": c.change,
                "class": c.class,
                "refused": c.refused,
                "freeze": c.freeze.as_ref().map(sa::Freeze::to_json),
            })).collect::<Vec<_>>(),
            "ops": self.ops.to_json(),
        })
    }
}

// ── the wire shape ──────────────────────────────────────────────────────

impl Report {
    /// The op's result row.
    ///
    /// Hand-built rather than derived, because this is a **wire format**:
    /// the same argument `ordo-identity`'s token MAC and
    /// `ordo-commandlog`'s chain hashing make for their own bytes. A derive
    /// would make the shape a consequence of a field name somebody renames.
    pub fn to_json(&self) -> Value {
        let schema = match &self.schema {
            SchemaOutcome::Created {
                tables,
                migration,
                event,
            } => json!({
                "state": "created",
                "tables": tables,
                "migration": migration,
                "event": event,
            }),
            SchemaOutcome::Matches { pending } => json!({
                "state": "matches",
                "pending": pending,
            }),
            SchemaOutcome::Migrated {
                changes,
                migration,
                event,
            } => json!({
                "state": "migrated",
                "migration": migration,
                "event": event,
                "changes": changes.iter()
                    .map(|(c, t)| json!({ "code": c, "change": t }))
                    .collect::<Vec<_>>(),
            }),
            SchemaOutcome::Behind { changes } => json!({
                "state": "behind",
                "changes": changes.iter()
                    .map(|(c, t)| json!({ "code": c, "change": t }))
                    .collect::<Vec<_>>(),
            }),
            SchemaOutcome::Untouched => json!({ "state": "untouched" }),
        };
        let activation = match &self.activation {
            Activation::Switched { from, to } => json!({
                "state": "switched", "from": from, "to": to,
            }),
            Activation::AlreadyActive { version } => json!({
                "state": "alreadyActive", "version": version,
            }),
            Activation::Staged => json!({ "state": "staged" }),
            Activation::RolloutStarted {
                id,
                strategy,
                from,
                to,
            } => json!({
                "state": "rolloutStarted", "rollout": id, "strategy": strategy,
                "from": from, "to": to,
            }),
        };
        json!({
            "version": self.version,
            "ordinal": self.ordinal,
            "label": self.provenance.label,
            "gitCommit": self.provenance.git_commit,
            "notes": self.notes,
            "schema": schema,
            "stored": match self.stored {
                Stored::Written => "written",
                Stored::AlreadyPresent => "alreadyPresent",
                Stored::Rebuilt => "rebuilt",
                Stored::EditionMoved => "editionMoved",
            },
            "activation": activation,
            "landedPrev": self.landed_prev,
            "tenants": {
                "advanced": self.tenants.advanced,
                "current": self.tenants.current,
                "held": self.tenants.held.iter()
                    .map(|(t, r)| json!({ "target": t, "reason": r }))
                    .collect::<Vec<_>>(),
            },
        })
    }

    /// Read a report back off the wire.
    ///
    /// Every unreadable field is an error rather than a default. A client
    /// that rendered a missing `schema` as "matches" would tell an operator
    /// their database is current on the strength of a parse failure.
    pub fn from_json(v: &Value) -> Result<Report, String> {
        let s = |k: &str| -> Result<String, String> {
            v[k].as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("the apply's result carried no `{k}`"))
        };
        let schema = &v["schema"];
        let schema = match schema["state"].as_str() {
            Some("created") => SchemaOutcome::Created {
                tables: usize::try_from(schema["tables"].as_u64().unwrap_or_default())
                    .unwrap_or_default(),
                migration: schema["migration"].as_i64().unwrap_or_default(),
                event: schema["event"].as_str().unwrap_or_default().to_string(),
            },
            Some("matches") => SchemaOutcome::Matches {
                pending: usize::try_from(schema["pending"].as_u64().unwrap_or_default())
                    .unwrap_or_default(),
            },
            Some("migrated") => SchemaOutcome::Migrated {
                migration: schema["migration"].as_i64().unwrap_or_default(),
                event: schema["event"].as_str().unwrap_or_default().to_string(),
                changes: schema["changes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| {
                        (
                            c["code"].as_str().unwrap_or_default().to_string(),
                            c["change"].as_str().unwrap_or_default().to_string(),
                        )
                    })
                    .collect(),
            },
            Some("untouched") => SchemaOutcome::Untouched,
            Some("behind") => SchemaOutcome::Behind {
                changes: schema["changes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| {
                        (
                            c["code"].as_str().unwrap_or_default().to_string(),
                            c["change"].as_str().unwrap_or_default().to_string(),
                        )
                    })
                    .collect(),
            },
            other => {
                return Err(format!(
                    "the apply's result named schema state {other:?}, which this client does \
                     not know; upgrade the client rather than guessing at what happened"
                ))
            }
        };
        let a = &v["activation"];
        let activation = match a["state"].as_str() {
            Some("switched") => Activation::Switched {
                from: a["from"].as_str().map(str::to_string),
                to: a["to"].as_str().unwrap_or_default().to_string(),
            },
            Some("alreadyActive") => Activation::AlreadyActive {
                version: a["version"].as_str().unwrap_or_default().to_string(),
            },
            Some("staged") => Activation::Staged,
            Some("rolloutStarted") => Activation::RolloutStarted {
                id: a["rollout"].as_i64().unwrap_or(0),
                strategy: a["strategy"].as_str().unwrap_or_default().to_string(),
                from: a["from"].as_str().map(str::to_string),
                to: a["to"].as_str().unwrap_or_default().to_string(),
            },
            other => {
                return Err(format!(
                    "the apply's result named activation state {other:?}, which this client \
                     does not know"
                ))
            }
        };
        let stored = match v["stored"].as_str() {
            Some("written") => Stored::Written,
            Some("alreadyPresent") => Stored::AlreadyPresent,
            Some("rebuilt") => Stored::Rebuilt,
            Some("editionMoved") => Stored::EditionMoved,
            other => {
                return Err(format!(
                    "the apply's result named stored state {other:?}, which this client does \
                     not know"
                ))
            }
        };
        Ok(Report {
            version: s("version")?,
            ordinal: v["ordinal"].as_u64(),
            provenance: versions::Provenance {
                label: v["label"].as_str().map(str::to_string),
                git_commit: v["gitCommit"].as_str().map(str::to_string),
            },
            notes: v["notes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|n| n.as_str().map(str::to_string))
                .collect(),
            schema,
            stored,
            activation,
            landed_prev: v["landedPrev"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|n| n.as_str().map(str::to_string))
                .collect(),
            // Absent from an older host's answer, which walked no tenants
            // in this shape: read as none rather than refused, because the
            // rest of the report is still true.
            tenants: TenantsReport {
                advanced: usize::try_from(v["tenants"]["advanced"].as_u64().unwrap_or_default())
                    .unwrap_or_default(),
                current: usize::try_from(v["tenants"]["current"].as_u64().unwrap_or_default())
                    .unwrap_or_default(),
                held: v["tenants"]["held"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|h| {
                        (
                            h["target"].as_str().unwrap_or_default().to_string(),
                            h["reason"].as_str().unwrap_or_default().to_string(),
                        )
                    })
                    .collect(),
            },
        })
    }
}

// ── the handler ─────────────────────────────────────────────────────────

pub use crate::deployment_ops::DeploymentOps;

/// What the plan says of the grantee key when the program calls
/// another deployment: whether the identity service has it. Shown
/// whether or not the granters then answer (G9).
pub async fn peer_key_note(
    peers: Option<&crate::peer_client::PeerClient>,
    source: &str,
) -> Option<String> {
    let program = Program::compile(source).ok()?;
    if !program.schema.calls_peers() {
        return None;
    }
    let client = peers?;
    Some(match client.key_state().await {
        Ok(state) => state.line(),
        Err(e) => {
            format!("peer key    whether the grantee key is registered could not be read: {e}")
        }
    })
}

/// Check the `peer` blocks of `source` against each granter
/// (`crate::peer_ops::check_uses`), keeping nothing: the plan's notes,
/// with what each granter serves and what it breaks in the versions served
/// here. A program that does not compile, or has no block, passes here:
/// the apply refuses the first itself.
pub async fn check_peers(
    pool: &Pool,
    peers: Option<&crate::peer_client::PeerClient>,
    source: &str,
) -> Result<Vec<String>, ApplyRefused> {
    let Ok(program) = Program::compile(source) else {
        return Ok(Vec::new());
    };
    let found = check_peer_blocks(peers, &program).await?;
    let mut notes = found.notes.clone();
    notes.extend(granter_notes(pool, &found, false).await);
    Ok(notes)
}

/// **What each granter serves, and what that breaks here** (owner,
/// 2026-11-30, asks 29 and 30): for each granter `found` asked, a line
/// naming its version and Ordo release, and a warning for each op it no
/// longer grants that a version served here calls, with those versions.
/// Kept in `$peergranters` when `keep` is set, as the live subscription
/// keeps it (`crate::peer_watch`).
pub async fn granter_notes(
    pool: &Pool,
    found: &crate::peer_ops::UsesCheck,
    keep: bool,
) -> Vec<String> {
    if found.answers.is_empty() {
        return Vec::new();
    }
    let mut notes = Vec::new();
    let served = match crate::peer_watch::served_calls(pool).await {
        Ok(s) => s,
        Err(e) => {
            notes.push(format!(
                "peer        the versions served here could not be read ({e}); what the \
                 granters' grants break in them is worked out by the live read of each grant"
            ));
            Vec::new()
        }
    };
    for (peer, handle, answer) in &found.answers {
        let seen = crate::peer_ops::GranterSeen::from_answer(
            peer,
            handle,
            answer,
            &served,
            ordo_exec::clock::now_secs(),
        );
        notes.extend(seen.notes());
        if keep {
            if let Err(e) = crate::peer_ops::keep_granter(pool, &seen).await {
                notes.push(format!(
                    "peer        {peer}: what it serves was not kept here ({e}); the live read \
                     of its grant keeps it at its next answer"
                ));
            }
        }
    }
    notes
}

/// `std.deployment.apply`.
///
/// `caller` is the principal the door proved, and it is what reaches
/// `$migrations` as the actor. See the module doc: there is no `--as`
/// here and there will not be one.
pub async fn apply(
    ops: &DeploymentOps,
    peers: Option<&crate::peer_client::PeerClient>,
    space: &str,
    bound: &BoundParams,
    caller: &str,
) -> Result<ExecResult, ExecError> {
    // Check 3 of the gate. See the module doc for why the profile and
    // the step-up requirement cannot express this one: they are
    // deployment-wide policy installed in every space, so a tenant
    // space's owner passes both and is still a space member.
    ops.home_only(space)?;

    let source = bound
        .0
        .get("program")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ExecError::internal("`$program` did not reach the platform op"))?;
    // Absent is **true**, which is the direct path's default: `ordo
    // apply` activates unless `--no-activate` is given, and a door that
    // defaulted the other way would make a deploy over the wire a
    // different act from a deploy on the box.
    let activate = bound
        .0
        .get("activate")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let code = parse_code(bound.0.get("code").and_then(|v| v.as_str()))
        .map_err(|refusal| ExecError::new(refusal.code(), refusal.to_string()))?;
    // What the CLI says about the source: asserted, as `--as` is on
    // the direct path, and checked for shape by `run_with`.
    let text = |k: &str| bound.0.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let provenance = versions::Provenance {
        label: text("label"),
        git_commit: text("gitCommit"),
    };

    // The granters this program calls are checked in the store sequence
    // itself (`run_program_with`), with this deployment's client.
    match run_with(
        &ops.pool,
        ops.pools.as_ref(),
        source,
        &code,
        caller,
        APPLY_OP_LABEL,
        activate,
        &provenance,
        peers,
    )
    .await
    {
        Ok(report) => {
            let activation = match &report.activation {
                Activation::Switched { from, .. } => format!(
                    "activation=switched was={}",
                    from.as_deref().unwrap_or("none")
                ),
                Activation::AlreadyActive { .. } => "activation=already-active".to_string(),
                Activation::Staged => "activation=staged".to_string(),
                Activation::RolloutStarted {
                    id, strategy, from, ..
                } => format!(
                    "activation=rollout rollout={id} strategy={strategy} was={}",
                    from.as_deref().unwrap_or("none")
                ),
            };
            ops.record(
                caller,
                APPLY,
                "applied",
                format!("version={} {activation} by={caller}", report.version),
            );
            Ok(ExecResult {
                position: None,
                rows: vec![report.to_json()],
                next_cursor: None,
            })
        }
        Err(refusal) => Err(ExecError::new(refusal.code(), refusal.to_string())),
    }
}

/// Check the `peer` blocks of `program` against each granter through
/// `client` (`crate::peer_ops::check_uses`). What the store sequence and
/// the plan call, so every version stored is held to the same grants.
/// Answers the plan's notes and what each granter answered.
pub async fn check_peer_blocks(
    client: Option<&crate::peer_client::PeerClient>,
    program: &Program,
) -> Result<crate::peer_ops::UsesCheck, ApplyRefused> {
    // An external from a peer calls the granter's `std.<table>.list`, or
    // the op its `peer` block names like the table, so that op is checked
    // as if the block listed it (`calls_of`, which the live read of each
    // grant compares too).
    let uses = crate::peer_ops::calls_of(&program.schema);
    let found = crate::peer_ops::check_uses(client, &uses).await;
    if !found.refusals.is_empty() {
        return Err(ApplyRefused::Peer(found.refusals));
    }
    Ok(found)
}

/// `std.deployment.apply`.
pub fn specs() -> Vec<OpSpec> {
    vec![
        // ── the deploy door (18l) ──
        //
        // `std.deployment.*`, and the namespace is the gate restated in
        // the name: every other op here acts on the space it is bound to,
        // and this one acts on the deployment that holds every space. See
        // `crate::apply_op`'s module doc for the three checks that stack
        // behind it, and in particular for the one neither the profile nor
        // step-up can express — the bound space must be the platform's
        // own, because the profile is deployment-wide policy installed in
        // every space and a tenant owner passes it.
        //
        // `Write`, and not arguably: it runs DDL, stores an artifact,
        // re-points the deployment and writes a `$migrations` row and a
        // security event. A `GET` that did any of those is a `GET` with
        // side effects.
        OpSpec {
            name: APPLY.to_string(),
            version_hash: PLATFORM_VERSION.to_string(),
            kind: OpKind::Write,
            params: vec![
                ParamSpec {
                    // The program **source**, not a compiled artifact.
                    // The service compiles it, through the same pipeline
                    // the load gate uses, which is what keeps "what was
                    // planned against this database" and "what a node
                    // would load" one thing. Accepting a client-compiled
                    // artifact would put the compiler on the caller's side
                    // of the trust boundary and make the deployment's
                    // schema a function of whichever `ordo` binary was
                    // nearest.
                    //
                    // A megabyte, measured at the door in the door's own
                    // vocabulary (`bound_violation`). Every `.ordo` file
                    // in this repository's corpus fits inside a few tens
                    // of kilobytes; a program past this is not a program.
                    name: "program".to_string(),
                    ty: ParamTy::Text {
                        max_len: Some(1024 * 1024),
                    },
                    required: true,
                    bounds: None,
                },
                ParamSpec {
                    // `--no-activate`, inverted. A bool for `ciphertext`'s
                    // stated reason: text with two legal spellings puts an
                    // enum check inside the handler, and an executor may
                    // not say `invalid_param`.
                    //
                    // Optional, defaulting to **activate**, because that is
                    // what `ordo apply` does without a flag. A door that
                    // defaulted the other way would make a deploy over the
                    // wire a different act from a deploy on the box, which
                    // is the one difference 17u exists to remove.
                    name: "activate".to_string(),
                    ty: ParamTy::Bool,
                    required: false,
                    bounds: None,
                },
                ParamSpec {
                    // Backend functions' code (`plan-backend-functions.md`
                    // §4.3): a JSON object from each `code "..."` path to
                    // `{"hash", "text"}`. The door hashes each text itself,
                    // refuses one that does not match the hash the caller
                    // read, and stores it by hash before the version that
                    // names it ([`CodeFiles`]). Text and
                    // not `json`, because `ORDO_JSON_MAX_BYTES` is the app's
                    // field limit and a bundle is not app data. Required
                    // only for a program that declares functions.
                    name: "code".to_string(),
                    ty: ParamTy::Text {
                        max_len: Some(MAX_DOOR_CODE as u32),
                    },
                    required: false,
                    bounds: None,
                },
                ParamSpec {
                    // `ordo apply --label`: one line of at most 80
                    // characters, which `run_with` checks and names. The
                    // bound here is only a ceiling, wide enough that the
                    // refusal a person reads is that one.
                    name: "label".to_string(),
                    ty: ParamTy::Text {
                        max_len: Some(1024),
                    },
                    required: false,
                    bounds: None,
                },
                ParamSpec {
                    // `ordo apply --branch <name>` (`plan-versions.md`
                    // §3.3): store without activating, and serve the
                    // version to the branch's own tenant alone
                    // (`crate::branches`). The name is checked there.
                    name: crate::branches::BRANCH_PARAM.to_string(),
                    ty: ParamTy::Text {
                        max_len: Some(crate::branches::MAX_BRANCH_CHARS as u32 * 4),
                    },
                    required: false,
                    bounds: None,
                },
                ParamSpec {
                    // The git commit the CLI read where the source lives,
                    // `-dirty` when the applied files had changes not in
                    // it. Asserted by the caller, as `--as` is on the
                    // direct path; checked for shape.
                    name: "gitCommit".to_string(),
                    ty: ParamTy::Text {
                        max_len: Some(crate::versions::MAX_COMMIT_CHARS as u32),
                    },
                    required: false,
                    bounds: None,
                },
            ],
            output_fields: vec![
                FieldSpec::new("version"),
                FieldSpec::new("notes"),
                FieldSpec::new("schema"),
                FieldSpec::new("stored"),
                FieldSpec::new("activation"),
            ],
            live_capable: false,
            reads_external: false,
            sync: Syncability::NotSyncable(NotSyncable::NotARead),
            requires_idempotency_key: false,
            public: Default::default(),
            refinable: RefineTier::None,
            aggregate_only: false,
            mode_label: None,
            cost: OpCost::default(),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ordo_api::ErrorCode;

    const WITH_FN: &str = "domain fx @ 0.1.0\n\nentity a {\n  n: int\n}\n\n\
                           op listA unbounded =\n  a[n]\n\n\
                           function hello in fx {\n  call($t: text(10)) -> json by member\n  \
                           code \"fn/hello.js\"\n}\n";

    fn file(text: &str) -> CodeFile {
        CodeFile {
            hash: ordo_plan::artifact::code_hash(text.as_bytes()),
            text: text.to_string(),
        }
    }

    #[test]
    fn the_doors_code_binds_as_the_local_apply_does() {
        let code: CodeFiles = [("fn/hello.js".to_string(), file("export default {};"))].into();
        let parsed = parse_code(Some(&code_text(&code))).expect("round trips");
        assert_eq!(parsed, code);
        let mut program = Program::compile(WITH_FN).expect("compiles");
        let before = (program.source_id.clone(), program.build_id.clone());
        let store = bind_code(&mut program, &parsed).expect("binds");
        assert_eq!(store.len(), 1);
        // The code hash is in the compiled program, which naming compares,
        // and in both fingerprints.
        assert_ne!(
            program.source_id, before.0,
            "the code hash is in the source fingerprint"
        );
        assert_ne!(program.build_id, before.1, "the code hash is in the build");
    }

    /// Owner ruling 2026-12-05: a busy database is `server_busy` with
    /// `Retry-After`, never a 500, and the apply says nothing was applied.
    #[test]
    fn a_busy_store_answers_server_busy_with_retry_after() {
        use axum::response::IntoResponse;
        let refused = ApplyRefused::from(ordo_exec::PoolError::Saturated);
        let exec = ExecError::new(refused.code(), refused.to_string());
        assert_eq!(exec.code, ErrorCode::ServerBusy);
        let response = ordo_api::ApiError::new(exec.code, exec.message).into_response();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(response
            .headers()
            .get(axum::http::header::RETRY_AFTER)
            .is_some());
    }

    #[test]
    fn missing_or_altered_code_is_refused_by_name() {
        let mut program = Program::compile(WITH_FN).expect("compiles");
        let missing = bind_code(&mut program, &CodeFiles::new()).unwrap_err();
        assert_eq!(missing.class(), "function_code_refused");
        assert!(missing.to_string().contains("fn/hello.js"), "{missing}");

        let mut altered = file("export default {};");
        altered.text.push(' ');
        let code: CodeFiles = [("fn/hello.js".to_string(), altered)].into();
        let refused = bind_code(&mut program, &code).unwrap_err();
        assert_eq!(refused.code(), ErrorCode::ApplyRefused);
        assert!(refused.to_string().contains("apply again"), "{refused}");

        let shape = parse_code(Some("[1]")).unwrap_err();
        assert_eq!(shape.class(), "function_code_refused");
    }

    #[test]
    fn a_report_round_trips_through_the_wire_shape() {
        for report in [
            Report {
                version: "v_1".into(),
                ordinal: Some(4),
                provenance: versions::Provenance {
                    label: Some("launch".into()),
                    git_commit: Some("0123456789abcdef-dirty".into()),
                },
                notes: vec!["a note".into()],
                schema: SchemaOutcome::Created {
                    tables: 3,
                    migration: 7,
                    event: "event recorded on the deployment stream".into(),
                },
                stored: Stored::Written,
                activation: Activation::Switched {
                    from: None,
                    to: "v_1".into(),
                },
                tenants: TenantsReport {
                    advanced: 2,
                    current: 1,
                    held: vec![(
                        "h:5432/t_x".into(),
                        "not_class_a: it adds a required field".into(),
                    )],
                },
                landed_prev: vec!["notes.heading prev(title)".into()],
            },
            Report {
                version: "v_2".into(),
                ordinal: None,
                provenance: Default::default(),
                notes: vec![],
                schema: SchemaOutcome::Matches { pending: 2 },
                stored: Stored::AlreadyPresent,
                activation: Activation::AlreadyActive {
                    version: "v_2".into(),
                },
                tenants: TenantsReport::default(),
                landed_prev: vec![],
            },
            Report {
                version: "v_3".into(),
                ordinal: None,
                provenance: Default::default(),
                notes: vec![],
                schema: SchemaOutcome::Behind {
                    changes: vec![("A2".into(), "new field `x`".into())],
                },
                stored: Stored::Written,
                activation: Activation::Staged,
                tenants: TenantsReport::default(),
                landed_prev: vec![],
            },
        ] {
            let back = Report::from_json(&report.to_json()).expect("round trip");
            assert_eq!(back, report);
        }
    }

    #[test]
    fn an_unknown_state_is_refused_rather_than_defaulted() {
        let v = json!({
            "version": "v", "notes": [],
            "schema": { "state": "from-a-newer-server" },
            "stored": "written",
            "activation": { "state": "staged" },
        });
        assert!(Report::from_json(&v).is_err());
    }

    #[test]
    fn a_lock_timeout_is_told_apart_from_a_real_failure() {
        use ordo_exec::PoolError;
        assert!(
            PoolError::LockTimeout("canceling statement due to lock timeout".into())
                .is_lock_timeout()
        );
        // The words alone are not the class.
        assert!(!PoolError::db("canceling statement due to lock timeout").is_lock_timeout());
        assert!(!PoolError::db("connection refused").is_lock_timeout());
    }
}
