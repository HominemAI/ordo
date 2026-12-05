//! Applying a program's schema to a deployment's database: the plan, the
//! probes, the class-A apply, and the first create.
//! `plan-schema-evolution.md` increments 1 and 2.
//!
//! # This belongs to the service
//!
//! Owner-ruled 2026-09-20: *"the apply belongs to the service as opposed to
//! a run from the client to the database."* So this module takes a
//! [`Pool`] and a compiled [`Program`] and returns structured outcomes; it
//! reads no environment, prints nothing, prompts for nothing, and shells
//! out to nothing. `ordo apply` and `ordo evolve` (through the door) are callers
//! that parse arguments, render what comes back and set an exit code, and
//! they exist to confirm the logic and to test it. A hosted control plane
//! (checklist 18l) calls the same functions from behind an owner-gated
//! platform op, and adds the door: who may apply, from where, with which
//! actor attested rather than asserted.
//!
//! # What it does, in order
//!
//! 1. [`plan`]: compile nothing (the caller did), read the serving
//!    artifact and the live shape, classify every difference
//!    (`ordo_schema::diff`) and probe every class-C and class-B change
//!    (`ordo_exec::migrate`). Read-only.
//! 2. [`schema_state`]: is the target empty, a match, behind, or a
//!    registry over no tables?
//! 3. [`create_schema`]: a first apply against an empty target runs the
//!    whole DDL through the one path the platform already had for a fresh
//!    database, `ordo_exec::spacedb::apply_schema`, which
//!    `provision::prepare_target` runs for a space's own database.
//! 4. [`triage`]: for a deployed schema, decide per change the statements
//!    to send or the reason not to. Class A applies; a foreign key, an
//!    enum pin or a check onto a table that exists is added `NOT VALID`
//!    and validated as its own step; a unique applies when it constrains
//!    no existing data; everything else is refused by name with the
//!    increment that owns it.
//! 5. [`execute`]: tables and alters in one transaction, then each
//!    `VALIDATE CONSTRAINT` on its own, then each
//!    `CREATE INDEX CONCURRENTLY` on its own, read back for validity.
//! 6. [`record`]: a `$migrations` row and a deployment-scoped
//!    `SchemaMigration` security event, whether the apply landed or not.
//!
//! [`apply`] composes 1 through 6 into one call and one structured answer.
//!
//! # Constraints onto a table that exists (§3.7)
//!
//! `ALTER TABLE … ADD CONSTRAINT` takes an `ACCESS EXCLUSIVE` lock and, in
//! its plain form, scans every row under it. Added `NOT VALID` it takes the
//! lock for a moment and scans nothing; new writes are checked from then
//! on. `VALIDATE CONSTRAINT` then scans the existing rows under a `SHARE
//! UPDATE EXCLUSIVE` lock, which lets reads and writes continue. So a
//! foreign key, an enum pin or a check onto a table that exists is two
//! steps: the `NOT VALID` add inside the transaction with the other
//! alters, and the validate after it commits, on its own. A brand-new
//! table keeps its constraints inline: there is nothing to scan and nobody
//! to lock out.
//!
//! The plan's probe has already checked the rows, so validation fails only
//! when a row that breaks the constraint was written between the probe and
//! the add. Then the apply fails naming the constraint and the table, and
//! **drops the constraint again** ([`ExecFailure::Validate`]). The table
//! holds what the transaction committed and nothing of the constraint,
//! which is what the plan's reverse (drop what was added) leaves too, and
//! the next apply plans the constraint afresh: its probe names the rows.
//! Leaving a `NOT VALID` constraint in place was the alternative, and it
//! was refused because the live shape would read it as present and no
//! later apply would validate it.
//!
//! # The one rule beyond class A, recorded so it is a decision
//!
//! Increment 2 is *"class A only, refusing everything else by name"*. One
//! extension was taken and recorded in `corpus-rulings.md`: a class-C
//! constraint is applied when the table is empty, or when every column it
//! names arrives in this same apply and its probe is clean by
//! construction. Those constraints are the column's own declaration; a
//! fresh `CREATE TABLE` would have carried them, and a column that arrived
//! without its foreign key would be a column the artifact asserts and the
//! gate refuses. With the `NOT VALID` path built, that rule now decides
//! only uniques, which have no `NOT VALID` form: a unique over existing
//! rows is refused with its statement carried, until §3.7's index built
//! `CONCURRENTLY` and attached with `USING INDEX` is built.

use ordo_exec::SecurityLogTx;
use std::collections::{BTreeMap, BTreeSet};

use std::time::Duration;

use ordo_exec::migrate;
use ordo_exec::{Pool, PoolError};
use ordo_schema::diff::{Change, Class, PlacesChoice};
use ordo_schema::{LiveShape, Schema};

pub use crate::name_refusal::NameRefusal;

// The schema of a live deployment is the pool's (`Pool::schema`,
// `ORDO_PG_SCHEMA`, `public` when unset). It was a constant here while
// `live_drift` compared the shadow against the literal `"public"`; the gate
// now asks the same pool, so a plan and the gate read one schema.

/// How many offending values a probe carries. Enough to recognise the shape
/// of the problem; not so many that the refusal scrolls past the verdict.
const SAMPLE: usize = 8;

/// The chunk the throughput measurement scans. The backfill's own unit of
/// work in increment 3, so the number means something there too.
const CHUNK: usize = 5_000;

// ── the program ─────────────────────────────────────────────────────────

/// A compiled program, in the four forms an apply needs.
#[derive(Debug, Clone)]
pub struct Program {
    pub schema: Schema,
    /// The byte-stable artifact document.
    pub doc: serde_json::Value,
    pub ddl: String,
    /// The name this program is stored and served under. Compiled, it is
    /// the declared version, or for a program that declares none the
    /// 16-hex digest of what it compiles to. An apply settles it with
    /// [`name_version`], which may answer a stored name.
    pub version: String,
    /// The `@` version the source declares, if any.
    pub declared: Option<String>,
    /// `ordo_plan::artifact::source_identity`: a fingerprint of what the
    /// developer wrote. A check, not a name.
    pub source_id: String,
    /// `ordo_plan::artifact::build_identity`: what this release built.
    pub build_id: String,
    pub source: String,
}

impl Program {
    /// Compile one program text through the same pipeline the load gate
    /// uses (`ordo_conformance::Fixture::from_source`), so what is planned
    /// against a database is what a node would load.
    pub fn compile(source: &str) -> Result<Program, String> {
        let mut fixture = ordo_conformance::Fixture::from_source(source, "")?;
        let doc = ordo_plan::artifact::program_artifact(&fixture.schema, &fixture.registry)
            .map_err(|e| format!("artifact: {e}"))?;
        let ddl = ordo_schema::ddl_for(&fixture.schema).map_err(|e| format!("ddl: {e}"))?;
        // Each external's schema from its setting, after the artifact is
        // taken: the artifact and its identity carry what the file wrote,
        // the same in every environment. The check and the apply then read
        // the schema this environment names.
        ordo_exec::peer::resolve(&mut fixture.schema, &ordo_exec::schema_from_env())
            .map_err(|e| e.to_string())?;
        Ok(Program::assemble(
            fixture.schema,
            doc,
            ddl,
            source.to_string(),
        ))
    }

    /// A program from its compiled parts, with both identities taken and
    /// the version named by the source identity.
    pub fn assemble(
        schema: Schema,
        doc: serde_json::Value,
        ddl: String,
        source: String,
    ) -> Program {
        let mut p = Program {
            schema,
            doc,
            ddl,
            version: String::new(),
            declared: None,
            source_id: String::new(),
            build_id: String::new(),
            source,
        };
        p.identify();
        p
    }

    fn identify(&mut self) {
        use ordo_plan::artifact as a;
        self.source_id = a::source_identity(
            &self.source,
            ordo_plan::edition::of_source(&self.source),
            &a::code_hashes(&self.doc),
        );
        self.build_id = a::build_identity(&self.doc, &self.ddl, a::ORDO_RELEASE);
        self.declared = a::declared_version(&self.source);
        self.version = match &self.declared {
            Some(d) => d.clone(),
            None => a::program_version(&self.doc, &self.ddl),
        };
    }

    /// Fills in each function's `code_hash` from `hashes` (code path to
    /// hash) and takes the identities again, so a change to a function's
    /// code alone is a new version (`plan-backend-functions.md` §4.3). A
    /// program with no functions is unchanged.
    pub fn bind_code(&mut self, hashes: &BTreeMap<String, String>) -> Result<(), String> {
        if self.schema.functions.is_empty() {
            return Ok(());
        }
        ordo_plan::artifact::bind_function_code(&mut self.doc, hashes)?;
        self.identify();
        Ok(())
    }

    /// The program a stored artifact holds: its source compiled, with each
    /// function's code hash read back from the stored document, under the
    /// name it was stored under. Compiling the source alone loses the
    /// hashes, and with them the identity.
    pub fn from_artifact(a: &crate::versions::Artifact) -> Result<Program, String> {
        let mut program = Program::compile(&a.source)?;
        if !program.schema.functions.is_empty() {
            let stored: serde_json::Value = serde_json::from_str(&a.artifact)
                .map_err(|e| format!("the stored artifact {} is not JSON: {e}", a.version))?;
            program.bind_code(&ordo_plan::artifact::code_hashes(&stored))?;
        }
        program.version = a.version.clone();
        Ok(program)
    }

    /// Whether this release builds `a` to the bytes stored for it. A
    /// release that renders the same source differently has a new build of
    /// the same version (`plan-versions.md` §1.1).
    pub fn builds_as(&self, a: &crate::versions::Artifact) -> bool {
        ordo_plan::artifact::to_bytes(&self.doc) == a.artifact && self.ddl == a.ddl
    }

    /// Whether this and `other` are the same program: the same compiled
    /// document and DDL. Comments and spacing do not reach either.
    fn same_program(&self, other: &Program) -> bool {
        self.doc == other.doc && self.ddl == other.ddl
    }
}

/// What [`name_version`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Naming {
    pub version: String,
    /// An earlier version under this declared version compiles to this
    /// program, so this is a new build of it at most.
    pub existing: bool,
    /// The warning for a new program that declares no `@` version (ask 10).
    pub note: Option<String>,
}

/// **Name a program before an apply stores it** (`plan-versions.md` §1.1,
/// owner, 2026-11-03, asks 6 and 13).
///
/// The declared `@` version names it. Each version already stored under
/// that number, newest first, is compared with this program as compiled
/// programs, so comments and spacing never count:
///
/// - When the stored build came from this Ordo release, its stored bytes
///   are compared directly.
/// - When it came from another release, or predates `$builds`, its stored
///   source is compiled under this release first. Only the developer's
///   changes then count, never Ordo's.
///
/// A match is that version, under its stored name. No match, with the
/// number unused, is the declared version itself. No match under a used
/// number is refused, naming the next number to use: the source must
/// always name what is applied (owner, 2026-11-03, ask 13).
///
/// A new number lower than the highest already applied is refused too, so
/// numbers rise in the order changes were made (ask 9). Going back to
/// content already stored is a match, never refused.
///
/// A program that declares no `@` version is named as before 2026-11-03,
/// by the 16-hex digest of what it compiles to, with a note saying how to
/// declare one (ask 10).
pub async fn name_version(pool: &Pool, program: &Program) -> Result<Naming, NameRefusal> {
    name_version_with(pool, program, true).await
}

/// [`name_version`] for a version that arrived with a staging clone
/// (`plan-versions.md` §3.4): its number was settled where it was applied,
/// so a number lower than the highest stored here is taken as it is. A
/// used number holding other content is still refused.
pub async fn name_arrival(pool: &Pool, program: &Program) -> Result<Naming, NameRefusal> {
    name_version_with(pool, program, false).await
}

async fn name_version_with(
    pool: &Pool,
    program: &Program,
    rising: bool,
) -> Result<Naming, NameRefusal> {
    let versions = crate::versions::Versions::on(pool);
    let registry_err = |e: crate::versions::VersionRefusal| NameRefusal::Registry(e.to_string());
    let declared = program.declared.as_deref();
    let stored = versions.revisions(declared).await.map_err(registry_err)?;
    for r in &stored {
        let same = if r.release.as_deref() == Some(ordo_plan::artifact::ORDO_RELEASE) {
            program.builds_as(&r.artifact)
        } else {
            Program::from_artifact(&r.artifact)
                .map(|old| old.same_program(program))
                .unwrap_or(false)
        };
        if same {
            return Ok(Naming {
                version: r.artifact.version.clone(),
                existing: true,
                note: None,
            });
        }
    }
    // **A removed version applied again** (`plan-versions.md` §1.6) keeps
    // its name and number: the store brings its tombstone back, and
    // refuses another program under the name as a collision.
    let own_name = declared.unwrap_or(&program.version);
    if ordo_exec::registry::is_removed(pool, own_name)
        .await
        .map_err(|e| NameRefusal::Registry(e.to_string()))?
    {
        return Ok(Naming {
            version: own_name.to_string(),
            existing: false,
            note: Some(format!(
                "`{own_name}` was removed here, and is stored again under its number"
            )),
        });
    }
    let Some(d) = declared else {
        // The digest names one compiled program, so a row stored under it
        // already is this program.
        let existing = versions
            .get(&program.version)
            .await
            .map_err(registry_err)?
            .is_some();
        let note = (!existing).then(|| {
            let name = ordo_syntax::parse_program(&program.source)
                .ok()
                .and_then(|p| p.domain)
                .map(|d| d.name.name)
                .unwrap_or_else(|| "<name>".into());
            format!(
                "this program declares no `@` version, so it is named by its compiled \
                 digest {}. Give it a number a person can read: start the source with \
                 `domain {name} @ 0.1.0`",
                ordo_plan::artifact::short(&program.version)
            )
        });
        return Ok(Naming {
            version: program.version.clone(),
            existing,
            note,
        });
    };
    let taken = !stored.is_empty() || versions.get(d).await.map_err(registry_err)?.is_some();
    let numbers = versions.declared_versions().await.map_err(registry_err)?;
    let next = ordo_plan::artifact::next_version(
        numbers.iter().map(String::as_str).chain(std::iter::once(d)),
    );
    if taken {
        return Err(NameRefusal::Taken {
            version: d.to_string(),
            next,
        });
    }
    // **Numbers rise on main's line alone.** A version stored only for a dev
    // branch and never activated does not count, so a branch at 0.5.x never
    // refuses main's 0.4.0 (`crate::branches`, owner 2026-11-24).
    let mains = if rising {
        crate::branches::main_declared_versions(pool)
            .await
            .map_err(|e| NameRefusal::Registry(e.to_string()))?
    } else {
        Vec::new()
    };
    if let Some(highest) =
        ordo_plan::artifact::highest_above(d, mains.iter().map(String::as_str)).filter(|_| rising)
    {
        return Err(NameRefusal::Behind {
            version: d.to_string(),
            highest,
            next,
        });
    }
    Ok(Naming {
        version: d.to_string(),
        existing: false,
        note: None,
    })
}

/// The artifact the deployment is serving, or `None` when there is no
/// registry or nothing is activated.
///
/// Errors are folded into `None` on purpose: a database with no `$artifacts`
/// table is a database that has never been applied to, which is a state a
/// plan must report on rather than fail at.
pub async fn deployed_artifact(pool: &Pool) -> Option<crate::versions::Artifact> {
    let versions = crate::versions::Versions::on(pool);
    let v = versions.active_version().await.ok()??;
    versions.get(&v).await.ok()?
}

/// The schema of the version the deployment is serving, or `None`.
pub async fn active_schema(pool: &Pool) -> Option<Schema> {
    deployed_artifact(pool).await.as_ref().and_then(recompile)
}

/// **Record what a version left behind on this database** (`$orphans`,
/// `plan-versions.md` §2.7, increment 14).
///
/// `prior` is the version the database held before, `program` the one it
/// holds now. Every field or entity `prior` declared, `program` does not,
/// and the live database still holds is an orphan: kept, never written.
/// Each is recorded once, with its columns, its sealed flag and a drop date.
/// An orphan `program` declares again is removed, because it is written
/// again. Answers the names newly recorded.
///
/// Called wherever a database is brought to a version: the deployment's own
/// apply, each tenant's database brought forward, and each stored step run.
pub async fn record_orphans(
    pool: &Pool,
    prior: &Schema,
    program: &Program,
    from: Option<&str>,
    actor: &str,
) -> Result<Vec<String>, String> {
    let live = migrate::live_shape(pool, pool.schema())
        .await
        .map_err(|e| format!("reading the live schema: {e}"))?;
    let mut left: Vec<ordo_exec::orphans::Left> = Vec::new();
    for c in ordo_schema::diff(&live, Some(prior), &program.schema) {
        match c {
            Change::DropField { entity, field } => {
                let Some(f) = prior.native(&entity).and_then(|e| e.field(&field)) else {
                    continue;
                };
                let table = live.table(&entity);
                let mut columns = vec![f.column()];
                if f.indexed && table.is_some_and(|t| t.columns.contains_key(&f.index_column())) {
                    columns.push(f.index_column());
                }
                left.push(ordo_exec::orphans::Left {
                    entity,
                    field: Some(field),
                    columns,
                    sealed: f.sealed || f.private,
                });
            }
            Change::DropEntity { entity } => {
                let sealed = prior
                    .native(&entity)
                    .is_some_and(|e| e.fields.iter().any(|f| f.sealed || f.private));
                left.push(ordo_exec::orphans::Left {
                    entity,
                    field: None,
                    columns: Vec::new(),
                    sealed,
                });
            }
            _ => {}
        }
    }
    // **A rename that has landed** (`plan-evolution-federation.md` §2): a
    // rename's old column is written while a version declares the `prev`
    // mark (`crate::dual_writes::rename_overlay`). A version that drops the
    // mark stops writing it, so it is an orphan from here, and a reader
    // loses it (Q1) instead of reading it frozen. A move's soak records
    // its own at the close; this is the same column on the apply path.
    for m in &prior.prev {
        let (Some(_), [old]) = (m.field.as_deref(), m.prev.as_slice()) else {
            continue;
        };
        let still = program
            .schema
            .prev
            .iter()
            .any(|n| n.entity == m.entity && n.prev.as_slice() == [old.clone()]);
        let declared = program
            .schema
            .native(&m.entity)
            .is_some_and(|e| e.field(old).is_some() || e.fields.iter().any(|f| f.column() == *old));
        let held = live
            .table(&m.entity)
            .is_some_and(|t| t.columns.contains_key(old.as_str()));
        if still || declared || !held || old.contains('.') {
            continue;
        }
        if left
            .iter()
            .any(|l| l.entity == m.entity && l.field.as_deref() == Some(old.as_str()))
        {
            continue;
        }
        left.push(ordo_exec::orphans::Left {
            entity: m.entity.clone(),
            field: Some(old.clone()),
            columns: vec![old.clone()],
            sealed: false,
        });
    }
    // **An entity rename that has landed**: a version that drops the
    // `(prev: old)` mark stops writing the old table. The rename lands
    // ([`land_entity_rename`]) and the old table is an orphan from here.
    // A move's soak lands its own at the close.
    for m in &prior.prev {
        let (None, [old]) = (m.field.as_deref(), m.prev.as_slice()) else {
            continue;
        };
        let still = program
            .schema
            .prev
            .iter()
            .any(|n| n.entity == m.entity && n.field.is_none());
        if still
            || program.schema.native(old).is_some()
            || program.schema.native(&m.entity).is_none()
            || live.table(old).is_none()
        {
            continue;
        }
        if land_entity_rename(pool, &program.schema, &m.entity, old).await? {
            left.push(ordo_exec::orphans::Left {
                entity: old.clone(),
                field: None,
                columns: Vec::new(),
                sealed: false,
            });
        }
    }
    let schema = &program.schema;
    ordo_exec::orphans::revive(pool, &|entity: &str, field: &str| {
        schema
            .native(entity)
            .is_some_and(|e| field.is_empty() || e.field(field).is_some())
    })
    .await
    .map_err(|e| format!("$orphans: {e}"))?;
    let names: Vec<String> = left
        .iter()
        .map(|l| match &l.field {
            Some(f) => format!("{}.{f}", l.entity),
            None => l.entity.clone(),
        })
        .collect();
    let written = ordo_exec::orphans::record(
        pool,
        &left,
        from,
        &program.version,
        actor,
        ordo_exec::clock::now_secs(),
    )
    .await
    .map_err(|e| format!("$orphans: {e}"))?;
    Ok(if written == 0 { Vec::new() } else { names })
}

fn recompile(a: &crate::versions::Artifact) -> Option<Schema> {
    ordo_conformance::Fixture::from_source(&a.source, "")
        .ok()
        .map(|f| f.schema)
}

// ── what the developer stated ───────────────────────────────────────────

/// What a developer stated for a change the plan cannot decide alone.
/// Today one kind: what happens to a stored money or decimal field's
/// amounts when its places change (25aa, ruled 2026-10-05).
///
/// Carried by the call (`ordo evolve --places`, `ordo plan --places`), because the
/// stored plan that should hold every choice (`plan-evolution-plans.md`
/// §3.1 and §3.2) is not built. Once applied, each choice is written to
/// `$places` with the change, and a tenant's database brought forward later
/// reads it from the deployment's own database ([`bring_forward_from`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Choices {
    /// `(entity, field)` to the stated choice.
    pub places: BTreeMap<(String, String), PlacesChoice>,
    /// `(entity, field)` to the backfill that fills it (`plan-versions.md`
    /// increment 10b): a new required field with no default (B2), or an
    /// optional field made required (B5). Only a stored plan carries these
    /// (`crate::evolve`); the apply path never states one, so there B2 and
    /// B5 stay refused as before.
    pub fills: BTreeMap<(String, String), Fill>,
    /// A declared rename (`prev`, §5 B4) is copied by the backfill worker,
    /// in chunks, rather than by one `UPDATE` in the step (increment 11a).
    /// Set by a stored plan (`crate::evolve`), whose step can run with live
    /// writes beside it: the new column lands open to nulls, the worker
    /// fills it, and its `NOT NULL` waits for the move's close. Never
    /// stated by a person, so outside the options text.
    pub renames_backfill: bool,
    /// A stored plan renders or runs this step (`crate::evolve`). Only then
    /// is a field that becomes sealed (B7) sealed, through the backfill
    /// worker with a key lease per space (`plan-versions.md` increment 13).
    /// The apply path leaves it `false`, and B7 stays refused there. Not
    /// part of the stored options: every stored plan has it.
    pub stored: bool,
    /// `seal.keep_plaintext` (`plan-versions.md` §2.2, D9): the fields
    /// whose plaintext column a seal keeps, renamed
    /// `<column>$plaintext` and orphaned, instead of dropping it. Off by
    /// default; stated by name with `--keep-plaintext <entity>.<field>`.
    pub keep_plaintext: std::collections::BTreeSet<(String, String)>,
    /// The uniques and checks, by constraint name, a stored step holds to
    /// its close ([`Triaged::held`]), as its receipt says. A run again of
    /// the step, which finds its new columns there and so no backfill,
    /// still holds them. Not part of the stored options.
    pub held: std::collections::BTreeSet<String>,
    /// The blind-index backfills (B8, B10) the database being planned is
    /// in the middle of, `(entity, field)`, read from its `$seals` by a
    /// stored step's run. A run again after the expand no longer sees the
    /// index column arrive, and a `unique` over it still lands at the
    /// backfill's end. Never stated by a person; not in the options.
    pub indexing_live: std::collections::BTreeSet<(String, String)>,
    /// `--reverse <entity>.<old field>=<expression>` (increment 15b): for a
    /// split or a merge (B12), each old field's value from the new
    /// version's fields. With one for every old field, the step is two-way:
    /// the soak keeps the old columns current and a revert loses nothing.
    pub reverses: BTreeMap<(String, String), String>,
    /// `--one-way`: the developer accepts a split or a merge with an old
    /// field that has no reverse (`forward-gaps` ask 18). Its soak cannot
    /// be reverted; the old columns are kept, orphaned, for a revert by
    /// hand.
    pub one_way: bool,
    /// `--correspond <part>.<link>` (entity splits, `forward-gaps` ask 8):
    /// part to the link field naming the whole row each of its rows comes
    /// from. One part row per whole row.
    pub correspond: BTreeMap<String, String>,
    /// The rules that name more than a link (`forward-gaps` ask 7): a pick
    /// (`first`, `latest`, `all`), its field, a condition. In the order
    /// written: a row is in the first rule whose condition it meets. Each
    /// rule's entity and link are in [`Choices::correspond`] too.
    pub rules: Vec<CorrespondRule>,
    /// The stored step's digest, set by its run (`crate::evolve`). An
    /// entity split records it in `$renames`, a system statement outside
    /// the digest, so each grant its mirror copies is logged with the
    /// step's actor (owner, 2026-11-29). Never stated; not in the options.
    pub step: Option<String>,
}

/// **A named correspondence rule** (`forward-gaps` ask 7, owner: *"dev
/// named"*): `<entity>.<link> [first|latest|all] [by <field>] [where
/// <condition>]`. `entity` holds the link; the condition is an Ordo
/// condition over its fields, in the version serving now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorrespondRule {
    pub entity: String,
    pub link: String,
    pub pick: Option<ordo_exec::pick::Pick>,
    pub by: Option<String>,
    pub condition: Option<String>,
}

impl CorrespondRule {
    /// The rule as it is written, and stored.
    pub fn text(&self) -> String {
        let mut s = format!("{}.{}", self.entity, self.link);
        if let Some(p) = self.pick {
            s.push_str(&format!(" {}", p.as_str()));
        }
        if let Some(b) = &self.by {
            s.push_str(&format!(" by {b}"));
        }
        if let Some(c) = &self.condition {
            s.push_str(&format!(" where {c}"));
        }
        s
    }

    /// Read one rule. The words are `first`, `latest`, `all`, `by` and
    /// `where`, in that order; everything after `where` is the condition.
    pub fn parse(rule: &str) -> Result<CorrespondRule, String> {
        let rule = rule.trim();
        let form = "write `<entity>.<link> [first|latest|all] [by <field>] [where <condition>]`";
        let (head, rest) = match rule.split_once(char::is_whitespace) {
            Some((h, r)) => (h, r.trim_start()),
            None => (rule, ""),
        };
        let (entity, link) = head
            .split_once('.')
            .ok_or_else(|| format!("`{rule}`: name the link as `<entity>.<link>`; {form}"))?;
        let word = |w: &str| !w.is_empty() && w.chars().all(|c| c.is_alphanumeric() || c == '_');
        if !word(entity) || !word(link) {
            return Err(format!("`{rule}`: {form}"));
        }
        // `where` as a word of its own: everything after it is the
        // condition.
        let at = rest.match_indices("where").map(|(i, _)| i).find(|&i| {
            (i == 0 || rest[..i].ends_with(char::is_whitespace))
                && rest[i + 5..].starts_with(char::is_whitespace)
        });
        let (before, condition) = match at {
            Some(i) => (rest[..i].trim(), Some(rest[i + 5..].trim().to_string())),
            None => (rest.trim(), None),
        };
        if condition.as_deref() == Some("") {
            return Err(format!("`{rule}`: `where` takes a condition; {form}"));
        }
        let mut words = before.split_whitespace();
        let mut pick = None;
        let mut by = None;
        let mut next = words.next();
        if let Some(w) = next {
            if let Some(p) = ordo_exec::pick::Pick::parse(w) {
                pick = Some(p);
                next = words.next();
            }
        }
        if let Some(w) = next {
            if w != "by" {
                return Err(format!("`{rule}`: `{w}` is not a word of a rule; {form}"));
            }
            let f = words
                .next()
                .filter(|f| word(f))
                .ok_or_else(|| format!("`{rule}`: `by` names a field; {form}"))?;
            by = Some(f.to_string());
            if let Some(w) = words.next() {
                return Err(format!("`{rule}`: `{w}` is not a word of a rule; {form}"));
            }
        }
        Ok(CorrespondRule {
            entity: entity.to_string(),
            link: link.to_string(),
            pick,
            by,
            condition,
        })
    }

    /// A rule that names only its link: the one row per row rule.
    pub fn is_plain(&self) -> bool {
        self.pick.is_none() && self.by.is_none() && self.condition.is_none()
    }
}

/// One backfill as the plan states it (`plan-backfill-dual-writes.md` §2,
/// §5, §6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fill {
    pub mapping: FillMapping,
    /// Summarised by default (ruled 2026-09-08); full images on request.
    pub audit: ordo_commandlog::BackfillAudit,
}

/// What computes the new value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FillMapping {
    /// An Ordo expression over the row's own fields (`title`, `price * 2`).
    Expr(String),
    /// A backend function of the version the step goes to (D16), called
    /// once per chunk, rows in and values out. `secrets` and `hosts` are
    /// what it may use (ruled 2026-11-23, Q14): anything else is refused,
    /// and the plan shows both.
    Function {
        name: String,
        secrets: Vec<String>,
        hosts: Vec<String>,
        /// **The value a row the function fails on takes** (owner ruling
        /// 2026-11-30): an expression over the row's own fields, declared
        /// with `else <expression>`, so it shows in the plan, its digest
        /// and the receipt. `None` lists such a row instead.
        fallback: Option<String>,
    },
    /// A sealed backfill (B7, increment 13): each row's plaintext sealed
    /// under its space's key, at its row. No mapping: the value is the
    /// same, only its custody changes.
    Seal,
    /// A blind-index backfill (B8, increment 13): each row's sealed value
    /// opened under its space's key and its blind index written.
    BlindIndex,
    /// An entity rename's copy (B4 on an entity): every row of the old
    /// table, named here, copied whole into the new one, in chunks.
    Copy(String),
    /// An entity split's copy (B13): one part row per row of the whole,
    /// its link naming that row, its id `<key>_<whole id>`, the moved
    /// columns copied. A part with `acl` of its own starts with a copy of
    /// each access row of its whole row (`access`, owner 2026-11-29).
    Part {
        whole: String,
        link: String,
        key: String,
        access: Option<ordo_exec::overlay::PartAccess>,
    },
    /// A move from another entity, or an entity merge (B14): each row of
    /// `from` gives its moved columns to the row its link names. `key` is
    /// `from`'s id prefix, for a row the new version gives back to it.
    Merge {
        from: String,
        link: String,
        key: String,
        columns: Vec<String>,
        /// `from` is gone in the new version.
        merge: bool,
        /// A move through a link that is not unique: its rule, as
        /// [`ordo_exec::pick::PickMove`] JSON. `None` pairs rows one to one.
        pick: Option<String>,
    },
}

impl FillMapping {
    /// The mapping as the plan stores it and the audit record names it.
    pub fn text(&self) -> String {
        match self {
            FillMapping::Expr(e) => e.clone(),
            FillMapping::Function {
                name,
                secrets,
                hosts,
                fallback,
            } => {
                let mut s = format!("fn {name}");
                if !secrets.is_empty() {
                    s.push_str(&format!(" secrets {}", secrets.join(",")));
                }
                if !hosts.is_empty() {
                    s.push_str(&format!(" hosts {}", hosts.join(",")));
                }
                if let Some(f) = fallback {
                    s.push_str(&format!(" else {f}"));
                }
                s
            }
            FillMapping::Seal => "seal".into(),
            FillMapping::BlindIndex => "blind index".into(),
            FillMapping::Copy(from) => format!("every row of {from}"),
            FillMapping::Part { whole, link, .. } => {
                format!("one row per row of {whole}, by {link}")
            }
            FillMapping::Merge {
                from,
                link,
                pick: None,
                ..
            } => {
                format!("each row of {from}, into the row its {link} names")
            }
            FillMapping::Merge {
                from,
                pick: Some(_),
                ..
            } => match self.pick() {
                Some(p) => format!(
                    "the values of {from}, by the rule over {}.{} ({})",
                    p.many,
                    p.link,
                    p.rules
                        .iter()
                        .map(|r| r.pick.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                None => format!("the values of {from}, by a rule"),
            },
        }
    }

    /// A move through a link that is not unique: its rule.
    pub fn pick(&self) -> Option<ordo_exec::pick::PickMove> {
        match self {
            FillMapping::Merge { pick: Some(p), .. } => {
                ordo_exec::pick::PickMove::from_json(&serde_json::from_str(p).ok()?)
            }
            _ => None,
        }
    }

    /// Read a mapping back: `fn <name> [secrets a,b] [hosts h,i] [else
    /// <expression>]`, or an expression.
    pub fn parse(text: &str) -> Result<FillMapping, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err(
                "the mapping is empty: write an expression, `title`, or `fn <name>`".into(),
            );
        }
        if text.contains(';') || text.contains('\n') {
            return Err(format!(
                "`{text}`: a mapping holds no `;` and no line break; `;` separates fills"
            ));
        }
        let Some(rest) = text.strip_prefix("fn ") else {
            return Ok(FillMapping::Expr(text.to_string()));
        };
        // `else <expression>`: the value a row the function fails on takes.
        let (rest, fallback) = match rest.split_once(" else ") {
            Some((head, expr)) => {
                let expr = expr.trim();
                if expr.is_empty() {
                    return Err(format!(
                        "`{text}`: `else` names the value a failing row takes: `fn <name> else \
                         <expression>`"
                    ));
                }
                (head, Some(expr.to_string()))
            }
            None => (rest, None),
        };
        let mut words = rest.split_whitespace();
        let name = words
            .next()
            .ok_or("`fn` names a function: `fn <name>`")?
            .to_string();
        let (mut secrets, mut hosts) = (Vec::new(), Vec::new());
        while let Some(w) = words.next() {
            let list = words
                .next()
                .ok_or_else(|| format!("`{w}` needs a comma-separated list after it"))?;
            let items: Vec<String> = list
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            match w {
                "secrets" => secrets = items,
                "hosts" => hosts = items,
                other => {
                    return Err(format!(
                        "`{other}`: after `fn {name}` come only `secrets <a,b>` and `hosts <h,i>`"
                    ))
                }
            }
        }
        Ok(FillMapping::Function {
            name,
            secrets,
            hosts,
            fallback,
        })
    }
}

impl Choices {
    /// Parse `notes.heading=title;notes.words=fn count`, adding to these
    /// choices. `images` names the fills whose audit is full per-row
    /// images, `notes.heading,notes.words`.
    pub fn parse_fills(&mut self, spec: &str, images: &str) -> Result<(), String> {
        for part in spec.split(';').map(str::trim).filter(|p| !p.is_empty()) {
            let (target, mapping) = part
                .split_once('=')
                .ok_or_else(|| format!("`{part}`: write `<entity>.<field>=<expression>`"))?;
            let (entity, field) = target
                .trim()
                .split_once('.')
                .ok_or_else(|| format!("`{target}`: name the field as `<entity>.<field>`"))?;
            self.fills.insert(
                (entity.trim().to_string(), field.trim().to_string()),
                Fill {
                    mapping: FillMapping::parse(mapping)?,
                    audit: ordo_commandlog::BackfillAudit::Summarised,
                },
            );
        }
        for target in images.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let key = target
                .split_once('.')
                .map(|(e, f)| (e.trim().to_string(), f.trim().to_string()))
                .ok_or_else(|| format!("`{target}`: name the field as `<entity>.<field>`"))?;
            let fill = self.fills.get_mut(&key).ok_or_else(|| {
                format!("`{target}` has no fill; images are chosen for a field the step fills")
            })?;
            fill.audit = ordo_commandlog::BackfillAudit::Images;
        }
        Ok(())
    }

    /// Parse `person.fullName=first + " " + last;...` into
    /// [`Choices::reverses`] (increment 15b).
    pub fn parse_reverses(&mut self, spec: &str) -> Result<(), String> {
        for part in spec.split(';').map(str::trim).filter(|p| !p.is_empty()) {
            let (target, mapping) = part
                .split_once('=')
                .ok_or_else(|| format!("`{part}`: write `<entity>.<old field>=<expression>`"))?;
            let (entity, field) = target
                .trim()
                .split_once('.')
                .ok_or_else(|| format!("`{target}`: name the field as `<entity>.<field>`"))?;
            let mapping = mapping.trim();
            if mapping.is_empty() || mapping.contains('\n') {
                return Err(format!(
                    "`{part}`: the reverse is one expression on one line"
                ));
            }
            self.reverses.insert(
                (entity.trim().to_string(), field.trim().to_string()),
                mapping.to_string(),
            );
        }
        Ok(())
    }

    /// Parse `--correspond` into [`Choices::correspond`] and
    /// [`Choices::rules`]. Rules are separated by `;`; a list of plain
    /// rules may also be separated by `,` (`stars.note,address.person`).
    /// A plain rule names a link: one row per row. A rule with a pick, a
    /// field or a condition is a named rule (`forward-gaps` ask 7).
    pub fn parse_correspond(&mut self, spec: &str) -> Result<(), String> {
        let parts: Vec<&str> = if spec.contains(';') || spec.trim().contains(char::is_whitespace) {
            spec.split(';').collect()
        } else {
            spec.split(',').collect()
        };
        for part in parts.into_iter().map(str::trim).filter(|p| !p.is_empty()) {
            self.add_correspond_rule(part)?;
        }
        Ok(())
    }

    /// Add one rule, as a stored plan holds it: the whole line, so a
    /// condition may hold any character.
    pub fn add_correspond_rule(&mut self, part: &str) -> Result<(), String> {
        let rule = CorrespondRule::parse(part)?;
        match self.correspond.get(&rule.entity) {
            Some(l) if *l != rule.link => {
                return Err(format!(
                    "`{part}`: the rules for `{}` name one link, and an earlier rule names `{l}`",
                    rule.entity
                ))
            }
            Some(_) if rule.is_plain() != self.rules_for(&rule.entity).is_empty() => {
                return Err(format!(
                    "`{part}`: `{}` has a plain rule and a named one. Write every rule for it \
                     with its pick (`first`, `latest`, `all`), or one plain rule",
                    rule.entity
                ))
            }
            _ => {}
        }
        self.correspond
            .insert(rule.entity.clone(), rule.link.clone());
        if !rule.is_plain() {
            self.rules.push(rule);
        }
        Ok(())
    }

    /// The named rules for `entity`, in the order written.
    pub fn rules_for(&self, entity: &str) -> Vec<&CorrespondRule> {
        self.rules.iter().filter(|r| r.entity == entity).collect()
    }

    /// Parse `notes.body,notes.title` into [`Choices::keep_plaintext`].
    pub fn parse_keep_plaintext(&mut self, spec: &str) -> Result<(), String> {
        for target in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (e, f) = target
                .split_once('.')
                .ok_or_else(|| format!("`{target}`: name the field as `<entity>.<field>`"))?;
            self.keep_plaintext
                .insert((e.trim().to_string(), f.trim().to_string()));
        }
        Ok(())
    }

    pub fn keeps_plaintext(&self, entity: &str, field: &str) -> bool {
        self.keep_plaintext
            .contains(&(entity.to_string(), field.to_string()))
    }

    pub fn fill_for(&self, entity: &str, field: &str) -> Option<&Fill> {
        self.fills.get(&(entity.to_string(), field.to_string()))
    }

    /// Parse `invoices.total=rescale,fees.rate=keep`.
    pub fn parse_places(spec: &str) -> Result<Choices, String> {
        let mut out = Choices::default();
        for part in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (target, choice) = part.split_once('=').ok_or_else(|| {
                format!("`{part}`: write `<entity>.<field>=rescale` or `<entity>.<field>=keep`")
            })?;
            let (entity, field) = target
                .trim()
                .split_once('.')
                .ok_or_else(|| format!("`{target}`: name the field as `<entity>.<field>`"))?;
            let choice = PlacesChoice::parse(choice)
                .ok_or_else(|| format!("`{choice}`: the choice is `rescale` or `keep`"))?;
            out.places.insert(
                (entity.trim().to_string(), field.trim().to_string()),
                choice,
            );
        }
        Ok(out)
    }

    pub fn places_for(&self, entity: &str, field: &str) -> Option<PlacesChoice> {
        self.places
            .get(&(entity.to_string(), field.to_string()))
            .copied()
    }
}

// ── the plan, as data ───────────────────────────────────────────────────

/// A probe's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// The change has no probe.
    None,
    /// Clean, and what was asked.
    Clean(String),
    /// Non-empty: what was asked, and the offending values.
    Dirty { what: String, lines: Vec<String> },
}

/// One change with its probe and its rulings.
#[derive(Debug, Clone)]
pub struct Assessed {
    pub change: Change,
    /// Refusal classes raised against this change: a ruling
    /// (`unseal_refused`), a deploy-order violation
    /// (`drop_read_by_active_op`), or the probe's own (`probe_not_empty`,
    /// `probe_unavailable — <why>`).
    pub refused: Vec<String>,
    /// §5 D3: the serving artifact's ops that still name what this drops.
    pub readers: Vec<String>,
    pub probe: Option<Result<Probe, String>>,
    /// Class B's freeze-estimate inputs: the entity's extent and the
    /// measured scan rate.
    pub extent: Option<(migrate::Extent, Option<f64>)>,
}

/// Everything the plan learned, before any of it is rendered. A report
/// prints it; the apply consumes it. One walk over the database, never
/// two, so what is applied is exactly what was reported.
#[derive(Debug, Clone)]
pub struct Plan {
    pub program: Program,
    pub deployed: Option<crate::versions::Artifact>,
    /// The serving artifact's source, recompiled. `None` when nothing is
    /// deployed or it no longer compiles.
    pub prior: Option<Schema>,
    pub prior_doc: Option<serde_json::Value>,
    pub live: LiveShape,
    pub assessed: Vec<Assessed>,
    /// Every refusal, `class on entity`, in report order.
    pub refusals: Vec<String>,
    pub destructive: usize,
    /// What the program's external entities found in this database: the
    /// refusals (already in `refusals`), the notes, and what is present and
    /// not Ordo's (slice C, `external-entities`).
    pub external: crate::external_check::ExternalReport,
    /// What the developer stated, which the triage applies.
    pub choices: Choices,
}

impl Plan {
    pub fn changes(&self) -> impl Iterator<Item = &Change> {
        self.assessed.iter().map(|a| &a.change)
    }

    /// How many of the program's entity tables the live schema holds.
    pub fn present(&self) -> usize {
        self.program
            .schema
            .entities
            .iter()
            .filter(|e| self.live.table(&e.name).is_some())
            .count()
    }
}

/// Read the deployment and the live shape, classify and probe. Read-only.
pub async fn plan(pool: &Pool, program: &Program) -> Result<Plan, String> {
    plan_with(pool, program, &Choices::default(), None).await
}

/// [`plan`], with what the developer stated, and with the program the
/// stored amounts were written under when the database cannot say
/// (`written`: a tenant's database has no registry; see
/// [`ordo_schema::diff::diff_with`]).
pub async fn plan_with(
    pool: &Pool,
    program: &Program,
    choices: &Choices,
    written: Option<&Schema>,
) -> Result<Plan, String> {
    plan_with_external(pool, program, choices, written, None).await
}

/// [`plan_with`], given the external report a caller already read from this
/// same database, so one apply reads the catalog once and not twice.
pub async fn plan_with_external(
    pool: &Pool,
    program: &Program,
    choices: &Choices,
    written: Option<&Schema>,
    external: Option<crate::external_check::ExternalReport>,
) -> Result<Plan, String> {
    let deployed = deployed_artifact(pool).await;
    let prior = deployed.as_ref().and_then(recompile);
    let prior_doc: Option<serde_json::Value> = deployed
        .as_ref()
        .and_then(|a| serde_json::from_str(&a.artifact).ok());
    let live = migrate::live_shape(pool, pool.schema())
        .await
        .map_err(|e| format!("reading the live schema: {e}"))?;
    let changes = ordo_schema::diff_with(
        &live,
        prior.as_ref(),
        prior.as_ref().or(written),
        &program.schema,
    );
    let mut assessed = assess_with(pool, &program.schema, &live, changes, choices).await;

    // The external entities against their tables, and the list of what is
    // here and not Ordo's. One read of the catalog; it changes nothing.
    let external = match external {
        Some(e) => e,
        None => crate::external_check::check(pool, &program.schema).await?,
    };
    let mut refusals = external.refusals();
    // The `prev` marks against the version the data was written under
    // (`plan-syntax-additions.md` §5): one the step cannot make refuses it.
    for i in ordo_schema::prev::check(prior.as_ref().or(written), &program.schema).errors {
        refusals.push(format!(
            "{} on `{}` — `{}`: {}. Fix: {}",
            i.class,
            i.mark.entity,
            i.mark.text(),
            i.message,
            i.fix
        ));
    }
    let mut destructive = 0usize;
    for a in &mut assessed {
        // §5 D3, which only a deployed artifact can raise: a drop of
        // something an op in the CURRENTLY ACTIVE artifact reads. The gate
        // would catch this after the fact as drift; catching it here is the
        // point of having a plan at all.
        a.readers = active_readers(prior_doc.as_ref(), &a.change);
        if !a.readers.is_empty() {
            a.refused.push("drop_read_by_active_op".into());
        }
        if a.change.refusal().is_none() && a.change.class() == Class::D {
            destructive += 1;
        }
        for r in &a.refused {
            let class = r.split(" — ").next().unwrap_or(r);
            refusals.push(format!("{class} on `{}`", a.change.entity()));
        }
    }

    Ok(Plan {
        program: program.clone(),
        deployed,
        prior,
        prior_doc,
        live,
        assessed,
        refusals,
        destructive,
        external,
        choices: choices.clone(),
    })
}

/// Classify and probe a change list against a live shape, with no deployed
/// artifact in the picture. What [`plan`] does, minus the registry, for a
/// caller that carries its own prior declaration (`ordo dev`).
pub async fn assess(
    pool: &Pool,
    schema: &Schema,
    live: &LiveShape,
    changes: Vec<Change>,
) -> Vec<Assessed> {
    assess_with(pool, schema, live, changes, &Choices::default()).await
}

/// [`assess`], with what the developer stated.
pub async fn assess_with(
    pool: &Pool,
    schema: &Schema,
    live: &LiveShape,
    changes: Vec<Change>,
    choices: &Choices,
) -> Vec<Assessed> {
    let mut out = Vec::with_capacity(changes.len());
    // Per-entity numbers are read once each: a schema with nine changes to
    // one entity must not count its rows nine times.
    let mut extents: BTreeMap<String, (migrate::Extent, Option<f64>)> = BTreeMap::new();
    // The sealed fields whose indexes a stored step computes (B8, B10): a
    // `unique` they gain is asked over those indexes at the backfill's end.
    let indexing: BTreeSet<(String, String)> = if choices.stored {
        let mut s = choices.indexing_live.clone();
        s.extend(changes.iter().filter_map(|c| indexed_by(schema, live, c)));
        s
    } else {
        BTreeSet::new()
    };
    for c in changes {
        let mut a = Assessed {
            refused: Vec::new(),
            readers: Vec::new(),
            probe: None,
            extent: None,
            change: c,
        };
        if let Some(class) = a.change.refusal() {
            a.refused.push(class.to_string());
            out.push(a);
            continue;
        }
        if a.change.class() == Class::B {
            a.extent = Some(entity_extent(pool, a.change.entity(), &mut extents).await);
        }
        if let Change::ChangePlaces { entity, field, .. } = &a.change {
            let choice = choices.places_for(entity, field);
            match places_check(pool, schema, &a.change, choice).await {
                Err(refusal) => a.refused.push(refusal),
                Ok(probed) => {
                    if matches!(probed, Ok(Probe::Dirty { .. })) {
                        a.refused.push("probe_not_empty".into());
                    }
                    if let Err(e) = &probed {
                        a.refused.push(format!("probe_unavailable — {e}"));
                    }
                    a.probe = Some(probed);
                }
            }
            out.push(a);
            continue;
        }
        // A required field the plan fills (10b): every row gets the mapping's
        // value, so the nulls the probe would count are what the backfill
        // is for. The probe still runs, and its count is reported.
        if let Change::AddRequiredField { entity, field } | Change::RequireField { entity, field } =
            &a.change
        {
            if let Some(fill) = choices.fill_for(entity, field) {
                let probed = probe(pool, schema, live, &a.change).await;
                a.probe = Some(match probed {
                    Ok(Probe::Dirty { what, .. }) => Ok(Probe::Clean(format!(
                        "{what}; the backfill fills them with `{}`",
                        fill.mapping.text()
                    ))),
                    other => other.map_err(|e| e.to_string()),
                });
                if let Some(Err(e)) = &a.probe {
                    a.refused.push(format!("probe_unavailable — {e}"));
                }
                out.push(a);
                continue;
            }
        }
        // A split or a merge in a stored plan (15b): every row the mapping
        // of a required new field does not parse is listed, by row, and the
        // step waits for them (`forward-gaps` ask 18).
        if let (Change::MapFields { entity, from, to }, true) = (&a.change, choices.stored) {
            if let Some(e) = schema.native(entity) {
                if let Ok((_, bfs, _, _)) = map_step(&a.change, e, live, from, to, choices) {
                    let probed = Box::pin(unparsed(pool, schema, &bfs)).await;
                    if matches!(probed, Ok(Probe::Dirty { .. })) {
                        a.refused.push("probe_not_empty".into());
                    }
                    if let Err(e) = &probed {
                        a.refused.push(format!("probe_unavailable — {e}"));
                    }
                    a.probe = Some(probed.map_err(|e| e.to_string()));
                }
            }
            out.push(a);
            continue;
        }
        // A move through a link that is not unique in a stored plan: every
        // row of the many side that meets no rule is listed, by row, and
        // the step waits for them (`forward-gaps` ask 7).
        if let (Change::MoveFields { .. }, true) = (&a.change, choices.stored) {
            // A database that holds no such table (a control database
            // whose tenants have their own) has no rows to list.
            if let Some(p) = move_pick(&a.change, schema, live, choices)
                .filter(|p| live.table(&p.many).is_some())
            {
                let probed = Box::pin(unmatched(pool, &p)).await;
                if matches!(probed, Ok(Probe::Dirty { .. })) {
                    a.refused.push("probe_not_empty".into());
                }
                if let Err(e) = &probed {
                    a.refused.push(format!("probe_unavailable — {e}"));
                }
                a.probe = Some(probed.map_err(|e| e.to_string()));
                out.push(a);
                continue;
            }
        }
        // B8 in a stored plan (increment 13): the worker opens every sealed
        // value under custody, so a destroyed epoch refuses the backfill
        // naming its row, rather than the plan, which holds no keys.
        if let (Change::IndexSealedField { .. }, false) = (&a.change, choices.stored) {
            a.refused.push(
                "index_needs_stored_plan — a blind index is computed for every row by the \
                 backfill worker; store the version with `ordo apply --no-activate`, then run \
                 the step with `ordo evolve --from <version> --to <version> --run`"
                    .into(),
            );
        }
        if let (Change::IndexSealedField { entity, field }, true) = (&a.change, choices.stored) {
            let extent = migrate::extent(pool, entity).await;
            a.probe = Some(match extent {
                Ok(x) => Ok(Probe::Clean(format!(
                    "sealed `{entity}`.`{field}` to index: {} row(s) in {} space(s), one key \
                     lease per space; a value under a destroyed epoch stops the backfill, \
                     naming its row",
                    x.rows, x.spaces
                ))),
                Err(e) => {
                    a.refused.push(format!("probe_unavailable — {e}"));
                    Err(e.to_string())
                }
            });
            out.push(a);
            continue;
        }
        if let Change::AddUnique { entity, field, .. } = &a.change {
            if indexing.contains(&(entity.clone(), field.clone())) {
                a.probe = Some(Ok(Probe::Clean(format!(
                    "duplicates over `{entity}`.`{field}`: found over the blind indexes the \
                     backfill computes, before its end; a space holding two rows with one \
                     value refuses the end, naming them"
                ))));
                out.push(a);
                continue;
            }
        }
        if let Change::Normalize { entity, field, .. } = &a.change {
            let reindexed = schema
                .native(entity)
                .is_some_and(|e| reindexes(e, live, field));
            if reindexed && !choices.stored {
                a.refused.push(
                    "reindex_needs_stored_plan — every row's blind index is computed again \
                     under the new normalization by the backfill worker; store the version \
                     with `ordo apply --no-activate`, then run the step with `ordo evolve \
                     --from <version> --to <version> --run`"
                        .into(),
                );
            }
        }
        let probed = probe(pool, schema, live, &a.change).await;
        match &probed {
            Err(e) => a.refused.push(format!("probe_unavailable — {e}")),
            Ok(Probe::Dirty { .. }) => a.refused.push("probe_not_empty".into()),
            Ok(Probe::Clean(_)) | Ok(Probe::None) => {}
        }
        a.probe = Some(probed.map_err(|e| e.to_string()));
        out.push(a);
    }
    out
}

async fn entity_extent(
    pool: &Pool,
    entity: &str,
    cache: &mut BTreeMap<String, (migrate::Extent, Option<f64>)>,
) -> (migrate::Extent, Option<f64>) {
    if let Some(v) = cache.get(entity) {
        return *v;
    }
    let extent = migrate::extent(pool, entity)
        .await
        .unwrap_or(migrate::Extent { rows: 0, spaces: 0 });
    let rate = migrate::chunk_rate(pool, entity, CHUNK)
        .await
        .ok()
        .flatten();
    cache.insert(entity.to_string(), (extent, rate));
    (extent, rate)
}

/// §5 D3: the ops of the **serving** artifact whose manifest still names
/// what this change drops.
///
/// Read from the deployed artifact document rather than from its recompiled
/// source, because the document's `scope` is the manifest — field-grain,
/// split into `read` and `written`, and the same bytes the grant pinned. A
/// re-derivation could disagree with what is actually deployed, and the
/// whole question here is what is actually deployed.
///
/// Only drops are asked about. An additive change moves an op's contract
/// (that is §5's A-note, counted under GRANTS) but breaks nothing: the
/// column it reads is still there.
pub fn active_readers(prior: Option<&serde_json::Value>, c: &Change) -> Vec<String> {
    let (entity, field) = match c {
        Change::DropField { entity, field } => (entity.as_str(), Some(field.as_str())),
        Change::DropEntity { entity } => (entity.as_str(), None),
        _ => return Vec::new(),
    };
    let Some(prior) = prior else {
        return Vec::new();
    };
    let Some(ops) = prior["ops"].as_array() else {
        return Vec::new();
    };
    let mut out: Vec<String> = ops
        .iter()
        .filter(|o| {
            o["scope"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|s| s["entity"].as_str() == Some(entity))
                .any(|s| match field {
                    // Dropping the entity: naming it at all is enough.
                    None => true,
                    Some(f) => ["read", "written"].iter().any(|half| {
                        s[half]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .any(|v| v.as_str() == Some(f))
                    }),
                })
        })
        .filter_map(|o| o["op"].as_str().map(str::to_string))
        .collect();
    out.sort();
    out.dedup();
    out
}

// ── the probes, per class ───────────────────────────────────────────────

/// The C1/C2 answer for a constraint whose column the live table does not
/// have yet — a `unique` arriving on the same deploy as the field it
/// constrains.
///
/// `duplicates` cannot be asked: `GROUP BY` over a column that does not
/// exist is a SQL error, and reporting that as `probe_unavailable` would
/// tell an operator the database was unreachable when in fact the answer is
/// known and is usually **no**.
///
/// It is known because of the null rule. The new column arrives either
/// nullable — every row null — or `NOT NULL DEFAULT <lit>` — every row the
/// same literal; and DL's `null == null` is TRUE, so `ddl_for` emits
/// `NULLS NOT DISTINCT` and both cases collide identically. So a space
/// holding two or more rows violates the constraint the instant it lands,
/// and no probe of the existing data can say otherwise. This is the C1 note
/// stated at its sharpest: the change every other SQL system would accept
/// on a nullable column is the one Ordo cannot.
async fn absent_column_unique(
    pool: &Pool,
    entity: &str,
    what: String,
) -> Result<Probe, ordo_exec::PoolError> {
    let extent = migrate::extent(pool, entity).await?;
    if extent.rows < 2 {
        return Ok(Probe::Clean(format!(
            "{what}: the column arrives with this deploy and `{entity}` holds \
             {} row(s), so nothing can collide",
            extent.rows
        )));
    }
    Ok(Probe::Dirty {
        what: format!("{what}: the column arrives with this deploy"),
        lines: vec![
            format!(
                "`{entity}` holds {} row(s) across {} space(s), and every one of them",
                extent.rows, extent.spaces
            ),
            "gets the SAME value — null for an optional field, the literal for a".into(),
            "defaulted one. DL's `null == null` is TRUE, so the generated DDL is".into(),
            "`UNIQUE NULLS NOT DISTINCT` and at most ONE such row per space is".into(),
            "admissible. Author this as two deploys: add the field, backfill".into(),
            "distinct values, then add the `unique`.".into(),
        ],
    })
}

/// Ask the database the one question the change's class needs answered.
pub async fn probe(
    pool: &Pool,
    schema: &Schema,
    live: &LiveShape,
    c: &Change,
) -> Result<Probe, ordo_exec::PoolError> {
    // Every probe below reads a column. One that the live table does not
    // have yet is not an error and not a clean answer — it is its own
    // question, and asking the database the first one would only produce a
    // syntax error dressed as an outage.
    let live_has = |entity: &str, cols: &[String]| {
        live.table(entity)
            .is_some_and(|t| cols.iter().all(|c| t.columns.contains_key(c)))
    };
    match c {
        // C1/C2 — duplicates, and the null rule that comes with them.
        Change::AddUnique { entity, column, .. } => {
            let what = format!("duplicates over `{entity}`.`{column}`");
            if !live_has(entity, std::slice::from_ref(column)) {
                return absent_column_unique(pool, entity, what).await;
            }
            let found =
                migrate::duplicates(pool, entity, std::slice::from_ref(column), SAMPLE).await?;
            Ok(dup_report(what, found))
        }
        Change::AddCompositeUnique { entity, key, .. } => {
            let cols = resolve_columns(schema, entity, key);
            let what = format!("duplicates over `{entity}` ({})", key.join(", "));
            if !live_has(entity, &cols) {
                return absent_column_unique(pool, entity, what).await;
            }
            let found = migrate::duplicates(pool, entity, &cols, SAMPLE).await?;
            Ok(dup_report(what, found))
        }
        // C3 — values outside the set.
        Change::AddEnum {
            entity,
            field,
            values,
            ..
        } => {
            let what = format!("values outside the set on `{entity}`.`{field}`");
            if !live_has(entity, std::slice::from_ref(field)) {
                return Ok(Probe::Clean(format!(
                    "{what}: the column arrives with this deploy, so it holds only its \
                     declared default"
                )));
            }
            let found = migrate::out_of_enum(pool, entity, field, values, SAMPLE).await?;
            if found.is_empty() {
                return Ok(Probe::Clean(what));
            }
            Ok(Probe::Dirty {
                what: format!("{what}: {} distinct offending value(s)", found.len()),
                lines: found
                    .iter()
                    .map(|o| {
                        format!(
                            "space `{}`  value {}  {} row(s)",
                            o.space,
                            o.value.as_deref().unwrap_or("NULL"),
                            o.rows
                        )
                    })
                    .collect(),
            })
        }
        // C5 — refs with no target.
        Change::AddForeignKey {
            entity,
            field,
            target,
            ..
        } => {
            let what = format!("dangling refs on `{entity}`.`{field}` → `{target}`");
            if !live_has(entity, std::slice::from_ref(field)) {
                return Ok(Probe::Clean(format!(
                    "{what}: the ref column arrives with this deploy, so it names nothing yet"
                )));
            }
            let found = migrate::dangling_refs(pool, entity, field, target).await?;
            if found.is_empty() {
                return Ok(Probe::Clean(what));
            }
            Ok(Probe::Dirty {
                what,
                lines: found
                    .iter()
                    .map(|d| {
                        format!(
                            "space `{}`  {} row(s) name a target that does not exist in \
                             that space",
                            d.space, d.rows
                        )
                    })
                    .collect(),
            })
        }
        // C9 — rows the invariant would refuse. An empty table has none
        // and is not asked; a check over a column that arrives with this
        // deploy would fail on every existing row (a null ordering
        // predicate is FALSE under the language's table), and the count
        // says so in numbers rather than by construction.
        Change::AddCheck {
            entity,
            source,
            sql,
            ..
        } => {
            let what = format!("rows violating `check {source}` on `{entity}`");
            if migrate::extent(pool, entity).await?.rows == 0 {
                return Ok(Probe::Clean(format!(
                    "{what}: `{entity}` is empty, so no row can violate it"
                )));
            }
            let found = migrate::check_violations(pool, entity, sql).await?;
            if found.is_empty() {
                return Ok(Probe::Clean(what));
            }
            let total: i64 = found.iter().map(|n| n.rows).sum();
            Ok(Probe::Dirty {
                what: format!("{what}: {total} row(s) in {} space(s)", found.len()),
                lines: found
                    .iter()
                    .take(SAMPLE)
                    .map(|n| format!("space `{}`  {} row(s)", n.space, n.rows))
                    .collect(),
            })
        }
        // B2/B5 — a required column over rows that may hold null.
        Change::RequireField { entity, field } | Change::AddRequiredField { entity, field } => {
            let what = format!("nulls in `{entity}`.`{field}`");
            // B2 with the column absent: there is no value to count, and no
            // value to write either. Every existing row needs one and the
            // program supplies none, so the answer is the row count.
            if !live_has(entity, std::slice::from_ref(field)) {
                let extent = migrate::extent(pool, entity).await?;
                if extent.rows == 0 {
                    return Ok(Probe::Clean(format!(
                        "{what}: `{entity}` is empty, so a required field with no default \
                         needs no mapping"
                    )));
                }
                return Ok(Probe::Dirty {
                    what: format!(
                        "{what}: {} existing row(s) in {} space(s) need a value this \
                         program does not declare",
                        extent.rows, extent.spaces
                    ),
                    lines: vec![
                        "§5 B2 — a required field with no default requires a declared".into(),
                        "mapping, and mappings are a v1 gap, so this refuses.".into(),
                    ],
                });
            }
            let found = migrate::nulls(pool, entity, field).await?;
            if found.is_empty() {
                return Ok(Probe::Clean(what));
            }
            let total: i64 = found.iter().map(|n| n.rows).sum();
            Ok(Probe::Dirty {
                what: format!(
                    "{what}: {total} row(s) in {} space(s) hold null and no mapping is \
                     declared (§5 B2/B5 — a mapping is a v1 gap, so this refuses)",
                    found.len()
                ),
                lines: found
                    .iter()
                    .take(SAMPLE)
                    .map(|n| format!("space `{}`  {} row(s)", n.space, n.rows))
                    .collect(),
            })
        }
        // B10 — a normalization change over a column that carries a unique.
        Change::Normalize {
            entity,
            field,
            to: Some(norm),
            ..
        } => {
            let declared = schema.native(entity).and_then(|e| e.field(field));
            let unique = declared.is_some_and(|f| f.unique);
            let what = format!("collisions under `normalize({norm})` on `{entity}`.`{field}`");
            // A sealed value is ciphertext, which SQL cannot fold. Its
            // collisions are equal blind indexes, found by the backfill
            // that computes them, at its end (B10).
            if declared.is_some_and(|f| f.sealed) {
                return Ok(Probe::Clean(format!(
                    "{what}: the values are sealed, so collisions are found over the blind \
                     indexes the backfill computes, before its end"
                )));
            }
            if !unique {
                return Ok(Probe::Clean(format!(
                    "{what}: the column carries no unique, so a merge loses no row"
                )));
            }
            let mapping = match norm.as_str() {
                "lower" => "lower({})",
                // The only other mapping the schema can carry today is
                // none. An unknown one is a refusal rather than a guess:
                // probing with the wrong expression answers a different
                // question and looks like an answer to this one.
                _ => {
                    return Ok(Probe::Dirty {
                        what: format!("`{norm}` is not a normalization this probe can express"),
                        lines: vec![
                            "the probe must apply the SAME mapping the backfill will".into()
                        ],
                    })
                }
            };
            let found = migrate::collisions(pool, entity, field, mapping, SAMPLE).await?;
            Ok(dup_report(what, found))
        }
        // B7/B8 — a sealed transform. The epochs must be checked before a
        // plan is offered, and a plan holds no key custody.
        // B7 from plaintext: nothing sealed yet, so no epoch to check. A
        // stored plan seals every row through the worker (increment 13).
        Change::SealField { entity, field } if live_has(entity, std::slice::from_ref(field)) => {
            let extent = migrate::extent(pool, entity).await?;
            Ok(Probe::Clean(format!(
                "`{entity}`.`{field}` to seal: {} row(s) in {} space(s), one key lease per \
                 space; the plaintext column is dropped once the seal verifies",
                extent.rows, extent.spaces
            )))
        }
        Change::SealField { entity, field } | Change::IndexSealedField { entity, field } => {
            let epochs = migrate::sealed_epochs(pool, entity, field).await.ok();
            let mut lines = vec![
                "every row in every space must be opened, transformed and RE-SEALED under"
                    .to_string(),
                "the current epoch, one key lease per space, inside one freeze window (§7.3)"
                    .to_string(),
            ];
            if let Some(e) = &epochs {
                for x in e.iter().take(SAMPLE) {
                    lines.push(format!(
                        "space `{}`  epoch {}  {} row(s)",
                        x.space, x.epoch, x.rows
                    ));
                }
            }
            lines.push(
                "a row under a DESTROYED epoch cannot be transformed, and writing null in"
                    .to_string(),
            );
            lines.push(
                "its place would be the platform deciding to lose data — so epoch liveness"
                    .to_string(),
            );
            lines.push(
                "must be checked against custody, which a read-only plan does not hold".to_string(),
            );
            Ok(Probe::Dirty {
                what: "sealed_epochs_unverified".into(),
                lines,
            })
        }
        // B3 between `text` and `json` (28b): every stored text must be a
        // JSON document before the column can become `jsonb`.
        Change::ChangeType {
            entity,
            field,
            live,
            declared,
        } if json_conversion(live, declared) == Some(JsonConversion::TextToJson) => {
            let what = format!("`{entity}`.`{field}` values that are not JSON");
            let Some(f) = schema.native(entity).and_then(|e| e.field(field)) else {
                return Ok(Probe::None);
            };
            let t = ordo_schema::ddl::q(entity);
            let col = ordo_schema::ddl::q(&f.column());
            let rows = pool
                .rows(&format!(
                    "SELECT id FROM {t} WHERE {col} IS NOT NULL \
                     AND NOT pg_input_is_valid({col}, 'jsonb') ORDER BY id"
                ))
                .await?;
            if rows.is_empty() {
                return Ok(Probe::Clean(format!(
                    "{what}: none, so every stored value parses as a document"
                )));
            }
            let mut lines: Vec<String> = rows
                .iter()
                .take(SAMPLE)
                .map(|r| format!("row `{}`", r[0].clone().unwrap_or_default()))
                .collect();
            lines.push("rewrite these as JSON first, or keep the field `text`".into());
            Ok(Probe::Dirty {
                what: format!("{what}: {} row(s)", rows.len()),
                lines,
            })
        }
        Change::ChangeType { live, declared, .. }
            if json_conversion(live, declared) == Some(JsonConversion::JsonToText) =>
        {
            Ok(Probe::Clean(
                "a document becomes its JSON text, which every document has".into(),
            ))
        }
        _ => Ok(Probe::None),
    }
}

// ── a change between `text` and `json` (28b) ─────────────────────────────

/// Which way a B3 type change crosses between `text` and `json`, if it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsonConversion {
    TextToJson,
    JsonToText,
}

/// The two B3 type changes this increment applies in place (28b). Every
/// other type change stays `not_class_a`.
///
/// Both are conversions Postgres does exactly: `jsonb::text` prints a
/// document, and `text::jsonb` parses one, which the probe has proved
/// every stored value is. A sealed field never reaches here: its column is
/// `bytea` either way, so the diff sees no change (see the plan's open
/// question on sealed conversions).
fn json_conversion(live: &str, declared: &str) -> Option<JsonConversion> {
    let base = |t: &str| t.split('(').next().unwrap_or(t).trim().to_string();
    match (base(live).as_str(), base(declared).as_str()) {
        ("text", "jsonb") => Some(JsonConversion::TextToJson),
        ("jsonb", "text") => Some(JsonConversion::JsonToText),
        _ => None,
    }
}

/// The statements that convert one column between `text` and `jsonb`.
///
/// Under an exclusive lock, so no write lands between the guard and the
/// conversion. The guard re-asks the probe's question over rows written
/// since the plan, and refuses rather than lets the cast fail half-way.
/// `rev` moves on every row, as a rescale does, so a client that caches
/// by `rev` refetches the value in its new shape.
fn json_conversion_steps(
    e: &ordo_schema::Entity,
    field: &str,
    way: JsonConversion,
) -> Result<Vec<String>, String> {
    let f = e
        .field(field)
        .ok_or_else(|| format!("`{}.{field}` is not declared", e.name))?;
    let t = ordo_schema::ddl::q(&e.name);
    let col = ordo_schema::ddl::q(&f.column());
    let mut out = vec![format!("LOCK TABLE {t} IN EXCLUSIVE MODE;\n")];
    match way {
        JsonConversion::TextToJson => {
            let why = format!(
                "json_conversion_not_json: a row of {}.{field} written since the plan is not \
                 a JSON document",
                e.name
            );
            out.push(format!(
                "DO $ordo$ BEGIN IF EXISTS (SELECT 1 FROM {t} WHERE {col} IS NOT NULL AND NOT \
                 pg_input_is_valid({col}, 'jsonb')) THEN RAISE EXCEPTION {}; END IF; END \
                 $ordo$;\n",
                ordo_exec::sql_lit(&why)
            ));
            out.push(format!(
                "ALTER TABLE {t} ALTER COLUMN {col} TYPE jsonb USING {col}::jsonb;\n"
            ));
        }
        JsonConversion::JsonToText => {
            out.push(format!(
                "ALTER TABLE {t} ALTER COLUMN {col} TYPE text USING {col}::text;\n"
            ));
        }
    }
    out.push(format!("UPDATE {t} SET \"rev\" = \"rev\" + 1;\n"));
    Ok(out)
}

// ── a change of places (25aa) ───────────────────────────────────────────

/// `10^n` for the places between two declarations, or `None` past what a
/// `bigint` can multiply by.
fn power_of_ten(from: u8, to: u8) -> Option<i64> {
    10i64.checked_pow(u32::from(from.abs_diff(to)))
}

/// `units` minor units at `places`, written as an amount: `2999` at 2 is
/// `29.99`.
fn amount(units: i64, places: u8) -> String {
    if places == 0 {
        return units.to_string();
    }
    let s = format!("{:0>width$}", units, width = usize::from(places) + 1);
    let (whole, frac) = s.split_at(s.len() - usize::from(places));
    format!("{whole}.{frac}")
}

/// The refusal for a change of places that says nothing about the stored
/// amounts: the entity, the field, the old and new places, and the two
/// choices, each with what it does to one amount.
pub fn places_unstated(c: &Change) -> String {
    let Change::ChangePlaces {
        entity,
        field,
        money,
        from,
        to,
    } = c
    else {
        return String::new();
    };
    let target = format!("{entity}.{field}");
    if *money {
        let factor = power_of_ten(*from, *to).unwrap_or(i64::MAX);
        let (verb, dir) = if to > from {
            ("multiplies", "smaller")
        } else {
            ("divides", "larger")
        };
        let example: i64 = 2999 * power_of_ten(0, *from).unwrap_or(1);
        let rescaled = if to > from {
            example.saturating_mul(factor)
        } else {
            example / factor
        };
        format!(
            "places_choice_required — `{target}` goes from money({from}) to money({to}). Its \
             stored amounts are whole numbers of minor units, so the change must say what \
             happens to them. `--places {target}=rescale` {verb} every stored amount by \
             {factor} so each keeps its value ({} stays {}, stored as {rescaled}). \
             `--places {target}=keep` leaves the stored numbers as written, so each reads \
             {factor} times {dir} ({} would read {}).",
            amount(example, *from),
            amount(rescaled, *to),
            amount(example, *from),
            amount(example, *to),
        )
    } else {
        format!(
            "places_choice_required — `{target}` goes from decimal({from}) to decimal({to}). \
             State `--places {target}=rescale` or `--places {target}=keep`. A decimal column \
             holds each value itself, so both keep 29.99 as 29.99 and alter the column to \
             {to} places. Fewer places are refused while any stored value has more."
        )
    }
}

/// Decide a change of places against its stated choice and the rows it
/// would move. `Err` is a refusal by class; `Ok` is the probe.
async fn places_check(
    pool: &Pool,
    schema: &Schema,
    c: &Change,
    choice: Option<PlacesChoice>,
) -> Result<Result<Probe, String>, String> {
    let Change::ChangePlaces {
        entity,
        field,
        money,
        from,
        to,
    } = c
    else {
        return Ok(Ok(Probe::None));
    };
    let Some(choice) = choice else {
        return Err(places_unstated(c));
    };
    let Some(f) = schema.native(entity).and_then(|e| e.field(field)) else {
        return Err(format!("internal — `{entity}.{field}` is not declared"));
    };
    let Some(factor) = power_of_ten(*from, *to) else {
        return Err(format!(
            "places_too_far — `{entity}.{field}` moves {} places, past what a bigint can scale",
            from.abs_diff(*to)
        ));
    };
    let target = format!("`{entity}`.`{field}`");
    let col = ordo_schema::ddl::q(&f.column());
    let t = ordo_schema::ddl::q(entity);
    if f.sealed && ((*money && choice == PlacesChoice::Rescale) || (!*money && to < from)) {
        return Err(format!(
            "places_sealed — `{entity}.{field}` is sealed, so its stored amounts are \
             ciphertext that SQL cannot {}. That needs the reseal worker, which is not built.{}",
            if *money {
                "rescale"
            } else {
                "check for places"
            },
            if *money {
                format!(" `--places {entity}.{field}=keep` applies with no rewrite.")
            } else {
                String::new()
            }
        ));
    }
    let (what, cond) = match (*money, choice, to > from) {
        (true, PlacesChoice::Keep, _) => {
            return Ok(Ok(Probe::Clean(format!(
                "{target}: keep stated; the stored numbers stay as written and read {factor} \
                 times {}",
                if to > from { "smaller" } else { "larger" }
            ))))
        }
        (true, PlacesChoice::Rescale, true) => (
            format!("amounts on {target} too large to multiply by {factor} in a bigint"),
            format!("abs({col}) > {}", i64::MAX / factor),
        ),
        (true, PlacesChoice::Rescale, false) => (
            format!("amounts on {target} that dividing by {factor} would cut short"),
            format!("{col} % {factor} <> 0"),
        ),
        (false, _, true) => {
            return Ok(Ok(Probe::Clean(format!(
                "{target}: more places keep every stored value"
            ))))
        }
        (false, _, false) => (
            format!("values on {target} with more than {to} places"),
            format!("{col} <> round({col}, {to})"),
        ),
    };
    let rows = pool
        .rows(&format!(
            "SELECT \"id\", {col}::text, count(*) OVER () FROM {t} WHERE {cond} \
             ORDER BY \"id\" LIMIT {SAMPLE}"
        ))
        .await;
    Ok(match rows {
        Err(e) => Err(e.to_string()),
        Ok(rows) if rows.is_empty() => Ok(Probe::Clean(what)),
        Ok(rows) => {
            let g = |r: &Vec<Option<String>>, i: usize| r.get(i).cloned().flatten();
            let total = rows.first().and_then(|r| g(r, 2)).unwrap_or_default();
            let mut lines: Vec<String> = rows
                .iter()
                .map(|r| {
                    format!(
                        "row `{}`  stored {}",
                        g(r, 0).unwrap_or_default(),
                        g(r, 1).unwrap_or_else(|| "NULL".into())
                    )
                })
                .collect();
            lines.push(format!("{total} row(s) in all"));
            Ok(Probe::Dirty { what, lines })
        }
    })
}

/// The statements a stated change of places sends, in the apply's
/// transaction: the rewrite, guarded against rows written since the probe,
/// then the `$places` row that records it. The row and the amounts commit
/// together, so a later plan never proposes the same rescale twice.
fn places_steps(
    c: &Change,
    e: &ordo_schema::Entity,
    choice: PlacesChoice,
    version: &str,
) -> Result<Vec<String>, String> {
    let Change::ChangePlaces {
        field,
        money,
        from,
        to,
        ..
    } = c
    else {
        return Ok(Vec::new());
    };
    let f = e
        .field(field)
        .ok_or_else(|| format!("`{}.{field}` is not declared", e.name))?;
    let factor = power_of_ten(*from, *to)
        .ok_or_else(|| format!("`{}.{field}` moves too many places", e.name))?;
    let t = ordo_schema::ddl::q(&e.name);
    let col = ordo_schema::ddl::q(&f.column());
    let guard = |cond: String, why: String| {
        format!(
            "DO $ordo$ BEGIN IF EXISTS (SELECT 1 FROM {t} WHERE {cond}) THEN RAISE EXCEPTION \
             {}; END IF; END $ordo$;\n",
            ordo_exec::sql_lit(&why)
        )
    };
    let lock = format!("LOCK TABLE {t} IN EXCLUSIVE MODE;\n");
    let mut out = vec![migrate::PLACES_DDL.to_string()];
    // A rescale moves `rev` on every row it rewrites, so a sync pull or a
    // device copy keyed on `rev` refetches the amount in its new places
    // (audit 2026-10-05d, finding 3). It appends no group. A revert past a
    // rescale reads the `$places` row below (its factor and the chain heads
    // it records) to convert the old amount and to expect the moved `rev`
    // (25ad, `ordo_exec::undo`).
    match (*money, choice, to > from) {
        (true, PlacesChoice::Keep, _) => {}
        (true, PlacesChoice::Rescale, true) => {
            out.push(lock);
            out.push(format!(
                "UPDATE {t} SET {col} = {col} * {factor}, \"rev\" = \"rev\" + 1;\n"
            ));
        }
        (true, PlacesChoice::Rescale, false) => {
            out.push(lock);
            out.push(guard(
                format!("{col} % {factor} <> 0"),
                format!(
                    "places_rescale_loses_digits: a row of {}.{field} written since the plan \
                     does not divide by {factor}",
                    e.name
                ),
            ));
            out.push(format!(
                "UPDATE {t} SET {col} = {col} / {factor}, \"rev\" = \"rev\" + 1;\n"
            ));
        }
        // A sealed decimal's ciphertext holds the value as written; more
        // places need no rewrite, and fewer were refused by the plan.
        (false, _, _) if f.sealed => {}
        (false, _, widening) => {
            if !widening {
                out.push(lock);
                out.push(guard(
                    format!("{col} <> round({col}, {to})"),
                    format!(
                        "places_narrowing_loses_digits: a row of {}.{field} written since the \
                         plan has more than {to} places",
                        e.name
                    ),
                ));
            }
            out.push(format!(
                "ALTER TABLE {t} ALTER COLUMN {col} TYPE numeric(1000, {to});\n"
            ));
        }
    }
    out.push(migrate::places_insert(
        &e.name,
        field,
        *from,
        *to,
        *money,
        choice.as_str(),
        version,
        now_ms(),
    ));
    Ok(out)
}

fn dup_report(what: String, found: Vec<migrate::Duplicate>) -> Probe {
    if found.is_empty() {
        return Probe::Clean(what);
    }
    let mut lines: Vec<String> = found
        .iter()
        .map(|d| {
            format!(
                "space `{}`  value {}  {} row(s)",
                d.space,
                d.value.as_deref().unwrap_or("NULL"),
                d.rows
            )
        })
        .collect();
    // §5's C1 note, in the words it asks for. DL's `null == null` is TRUE,
    // so `ddl_for` emits `UNIQUE NULLS NOT DISTINCT` and a nullable unique
    // column admits at most ONE null row per space. This is the line that
    // stops an operator concluding the tool is broken.
    if found.iter().any(|d| d.value.is_none()) {
        lines.push("DL's `null == null` is TRUE, so the generated DDL is `UNIQUE NULLS NOT".into());
        lines.push(
            "DISTINCT` and at most ONE null row per space is admissible. Every other SQL".into(),
        );
        lines.push("system would accept this table.".into());
    }
    Probe::Dirty { what, lines }
}

/// A composite key names FIELDS; the constraint lands on COLUMNS, and for a
/// sealed field those differ. `ddl_for` refuses a composite key over a
/// sealed field outright, so this only has to be right for the plain case —
/// but it is written from the same rule rather than assuming it.
fn resolve_columns(schema: &Schema, entity: &str, key: &[String]) -> Vec<String> {
    let Some(e) = schema.native(entity) else {
        return key.to_vec();
    };
    key.iter()
        .map(|name| match e.field(name) {
            Some(f) if f.indexed => f.index_column(),
            Some(f) => f.column(),
            None => name.clone(),
        })
        .collect()
}

// ── the target's state ──────────────────────────────────────────────────

/// What the live database holds of a program's schema, against what the
/// registry says is serving.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaState {
    /// None of the program's entity tables exist and nothing is serving:
    /// a first apply creates the schema.
    Empty,
    /// The registry names a serving version and none of its tables exist.
    /// Not an empty target: creating over it would leave a registry that
    /// describes a database that never existed.
    Ghost { serving: String },
    /// The live schema holds everything this program asserts. `pending`
    /// counts the changes that remain and sequence artifact-first (drops),
    /// which the gate tolerates and increment 5 contracts.
    Matches { pending: usize },
    /// The live schema lacks something this program asserts; the gate
    /// would refuse an artifact of it. The blocking changes.
    Behind(Vec<Change>),
}

/// Read the state. Read-only.
pub async fn schema_state(pool: &Pool, schema: &Schema) -> Result<SchemaState, String> {
    let live = migrate::live_shape(pool, pool.schema())
        .await
        .map_err(|e| format!("reading the live schema: {e}"))?;
    let deployed = deployed_artifact(pool).await;
    let present = schema
        .entities
        .iter()
        .filter(|e| live.table(&e.name).is_some())
        .count();
    if present == 0 {
        return Ok(match deployed {
            Some(a) => SchemaState::Ghost { serving: a.version },
            None => SchemaState::Empty,
        });
    }
    let prior = deployed.as_ref().and_then(recompile);
    let changes = ordo_schema::diff(&live, prior.as_ref(), schema);
    let (blocking, pending): (Vec<Change>, Vec<Change>) =
        changes.into_iter().partition(Change::gate_blocking);
    Ok(if blocking.is_empty() {
        SchemaState::Matches {
            pending: pending.len(),
        }
    } else {
        SchemaState::Behind(blocking)
    })
}

/// Why a database does not hold a stored version ([`holds`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotHeld {
    /// Nothing is stored under the name.
    Unknown(String),
    /// The stored program no longer compiles with this build.
    Uncompilable(String),
    /// The registry names a serving version and none of its tables exist.
    Ghost { serving: String },
    /// None of the version's tables exist.
    Empty,
    /// The database lacks something the version declares.
    Behind(Vec<Change>),
    /// The registry or the database could not be read. Asking again may
    /// succeed.
    Unread(String),
}

impl std::fmt::Display for NotHeld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotHeld::Unknown(v) => write!(f, "no version is stored as {v}"),
            NotHeld::Uncompilable(e) => {
                write!(
                    f,
                    "the stored program no longer compiles with this build: {e}"
                )
            }
            NotHeld::Ghost { serving } => write!(
                f,
                "the registry says {serving} is serving and none of its tables exist"
            ),
            NotHeld::Empty => write!(f, "none of its tables exist"),
            NotHeld::Behind(changes) => write!(
                f,
                "it lacks {}",
                changes
                    .iter()
                    .map(|c| c.to_string())
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
            NotHeld::Unread(e) => write!(f, "it could not be read: {e}"),
        }
    }
}

/// **The load gate every activation passes**: `version` is stored in
/// `registry`, compiles with this build, and `pool` holds every table and
/// column it declares, so a node could load it. Read-only.
///
/// One function for every route to "active" (AGENTS.md rule 11): the
/// activation of a stored version and a revoke's move
/// (`crate::apply_op`), and a rollout's end (`crate::rollouts`).
pub async fn holds(pool: &Pool, registry: &Pool, version: &str) -> Result<(), NotHeld> {
    let stored = crate::versions::Versions::on(registry)
        .get(version)
        .await
        .map_err(|e| NotHeld::Unread(e.to_string()))?
        .ok_or_else(|| NotHeld::Unknown(version.to_string()))?;
    let schema = ordo_conformance::Fixture::from_source(&stored.source, "")
        .map_err(|e| NotHeld::Uncompilable(e.to_string()))?
        .schema;
    match schema_state(pool, &schema).await.map_err(NotHeld::Unread)? {
        SchemaState::Matches { .. } => Ok(()),
        SchemaState::Ghost { serving } => Err(NotHeld::Ghost { serving }),
        SchemaState::Empty => Err(NotHeld::Empty),
        SchemaState::Behind(changes) => Err(NotHeld::Behind(changes)),
    }
}

// ── the first apply ─────────────────────────────────────────────────────

/// What a first apply did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Created {
    pub tables: usize,
    /// The `$migrations` row.
    pub migration: i64,
    /// Whether the security event landed, in one line.
    pub event: String,
}

/// Create the whole schema on an empty target: the one DDL path the
/// platform already had for a fresh database
/// (`ordo_exec::spacedb::apply_schema`, which `provision::prepare_target`
/// runs for a space's own database), recorded as a `create` migration.
///
/// The caller has established [`SchemaState::Empty`]; this does not
/// re-check it, because `apply_schema`'s own guard (the presence of
/// `members`) answers a narrower question, and a `false` from it here
/// means the two disagreed, which is reported rather than smoothed over.
pub async fn create_schema(
    pool: &Pool,
    program: &Program,
    actor: &str,
    op: &str,
) -> Result<Created, String> {
    let changes = program
        .schema
        .entities
        .iter()
        .map(|e| format!("A1 — new entity `{}`", e.name))
        .collect::<Vec<_>>()
        .join("\n");
    match ordo_exec::spacedb::apply_schema(pool, &program.ddl).await {
        Ok(true) => {}
        Ok(false) => {
            return Err(
                "`members` already exists, so the schema was not created; the target is \
                 not empty in the way `apply_schema` measures it"
                    .into(),
            )
        }
        Err(e) => {
            let _ = record(
                pool,
                &Record {
                    kind: migrate::kind::CREATE,
                    from: None,
                    to: &program.version,
                    actor,
                    op,
                    changes: &changes,
                    ddl: &program.ddl,
                    phase: migrate::phase::FAILED,
                    note: &e.to_string(),
                },
            )
            .await;
            return Err(format!("creating the schema: {e}"));
        }
    }
    let (migration, event) = record(
        pool,
        &Record {
            kind: migrate::kind::CREATE,
            from: None,
            to: &program.version,
            actor,
            op,
            changes: &changes,
            ddl: &program.ddl,
            phase: migrate::phase::APPLIED,
            note: "",
        },
    )
    .await?;
    Ok(Created {
        tables: program.schema.entities.len(),
        migration,
        event,
    })
}

// ── the additive apply ──────────────────────────────────────────────────

/// Where a statement runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    /// `CREATE TABLE`, first, so everything after may reference it.
    Table,
    /// `ALTER TABLE … ADD`: columns and constraints, in the same
    /// transaction as the tables. A constraint onto a table that exists
    /// is added `NOT VALID` here and validated in [`Phase::Validate`].
    Alter,
    /// `ALTER TABLE … VALIDATE CONSTRAINT`: after the transaction commits,
    /// one statement on its own, so the rows are scanned under a lock that
    /// lets writes continue instead of the `ACCESS EXCLUSIVE` the
    /// transaction held.
    Validate,
    /// `CREATE INDEX CONCURRENTLY`: after the transaction commits, one
    /// statement at a time, because it cannot run inside one.
    ConcurrentIndex,
}

/// One statement the apply will send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub code: &'static str,
    pub phase: Phase,
    pub sql: String,
    /// The index a `ConcurrentIndex` step creates, read back for validity.
    pub index: Option<String>,
    /// The constraint a `Validate` step validates, dropped again when the
    /// validation fails ([`ExecFailure::Validate`]).
    pub constraint: Option<String>,
    /// The table the statement takes its lock on, named when the lock
    /// cannot be had ([`ExecFailure::LockTimeout`]).
    pub table: String,
}

/// A change this increment does not apply, and what a caller can do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub change: Change,
    /// A greppable class: `plan_refused`, `not_class_a`, `artifact_first`,
    /// `blind_index_backfill_required`, `constraint_over_existing_rows`.
    pub class: &'static str,
    pub why: String,
    /// The statement this increment would have sent, for an operator who
    /// has read the probe to run by hand. `None` when hand SQL would be
    /// guessing at a transform.
    pub run: Option<String>,
}

/// What the triage decided: every step to send, or every reason not to.
/// Either `refused` is empty and `steps` is the whole apply, or nothing is
/// sent. An apply that landed half its changes would leave a database
/// that matches no version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Triaged {
    pub steps: Vec<Step>,
    pub refused: Vec<Refused>,
    /// The backfills the step runs after `steps` commit (10b): only a
    /// stored plan's fills make one. Empty on the apply path.
    pub backfills: Vec<BackfillStep>,
    /// What lands once every backfill has verified: the `NOT NULL` each
    /// filled field declares. Never sent by [`execute`]; the backfill's
    /// caller sends it ([`crate::backfill`]).
    pub after: Vec<Step>,
    /// The uniques and checks the new version adds, held to `after` in a
    /// step with dual writes (increment 11b part 4): the version before
    /// still writes until the step's soaks close, so the database cannot
    /// hold them yet. The host holds them on the moving versions' writes,
    /// and the rows are checked against them before they land.
    pub held: Vec<Held>,
    /// The splits and merges (B12, increment 15b): what keeps each old
    /// column current while the new version writes, and whether the step
    /// is one way.
    pub maps: Vec<MapStep>,
}

/// **A split or merge in a stored step** (B12, `plan-versions.md`
/// increment 15b). Its new fields are backfills ([`BackfillStep`], code
/// `B12`); this is the rest: the old fields, and the reverse rule for each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapStep {
    pub entity: String,
    /// The old fields.
    pub from: Vec<String>,
    /// The new fields.
    pub to: Vec<String>,
    /// Each old field's reverse, where one was given.
    pub reverse: Vec<ReverseSet>,
    /// An old field has no reverse, and `--one-way` accepted it.
    pub one_way: bool,
}

/// One old field kept current from the new ones while the new version
/// writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReverseSet {
    pub field: String,
    pub column: String,
    /// The expression as written.
    pub mapping: String,
    /// It lowered to SQL over the new version's columns.
    pub sql: String,
    /// The version before requires it, so a write the reverse leaves
    /// empty is refused by name.
    pub required: bool,
}

/// The code of a reverse function's fill: a backfill of an old field from
/// the new ones, over the rows the new version wrote, run by a revert.
pub const REVERSE_FILL_CODE: &str = "B12R";

impl ReverseSet {
    /// A reverse by a backend function (`fn <name> ...`), or `None` for an
    /// expression.
    pub fn function(&self) -> Option<FillMapping> {
        if !self.mapping.trim_start().starts_with("fn ") {
            return None;
        }
        FillMapping::parse(&self.mapping)
            .ok()
            .filter(|m| matches!(m, FillMapping::Function { .. }))
    }

    /// The fill a revert runs for a reverse function: the old column of
    /// `entity`, by the function, over the rows the new version wrote.
    /// `ty` is the old column's type.
    pub fn fill(&self, entity: &str, ty: &str) -> Option<BackfillStep> {
        Some(BackfillStep {
            code: REVERSE_FILL_CODE,
            entity: entity.to_string(),
            field: self.field.clone(),
            column: self.column.clone(),
            column_ty: ty.to_string(),
            mapping: self.function()?,
            sql: None,
            fallback_sql: None,
            audit: ordo_commandlog::BackfillAudit::Summarised,
            sealing_from: None,
            indexing_from: None,
            kept_plaintext: None,
        })
    }
}

impl MapStep {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "entity": self.entity,
            "from": self.from,
            "to": self.to,
            "reverse": self.reverse.iter().map(|r| serde_json::json!({
                "field": r.field, "column": r.column, "mapping": r.mapping,
                "sql": r.sql, "required": r.required,
            })).collect::<Vec<_>>(),
            "oneWay": self.one_way,
        })
    }

    pub fn from_json(v: &serde_json::Value) -> Option<MapStep> {
        let names = |k: &str| -> Option<Vec<String>> {
            v[k].as_array()?
                .iter()
                .map(|x| x.as_str().map(String::from))
                .collect()
        };
        Some(MapStep {
            entity: v["entity"].as_str()?.to_string(),
            from: names("from")?,
            to: names("to")?,
            reverse: v["reverse"]
                .as_array()?
                .iter()
                .map(|r| {
                    Some(ReverseSet {
                        field: r["field"].as_str()?.to_string(),
                        column: r["column"].as_str()?.to_string(),
                        mapping: r["mapping"].as_str()?.to_string(),
                        sql: r["sql"].as_str()?.to_string(),
                        required: r["required"].as_bool()?,
                    })
                })
                .collect::<Option<Vec<_>>>()?,
            one_way: v["oneWay"].as_bool()?,
        })
    }

    /// Every map of a stored receipt.
    pub fn all_of(receipt: &serde_json::Value) -> Vec<MapStep> {
        receipt["maps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(MapStep::from_json)
            .collect()
    }
}

/// One unique or check held to a step's close ([`Triaged::held`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub entity: String,
    /// The constraint's name in the database.
    pub name: String,
    pub kind: HeldKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldKind {
    /// A unique over `columns`, within a space. `distinct_nulls`: two nulls
    /// do not collide (a blind index); otherwise they do.
    Unique {
        fields: Vec<String>,
        columns: Vec<String>,
        distinct_nulls: bool,
    },
    /// A row invariant: `sql` over the row's own columns.
    Check { source: String, sql: String },
}

impl Held {
    pub fn to_json(&self) -> serde_json::Value {
        match &self.kind {
            HeldKind::Unique {
                fields,
                columns,
                distinct_nulls,
            } => serde_json::json!({
                "entity": self.entity, "name": self.name, "kind": "unique",
                "fields": fields, "columns": columns, "distinctNulls": distinct_nulls,
            }),
            HeldKind::Check { source, sql } => serde_json::json!({
                "entity": self.entity, "name": self.name, "kind": "check",
                "source": source, "sql": sql,
            }),
        }
    }

    pub fn from_json(v: &serde_json::Value) -> Option<Held> {
        let strings = |k: &str| -> Option<Vec<String>> {
            v[k].as_array()?
                .iter()
                .map(|c| c.as_str().map(String::from))
                .collect()
        };
        let kind = match v["kind"].as_str()? {
            "unique" => HeldKind::Unique {
                fields: strings("fields")?,
                columns: strings("columns")?,
                distinct_nulls: v["distinctNulls"].as_bool()?,
            },
            "check" => HeldKind::Check {
                source: v["source"].as_str()?.to_string(),
                sql: v["sql"].as_str()?.to_string(),
            },
            _ => return None,
        };
        Some(Held {
            entity: v["entity"].as_str()?.to_string(),
            name: v["name"].as_str()?.to_string(),
            kind,
        })
    }

    /// What a written row must hold, as SQL over its own table
    /// (`"<entity>"`): the guard the host runs on each row a moving version
    /// writes while the constraint is held.
    pub fn holds(&self) -> String {
        let t = ordo_schema::ddl::q(&self.entity);
        match &self.kind {
            HeldKind::Unique {
                columns,
                distinct_nulls,
                ..
            } => {
                let cols: Vec<String> = columns.iter().map(|c| ordo_schema::ddl::q(c)).collect();
                let join = |op: &dyn Fn(&str) -> String| {
                    cols.iter().map(|c| op(c)).collect::<Vec<_>>().join(" AND ")
                };
                let other = |same: String| {
                    format!(
                        "EXISTS (SELECT 1 FROM {t} AS o WHERE o.\"$space\" = {t}.\"$space\" \
                         AND o.\"id\" <> {t}.\"id\" AND {same})"
                    )
                };
                // Spelled with `=` so the held index ([`Held::index`]) is
                // read: `IS NOT DISTINCT FROM`, or an `OR` for the nulls, is
                // not indexable, and the table would be read for each row.
                let equal = other(join(&|c| format!("o.{c} = {t}.{c}")));
                if *distinct_nulls {
                    format!("NOT {equal}")
                } else {
                    // Two nulls collide too. Asked only of a row that holds
                    // a null there, which a required field never does.
                    let present = join(&|c| format!("{t}.{c} IS NOT NULL"));
                    let alike = other(join(&|c| format!("o.{c} IS NOT DISTINCT FROM {t}.{c}")));
                    format!("NOT {equal} AND ({present} OR NOT {alike})")
                }
            }
            // Postgres passes a check whose result is null.
            HeldKind::Check { sql, .. } => format!("coalesce(({sql}), true)"),
        }
    }

    /// **The plain index a held unique's guard reads** (11b part 5):
    /// `(index name, CREATE INDEX CONCURRENTLY …)` over the space and the
    /// unique's columns, made once the expand has made them and dropped at
    /// the close. Without it the guard reads the whole table for each row
    /// written. `None` for a check, whose guard reads the row alone.
    pub fn index(&self) -> Option<(String, String)> {
        let HeldKind::Unique { columns, .. } = &self.kind else {
            return None;
        };
        let mut name = format!("{}$held", self.name);
        if name.len() > 63 {
            let mut cut = 63;
            while !name.is_char_boundary(cut) {
                cut -= 1;
            }
            name.truncate(cut);
        }
        let cols = std::iter::once(ordo_schema::ddl::q(ordo_schema::SPACE_COLUMN))
            .chain(columns.iter().map(|c| ordo_schema::ddl::q(c)))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS {} ON {} ({cols});\n",
            ordo_schema::ddl::q(&name),
            ordo_schema::ddl::q(&self.entity)
        );
        Some((name, sql))
    }

    /// The guard's rule, and what it asks, in words. `to` is the version
    /// that adds it.
    pub fn rule(&self, to: &str) -> (String, String) {
        match &self.kind {
            HeldKind::Unique { fields, .. } => (
                format!("holds the unique `{}` that `{to}` adds", self.name),
                format!("{} unique in its space", fields.join(", ")),
            ),
            HeldKind::Check { source, .. } => (
                format!("holds the check `{}` that `{to}` adds", self.name),
                format!("check {source}"),
            ),
        }
    }

    /// The rows that break it, `space/id`, at most `limit`: what a close
    /// names when the constraint would not land.
    pub async fn breaking(&self, pool: &Pool, limit: usize) -> Result<Vec<String>, String> {
        let t = ordo_schema::ddl::q(&self.entity);
        let sql = match &self.kind {
            // One pass: the rows of each duplicated key, in a space.
            HeldKind::Unique {
                columns,
                distinct_nulls,
                ..
            } => {
                let cols = columns
                    .iter()
                    .map(|c| ordo_schema::ddl::q(c))
                    .collect::<Vec<_>>();
                let present = if *distinct_nulls {
                    format!(
                        "WHERE {}",
                        cols.iter()
                            .map(|c| format!("{c} IS NOT NULL"))
                            .collect::<Vec<_>>()
                            .join(" AND ")
                    )
                } else {
                    String::new()
                };
                format!(
                    "SELECT \"$space\", \"id\"::text FROM (SELECT \"$space\", \"id\", \
                     count(*) OVER (PARTITION BY \"$space\", {k}) AS n FROM {t} {present}) d \
                     WHERE n > 1 ORDER BY \"$space\", \"id\" LIMIT {limit}",
                    k = cols.join(", ")
                )
            }
            HeldKind::Check { sql, .. } => format!(
                "SELECT \"$space\", \"id\"::text FROM {t} WHERE NOT coalesce(({sql}), true) \
                 ORDER BY \"$space\", \"id\" LIMIT {limit}"
            ),
        };
        let rows = pool.rows(&sql).await.map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|r| {
                format!(
                    "{}/{}",
                    r.first().cloned().flatten().unwrap_or_default(),
                    r.get(1).cloned().flatten().unwrap_or_default()
                )
            })
            .collect())
    }
}

/// A statement a stored receipt's `after` holds, as [`execute`] runs it: a
/// `VALIDATE CONSTRAINT` runs after the transaction, on its own (§3.7).
pub fn after_step(sql: &str) -> Step {
    let sql = sql.trim_end();
    let validate = sql
        .strip_prefix("ALTER TABLE ")
        .and_then(|rest| rest.split_once(" VALIDATE CONSTRAINT "))
        .map(|(table, name)| {
            let unq = |s: &str| {
                s.trim()
                    .trim_end_matches(';')
                    .trim_matches('"')
                    .replace("\"\"", "\"")
            };
            (unq(table), unq(name))
        });
    match validate {
        Some((table, name)) => Step {
            code: "C9",
            phase: Phase::Validate,
            sql: format!("{sql}\n"),
            index: None,
            constraint: Some(name),
            table,
        },
        None => Step {
            code: "B",
            phase: Phase::Alter,
            sql: format!("{sql}\n"),
            index: None,
            constraint: None,
            table: String::new(),
        },
    }
}

/// One backfill a step runs, as rendered (`plan-backfill-dual-writes.md`
/// §2). Everything in it is in the receipt, so in the plan digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfillStep {
    /// `B2` (a new required field) or `B5` (an optional field made
    /// required).
    pub code: &'static str,
    pub entity: String,
    pub field: String,
    /// The physical column filled.
    pub column: String,
    /// Its Postgres type.
    pub column_ty: String,
    pub mapping: FillMapping,
    /// The mapping lowered to SQL over the row's own columns. `None` for a
    /// backfill function, which computes values outside the database.
    pub sql: Option<String>,
    /// A backfill function's `else <expression>`, lowered to SQL over the
    /// row's own columns: the value a row the function fails on takes.
    pub fallback_sql: Option<String>,
    pub audit: ordo_commandlog::BackfillAudit,
    /// A sealed backfill (B7): the plaintext column the seal reads. The
    /// filled `column` is a new `bytea` beside it; once verified, the
    /// plaintext column is dropped and the sealed one takes its name.
    pub sealing_from: Option<String>,
    /// A blind-index backfill (B8): the sealed column each row's index is
    /// computed from. The filled `column` is `<field>$bidx`, made
    /// `NOT NULL` once verified.
    pub indexing_from: Option<String>,
    /// `seal.keep_plaintext`: the name the plaintext column is kept under,
    /// orphaned, instead of being dropped.
    pub kept_plaintext: Option<String>,
}

impl BackfillStep {
    pub fn to_json(&self) -> serde_json::Value {
        let mut j = serde_json::json!({
            "code": self.code,
            "entity": self.entity,
            "field": self.field,
            "column": self.column,
            "type": self.column_ty,
            "mapping": self.mapping.text(),
            "sql": self.sql,
            "audit": self.audit.as_str(),
        });
        // Present only on a sealed backfill, so every plan stored before
        // them keeps its digest.
        if let Some(plain) = &self.sealing_from {
            j["sealFrom"] = serde_json::json!(plain);
        }
        if let Some(kept) = &self.kept_plaintext {
            j["keptAs"] = serde_json::json!(kept);
        }
        if let Some(from) = &self.indexing_from {
            j["indexFrom"] = serde_json::json!(from);
        }
        // Present only on a function fill with a fallback.
        if let Some(f) = &self.fallback_sql {
            j["fallbackSql"] = serde_json::json!(f);
        }
        // Present only on an entity rename's copy.
        if let FillMapping::Copy(from) = &self.mapping {
            j["copyFrom"] = serde_json::json!(from);
        }
        // Present only on an entity split's copy.
        if let FillMapping::Part {
            whole,
            link,
            key,
            access,
        } = &self.mapping
        {
            j["partOf"] = serde_json::json!({ "whole": whole, "link": link, "key": key });
            // Present only on a part with `acl` of its own, so every plan
            // stored before keeps its digest.
            if let Some(a) = access {
                j["partOf"]["access"] = a.to_json();
            }
        }
        // Present only on a move's or a merge's copy.
        if let FillMapping::Merge {
            from,
            link,
            key,
            columns,
            merge,
            pick,
        } = &self.mapping
        {
            j["mergeFrom"] = serde_json::json!({
                "from": from, "link": link, "key": key, "columns": columns, "merge": merge,
            });
            // Present only on a move through a link that is not unique.
            if let Some(p) = pick {
                j["mergeFrom"]["pick"] = serde_json::json!(p);
            }
        }
        j
    }

    /// A move's or a merge's copy: the entity the rows come from, its link,
    /// the moved columns, and whether it is a merge.
    pub fn merge_from(&self) -> Option<(&str, &str, &[String], bool)> {
        match &self.mapping {
            FillMapping::Merge {
                from,
                link,
                columns,
                merge,
                ..
            } => Some((from, link, columns, *merge)),
            _ => None,
        }
    }

    /// A move through a link that is not unique: its rule.
    pub fn pick(&self) -> Option<ordo_exec::pick::PickMove> {
        self.mapping.pick()
    }

    /// An entity split's copy: the whole, its link and the part's key.
    pub fn part_of(&self) -> Option<(&str, &str, &str)> {
        match &self.mapping {
            FillMapping::Part {
                whole, link, key, ..
            } => Some((whole, link, key)),
            _ => None,
        }
    }

    /// An entity split's copy whose part declares `acl`: the access rows
    /// each part row starts with.
    pub fn part_access(&self) -> Option<&ordo_exec::overlay::PartAccess> {
        match &self.mapping {
            FillMapping::Part { access, .. } => access.as_ref(),
            _ => None,
        }
    }

    /// An entity rename's copy: the old table, when this backfill is one.
    pub fn copy_from(&self) -> Option<&str> {
        match &self.mapping {
            FillMapping::Copy(from) => Some(from),
            _ => None,
        }
    }

    /// Read one back from a stored receipt ([`BackfillStep::to_json`]).
    pub fn from_json(v: &serde_json::Value) -> Option<BackfillStep> {
        let code = match v["code"].as_str()? {
            "B2" => "B2",
            "B4" => "B4",
            "B5" => "B5",
            "B12" => "B12",
            "B13" => "B13",
            "B14" => "B14",
            "B7" => "B7",
            "B8" => "B8",
            "B10" => "B10",
            _ => return None,
        };
        Some(BackfillStep {
            code,
            entity: v["entity"].as_str()?.to_string(),
            field: v["field"].as_str()?.to_string(),
            column: v["column"].as_str()?.to_string(),
            column_ty: v["type"].as_str()?.to_string(),
            // A seal's mapping is `seal`, which reads back as no expression.
            mapping: if v["sealFrom"].is_string() {
                FillMapping::Seal
            } else if v["indexFrom"].is_string() {
                FillMapping::BlindIndex
            } else if let Some(from) = v["copyFrom"].as_str() {
                FillMapping::Copy(from.to_string())
            } else if v["partOf"].is_object() {
                FillMapping::Part {
                    whole: v["partOf"]["whole"].as_str()?.to_string(),
                    link: v["partOf"]["link"].as_str()?.to_string(),
                    key: v["partOf"]["key"].as_str()?.to_string(),
                    access: ordo_exec::overlay::PartAccess::from_json(&v["partOf"]["access"]),
                }
            } else if v["mergeFrom"].is_object() {
                let m = &v["mergeFrom"];
                FillMapping::Merge {
                    from: m["from"].as_str()?.to_string(),
                    link: m["link"].as_str()?.to_string(),
                    key: m["key"].as_str()?.to_string(),
                    columns: m["columns"]
                        .as_array()?
                        .iter()
                        .map(|c| c.as_str().map(String::from))
                        .collect::<Option<Vec<_>>>()?,
                    merge: m["merge"].as_bool()?,
                    pick: m["pick"].as_str().map(String::from),
                }
            } else {
                FillMapping::parse(v["mapping"].as_str()?).ok()?
            },
            sql: v["sql"].as_str().map(String::from),
            fallback_sql: v["fallbackSql"].as_str().map(String::from),
            audit: match v["audit"].as_str()? {
                "images" => ordo_commandlog::BackfillAudit::Images,
                _ => ordo_commandlog::BackfillAudit::Summarised,
            },
            sealing_from: v["sealFrom"].as_str().map(String::from),
            kept_plaintext: v["keptAs"].as_str().map(String::from),
            indexing_from: v["indexFrom"].as_str().map(String::from),
        })
    }
}

/// The physical column a sealed backfill (B7) fills beside the plaintext
/// one, until the plaintext is dropped and it takes the field's name.
pub fn seal_column(field: &ordo_schema::Field) -> String {
    format!("{}$seal", field.column())
}

/// The sealed backfill for a field a stored plan seals (B7), and the
/// statements that land once it verifies: the plaintext column dropped,
/// the sealed one renamed to the field's column, and its `NOT NULL`.
fn seal_step(
    c: &Change,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    field: &str,
    version: &str,
    keep_plaintext: bool,
) -> Result<SealStep, Box<Refused>> {
    let refuse = |class: &'static str, why: String| -> Box<Refused> {
        Box::new(Refused {
            change: c.clone(),
            class,
            why,
            run: None,
        })
    };
    let Some(f) = e.field(field) else {
        return Err(refuse(
            "mapping_invalid",
            format!("`{}.{field}` is not declared", e.name),
        ));
    };
    if f.indexed || f.unique {
        return Err(refuse(
            "seal_then_index",
            format!(
                "`{}.{field}` becomes `sealed indexed` or `sealed unique` in one step. Its \
                 blind index is computed from the sealed value, so seal it plain in one version, \
                 then add `indexed` in a later one (B8, §5 D5)",
                e.name
            ),
        ));
    }
    if f.is_content() {
        return Err(refuse(
            "mapping_invalid",
            format!(
                "`{}.{field}` is a file: its bytes are sealed by the blob door",
                e.name
            ),
        ));
    }
    let live_ty = live
        .table(&e.name)
        .and_then(|t| t.columns.get(&f.column()))
        .map(|col| col.ty.clone())
        .unwrap_or_default();
    if live_ty != "text" {
        return Err(refuse(
            "seal_type_not_built",
            format!(
                "`{}.{field}` is `{live_ty}` before the step. A sealed backfill seals a `text` \
                 field's value as it reads; another type is not built. Make it `text` in one \
                 version, then seal it in a later one",
                e.name
            ),
        ));
    }
    let table = ordo_schema::ddl::q(&e.name);
    let plain = ordo_schema::ddl::q(&f.column());
    let sealed = seal_column(f);
    let not_null = ordo_schema::ddl::physical_columns(e)
        .iter()
        .any(|pc| pc.name == f.column() && pc.not_null);
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let kept = keep_plaintext.then(|| kept_plaintext_column(f));
    // **The seal recorded where it runs** (`$seals`, live writes during
    // the seal): the expand takes `"$renames"` exclusively, as a rename's
    // does, so every write after it reads the row and seals what it wrote,
    // and every write before it has committed.
    let record = vec![
        format!("{};\n", ordo_exec::overlay::RENAMES_DDL),
        format!("{};\n", ordo_exec::overlay::SEALS_DDL),
        "LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n".to_string(),
        format!(
            "INSERT INTO \"$seals\" (\"entity\", \"field\", \"kind\", \"source\", \"target\", \
             \"version\") VALUES ({}, {}, 'seal', {}, {}, {}) ON CONFLICT (\"entity\", \"field\", \
             \"kind\") DO UPDATE SET \"source\" = EXCLUDED.\"source\", \"target\" = \
             EXCLUDED.\"target\", \"version\" = EXCLUDED.\"version\";\n",
            lit(&e.name),
            lit(field),
            lit(&f.column()),
            lit(&sealed),
            lit(version),
        ),
    ];
    // **The end, in one transaction under the same lock**: no write lands
    // between its seal and the plaintext's drop. A row written outside the
    // write path after verify, and left unsealed, refuses the end.
    let gone = match &kept {
        None => format!("ALTER TABLE {table} DROP COLUMN {plain};\n"),
        Some(k) => format!(
            "ALTER TABLE {table} RENAME COLUMN {plain} TO {};\n",
            ordo_schema::ddl::q(k)
        ),
    };
    let mut end = format!(
        "{};\n\
         LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n\
         DO $ordo$ BEGIN IF EXISTS (SELECT 1 FROM {table} WHERE {sq} IS NULL AND {plain} IS NOT \
         NULL) THEN RAISE EXCEPTION 'seal_unfinished: a row of {name}.{field} was written \
         outside the write path after verify and is not sealed; run the step again'; END IF; \
         END $ordo$;\n\
         {gone}\
         ALTER TABLE {table} RENAME COLUMN {sq} TO {plain};\n",
        ordo_exec::overlay::RENAMES_DDL,
        sq = ordo_schema::ddl::q(&sealed),
        name = e.name,
    );
    if not_null {
        end.push_str(&format!(
            "ALTER TABLE {table} ALTER COLUMN {plain} SET NOT NULL;\n"
        ));
    }
    end.push_str(&format!(
        "DELETE FROM \"$seals\" WHERE \"entity\" = {} AND \"field\" = {} AND \"kind\" = 'seal';\n",
        lit(&e.name),
        lit(field)
    ));
    Ok(SealStep {
        backfill: BackfillStep {
            code: c.code(),
            entity: e.name.clone(),
            field: field.to_string(),
            column: sealed,
            column_ty: "bytea".into(),
            mapping: FillMapping::Seal,
            sql: None,
            audit: ordo_commandlog::BackfillAudit::Summarised,
            sealing_from: Some(f.column()),
            kept_plaintext: kept,
            fallback_sql: None,
            indexing_from: None,
        },
        record,
        after: vec![end],
    })
}

/// The blind-index backfill for a sealed field that gains `indexed` (B8),
/// and the end that lands once it verifies: the index made `NOT NULL`.
/// Recorded in `$seals` as kind `index`, so a write by the version before,
/// which seals the field and computes no index, writes the index too.
fn index_step(
    c: &Change,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    field: &str,
    version: &str,
) -> Result<SealStep, Box<Refused>> {
    let refuse = |class: &'static str, why: String| -> Box<Refused> {
        Box::new(Refused {
            change: c.clone(),
            class,
            why,
            run: None,
        })
    };
    let Some(f) = e.field(field) else {
        return Err(refuse(
            "mapping_invalid",
            format!("`{}.{field}` is not declared", e.name),
        ));
    };
    let live_ty = live
        .table(&e.name)
        .and_then(|t| t.columns.get(&f.column()))
        .map(|col| col.ty.clone())
        .unwrap_or_default();
    if live_ty != "bytea" {
        return Err(refuse(
            "seal_then_index",
            format!(
                "`{}.{field}` is not sealed before the step. Its blind index is computed from the \
                 sealed value, so seal it plain in one version, then add `indexed` in a later \
                 one (B8, §5 D5)",
                e.name
            ),
        ));
    }
    let table = ordo_schema::ddl::q(&e.name);
    let bidx = f.index_column();
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let record = index_record(e, f, "index", &bidx, version);
    // `sealed indexed unique` (C1 over blind indexes): its duplicates are
    // found over the indexes the backfill computed, under the end's lock,
    // and the constraint lands in the same transaction.
    let mut end = format!(
        "{};\n\
         LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n\
         DO $ordo$ BEGIN IF EXISTS (SELECT 1 FROM {table} WHERE {b} IS NULL) THEN RAISE \
         EXCEPTION 'index_unfinished: a row of {name}.{field} was written outside the write \
         path after verify and has no blind index; run the step again'; END IF; END $ordo$;\n\
         ALTER TABLE {table} ALTER COLUMN {b} SET NOT NULL;\n",
        ordo_exec::overlay::RENAMES_DDL,
        b = ordo_schema::ddl::q(&bidx),
        name = e.name,
    );
    end.push_str(&sealed_unique_end(e, f, &bidx));
    end.push_str(&format!(
        "DELETE FROM \"$seals\" WHERE \"entity\" = {} AND \"field\" = {} AND \"kind\" = 'index';\n",
        lit(&e.name),
        lit(field),
    ));
    Ok(SealStep {
        backfill: BackfillStep {
            code: c.code(),
            entity: e.name.clone(),
            field: field.to_string(),
            column: bidx,
            column_ty: "bytea".into(),
            mapping: FillMapping::BlindIndex,
            sql: None,
            audit: ordo_commandlog::BackfillAudit::Summarised,
            sealing_from: None,
            kept_plaintext: None,
            fallback_sql: None,
            indexing_from: Some(f.column()),
        },
        record,
        after: vec![end],
    })
}

/// The record of a blind-index backfill in `$seals` (`index`, B8, or
/// `reindex`, B10), with the normalization its target is computed under,
/// so a write by any version computes the same index the worker does.
fn index_record(
    e: &ordo_schema::Entity,
    f: &ordo_schema::Field,
    kind: &str,
    target: &str,
    version: &str,
) -> Vec<String> {
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    vec![
        format!("{};\n", ordo_exec::overlay::RENAMES_DDL),
        format!("{};\n", ordo_exec::overlay::SEALS_DDL),
        // After the lock: the `ALTER` locks `$seals`, which a write reads
        // under `"$renames"`. Taken first, a write holding `"$renames"`
        // and reading `$seals` would deadlock with it.
        "LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n".to_string(),
        format!("{};\n", ordo_exec::overlay::SEALS_NORMALIZE_DDL),
        format!(
            "INSERT INTO \"$seals\" (\"entity\", \"field\", \"kind\", \"source\", \"target\", \
             \"version\", \"normalize\") VALUES ({}, {}, {}, {}, {}, {}, {}) ON CONFLICT \
             (\"entity\", \"field\", \"kind\") DO UPDATE SET \"source\" = EXCLUDED.\"source\", \
             \"target\" = EXCLUDED.\"target\", \"version\" = EXCLUDED.\"version\", \
             \"normalize\" = EXCLUDED.\"normalize\";\n",
            lit(&e.name),
            lit(&f.name),
            lit(kind),
            lit(&f.column()),
            lit(target),
            lit(version),
            lit(f.normalize.as_deref().unwrap_or("")),
        ),
    ]
}

/// The end of a blind index's backfill for a `sealed indexed unique` field
/// (C1 over blind indexes, §7.3): two rows of one space with one index
/// refuse the end by name, then the constraint lands, in the end's
/// transaction under its lock. Nothing for a field that is not unique.
/// The step's run names the rows first (`crate::evolve`); this is the
/// guard for a write between that read and the lock.
fn sealed_unique_end(e: &ordo_schema::Entity, f: &ordo_schema::Field, column: &str) -> String {
    if !f.unique || f.implicit {
        return String::new();
    }
    format!(
        "DO $ordo$ BEGIN IF EXISTS (SELECT 1 FROM {t} GROUP BY \"$space\", {c} HAVING count(*) > \
         1) THEN RAISE EXCEPTION 'sealed_unique_duplicates: two rows of one space hold the same \
         {name}.{field}; change one of each, then run the step again'; END IF; END $ordo$;\n{}",
        ordo_schema::ddl::unique(e, f).unwrap_or_default(),
        t = ordo_schema::ddl::q(&e.name),
        c = ordo_schema::ddl::q(column),
        name = e.name,
        field = f.name,
    )
}

/// Whether a `normalize` change on `field` has blind indexes to compute
/// again (B10): the field is sealed and indexed, and the database holds
/// its index, computed under the old normalization.
fn reindexes(e: &ordo_schema::Entity, live: &LiveShape, field: &str) -> bool {
    e.field(field).is_some_and(|f| {
        f.sealed
            && f.indexed
            && live
                .table(&e.name)
                .is_some_and(|t| t.columns.contains_key(&f.index_column()))
    })
}

/// The `(entity, field)`s whose blind indexes a stored step computes by
/// backfill: a sealed field gaining `indexed` (B8), and one whose
/// `normalize` changes (B10). Empty outside a stored plan.
fn indexed_by_backfill(
    schema: &Schema,
    live: &LiveShape,
    assessed: &[Assessed],
    choices: &Choices,
) -> BTreeSet<(String, String)> {
    if !choices.stored {
        return BTreeSet::new();
    }
    let mut out = choices.indexing_live.clone();
    out.extend(
        assessed
            .iter()
            .filter(|a| a.refused.is_empty())
            .filter_map(|a| indexed_by(schema, live, &a.change)),
    );
    out
}

/// The `(entity, field)` whose blind indexes change `c` computes by
/// backfill, if it does.
fn indexed_by(schema: &Schema, live: &LiveShape, c: &Change) -> Option<(String, String)> {
    match c {
        Change::IndexSealedField { entity, field } => Some((entity.clone(), field.clone())),
        Change::Normalize { entity, field, .. }
            if schema
                .native(entity)
                .is_some_and(|e| reindexes(e, live, field)) =>
        {
            Some((entity.clone(), field.clone()))
        }
        _ => None,
    }
}

/// The physical column a re-normalized blind index (B10) is computed into
/// beside the one the version before reads, until it takes its name.
pub fn reindex_column(field: &ordo_schema::Field) -> String {
    format!("{}$next", field.index_column())
}

/// The physical column B10 keeps the old blind index in after its end,
/// written by every write, until its orphan is pruned.
pub fn kept_index_column(field: &ordo_schema::Field) -> String {
    format!("{}$prev", field.index_column())
}

/// The statements that make `incoming` the field's blind index and keep
/// the one it replaces as `outgoing`, open to nulls, under a lock the
/// caller holds. The field's unique and indexes are made again over the
/// new index: renamed, they would follow the old one. `incoming` and
/// `outgoing` may be one name (a swap).
fn swap_index_columns(
    e: &ordo_schema::Entity,
    f: &ordo_schema::Field,
    incoming: &str,
    outgoing: &str,
) -> String {
    let q = ordo_schema::ddl::q;
    let table = q(&e.name);
    let bidx = f.index_column();
    let swap = format!("{bidx}$swap");
    let keys: Vec<Vec<String>> = e
        .all_indexes()
        .into_iter()
        .filter(|k| k.contains(&f.name))
        .collect();
    let mut out = format!(
        "ALTER TABLE {table} DROP CONSTRAINT IF EXISTS {};\n",
        q(&ordo_schema::diff::unique_name(&e.name, &f.name))
    );
    for key in &keys {
        out.push_str(&format!(
            "DROP INDEX IF EXISTS {};\n",
            q(&ordo_schema::diff::index_name(&e.name, key))
        ));
    }
    out.push_str(&format!(
        "ALTER TABLE {table} RENAME COLUMN {b} TO {s};\n\
         ALTER TABLE {table} RENAME COLUMN {i} TO {b};\n\
         ALTER TABLE {table} RENAME COLUMN {s} TO {o};\n\
         ALTER TABLE {table} ALTER COLUMN {o} DROP NOT NULL;\n\
         ALTER TABLE {table} ALTER COLUMN {b} SET NOT NULL;\n",
        b = q(&bidx),
        s = q(&swap),
        i = q(incoming),
        o = q(outgoing),
    ));
    out.push_str(&sealed_unique_end(e, f, &bidx));
    for key in &keys {
        if let Ok(Some(sql)) = ordo_schema::ddl::index(e, key, false) {
            out.push_str(&sql);
        }
    }
    out
}

/// **A rollback across B10 reads a whole index** (owner, 2026-11-24, PR
/// 80). For every blind index B10 kept (`$seals` kind `kept`) whose
/// normalization is the one `schema` declares, the kept index and the
/// field's index trade places under the `"$renames"` lock, and the row
/// records the normalization of the index now kept: `leaving`'s, the
/// version that served before. Every write kept both current, so `==`
/// under `schema` finds every row. Run before an activation's gate, and by
/// a node before it serves a tenant with a database of its own on a pin
/// (`crate::spaces::Spaces::resolve`), so every path that moves a tenant
/// back across B10, or forward again, reads a whole index.
///
/// The kept row's `live` says what the field's own index is under, and so
/// what the kept one becomes. A row recorded before that column takes
/// `leaving`'s declaration; with neither it is refused, not guessed. The
/// normalization is asked again under the lock, so two nodes trading at
/// once trade once. With `fence`, `(space, epoch)`, the space's pin fence
/// rises to the epoch in the trade's transaction, so a node still on the
/// pin before writes nothing more into the index it no longer reads. The
/// fields traded, `entity.field`.
pub async fn restore_kept_indexes(
    pool: &Pool,
    schema: &Schema,
    leaving: Option<&Schema>,
    fence: Option<(&str, i64)>,
) -> Result<Vec<String>, String> {
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let mut done = Vec::new();
    for k in kept_indexes_due(pool, schema)
        .await
        .map_err(|e| e.to_string())?
    {
        let (Some(e), entity, field) = (schema.native(&k.entity), &k.entity, &k.field) else {
            continue;
        };
        let Some(f) = e.field(field) else {
            continue;
        };
        let norm = f.normalize.clone().unwrap_or_default();
        let other = match k.live.clone().or_else(|| {
            leaving
                .and_then(|s| s.native(entity))
                .and_then(|e| e.field(field))
                .map(|f| f.normalize.clone().unwrap_or_default())
        }) {
            Some(o) => o,
            None => {
                return Err(format!(
                    "the kept index of `{entity}.{field}` does not record the normalization \
                     of the index it would replace, so it is not traded in. `ordo rollback` \
                     on the deployment trades it, or `ordo evolve --prune` drops it"
                ))
            }
        };
        let tx = pool.begin().await.map_err(|e| e.to_string())?;
        let traded = async {
            tx.rows(&format!(
                "{};\nLOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n{};\n",
                ordo_exec::overlay::RENAMES_DDL,
                ordo_exec::overlay::SEALS_LIVE_DDL,
            ))
            .await?;
            let now = tx
                .rows(&format!(
                    "SELECT coalesce(to_jsonb(s) ->> 'normalize', '') FROM \"$seals\" s WHERE \
                     s.\"entity\" = {} AND s.\"field\" = {} AND s.\"kind\" = 'kept'",
                    lit(entity),
                    lit(field),
                ))
                .await?;
            if now.first().and_then(|r| r.first().cloned().flatten()) != Some(norm.clone()) {
                return Ok(false); // traded by another node meanwhile
            }
            tx.rows(&format!(
                "{}UPDATE \"$seals\" SET \"normalize\" = {}, \"live\" = {} WHERE \"entity\" = \
                 {} AND \"field\" = {} AND \"kind\" = 'kept';\n",
                swap_index_columns(e, f, &k.target, &k.target),
                lit(&other),
                lit(&norm),
                lit(entity),
                lit(field),
            ))
            .await?;
            if let Some((space, epoch)) = fence {
                tx.rows(&format!(
                    "{};\nINSERT INTO \"$pin_fence\" (\"space\", \"epoch\") VALUES ({}, {epoch}) \
                     ON CONFLICT (\"space\") DO UPDATE SET \"epoch\" = \
                     GREATEST(\"$pin_fence\".\"epoch\", EXCLUDED.\"epoch\");\n",
                    ordo_exec::PIN_FENCE_DDL,
                    lit(space),
                ))
                .await?;
            }
            Ok::<bool, ordo_exec::PoolError>(true)
        }
        .await;
        match traded {
            Ok(true) => {
                tx.commit().await.map_err(|e| e.to_string())?;
                done.push(format!("{entity}.{field}"));
            }
            Ok(false) => {
                let _ = tx.rollback().await;
            }
            Err(e) => {
                let _ = tx.rollback().await;
                return Err(format!("the kept index of `{entity}.{field}`: {e}"));
            }
        }
    }
    Ok(done)
}

/// `prior` with each field in `kept` declaring the normalization `program`
/// does: what a database keeping that index whole holds, so a diff from
/// `prior` to `program` sees no `normalize` change to compute again. The
/// node trades the kept index in before it serves `program`.
pub fn as_kept(prior: &Schema, program: &Schema, kept: &[KeptIndex]) -> Schema {
    let mut out = prior.clone();
    for k in kept {
        let declared = program
            .native(&k.entity)
            .and_then(|e| e.field(&k.field))
            .and_then(|f| f.normalize.clone());
        if let Some(f) = out
            .entities
            .iter_mut()
            .find(|e| e.name == k.entity)
            .and_then(|e| e.fields.iter_mut().find(|f| f.name == k.field))
        {
            f.normalize = declared;
        }
    }
    out
}

/// One blind index B10 kept that `schema` reads: its normalization is the
/// one `schema` declares, and its column is still there.
#[derive(Debug, Clone)]
pub struct KeptIndex {
    pub entity: String,
    pub field: String,
    /// `<field>$bidx$prev`.
    pub target: String,
    /// The normalization the field's own index is under, when the row
    /// records it.
    pub live: Option<String>,
}

/// **The trade every activation makes** on the deployment's own database
/// ([`restore_kept_indexes`]): a blind index kept under the normalization
/// `version` declares is traded back in before "active" moves to it, so
/// `==` under `version` finds every row. `registry` holds the stored
/// versions; the version leaving is the active one. Called by every route
/// to "active": an apply that activates, the activation of a stored
/// version, and a rollout's end. Nothing when no index was kept, or when
/// `version` is not stored or does not compile (the gate, [`holds`],
/// refuses those by name). The fields traded, `entity.field`.
pub async fn trade_kept(
    pool: &Pool,
    registry: &Pool,
    version: &str,
) -> Result<Vec<String>, String> {
    let v = crate::versions::Versions::on(registry);
    let compile = |source: &str| {
        ordo_conformance::Fixture::from_source(source, "")
            .ok()
            .map(|f| f.schema)
    };
    let Some(target) = v
        .get(version)
        .await
        .map_err(|e| e.to_string())?
        .and_then(|a| compile(&a.source))
    else {
        return Ok(Vec::new());
    };
    let leaving = match v.active_version().await.map_err(|e| e.to_string())? {
        Some(a) if a != version => v
            .get(&a)
            .await
            .map_err(|e| e.to_string())?
            .and_then(|a| compile(&a.source)),
        _ => None,
    };
    restore_kept_indexes(pool, &target, leaving.as_ref(), None).await
}

/// The kept blind indexes [`restore_kept_indexes`] would trade in for
/// `schema`. Reads; changes nothing. Empty on a database with no `$seals`.
/// The database's own error, so a caller can tell a busy pool apart.
pub async fn kept_indexes_due(
    pool: &Pool,
    schema: &Schema,
) -> Result<Vec<KeptIndex>, ordo_exec::PoolError> {
    Ok(kept_due_in(&kept_indexes(pool).await?, schema))
}

/// Of `held` ([`kept_indexes`]), those `schema` reads.
pub fn kept_due_in(held: &[(KeptIndex, String)], schema: &Schema) -> Vec<KeptIndex> {
    held.iter()
        .filter(|(k, norm)| {
            schema
                .native(&k.entity)
                .and_then(|e| e.field(&k.field))
                .filter(|f| f.sealed && f.indexed)
                .map(|f| f.normalize.clone().unwrap_or_default())
                .as_deref()
                == Some(norm.as_str())
        })
        .map(|(k, _)| k.clone())
        .collect()
}

/// Every blind index B10 kept on this database whose column is still
/// there, with the normalization it is under, due or not.
pub async fn kept_indexes(pool: &Pool) -> Result<Vec<(KeptIndex, String)>, ordo_exec::PoolError> {
    let rows = match pool
        .rows(
            "SELECT s.\"entity\", s.\"field\", s.\"target\", coalesce(to_jsonb(s) ->> \
             'normalize', ''), to_jsonb(s) ->> 'live', EXISTS (SELECT 1 FROM \
             information_schema.columns c WHERE c.table_schema = current_schema() AND \
             c.table_name = s.\"entity\" AND c.column_name = s.\"target\") FROM \"$seals\" s \
             WHERE s.\"kind\" = 'kept'",
        )
        .await
    {
        Ok(r) => r,
        Err(e) if e.is_missing_table() => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut due = Vec::new();
    for r in rows {
        let (Some(entity), Some(field), Some(target), Some(norm)) = (
            r.first().cloned().flatten(),
            r.get(1).cloned().flatten(),
            r.get(2).cloned().flatten(),
            r.get(3).cloned().flatten(),
        ) else {
            continue;
        };
        // Pruned: the column is gone, and the version before with it.
        if !matches!(r.get(5).cloned().flatten().as_deref(), Some("t" | "true")) {
            continue;
        }
        due.push((
            KeptIndex {
                entity,
                field,
                target,
                live: r.get(4).cloned().flatten(),
            },
            norm,
        ));
    }
    Ok(due)
}

/// **B10: a sealed indexed field's `normalize` changes.** Every row's blind
/// index is computed again under the new normalization into
/// `<field>$bidx$next`, beside the index the version before reads and
/// writes. Recorded in `$seals` as kind `reindex`, with the normalization,
/// so every write fills it too. Once verified, the end, under the lock:
/// a row left without one refuses it; under `unique`, two rows of one
/// space with one index refuse it (C4's collisions, found over the indexes
/// themselves since the values are sealed); then the old index is dropped,
/// the new one takes its name, and the field's constraints and indexes
/// are made again over it.
fn reindex_step(
    c: &Change,
    e: &ordo_schema::Entity,
    field: &str,
    version: &str,
    from_normalize: Option<&str>,
) -> Result<SealStep, Box<Refused>> {
    let Some(f) = e.field(field) else {
        return Err(Box::new(Refused {
            change: c.clone(),
            class: "mapping_invalid",
            why: format!("`{}.{field}` is not declared", e.name),
            run: None,
        }));
    };
    let next = reindex_column(f);
    let record = index_record(e, f, "reindex", &next, version);
    let end = reindex_end(e, f, version, from_normalize, false);
    Ok(SealStep {
        backfill: BackfillStep {
            code: "B10",
            entity: e.name.clone(),
            field: field.to_string(),
            column: next,
            column_ty: "bytea".into(),
            mapping: FillMapping::BlindIndex,
            sql: None,
            audit: ordo_commandlog::BackfillAudit::Summarised,
            sealing_from: None,
            kept_plaintext: None,
            fallback_sql: None,
            indexing_from: Some(f.column()),
        },
        record,
        after: vec![end],
    })
}

/// **B10's end** (increment 13), under the `"$renames"` lock, once every
/// row has its index under the new normalization in `<field>$bidx$next`.
///
/// On a tenant's database the new index takes the field's name, and the
/// old one is kept as `<field>$bidx$prev`, written by every write under its
/// own normalization (`$seals` kind `kept`) until its orphan is pruned: a
/// move back trades it in ([`restore_kept_indexes`]) and reads a whole
/// index.
///
/// With `keep_live`, on the deployment's own database, every space there
/// serves the active version until the activation: the old index stays the
/// field's, and the new one is kept as `<field>$bidx$prev` under the new
/// normalization. The activation of the version declaring it trades it in
/// for every space at once, so no space there reads the other index
/// meanwhile.
pub fn reindex_end(
    e: &ordo_schema::Entity,
    f: &ordo_schema::Field,
    version: &str,
    from_normalize: Option<&str>,
    keep_live: bool,
) -> String {
    let table = ordo_schema::ddl::q(&e.name);
    let field = f.name.as_str();
    let next = reindex_column(f);
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let prev = kept_index_column(f);
    let old = from_normalize.unwrap_or("").to_string();
    let new = f.normalize.clone().unwrap_or_default();
    let (kept, live) = if keep_live { (new, old) } else { (old, new) };
    let mut end = format!(
        "{};\n\
         LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n\
         DO $ordo$ BEGIN IF EXISTS (SELECT 1 FROM {table} WHERE {n} IS NULL) THEN RAISE \
         EXCEPTION 'index_unfinished: a row of {name}.{field} was written outside the write \
         path after verify and has no blind index; run the step again'; END IF; END $ordo$;\n",
        ordo_exec::overlay::RENAMES_DDL,
        n = ordo_schema::ddl::q(&next),
        name = e.name,
    );
    if keep_live {
        end.push_str(&format!(
            "ALTER TABLE {table} RENAME COLUMN {n} TO {p};\n",
            n = ordo_schema::ddl::q(&next),
            p = ordo_schema::ddl::q(&prev),
        ));
    } else {
        end.push_str(&swap_index_columns(e, f, &next, &prev));
    }
    end.push_str(&format!(
        "{live_ddl};\n\
         DELETE FROM \"$seals\" WHERE \"entity\" = {e} AND \"field\" = {fl} AND \"kind\" = \
         'reindex';\n\
         INSERT INTO \"$seals\" (\"entity\", \"field\", \"kind\", \"source\", \"target\", \
         \"version\", \"normalize\", \"live\") VALUES ({e}, {fl}, 'kept', {s}, {p}, {v}, {o}, \
         {l}) ON CONFLICT (\"entity\", \"field\", \"kind\") DO UPDATE SET \"target\" = \
         EXCLUDED.\"target\", \"version\" = EXCLUDED.\"version\", \"normalize\" = \
         EXCLUDED.\"normalize\", \"live\" = EXCLUDED.\"live\";\n",
        live_ddl = ordo_exec::overlay::SEALS_LIVE_DDL,
        e = lit(&e.name),
        fl = lit(field),
        s = lit(&f.column()),
        p = lit(&prev),
        v = lit(version),
        o = lit(&kept),
        l = lit(&live),
    ));
    end
}

/// A seal's statements (increment 13): its record in `$seals`, the
/// backfill, and the end that lands once it verifies.
struct SealStep {
    backfill: BackfillStep,
    record: Vec<String>,
    after: Vec<String>,
}

/// The name `seal.keep_plaintext` keeps a sealed field's plaintext column
/// under, orphaned.
pub fn kept_plaintext_column(field: &ordo_schema::Field) -> String {
    format!("{}$plaintext", field.column())
}

/// The backfill for a B2 or B5 change the plan fills, or the refusal.
fn backfill_step(
    c: &Change,
    e: &ordo_schema::Entity,
    field: &str,
    fill: &Fill,
) -> Result<BackfillStep, Box<Refused>> {
    let refuse = |class: &'static str, why: String| -> Box<Refused> {
        Box::new(Refused {
            change: c.clone(),
            class,
            why,
            run: None,
        })
    };
    let Some(f) = e.field(field) else {
        return Err(refuse(
            "mapping_invalid",
            format!("`{}.{field}` is not declared", e.name),
        ));
    };
    // A function fills a sealed field (owner ruling 2026-11-30, ask 4):
    // the fill seals its answer under the row's space key. Every other
    // fill of a sealed field, and any fill of a blind-indexed one, is not
    // built.
    let by_function = matches!(fill.mapping, FillMapping::Function { .. });
    if f.indexed || (f.sealed && !by_function) {
        return Err(refuse(
            "sealed_backfill_not_built",
            format!(
                "`{}.{field}` is sealed: a sealed backfill needs a key lease per space and no \
                 plaintext dual write (plan-versions.md increment 13). Fill it in a version \
                 before the one that seals it",
                e.name
            ),
        ));
    }
    if f.is_content() {
        return Err(refuse(
            "mapping_invalid",
            format!(
                "`{}.{field}` is a file: a handle is minted by an upload, never computed",
                e.name
            ),
        ));
    }
    // An expression over the row's own fields, lowered to SQL.
    let lower = |src: &str| -> Result<String, Box<Refused>> {
        let expr = ordo_syntax::parse_expr(src).map_err(|err| {
            refuse(
                "mapping_invalid",
                format!("the mapping `{src}` does not parse: {err}"),
            )
        })?;
        // The row's own fields, without the one being filled: it holds
        // nothing yet.
        let fields: Vec<ordo_schema::Field> = e
            .fields
            .iter()
            .filter(|x| x.name != field)
            .cloned()
            .collect();
        let sql = ordo_schema::check::render_mapping(&e.name, &fields, &expr)
            .map_err(|err| refuse("mapping_invalid", format!("{}: {}", err.code, err.message)))?;
        if money_places(f).is_some() {
            if let Some((class, why)) = mapping_fits(&e.name, f, &fields, &expr, src, "") {
                return Err(refuse(class, why));
            }
        }
        Ok(stored_sql(f, &sql))
    };
    let mut fallback_sql = None;
    let sql = match &fill.mapping {
        FillMapping::Expr(src) => Some(lower(src)?),
        FillMapping::Function { fallback, .. } => {
            if let Some(src) = fallback {
                // A fallback is computed in the database: for a sealed
                // field that is plaintext in a migration (D9).
                if f.sealed {
                    return Err(refuse(
                        "mapping_invalid",
                        format!(
                            "`{}.{field}` is sealed, and `else {src}` would compute its value \
                             in the database as plaintext. Drop `else`: a row the function \
                             fails on is listed, and a run again retries it",
                            e.name
                        ),
                    ));
                }
                fallback_sql = Some(lower(src)?);
            }
            None
        }
        FillMapping::Seal
        | FillMapping::BlindIndex
        | FillMapping::Copy(_)
        | FillMapping::Part { .. }
        | FillMapping::Merge { .. } => {
            return Err(refuse(
                "mapping_invalid",
                format!("`seal` is not a fill: a stored plan seals `{}.{field}` when the version declares it `sealed`", e.name),
            ))
        }
    };
    if fill.audit == ordo_commandlog::BackfillAudit::Images
        && e.fields.iter().any(|x| x.sealed || x.is_content())
    {
        return Err(refuse(
            "backfill_images_unsupported",
            format!(
                "`{}` has a sealed or file field, and full images of its rows need the custody \
                 the write path uses. Leave `--audit-images` off for `{}.{field}`: the \
                 summarised record is the default",
                e.name, e.name
            ),
        ));
    }
    Ok(BackfillStep {
        code: c.code(),
        entity: e.name.clone(),
        field: field.to_string(),
        column: f.column(),
        column_ty: ordo_schema::ddl::column_ty(f),
        mapping: fill.mapping.clone(),
        sql,
        audit: fill.audit,
        sealing_from: None,
        kept_plaintext: None,
        fallback_sql,
        indexing_from: None,
    })
}

/// Decide, for every assessed change, the statements to send or the
/// reason not to. Reads row counts; writes nothing.
pub async fn triage(
    pool: &Pool,
    schema: &Schema,
    live: &LiveShape,
    assessed: &[Assessed],
) -> Result<Triaged, String> {
    triage_with(pool, schema, live, assessed, &Choices::default(), "").await
}

/// [`triage`], with what the developer stated and the version being
/// applied, which a change of places records in `$places`.
pub async fn triage_with(
    pool: &Pool,
    schema: &Schema,
    live: &LiveShape,
    assessed: &[Assessed],
    choices: &Choices,
    version: &str,
) -> Result<Triaged, String> {
    // Rows in each live table a change touches, read once per entity. A
    // table this apply creates holds none.
    let mut rows: BTreeMap<String, i64> = BTreeMap::new();
    for a in assessed.iter().filter(|a| a.refused.is_empty()) {
        let Some(e) = schema.native(a.change.entity()) else {
            continue;
        };
        if live.table(&e.name).is_some() && !rows.contains_key(&e.name) {
            let n = migrate::extent(pool, &e.name)
                .await
                .map_err(|x| format!("counting `{}`: {x}", e.name))?
                .rows;
            rows.insert(e.name.clone(), n);
        }
    }
    triage_counted(schema, live, assessed, choices, version, &rows)
}

/// [`triage_with`], given the rows each live table holds (`rows`; a table
/// not named holds none). Reads nothing. A stored plan renders its step
/// with this against an empty database of the version it starts from
/// (`crate::evolve`), so the rendering is the same in every environment.
pub fn triage_counted(
    schema: &Schema,
    live: &LiveShape,
    assessed: &[Assessed],
    choices: &Choices,
    version: &str,
    rows: &BTreeMap<String, i64>,
) -> Result<Triaged, String> {
    // The columns this apply brings into existence, `(entity, column)`.
    // A constraint over only these constrains no existing data.
    let arriving = arriving_columns(schema, assessed, choices);
    // The sealed fields whose blind index a stored step computes (B8) or
    // computes again (B10): a `unique` they gain lands at that backfill's
    // end, over the indexes it computed (C1 over blind indexes).
    let indexing = indexed_by_backfill(schema, live, assessed, choices);
    let cx = TriageCx {
        schema,
        live,
        choices,
        version,
        arriving: &arriving,
        indexing: &indexing,
    };
    let mut out = TriageOut::default();
    for a in assessed {
        triage_change(&cx, a, rows, &mut out)?;
    }
    let TriageOut {
        mut steps,
        refused,
        mut backfills,
        mut after,
        maps,
    } = out;
    // An entity rename's copy runs first: a part split off the renamed
    // entity links to its new table, so its rows need theirs there.
    backfills.sort_by_key(|b| b.copy_from().is_none());
    let held = hold_to_close(
        schema, assessed, choices, &backfills, &mut steps, &mut after,
    );
    steps.sort_by_key(|s| s.phase);
    after.sort_by_key(|s| s.phase);
    Ok(Triaged {
        steps,
        refused,
        backfills,
        after,
        held,
        maps,
    })
}

/// What every change's triage reads: the program, the live shape, the
/// developer's choices, the version, and the two sets worked out first.
struct TriageCx<'a> {
    schema: &'a Schema,
    live: &'a LiveShape,
    choices: &'a Choices,
    version: &'a str,
    arriving: &'a BTreeSet<(String, String)>,
    indexing: &'a BTreeSet<(String, String)>,
}

/// What the triage gathers, change by change, before the close is held.
#[derive(Default)]
struct TriageOut {
    steps: Vec<Step>,
    refused: Vec<Refused>,
    backfills: Vec<BackfillStep>,
    after: Vec<Step>,
    maps: Vec<MapStep>,
}

/// A schema error as the triage reports it.
fn ddl_err(x: ordo_schema::SchemaError) -> String {
    format!("{}: {}", x.code, x.message)
}

/// One statement of change `c` on `e`, in the alter phase.
fn alter_step(c: &Change, e: &ordo_schema::Entity, sql: String) -> Step {
    Step {
        code: c.code(),
        phase: Phase::Alter,
        sql,
        index: None,
        constraint: None,
        table: e.name.clone(),
    }
}

/// The columns this apply brings into existence, `(entity, column)`.
fn arriving_columns(
    schema: &Schema,
    assessed: &[Assessed],
    choices: &Choices,
) -> BTreeSet<(String, String)> {
    let mut arriving: BTreeSet<(String, String)> = BTreeSet::new();
    for a in assessed {
        match &a.change {
            Change::AddEntity { entity }
            | Change::RenameEntity { entity, .. }
            | Change::SplitEntity { entity, .. } => {
                if let Some(e) = schema.native(entity) {
                    for pc in ordo_schema::ddl::physical_columns(e) {
                        arriving.insert((entity.clone(), pc.name));
                    }
                }
            }
            Change::AddOptionalField { entity, field }
            | Change::AddConstantField { entity, field, .. }
            | Change::RenameField { entity, field, .. } => {
                if let Some(f) = schema.native(entity).and_then(|e| e.field(field)) {
                    arriving.insert((entity.clone(), f.column()));
                    if f.indexed {
                        arriving.insert((entity.clone(), f.index_column()));
                    }
                }
            }
            // A new required field a stored step fills by an expression:
            // its column arrives empty, and a unique over it is held to the
            // close and checked against the filled rows then (11b part 4).
            // A split's or a merge's new columns arrive empty too.
            Change::MoveFields { entity, fields, .. } => {
                if let Some(e) = schema.native(entity) {
                    for f in fields {
                        if let Some(f) = e.field(&f.name) {
                            arriving.insert((entity.clone(), f.column()));
                        }
                    }
                }
            }
            Change::MapFields { entity, to, .. } => {
                if let Some(e) = schema.native(entity) {
                    for t in to {
                        if let Some(f) = e.field(t) {
                            arriving.insert((entity.clone(), f.column()));
                        }
                    }
                }
            }
            Change::AddRequiredField { entity, field }
                if matches!(
                    choices.fill_for(entity, field).map(|f| &f.mapping),
                    Some(FillMapping::Expr(_))
                ) =>
            {
                if let Some(f) = schema.native(entity).and_then(|e| e.field(field)) {
                    arriving.insert((entity.clone(), f.column()));
                }
            }
            _ => {}
        }
    }
    arriving
}

/// The statements, or the refusal, for one assessed change.
fn triage_change(
    cx: &TriageCx,
    a: &Assessed,
    rows: &BTreeMap<String, i64>,
    out: &mut TriageOut,
) -> Result<(), String> {
    let (schema, live, choices, version) = (cx.schema, cx.live, cx.choices, cx.version);
    let c = &a.change;
    if !a.refused.is_empty() {
        out.refused.push(Refused {
            change: c.clone(),
            class: "plan_refused",
            why: a.refused.join("; "),
            run: None,
        });
        return Ok(());
    }
    let Some(e) = schema.native(c.entity()) else {
        // A drop names an entity the program no longer declares. It is
        // refused by class; nothing here needs its declaration.
        out.refused.push(not_built(c));
        return Ok(());
    };
    // Rows in the live table. A table this apply creates holds none.
    let live_rows = if live.table(&e.name).is_some() {
        rows.get(&e.name).copied().unwrap_or(0)
    } else {
        0
    };
    let alter = |sql: String| alter_step(c, e, sql);
    match c {
        Change::AddEntity { .. } => add_entity_steps(schema, c, e, out)?,
        Change::AddOptionalField { field, .. } | Change::AddConstantField { field, .. } => {
            add_field_steps(c, e, field, live_rows, out)?
        }
        Change::AddIndex { object, .. } => add_index_step(c, e, object, out)?,
        Change::DropIndex { object, .. } => out.refused.push(drop_index_refused(c, object)),
        // Folded into the backfill's end that computes its indexes.
        Change::AddUnique { field, .. }
            if cx.indexing.contains(&(e.name.clone(), field.clone())) => {}
        Change::AddUnique { field, column, .. } => {
            add_unique_steps(cx, c, e, field, column, live_rows, out)?
        }
        Change::AddCompositeUnique { key, .. } => {
            add_composite_unique_steps(cx, c, e, key, live_rows, out)?
        }
        Change::AddEnum { field, object, .. } => add_enum_steps(c, e, field, object, out)?,
        Change::AddForeignKey { field, object, .. } => {
            add_foreign_key_steps(schema, c, e, field, object, out)?
        }
        Change::ChangeType {
            field,
            live,
            declared,
            ..
        } if json_conversion(live, declared).is_some() => {
            let way = json_conversion(live, declared).expect("matched just above");
            out.steps
                .extend(json_conversion_steps(e, field, way)?.into_iter().map(alter));
        }
        Change::ChangePlaces { field, .. } => places_change(c, e, field, choices, version, out)?,
        Change::RenameField { from, field, .. } if choices.renames_backfill => {
            rename_backfill_change(c, e, live, from, field, version, out)
        }
        Change::RenameField { from, field, .. } => {
            out.steps.extend(
                rename_field_steps(e, live, from, field, version)?
                    .into_iter()
                    .map(alter),
            );
        }
        Change::MapFields { from, to, .. } => map_fields_change(c, e, live, from, to, choices, out),
        Change::RenameEntity { from, .. } => take_entity_parts(
            rename_entity_steps(c, schema, e, live, from, version, choices),
            out,
        ),
        Change::SplitEntity { from, fields, .. } => take_entity_parts(
            split_entity_steps(c, schema, e, from, fields, version, choices),
            out,
        ),
        Change::MoveFields {
            fields,
            merge,
            source,
            ..
        } => take_entity_parts(
            move_steps(c, schema, e, live, source, fields, *merge, version, choices),
            out,
        ),
        Change::AddCheck { object, .. } => add_check_steps(c, e, object, out)?,
        // A required field a stored plan fills (10b): expand with the
        // column nullable, backfill, then `SET NOT NULL` once verified.
        Change::AddRequiredField { field, .. } | Change::RequireField { field, .. }
            if choices.fill_for(&e.name, field).is_some() =>
        {
            fill_change(c, e, field, choices, out)
        }
        // A field that becomes sealed, in a stored plan (increment 13):
        // expand with a `bytea` beside the plaintext, seal every row
        // through the worker, then drop the plaintext once it verifies
        // (D9). No plaintext dual write.
        Change::SealField { field, .. } if choices.stored => {
            let keep = choices.keeps_plaintext(&e.name, field);
            take_seal_step(c, e, seal_step(c, e, live, field, version, keep), out)
        }
        // A sealed field that gains its blind index, in a stored plan
        // (B8, increment 13): expand the index column open to nulls,
        // compute every row's index through the worker, then make it
        // required once it verifies.
        Change::IndexSealedField { field, .. } if choices.stored => {
            take_seal_step(c, e, index_step(c, e, live, field, version), out)
        }
        // B10 in a stored plan (increment 13): every row's blind index
        // is computed again under the new normalization.
        Change::Normalize { field, from, .. } if choices.stored && reindexes(e, live, field) => {
            take_seal_step(
                c,
                e,
                reindex_step(c, e, field, version, from.as_deref()),
                out,
            )
        }
        // No blind index is stored under the old normalization (a field
        // with none, or one a B8 in this step computes under the new):
        // nothing to compute again.
        Change::Normalize { field, .. } if !reindexes(e, live, field) => {}
        Change::Normalize { entity, field, .. } => out
            .refused
            .push(reindex_needs_stored_plan(c, entity, field)),
        Change::IndexSealedField { entity, field } => {
            out.refused.push(index_needs_stored_plan(c, entity, field))
        }
        Change::SealField { entity, field } => {
            out.refused.push(seal_needs_stored_plan(c, entity, field))
        }
        _ => out.refused.push(not_built(c)),
    }
    Ok(())
}

/// A brand-new table: its constraints ride inline, in the transaction.
fn add_entity_steps(
    schema: &Schema,
    c: &Change,
    e: &ordo_schema::Entity,
    out: &mut TriageOut,
) -> Result<(), String> {
    let alter = |sql: String| alter_step(c, e, sql);
    let steps = &mut out.steps;
    // A brand-new table: its constraints ride inline, in the
    // transaction. Nothing exists to scan or to lock out.
    steps.push(Step {
        code: c.code(),
        phase: Phase::Table,
        sql: ordo_schema::ddl::create_table(e).map_err(ddl_err)?,
        index: None,
        constraint: None,
        table: e.name.clone(),
    });
    for f in &e.fields {
        steps.extend(ordo_schema::ddl::foreign_key(schema, e, f).map(alter));
        steps.extend(ordo_schema::ddl::unique(e, f).map(alter));
    }
    for key in &e.unique_keys {
        steps.extend(
            ordo_schema::ddl::composite_unique(e, key)
                .map_err(ddl_err)?
                .map(alter),
        );
    }
    // Plain `CREATE INDEX`, inside the transaction: the table
    // is new and empty, so there is no write to avoid blocking
    // and no invalid-index window to surface.
    for key in &e.all_indexes() {
        steps.extend(
            ordo_schema::ddl::index(e, key, false)
                .map_err(ddl_err)?
                .map(alter),
        );
    }
    Ok(())
}

/// An optional or constant field added to `e`, or its refusal when its
/// blind index cannot land on the rows already there.
fn add_field_steps(
    c: &Change,
    e: &ordo_schema::Entity,
    field: &str,
    live_rows: i64,
    out: &mut TriageOut,
) -> Result<(), String> {
    let alter = |sql: String| alter_step(c, e, sql);
    let Some(f) = e.field(field) else {
        return Err(format!("`{}.{field}` is not declared", e.name));
    };
    if f.indexed && live_rows > 0 {
        out.refused.push(Refused {
            change: c.clone(),
            class: "blind_index_backfill_required",
            why: format!(
                "`{}` is `bytea NOT NULL` with no default (a null HMACs the null \
                 sentinel), so it cannot land on the {live_rows} row(s) `{}` \
                 holds without a digest for every one of them under every \
                 space's key (§7.3). Increment 4 builds that backfill.",
                f.index_column(),
                e.name
            ),
            run: None,
        });
        return Ok(());
    }
    out.steps.extend(
        ordo_schema::ddl::add_column(e, f)
            .map_err(ddl_err)?
            .into_iter()
            .map(alter),
    );
    Ok(())
}

/// A declared index, built concurrently.
fn add_index_step(
    c: &Change,
    e: &ordo_schema::Entity,
    object: &str,
    out: &mut TriageOut,
) -> Result<(), String> {
    let key = e
        .all_indexes()
        .into_iter()
        .find(|k| ordo_schema::diff::index_name(&e.name, k) == *object)
        .ok_or_else(|| format!("`{object}` is not an index `{}` declares", e.name))?;
    if let Some(sql) = ordo_schema::ddl::index(e, &key, true).map_err(ddl_err)? {
        out.steps.push(Step {
            code: c.code(),
            phase: Phase::ConcurrentIndex,
            sql,
            index: Some(object.to_string()),
            constraint: None,
            table: e.name.clone(),
        });
    }
    Ok(())
}

/// A dropped index waits for the artifact that no longer declares it.
fn drop_index_refused(c: &Change, object: &str) -> Refused {
    Refused {
        change: c.clone(),
        class: "artifact_first",
        why: "the SERVING artifact still declares this index, and the gate compares \
              index definitions: dropping it now makes the serving artifact drift \
              on its next load (§8.1). Activate the artifact that no longer declares \
              it, then drop it."
            .into(),
        run: Some(format!(
            "DROP INDEX CONCURRENTLY {};",
            ordo_schema::ddl::q(object)
        )),
    }
}

/// A unique on one field.
fn add_unique_steps(
    cx: &TriageCx,
    c: &Change,
    e: &ordo_schema::Entity,
    field: &str,
    column: &String,
    live_rows: i64,
    out: &mut TriageOut,
) -> Result<(), String> {
    let Some(f) = e.field(field) else {
        return Err(format!("`{}.{field}` is not declared", e.name));
    };
    let sql = ordo_schema::ddl::unique(e, f).unwrap_or_default();
    constraint(
        c,
        e,
        std::slice::from_ref(column),
        live_rows,
        cx.arriving,
        sql,
        &mut out.steps,
        &mut out.refused,
    );
    Ok(())
}

/// A unique over several fields.
fn add_composite_unique_steps(
    cx: &TriageCx,
    c: &Change,
    e: &ordo_schema::Entity,
    key: &[String],
    live_rows: i64,
    out: &mut TriageOut,
) -> Result<(), String> {
    let cols = resolve_columns(cx.schema, &e.name, key);
    let sql = ordo_schema::ddl::composite_unique(e, key)
        .map_err(ddl_err)?
        .unwrap_or_default();
    constraint(
        c,
        e,
        &cols,
        live_rows,
        cx.arriving,
        sql,
        &mut out.steps,
        &mut out.refused,
    );
    Ok(())
}

/// A value set, added not valid and then validated.
fn add_enum_steps(
    c: &Change,
    e: &ordo_schema::Entity,
    field: &str,
    object: &str,
    out: &mut TriageOut,
) -> Result<(), String> {
    let Some(f) = e.field(field) else {
        return Err(format!("`{}.{field}` is not declared", e.name));
    };
    let clause = ordo_schema::ddl::enum_constraint(e, f).unwrap_or_default();
    let sql = format!(
        "ALTER TABLE {} ADD {clause};\n",
        ordo_schema::ddl::q(&e.name)
    );
    out.steps
        .extend(not_valid_then_validate(c, e, object, &sql));
    Ok(())
}

/// A reference, added not valid and then validated.
fn add_foreign_key_steps(
    schema: &Schema,
    c: &Change,
    e: &ordo_schema::Entity,
    field: &str,
    object: &str,
    out: &mut TriageOut,
) -> Result<(), String> {
    let Some(f) = e.field(field) else {
        return Err(format!("`{}.{field}` is not declared", e.name));
    };
    let sql = ordo_schema::ddl::foreign_key(schema, e, f).unwrap_or_default();
    out.steps
        .extend(not_valid_then_validate(c, e, object, &sql));
    Ok(())
}

/// A change of places: its statements, or a refusal until the developer
/// states how.
fn places_change(
    c: &Change,
    e: &ordo_schema::Entity,
    field: &str,
    choices: &Choices,
    version: &str,
    out: &mut TriageOut,
) -> Result<(), String> {
    let alter = |sql: String| alter_step(c, e, sql);
    match choices.places_for(&e.name, field) {
        None => out.refused.push(Refused {
            change: c.clone(),
            class: "places_choice_required",
            why: places_unstated(c),
            run: None,
        }),
        Some(choice) => {
            out.steps
                .extend(places_steps(c, e, choice, version)?.into_iter().map(alter));
        }
    }
    Ok(())
}

/// A field rename copied by a backfill.
fn rename_backfill_change(
    c: &Change,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    from: &str,
    field: &str,
    version: &str,
    out: &mut TriageOut,
) {
    let alter = |sql: String| alter_step(c, e, sql);
    match rename_backfill(c, e, live, from, field, version) {
        Err(r) => out.refused.push(*r),
        Ok((expand, b, close)) => {
            out.steps.extend(expand.into_iter().map(alter));
            if let Some(sql) = close {
                out.after.push(Step {
                    code: c.code(),
                    phase: Phase::Alter,
                    sql,
                    index: None,
                    constraint: None,
                    table: e.name.clone(),
                });
            }
            out.backfills.push(b);
        }
    }
}

/// A split or merge of fields (`map`).
fn map_fields_change(
    c: &Change,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    from: &[ordo_schema::Field],
    to: &[String],
    choices: &Choices,
    out: &mut TriageOut,
) {
    let alter = |sql: String| alter_step(c, e, sql);
    match map_step(c, e, live, from, to, choices) {
        Err(r) => out.refused.push(*r),
        Ok((expand, bfs, close, m)) => {
            out.steps.extend(expand.into_iter().map(alter));
            for sql in close {
                out.after.push(Step {
                    code: c.code(),
                    phase: Phase::Alter,
                    sql,
                    index: None,
                    constraint: None,
                    table: e.name.clone(),
                });
            }
            out.backfills.extend(bfs);
            out.maps.push(m);
        }
    }
}

/// The parts of an entity rename, split or move, or its refusal. One
/// helper for 3 arms that were the same.
fn take_entity_parts(parts: Result<EntityRenameParts, Box<Refused>>, out: &mut TriageOut) {
    match parts {
        Err(r) => out.refused.push(*r),
        Ok((s, b, a)) => {
            out.steps.extend(s);
            out.backfills.extend(b);
            out.after.extend(a);
        }
    }
}

/// A declared check, added not valid and then validated.
fn add_check_steps(
    c: &Change,
    e: &ordo_schema::Entity,
    object: &str,
    out: &mut TriageOut,
) -> Result<(), String> {
    let Some(chk) = e.checks.iter().find(|k| k.name == *object) else {
        return Err(format!("`{object}` is not a check `{}` declares", e.name));
    };
    let clause = ordo_schema::ddl::check_constraint(chk);
    let sql = format!(
        "ALTER TABLE {} ADD {clause};\n",
        ordo_schema::ddl::q(&e.name)
    );
    out.steps
        .extend(not_valid_then_validate(c, e, object, &sql));
    Ok(())
}

/// A required field a stored plan fills.
fn fill_change(
    c: &Change,
    e: &ordo_schema::Entity,
    field: &str,
    choices: &Choices,
    out: &mut TriageOut,
) {
    let alter = |sql: String| alter_step(c, e, sql);
    let fill = choices
        .fill_for(&e.name, field)
        .expect("matched just above");
    match backfill_step(c, e, field, fill) {
        Err(r) => out.refused.push(*r),
        Ok(b) => {
            if matches!(c, Change::AddRequiredField { .. }) {
                out.steps.push(alter(format!(
                    "ALTER TABLE {} ADD COLUMN {} {};\n",
                    ordo_schema::ddl::q(&e.name),
                    ordo_schema::ddl::q(&b.column),
                    b.column_ty
                )));
            }
            out.after.push(Step {
                code: c.code(),
                phase: Phase::Alter,
                sql: format!(
                    "ALTER TABLE {} ALTER COLUMN {} SET NOT NULL;\n",
                    ordo_schema::ddl::q(&e.name),
                    ordo_schema::ddl::q(&b.column)
                ),
                index: None,
                constraint: None,
                table: e.name.clone(),
            });
            out.backfills.push(b);
        }
    }
}

/// A seal, a blind index or a reindex in a stored plan, or its refusal.
/// One helper for 3 arms that were the same.
fn take_seal_step(
    c: &Change,
    e: &ordo_schema::Entity,
    step: Result<SealStep, Box<Refused>>,
    out: &mut TriageOut,
) {
    let alter = |sql: String| alter_step(c, e, sql);
    match step {
        Err(r) => out.refused.push(*r),
        Ok(SealStep {
            backfill: b,
            record,
            after: contract,
        }) => {
            out.steps.extend(record.into_iter().map(alter));
            out.steps.push(alter(format!(
                "ALTER TABLE {} ADD COLUMN IF NOT EXISTS {} bytea;\n",
                ordo_schema::ddl::q(&e.name),
                ordo_schema::ddl::q(&b.column),
            )));
            out.after.extend(contract.into_iter().map(|sql| Step {
                code: c.code(),
                phase: Phase::Alter,
                sql,
                index: None,
                constraint: None,
                table: e.name.clone(),
            }));
            out.backfills.push(b);
        }
    }
}

/// A new normalization outside a stored plan.
fn reindex_needs_stored_plan(c: &Change, entity: &str, field: &str) -> Refused {
    Refused {
        change: c.clone(),
        class: "reindex_needs_stored_plan",
        why: format!(
            "sealed `{entity}.{field}` changes its `normalize`. Every row's blind \
                 index is computed again under it by the backfill worker, with a key \
                 lease per space (plan-versions.md increment 13, B10). `ordo apply` does \
                 not run that. Store the version with `ordo apply --no-activate`, then \
                 run the step with `ordo evolve --from <version> --to <version> --run`"
        ),
        run: None,
    }
}

/// A new blind index outside a stored plan.
fn index_needs_stored_plan(c: &Change, entity: &str, field: &str) -> Refused {
    Refused {
        change: c.clone(),
        class: "index_needs_stored_plan",
        why: format!(
            "sealed `{entity}.{field}` gains a blind index. Every row's sealed value is \
             opened under its space's key and its index written by the backfill worker \
             (plan-versions.md increment 13). `ordo apply` does not run that. Store the \
             version with `ordo apply --no-activate`, then run the step with \
             `ordo evolve --from <version> --to <version> --run`"
        ),
        run: None,
    }
}

/// A field sealed outside a stored plan.
fn seal_needs_stored_plan(c: &Change, entity: &str, field: &str) -> Refused {
    Refused {
        change: c.clone(),
        class: "seal_needs_stored_plan",
        why: format!(
            "`{entity}.{field}` becomes sealed. Every row's plaintext is sealed under its \
             space's key by the backfill worker, then the plaintext column is dropped \
             (plan-versions.md increment 13). `ordo apply` does not run that. Store the \
             version with `ordo apply --no-activate`, then run the step with \
             `ordo evolve --from <version> --to <version> --run`"
        ),
        run: None,
    }
}

/// **Held to the close** (increment 11b part 4, `plan-backfill-dual-
/// writes.md` §4): in a step with dual writes the version before keeps
/// writing until the soaks close, so a unique or a check the new version
/// adds lands then, once the rows are checked against it.
fn hold_to_close(
    schema: &Schema,
    assessed: &[Assessed],
    choices: &Choices,
    backfills: &[BackfillStep],
    steps: &mut Vec<Step>,
    after: &mut Vec<Step>,
) -> Vec<Held> {
    let mut held = Vec::new();
    let dual = backfills
        .iter()
        .any(|b| b.sql.is_some() && b.sealing_from.is_none() && b.indexing_from.is_none());
    for a in assessed.iter().filter(|a| a.refused.is_empty()) {
        let Some(e) = schema.native(a.change.entity()) else {
            continue;
        };
        let stated = match &a.change {
            Change::AddUnique { object, .. }
            | Change::AddCompositeUnique { object, .. }
            | Change::AddCheck { object, .. } => choices.held.contains(object),
            _ => false,
        };
        if !dual && !stated {
            continue;
        }
        let h = match &a.change {
            Change::AddUnique {
                field,
                object,
                column,
                ..
            } => Held {
                entity: e.name.clone(),
                name: object.clone(),
                kind: HeldKind::Unique {
                    fields: vec![field.clone()],
                    columns: vec![column.clone()],
                    distinct_nulls: e.field(field).is_some_and(|f| f.indexed),
                },
            },
            Change::AddCompositeUnique { key, object, .. } => Held {
                entity: e.name.clone(),
                name: object.clone(),
                kind: HeldKind::Unique {
                    fields: key.clone(),
                    columns: resolve_columns(schema, &e.name, key),
                    distinct_nulls: false,
                },
            },
            Change::AddCheck {
                object,
                source,
                sql,
                ..
            } => Held {
                entity: e.name.clone(),
                name: object.clone(),
                kind: HeldKind::Check {
                    source: source.clone(),
                    sql: sql.clone(),
                },
            },
            _ => continue,
        };
        // Its statements, when the triage made them, wait for the close.
        let code = a.change.code();
        let named = ordo_schema::ddl::q(&h.name);
        let mine = |s: &Step| s.code == code && s.table == e.name && s.sql.contains(&named);
        if !steps.iter().any(mine) {
            continue;
        }
        let (moved, kept): (Vec<Step>, Vec<Step>) =
            std::mem::take(steps).into_iter().partition(mine);
        *steps = kept;
        after.extend(moved);
        held.push(h);
    }
    held
}

/// The statements of a declared rename (§5 B4, `plan-syntax-additions.md`
/// §5), as `ordo apply` makes it: the new column, open to nulls; the old
/// column's values copied into it; then the new column's `NOT NULL`. The
/// old column is kept with its `NOT NULL`, so the version before still
/// loads over this database and a rollback by `ordo apply` is not refused.
/// The serving version still reads it until its tenants move. Never
/// `ALTER … RENAME`, which would drift the serving version the instant it
/// landed. The new column's unique, reference and value set are their own
/// changes in the same step.
///
/// **No write is lost between the copy and the pin switch.** Both
/// versions' writes reach both columns through the host's dual writes
/// (increment 11a, [`crate::dual_writes::rename_overlays`]): a write on the
/// version before also sets the new column from the old one, and a write
/// on the new version sets the old column from the new one, each in the
/// write's own transaction. An insert that does not name a required
/// column takes its default first: the old column keeps its own, or gets
/// the new field's when it has none (`prev_default_required` refuses a
/// rename with neither).
pub fn rename_field_steps(
    e: &ordo_schema::Entity,
    live: &LiveShape,
    from: &str,
    field: &str,
    version: &str,
) -> Result<Vec<String>, String> {
    let Some(f) = e.field(field) else {
        return Err(format!("`{}.{field}` is not declared", e.name));
    };
    let mut open = e.clone();
    for g in open.fields.iter_mut().filter(|g| g.name == field) {
        g.optional = true;
    }
    let of = open
        .field(field)
        .ok_or_else(|| format!("`{}.{field}` is not declared", e.name))?;
    let mut out = rename_recorded(e, f, from, version);
    out.extend(
        ordo_schema::ddl::add_column(&open, of)
            .map_err(|x| format!("{}: {}", x.code, x.message))?,
    );
    out.extend(rename_old_default(e, f, live, from)?);
    let t = ordo_schema::ddl::q(&e.name);
    let new = ordo_schema::ddl::q(&f.column());
    let old = ordo_schema::ddl::q(from);
    out.push(format!("UPDATE {t} SET {new} = {old};\n"));
    if !f.optional {
        out.push(format!(
            "ALTER TABLE {t} ALTER COLUMN {new} SET NOT NULL;\n"
        ));
    }
    Ok(out)
}

/// **The rename recorded in the database it changes** (`$renames`,
/// [`ordo_exec::overlay::RENAMES_DDL`]), before its new column: the table,
/// its exclusive lock, and the rename's row. The lock waits for every write
/// that read the table before it, and every write after reads the row, so
/// no write lands between the new column and its dual writes, whatever a
/// node has read. [`execute`] runs these first in the step's transaction,
/// before any table's lock, in the order every write takes them.
fn rename_recorded(
    e: &ordo_schema::Entity,
    f: &ordo_schema::Field,
    from: &str,
    version: &str,
) -> Vec<String> {
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    vec![
        format!("{};\n", ordo_exec::overlay::RENAMES_DDL),
        "LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n".to_string(),
        format!(
            "INSERT INTO \"$renames\" (\"entity\", \"from\", \"field\", \"column\", \"version\") \
             VALUES ({}, {}, {}, {}, {}) ON CONFLICT (\"entity\", \"from\") DO UPDATE SET \
             \"field\" = EXCLUDED.\"field\", \"column\" = EXCLUDED.\"column\", \
             \"version\" = EXCLUDED.\"version\";\n",
            lit(&e.name),
            lit(from),
            lit(&f.name),
            lit(&f.column()),
            lit(version)
        ),
    ]
}

/// **An entity rename** (`(prev: from)`, §5 B4): the new table made as the
/// program declares it, every row of the old one copied into it, and both
/// kept current until the rename lands. The step:
///
/// - records the rename in `$renames` (empty `field`), under its exclusive
///   lock, first: every write after it copies what it writes into the
///   other name's table (`ordo_exec::overlay::entity_mirrors`), and every
///   write before it has committed;
/// - makes the new table, copies the rows, then its uniques and indexes;
/// - adds the new table's references `NOT VALID`, validated after the
///   step, so the order the rows were copied in never matters;
/// - makes each reference another table holds into the old table checked
///   at commit (`DEFERRABLE INITIALLY DEFERRED`): a write by the new
///   version adds its row to the new table, and the dual write adds it to
///   the old one only after the write's own statements.
///
/// The old table is kept whole, so the version before still serves over
/// the database and a revert is a pin switch. The rename lands at a soak's
/// close, or when a version drops the mark ([`land_entity_rename`]).
///
/// Refused: a sealed field (`rename_entity_sealed`: its ciphertext is
/// bound to the entity's name), and a column the old table does not hold
/// (`rename_entity_reshaped`: rename in one version, change the fields in
/// the next). Ids keep the key they were minted with.
fn rename_entity_steps(
    c: &Change,
    schema: &Schema,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    from: &str,
    version: &str,
    choices: &Choices,
) -> Result<EntityRenameParts, Box<Refused>> {
    let refuse = |class: &'static str, why: String| -> Box<Refused> {
        Box::new(Refused {
            change: c.clone(),
            class,
            why,
            run: None,
        })
    };
    if let Some(f) = e.fields.iter().find(|f| f.sealed || f.private) {
        return Err(refuse(
            "rename_entity_sealed",
            format!(
                "`{}.{}` is sealed, and a sealed value is bound to its entity's name, so a copy \
                 under `{}` could not be opened. Keep the name `{from}`, or unseal `{}` in a \
                 version before the rename",
                e.name, f.name, e.name, f.name
            ),
        ));
    }
    if e.acl_levels.is_some() {
        return Err(refuse(
            "rename_entity_acl",
            format!(
                "`{}` declares `acl`, whose access rows live in an entity named after it \
                 (`{from}Access`). Renaming it would leave every share behind under the old \
                 name. Keep the name `{from}`",
                e.name
            ),
        ));
    }
    let Some(old) = live.table(from) else {
        return Err(refuse(
            "mapping_invalid",
            format!("the database holds no table `{from}` to rename"),
        ));
    };
    let columns: Vec<String> = ordo_schema::ddl::physical_columns(e)
        .into_iter()
        .map(|c| c.name)
        .collect();
    let missing: Vec<String> = columns
        .iter()
        .filter(|c| !old.columns.contains_key(*c))
        .map(|c| format!("`{c}`"))
        .collect();
    if !missing.is_empty() {
        return Err(refuse(
            "rename_entity_reshaped",
            format!(
                "`{}` declares {} that `{from}` does not hold. Both names hold the same rows \
                 while the rename runs, so the step that renames an entity keeps its fields. \
                 Rename it in one version, and change its fields in the next",
                e.name,
                missing.join(", ")
            ),
        ));
    }
    let ddl_err = |x: ordo_schema::SchemaError| {
        refuse("mapping_invalid", format!("{}: {}", x.code, x.message))
    };
    let step = |phase: Phase, table: &str, sql: String| Step {
        code: c.code(),
        phase,
        sql,
        index: None,
        constraint: None,
        table: table.to_string(),
    };
    // Parts split off the entity in the same step take some of its
    // columns: both names then hold only the columns the new one declares,
    // and the rename's row names them for the mirrors.
    let shared = (ordo_schema::prev::split_whole(schema, from) == Some(e.name.as_str()))
        .then_some(columns.as_slice());
    if shared.is_some() {
        // Each column of the old table goes to the new name or to a part:
        // one neither declares would be left behind with the old table.
        let parts: Vec<String> = schema
            .prev
            .iter()
            .filter(|m| m.field.is_none() && m.prev == [from.to_string()] && m.entity != e.name)
            .filter_map(|m| schema.native(&m.entity))
            .flat_map(|p| p.declared().map(|f| f.column()).collect::<Vec<_>>())
            .collect();
        let left: Vec<String> = ordo_schema::ddl::physical_columns(e)
            .into_iter()
            .map(|c| c.name)
            .chain(parts)
            .collect();
        let behind: Vec<String> = old
            .columns
            .keys()
            .filter(|c| !left.contains(c) && !c.starts_with('$'))
            .map(|c| format!("`{c}`"))
            .collect();
        if !behind.is_empty() {
            return Err(refuse(
                "rename_entity_reshaped",
                format!(
                    "`{from}` becomes `{}` and parts split off it, and neither holds {}. A split \
                     moves fields as they are, and a rename keeps them. Declare each in `{}` or \
                     in a part, and drop it in the next version",
                    e.name,
                    behind.join(", "),
                    e.name
                ),
            ));
        }
    }
    let mut out: Vec<Step> = entity_rename_recorded(&e.name, from, version, shared)
        .into_iter()
        .map(|sql| step(Phase::Alter, &e.name, sql))
        .collect();
    out.push(step(
        Phase::Table,
        &e.name,
        ordo_schema::ddl::create_table(e).map_err(ddl_err)?,
    ));
    // `ordo apply` copies in the step. A stored step copies with the
    // backfill worker, in chunks, while `$renames` keeps every row written
    // meanwhile current in both tables.
    // **Only a stored step renames an entity**: its copy runs in chunks with
    // the backfill worker while `$renames` keeps every write current in
    // both tables. `ordo apply` runs no worker, and a copy in its step would
    // hold every write for its length.
    if !choices.renames_backfill {
        return Err(refuse(
            "rename_entity_needs_stored_plan",
            format!(
                "`{}` renames `{from}`. The rows are copied in chunks by the backfill worker, \
                 with every write kept in both tables meanwhile. `ordo apply` does not run that. \
                 Store the version with `ordo apply --no-activate`, then run the step with \
                 `ordo evolve --from <version> --to <version> --run`, or move tenants with \
                 `ordo evolve --tenant <id>`",
                e.name
            ),
        ));
    }
    let stored = true;
    let copy = vec![BackfillStep {
        code: c.code(),
        entity: e.name.clone(),
        field: String::new(),
        column: String::new(),
        column_ty: String::new(),
        mapping: FillMapping::Copy(from.to_string()),
        sql: None,
        audit: ordo_commandlog::BackfillAudit::Summarised,
        sealing_from: None,
        kept_plaintext: None,
        fallback_sql: None,
        indexing_from: None,
    }];
    let mut later = Vec::new();
    for f in &e.fields {
        out.extend(ordo_schema::ddl::unique(e, f).map(|sql| step(Phase::Alter, &e.name, sql)));
    }
    for key in &e.unique_keys {
        out.extend(
            ordo_schema::ddl::composite_unique(e, key)
                .map_err(ddl_err)?
                .map(|sql| step(Phase::Alter, &e.name, sql)),
        );
    }
    for key in &e.all_indexes() {
        out.extend(
            ordo_schema::ddl::index(e, key, false)
                .map_err(ddl_err)?
                .map(|sql| step(Phase::Alter, &e.name, sql)),
        );
    }
    for f in &e.fields {
        if let Some(sql) = ordo_schema::ddl::foreign_key(schema, e, f) {
            // A reference into the table being copied (its own tree) waits
            // for the copy: a chunk may hold a row before its parent.
            let into_itself =
                matches!(&f.ty, ordo_schema::FieldTy::Ref { target, .. } if *target == e.name);
            if stored && into_itself {
                later.push(sql);
                continue;
            }
            out.extend(not_valid_then_validate(
                c,
                e,
                &format!("{}${}$fk", e.name, f.name),
                &sql,
            ));
        }
    }
    for (g, fk) in references_into(schema, &e.name) {
        if live.table(&g).is_some_and(|t| t.constraints.contains(&fk)) {
            out.push(step(
                Phase::Alter,
                &g,
                format!(
                    "ALTER TABLE {} ALTER CONSTRAINT {} DEFERRABLE INITIALLY DEFERRED;\n",
                    ordo_schema::ddl::q(&g),
                    ordo_schema::ddl::q(&fk)
                ),
            ));
        }
    }
    let after = later
        .into_iter()
        .map(|sql| step(Phase::Alter, &e.name, sql))
        .collect();
    Ok((out, copy, after))
}

/// **An entity split** (B13; `forward-gaps` ask 8, owner: *"declared
/// correspondence tool based on prev"*): `part (prev: whole)` while `whole`
/// stays declared. The step:
///
/// - records the split in `$renames` (`field` [`ordo_exec::overlay::SPLIT_FIELD`],
///   `column` the link, `split` the part's key and moved columns), under its
///   exclusive lock, first: every write after it keeps both shapes current
///   (`ordo_exec::overlay::split_mirrors`);
/// - makes the part's table, its uniques and indexes, and its references
///   `NOT VALID` then validated, the link checked at commit
///   (`DEFERRABLE INITIALLY DEFERRED`) so the version before can delete a
///   whole row and the overlay its part row after;
/// - copies one part row per whole row with the backfill worker, in
///   chunks: the rule `--correspond <part>.<link>` states.
///
/// The whole keeps the moved columns, kept current, orphaned at the close,
/// when the link is checked at once again.
///
/// Refused, each naming the fix: no stored plan (`split_needs_stored_plan`);
/// no rule (`split_rule_required`); a link that is not `-> whole owned
/// unique` and required (`split_entity_link`); a part field the whole does
/// not hold the same way, or a moved field the whole still declares
/// (`split_entity_reshaped`); a sealed or file field (`split_entity_sealed`);
/// a moved field required with no default (`split_default_required`: the
/// new version's inserts of the whole do not name it); a part that is a
/// tree, or has `acl` while the whole has none (`split_entity_acl`); a
/// level of the whole a part with `acl` does not hold the same way
/// (`split_acl_level`). A part with `acl` of its own starts with a copy of
/// each grant of its whole row ([`part_access`]).
fn split_entity_steps(
    c: &Change,
    schema: &Schema,
    e: &ordo_schema::Entity,
    whole: &str,
    moved: &[ordo_schema::Field],
    version: &str,
    choices: &Choices,
) -> Result<EntityRenameParts, Box<Refused>> {
    let refuse = |class: &'static str, why: String| -> Box<Refused> {
        Box::new(Refused {
            change: c.clone(),
            class,
            why,
            run: None,
        })
    };
    let part = &e.name;
    // The whole as the new version names it: itself, or the entity this
    // step renames it to (owner, 2026-11-29).
    let whole_as = ordo_schema::prev::split_whole(schema, whole).unwrap_or(whole);
    let candidate = e
        .fields
        .iter()
        .find(|f| matches!(&f.ty, ordo_schema::FieldTy::Ref { target, .. } if target == whole_as))
        .map(|f| f.name.clone())
        .unwrap_or_else(|| whole_as.to_string());
    if !choices.renames_backfill {
        return Err(refuse(
            "split_needs_stored_plan",
            format!(
                "`{part}` is split off `{whole}`. Its rows are copied in chunks by the backfill \
                 worker, with every write kept in both shapes meanwhile. `ordo apply` does not \
                 run that. Store the version with `ordo apply --no-activate`, then move tenants \
                 with `ordo evolve --from <version> --to <version> --correspond \
                 {part}.{candidate}` and `ordo evolve --tenant <id>`"
            ),
        ));
    }
    let Some(link_name) = choices.correspond.get(part) else {
        return Err(refuse(
            "split_rule_required",
            format!(
                "`{part}` takes its rows from `{whole}`, and Ordo does not guess how they \
                 correspond. State it: `--correspond {part}.{candidate}`, one `{part}` row per \
                 `{whole}` row, its `{candidate}` naming it"
            ),
        ));
    };
    if let Some(r) = choices.rules_for(part).first() {
        return Err(refuse(
            "correspond_rule_not_built",
            format!(
                "`{}`: a split makes one `{part}` row per `{whole}` row, so a pick or a \
                 condition has nothing to choose from. State the plain rule: `--correspond \
                 {part}.{link_name}`",
                r.text()
            ),
        ));
    }
    let link_fix =
        format!("declare the link in `{part}`: `{link_name} -> {whole_as} owned unique`, required");
    let Some(link) = e.field(link_name) else {
        return Err(refuse(
            "split_entity_link",
            format!("`{part}` declares no `{link_name}`; {link_fix}"),
        ));
    };
    let owned_ref = matches!(&link.ty,
        ordo_schema::FieldTy::Ref { target, owned: true, .. } if target == whole_as);
    if !owned_ref || !link.unique || link.optional {
        return Err(refuse(
            "split_entity_link",
            format!(
                "`{part}.{link_name}` must name one `{whole}` row each, and be part of it: \
                 {link_fix}"
            ),
        ));
    }
    if e.is_tree {
        return Err(refuse(
            "split_entity_acl",
            format!(
                "`{part}` is a tree. A part takes its access from `{whole}` through its owned \
                 link. Drop the tree from `{part}` in this version"
            ),
        ));
    }
    let whole_now = schema.native(whole);
    let access = match &e.acl_levels {
        None => None,
        Some(levels) => Some(
            part_access(schema, whole, whole_now, part, levels)
                .map_err(|(class, why)| refuse(class, why))?,
        ),
    };
    let mut columns = Vec::new();
    let mut cleared = Vec::new();
    for f in e.declared().filter(|f| f.name != *link_name) {
        let Some(was) = moved.iter().find(|m| m.name == f.name) else {
            return Err(refuse(
                "split_entity_reshaped",
                format!(
                    "`{part}.{}` is not a field of `{whole}` in the version serving now. A split \
                     moves fields as they are. Split them in this version, and add or change \
                     fields in the next",
                    f.name
                ),
            ));
        };
        if f.sealed || f.private || was.sealed || f.is_content() {
            return Err(refuse(
                "split_entity_sealed",
                format!(
                    "`{whole}.{}` is sealed or a file. A sealed value is bound to its entity, \
                     and a file's handle to its row, so neither moves into `{part}`. Keep it in \
                     `{whole}`",
                    f.name
                ),
            ));
        }
        let ty = |x: &ordo_schema::Field| {
            (
                ordo_schema::ddl::column_ty(x),
                x.text_max,
                x.optional,
                x.ty.clone(),
            )
        };
        if ty(f) != ty(was) {
            return Err(refuse(
                "split_entity_reshaped",
                format!(
                    "`{part}.{}` is not declared as `{whole}.{}` was (its type or whether it is \
                     optional). A split moves fields as they are; change them in the next \
                     version",
                    f.name, f.name
                ),
            ));
        }
        if whole_now.is_some_and(|w| w.field(&f.name).is_some()) {
            return Err(refuse(
                "split_entity_reshaped",
                format!(
                    "`{whole}.{}` is still declared, so `{part}.{}` would copy it, not move it. \
                     Remove it from `{whole}`",
                    f.name, f.name
                ),
            ));
        }
        let default = ordo_schema::ddl::column_default(was)
            .map_err(|x| refuse("mapping_invalid", format!("{}: {}", x.code, x.message)))?;
        if !was.optional && default.is_none() {
            return Err(refuse(
                "split_default_required",
                format!(
                    "`{whole}.{}` is required with no default. While both versions write, the \
                     new version's inserts of `{whole}` do not name it, and the version before \
                     would read a value nobody wrote. Give it a default, or make it optional, in \
                     a version before this one",
                    f.name
                ),
            ));
        }
        cleared.push(serde_json::json!([
            was.column(),
            default.unwrap_or_else(|| "NULL".into())
        ]));
        columns.push(f.column());
    }
    let ddl_err = |x: ordo_schema::SchemaError| {
        refuse("mapping_invalid", format!("{}: {}", x.code, x.message))
    };
    let step = |phase: Phase, table: &str, sql: String| Step {
        code: c.code(),
        phase,
        sql,
        index: None,
        constraint: None,
        table: table.to_string(),
    };
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let mut shape = serde_json::json!({
        "key": e.key, "columns": columns, "cleared": cleared,
    });
    // Present only on a part with `acl` of its own: the forward mirror
    // copies each grant on the whole to the part.
    if let Some(a) = &access {
        shape["access"] = a.to_json();
        if let Some(step) = &choices.step {
            shape["step"] = step.as_str().into();
        }
    }
    let shape = shape.to_string();
    let mut out: Vec<Step> = [
        format!("{};\n", ordo_exec::overlay::RENAMES_DDL),
        "ALTER TABLE \"$renames\" ADD COLUMN IF NOT EXISTS \"split\" text;\n".to_string(),
        "LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n".to_string(),
        format!(
            "INSERT INTO \"$renames\" (\"entity\", \"from\", \"field\", \"column\", \
             \"version\", \"split\") VALUES ({}, {}, {}, {}, {}, {}) ON CONFLICT (\"entity\", \
             \"from\") DO UPDATE SET \"version\" = EXCLUDED.\"version\", \
             \"split\" = EXCLUDED.\"split\";\n",
            lit(part),
            lit(whole),
            lit(ordo_exec::overlay::SPLIT_FIELD),
            lit(&link.column()),
            lit(version),
            lit(&shape)
        ),
    ]
    .into_iter()
    .map(|sql| step(Phase::Alter, part, sql))
    .collect();
    out.push(step(
        Phase::Table,
        part,
        ordo_schema::ddl::create_table(e).map_err(ddl_err)?,
    ));
    for f in &e.fields {
        out.extend(ordo_schema::ddl::unique(e, f).map(|sql| step(Phase::Alter, part, sql)));
    }
    for key in &e.unique_keys {
        out.extend(
            ordo_schema::ddl::composite_unique(e, key)
                .map_err(ddl_err)?
                .map(|sql| step(Phase::Alter, part, sql)),
        );
    }
    for key in &e.all_indexes() {
        out.extend(
            ordo_schema::ddl::index(e, key, false)
                .map_err(ddl_err)?
                .map(|sql| step(Phase::Alter, part, sql)),
        );
    }
    let link_fk = format!("{part}${link_name}$fk");
    for f in &e.fields {
        if let Some(sql) = ordo_schema::ddl::foreign_key(schema, e, f) {
            let sql = if f.name == *link_name {
                format!(
                    "{} DEFERRABLE INITIALLY DEFERRED;\n",
                    sql.trim_end().trim_end_matches(';')
                )
            } else {
                sql
            };
            out.extend(not_valid_then_validate(
                c,
                e,
                &format!("{part}${}$fk", f.name),
                &sql,
            ));
        }
    }
    let copy = vec![BackfillStep {
        code: c.code(),
        entity: part.clone(),
        field: String::new(),
        column: link.column(),
        column_ty: String::new(),
        mapping: FillMapping::Part {
            whole: whole.to_string(),
            link: link.column(),
            key: e.key.clone(),
            access: access.clone(),
        },
        sql: None,
        audit: ordo_commandlog::BackfillAudit::Summarised,
        sealing_from: None,
        kept_plaintext: None,
        fallback_sql: None,
        indexing_from: None,
    }];
    // At the close the link is checked at once again, as declared.
    let after = vec![step(
        Phase::Alter,
        part,
        format!(
            "ALTER TABLE {} ALTER CONSTRAINT {} NOT DEFERRABLE;\n",
            ordo_schema::ddl::q(part),
            ordo_schema::ddl::q(&link_fk)
        ),
    )];
    Ok((out, copy, after))
}

/// **The grants a part with `acl` of its own starts with** (owner,
/// 2026-11-29, board `versions-remainders-the-build-left-with` ask 6): a
/// copy of each access row of its whole row, the same member and level.
/// Refused by name: a whole with no `acl` (`split_entity_acl`: there is
/// nothing to copy, and each part row would start with no access rows); a
/// level of the whole the part does not declare, or declares at another
/// place, so it would confer more or less (`split_acl_level`).
fn part_access(
    schema: &Schema,
    whole: &str,
    whole_now: Option<&ordo_schema::Entity>,
    part: &str,
    levels: &[String],
) -> Result<ordo_exec::overlay::PartAccess, (&'static str, String)> {
    let Some(whole_levels) = whole_now.and_then(|w| w.acl_levels.as_ref()) else {
        return Err((
            "split_entity_acl",
            format!(
                "`{part}` declares `acl` and `{whole}` has none in this version, so there are no \
                 grants to copy and each `{part}` row would start with no access rows. Drop \
                 `acl` from `{part}`: it takes its access from `{whole}` through its owned link"
            ),
        ));
    };
    // What a level confers is its place in the ladder: the first reads,
    // the second writes, the last administers (DL §acl).
    let rights = |ladder: &[String], level: &str| -> Option<&'static str> {
        let at = ladder.iter().position(|l| l == level)?;
        let admin = ladder.len().saturating_sub(1);
        Some(if at == admin {
            "administers"
        } else if at >= admin.min(1) {
            "writes"
        } else {
            "reads"
        })
    };
    let ladder = format!("acl ({})", whole_levels.join(", "));
    for level in whole_levels {
        let was = rights(whole_levels, level).unwrap_or("reads");
        match rights(levels, level) {
            None => {
                return Err((
                    "split_acl_level",
                    format!(
                        "`{whole}` grants `{level}`, and `{part}` declares no level `{level}`, so \
                         a copied grant would hold a level `{part}` does not have. Declare it: \
                         `{ladder}` on `{part}`"
                    ),
                ))
            }
            Some(now) if now != was => {
                return Err((
                    "split_acl_level",
                    format!(
                        "`{level}` {was} on `{whole}` and {now} on `{part}`: a level confers by \
                         its place in the ladder, so a copied grant would confer more or less \
                         than it did. Declare `{part}`'s levels in the same places: `{ladder}`"
                    ),
                ))
            }
            Some(_) => {}
        }
    }
    let back = |root: &str, table: &str| -> Option<String> {
        let name = root.strip_suffix('s').unwrap_or(root);
        Some(schema.native(table)?.field(name)?.column())
    };
    let (from, to) = (format!("{whole}Access"), format!("{part}Access"));
    let missing = || {
        (
            "split_entity_acl",
            format!("`{part}`'s or `{whole}`'s access entity is not in this version"),
        )
    };
    Ok(ordo_exec::overlay::PartAccess {
        from_link: back(whole, &from).ok_or_else(missing)?,
        to_link: back(part, &to).ok_or_else(missing)?,
        key: schema.native(&to).ok_or_else(missing)?.key.clone(),
        from,
        to,
    })
}

/// **A move from another entity, or an entity merge** (B14; `forward-gaps`
/// asks 7 and 8, owner: *"dev named"*, *"declared correspondence tool based
/// on prev"*): fields of `e` each `prev(<source>.<field>)`. The rule is the
/// stored plan's `--correspond <source>.<link>`: each `source` row gives its
/// values to the `e` row its link names. The built link is the one a split
/// makes, `-> e owned unique` and required, so the rows pair one to one.
/// The step:
///
/// - records the move in `$renames` (`field` [`ordo_exec::overlay::MERGE_FIELD`],
///   `column` the link, `split` the source's key, the moved columns, what
///   each becomes in `e` when its source row goes, and whether it is a
///   merge), under its exclusive lock, first: every write after it keeps
///   both shapes current (`ordo_exec::overlay::split_mirrors`);
/// - adds the moved columns to `e`, open to nulls, each with its default;
/// - copies each source row's values with the backfill worker, in chunks.
///
/// A required moved column's `NOT NULL` lands at the close. An entity merge
/// (the source is gone) keeps the source table, kept current by the new
/// version's writes, so a revert in the soak loses nothing; it is orphaned
/// at the close. A move whose source stays is one way: a value the new
/// version gives an `e` row with no source row has no place in the version
/// before, so the step needs `--one-way`, and the old columns are orphaned
/// at the close.
///
/// Refused, each naming the fix: `move_needs_stored_plan`,
/// `move_rule_required`, `move_link` (no link from the source to `e`, or not
/// `owned unique` and required), `move_rule_not_built` (a link to `e` that
/// is not unique: several source rows per row, `forward-gaps` ask 7),
/// `move_reshaped`, `move_sealed`, `move_ref_not_built`,
/// `move_column_orphaned`, `move_default_required`, `move_acl`,
/// `one_way_unconfirmed`.
#[allow(clippy::too_many_arguments)]
fn move_steps(
    c: &Change,
    schema: &Schema,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    source: &ordo_schema::Entity,
    moved: &[ordo_schema::Field],
    merge: bool,
    version: &str,
    choices: &Choices,
) -> Result<EntityRenameParts, Box<Refused>> {
    let refuse = |class: &'static str, why: String| -> Box<Refused> {
        Box::new(Refused {
            change: c.clone(),
            class,
            why,
            run: None,
        })
    };
    let (into, from) = (&e.name, &source.name);
    let is_link = |f: &ordo_schema::Field| matches!(&f.ty, ordo_schema::FieldTy::Ref { target, .. } if target == into);
    let candidate = source
        .fields
        .iter()
        .find(|f| is_link(f))
        .map(|f| f.name.clone())
        .unwrap_or_else(|| into.to_string());
    let what = if merge {
        format!("`{from}` merges into `{into}`")
    } else {
        format!("fields of `{from}` move to `{into}`")
    };
    if !choices.renames_backfill {
        return Err(refuse(
            "move_needs_stored_plan",
            format!(
                "{what}. Its values are copied in chunks by the backfill worker, with every \
                 write kept in both shapes meanwhile. `ordo apply` does not run that. Store the \
                 version with `ordo apply --no-activate`, then move tenants with `ordo evolve \
                 --from <version> --to <version> --correspond {from}.{candidate}` and `ordo \
                 evolve --tenant <id>`"
            ),
        ));
    }
    // Into the many side: the rule names a link of `into` to `from`, and
    // which of its rows take the values.
    let back = e
        .fields
        .iter()
        .find(|f| matches!(&f.ty, ordo_schema::FieldTy::Ref { target, .. } if target == from));
    if let (None, Some(link_name)) = (choices.correspond.get(from), choices.correspond.get(into)) {
        let rules = choices.rules_for(into);
        let Some(link) = e.field(link_name).filter(
            |f| matches!(&f.ty, ordo_schema::FieldTy::Ref { target, .. } if target == from),
        ) else {
            return Err(refuse(
                "move_link",
                format!(
                    "`{into}.{link_name}` is not a link to `{from}`. A rule names the link that \
                     pairs the rows: `--correspond {into}.<link> all`, the link `-> {from} \
                     owned`, required"
                ),
            ));
        };
        if rules.is_empty() {
            return Err(refuse(
                "move_rule_required",
                format!(
                    "{what}, and several `{into}` rows may name one `{from}` row. Name which of \
                     them take its values: `--correspond \"{into}.{link_name} all\"`, or \
                     `first by <field>` or `latest by <field>` in place of `all`"
                ),
            ));
        }
        return pick_move_steps(
            c, schema, e, live, source, moved, merge, version, choices, link, &rules, true,
        );
    }
    let Some(link_name) = choices.correspond.get(from) else {
        let hint = match (source.fields.iter().find(|f| is_link(f)), back) {
            (None, Some(b)) => format!(
                "`--correspond \"{into}.{} all\"`, every `{into}` row taking the values of the \
                 `{from}` row it names, or `first by <field>` or `latest by <field>` in place of \
                 `all`",
                b.name
            ),
            _ => format!(
                "`--correspond {from}.{candidate}`, each `{from}` row into the `{into}` row its \
                 `{candidate}` names"
            ),
        };
        return Err(refuse(
            "move_rule_required",
            format!(
                "{what}, and Ordo does not guess which `{into}` row each `{from}` row's values \
                 go to. State it: {hint}"
            ),
        ));
    };
    let link_fix = format!(
        "in a version before this one, declare the link in `{from}`: `{link_name} -> {into} \
         owned unique`, required"
    );
    let Some(link) = source.field(link_name) else {
        return Err(refuse(
            "move_link",
            format!("`{from}` declares no `{link_name}` in the version serving now; {link_fix}"),
        ));
    };
    if !is_link(link) {
        return Err(refuse(
            "move_link",
            format!(
                "`{from}.{link_name}` is not a link to `{into}`. The rule built pairs each \
                 `{from}` row with the `{into}` row its link names, `-> {into} owned unique`"
            ),
        ));
    }
    let rules = choices.rules_for(from);
    if !link.unique {
        if rules.is_empty() {
            return Err(refuse(
                "move_rule_required",
                format!(
                    "`{from}.{link_name}` is not unique, so several `{from}` rows may name one \
                     `{into}` row. Name which one gives the values: `--correspond \
                     \"{from}.{link_name} latest by <field>\"`, or `first by <field>`, the \
                     field ordering the rows"
                ),
            ));
        }
        return pick_move_steps(
            c, schema, e, live, source, moved, merge, version, choices, link, &rules, false,
        );
    }
    if let Some(r) = rules.first() {
        return Err(refuse(
            "correspond_rule_not_built",
            format!(
                "`{}`: `{from}.{link_name}` is unique, so each `{into}` row has at most one \
                 `{from}` row, and a pick or a condition has nothing to choose from. State the \
                 plain rule: `--correspond {from}.{link_name}`",
                r.text()
            ),
        ));
    }
    let owned = matches!(&link.ty, ordo_schema::FieldTy::Ref { owned: true, .. });
    if !owned || link.optional {
        return Err(refuse(
            "move_link",
            format!(
                "`{from}.{link_name}` must name one `{into}` row each, and be part of it: \
                 {link_fix}"
            ),
        ));
    }
    if source.acl_levels.is_some() || source.is_tree {
        return Err(refuse(
            "move_acl",
            format!(
                "`{from}` declares `acl` or is a tree, and its rows' access would not follow \
                 the values into `{into}`. Drop it from `{from}` in a version before this one"
            ),
        ));
    }
    if merge {
        // A merge moves every field: one left behind would be dropped.
        if let Some(left) = source
            .declared()
            .find(|f| f.name != *link_name && !moved.iter().any(|m| m.name == f.name))
        {
            return Err(refuse(
                "move_reshaped",
                format!(
                    "`{from}` is gone and `{from}.{}` does not move into `{into}`. A merge moves \
                     every field: mark it `prev({from}.{})` in `{into}`, or remove it from \
                     `{from}` in a version before this one",
                    left.name, left.name
                ),
            ));
        }
    }
    let MovedColumns {
        columns,
        cleared,
        expand,
        close,
    } = move_columns(c, schema, e, live, from, moved, merge, merge)?;
    if !merge && !choices.one_way {
        return Err(refuse(
            "one_way_unconfirmed",
            format!(
                "`{from}` stays, so a value the new version gives a `{into}` row that no `{from}` \
                 row names has no place in the version before, and a revert in the soak could \
                 lose it. Accept this one way change with `--one-way`; revert then requires \
                 this or manual intervention. A merge (`{from}` removed, every field moved) \
                 keeps both shapes and reverts"
            ),
        ));
    }
    let step = |phase: Phase, table: &str, sql: String| Step {
        code: c.code(),
        phase,
        sql,
        index: None,
        constraint: None,
        table: table.to_string(),
    };
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let shape = serde_json::json!({
        "key": source.key, "columns": columns, "cleared": cleared, "merge": merge,
    })
    .to_string();
    let mut out: Vec<Step> = [
        format!("{};\n", ordo_exec::overlay::RENAMES_DDL),
        "ALTER TABLE \"$renames\" ADD COLUMN IF NOT EXISTS \"split\" text;\n".to_string(),
        "LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n".to_string(),
        format!(
            "INSERT INTO \"$renames\" (\"entity\", \"from\", \"field\", \"column\", \
             \"version\", \"split\") VALUES ({}, {}, {}, {}, {}, {}) ON CONFLICT (\"entity\", \
             \"from\") DO UPDATE SET \"version\" = EXCLUDED.\"version\", \
             \"split\" = EXCLUDED.\"split\";\n",
            lit(from),
            lit(into),
            lit(ordo_exec::overlay::MERGE_FIELD),
            lit(&link.column()),
            lit(version),
            lit(&shape)
        ),
    ]
    .into_iter()
    .map(|sql| step(Phase::Alter, into, sql))
    .collect();
    out.extend(expand.into_iter().map(|sql| step(Phase::Alter, into, sql)));
    // After a merge the new version deletes a row of `into` with no
    // knowledge of `from`, and the overlay deletes the `from` row naming it
    // after: the link is checked at commit until the close drops it.
    if merge {
        out.push(step(
            Phase::Alter,
            from,
            format!(
                "ALTER TABLE {} ALTER CONSTRAINT {} DEFERRABLE INITIALLY DEFERRED;\n",
                ordo_schema::ddl::q(from),
                ordo_schema::ddl::q(&format!("{from}${link_name}$fk"))
            ),
        ));
    }
    let copy = vec![BackfillStep {
        code: c.code(),
        entity: into.clone(),
        field: from.clone(),
        column: columns.first().cloned().unwrap_or_default(),
        column_ty: String::new(),
        mapping: FillMapping::Merge {
            from: from.clone(),
            link: link.column(),
            key: source.key.clone(),
            columns: columns.clone(),
            merge,
            pick: None,
        },
        sql: None,
        audit: ordo_commandlog::BackfillAudit::Summarised,
        sealing_from: None,
        kept_plaintext: None,
        fallback_sql: None,
        indexing_from: None,
    }];
    let after = close
        .into_iter()
        .map(|sql| step(Phase::Alter, into, sql))
        .collect();
    Ok((out, copy, after))
}

/// **A move through a link that is not unique** (B14 with a named rule;
/// `forward-gaps` ask 7, owner: *"dev named"*; [`ordo_exec::pick`]). The
/// link is a field of the many side naming a row of the one side:
///
/// - into the one side (`into_many` false, the link a field of `source`):
///   each rule picks the row that gives the values, `first` or `latest`
///   `by` a field;
/// - into the many side (`into_many` true, the link a field of `e`): each
///   rule picks the rows that take them, `all`, or the `first` or `latest`.
///
/// Each rule may carry a condition over the many side's fields, in Ordo's
/// own expression language; a row is in the first rule it meets, and the
/// pre-check lists the rows that meet none. The step records the move in
/// `$renames` (as a move's row, its shape holding `pick`), adds the
/// columns, and the backfill worker sets each group in chunks. The version
/// before keeps them current in each write's own transaction; the version
/// after writes nothing back, so the step is one way (`--one-way`).
///
/// **A merge** (`from` gone, every field moved into the one side; owner,
/// 2026-11-29): the same, one way. The link to `into` takes `from`'s rows
/// with a deleted `into` row (`ON DELETE CASCADE`) until the close, which
/// orphans `from` whole; the rows the rule leaves out stay there until a
/// prune.
///
/// Refused, each naming the fix: `move_reshaped` (a merge that leaves a
/// field behind), `correspond_rule_invalid` (a rule with no pick, `all` into the one
/// side, `first` or `latest` with no `by`, a field or a condition Ordo
/// cannot read), `move_link`, `move_acl`, and what [`move_columns`]
/// refuses.
#[allow(clippy::too_many_arguments)]
fn pick_move_steps(
    c: &Change,
    schema: &Schema,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    source: &ordo_schema::Entity,
    moved: &[ordo_schema::Field],
    merge: bool,
    version: &str,
    choices: &Choices,
    link: &ordo_schema::Field,
    rules: &[&CorrespondRule],
    into_many: bool,
) -> Result<EntityRenameParts, Box<Refused>> {
    use ordo_exec::pick::Pick;
    let refuse = |class: &'static str, why: String| -> Box<Refused> {
        Box::new(Refused {
            change: c.clone(),
            class,
            why,
            run: None,
        })
    };
    let (into, from) = (&e.name, &source.name);
    let (one, many) = if into_many {
        (from, into)
    } else {
        (into, from)
    };
    let link_name = &link.name;
    // A merge through a link that is not unique: `from` is gone, and the
    // rule picks the one of its rows that gives each `into` row its values.
    // Into the many side `from` would be the one side, which the many side
    // still links to, so it cannot be gone.
    if merge && into_many {
        return Err(refuse(
            "move_link",
            format!(
                "`{from}` is gone, and `{into}.{link_name}` still names it. Keep `{from}`, or \
                 move the fields one way (`--one-way`) and remove the link in the next version"
            ),
        ));
    }
    if merge {
        // A merge moves every field: one left behind would be dropped.
        if let Some(left) = source
            .declared()
            .find(|f| f.name != *link_name && !moved.iter().any(|m| m.name == f.name))
        {
            return Err(refuse(
                "move_reshaped",
                format!(
                    "`{from}` is gone and `{from}.{}` does not move into `{into}`. A merge moves \
                     every field: mark it `prev({from}.{})` in `{into}`, or remove it from \
                     `{from}` in a version before this one",
                    left.name, left.name
                ),
            ));
        }
    }
    let owned = matches!(&link.ty, ordo_schema::FieldTy::Ref { owned: true, .. });
    if !owned || link.optional {
        return Err(refuse(
            "move_link",
            format!(
                "`{many}.{link_name}` must name one `{one}` row each, and be part of it. In a \
                 version before this one, declare it `{link_name} -> {one} owned`, required"
            ),
        ));
    }
    if into_many
        && !live
            .table(many)
            .is_some_and(|t| t.columns.contains_key(&link.column()))
    {
        return Err(refuse(
            "move_link",
            format!(
                "`{many}.{link_name}` is not in the version serving now. Declare the link in a \
                 version before this one, then move the fields"
            ),
        ));
    }
    // The many side is part of the one side (`owned`), so both read alike;
    // its own `acl` or tree would not follow the values.
    let many_entity = if into_many { e } else { source };
    if many_entity.acl_levels.is_some() || many_entity.is_tree {
        return Err(refuse(
            "move_acl",
            format!(
                "`{many}` declares `acl` or is a tree, and its rows' access would not follow the \
                 values. Drop it from `{many}` in a version before this one"
            ),
        ));
    }
    // The many side's fields a rule may read, as served now. Into the many
    // side, the moved fields are not among them yet.
    let fields: Vec<ordo_schema::Field> = if into_many {
        e.fields
            .iter()
            .filter(|f| !moved.iter().any(|m| m.name == f.name))
            .cloned()
            .collect()
    } else {
        source.fields.clone()
    };
    let words = if into_many {
        "`all`, `first by <field>` or `latest by <field>`"
    } else {
        "`first by <field>` or `latest by <field>`"
    };
    let mut picked = Vec::new();
    for r in rules {
        let invalid =
            |why: String| refuse("correspond_rule_invalid", format!("`{}`: {why}", r.text()));
        let Some(pick) = r.pick else {
            return Err(invalid(format!(
                "name which `{many}` rows the rule pairs: {words}"
            )));
        };
        if pick == Pick::All && !into_many {
            return Err(invalid(format!(
                "several `{many}` rows cannot all give one `{one}` row its value. Name one: \
                 {words}"
            )));
        }
        let by = match (&r.by, pick) {
            (Some(_), Pick::All) => {
                return Err(invalid("`all` takes every row, so it takes no `by`".into()))
            }
            (None, Pick::All) => None,
            (None, _) => {
                return Err(invalid(format!(
                    "Ordo keeps no creation time for a row, so `{p}` needs the field that \
                     orders the rows: `{p} by <field>`",
                    p = pick.as_str()
                )))
            }
            (Some(b), _) => {
                let f = fields.iter().find(|f| f.name == *b).ok_or_else(|| {
                    invalid(format!(
                        "`{many}` has no field `{b}` in the version serving now"
                    ))
                })?;
                if f.sealed || f.private || ordo_schema::check::field_type(f).is_none() {
                    return Err(invalid(format!(
                        "`{many}.{b}` does not order its rows: name a text, number, date or \
                         time field that is not sealed"
                    )));
                }
                Some(f.column())
            }
        };
        let when = match &r.condition {
            None => None,
            Some(src) => {
                let cond = ordo_syntax::parse_condition(src).map_err(|err| {
                    invalid(format!("the condition `{src}` does not parse: {err}"))
                })?;
                Some(
                    ordo_schema::check::render_condition(many, &fields, &cond)
                        .map_err(|err| invalid(format!("{}: {}", err.code, err.message)))?,
                )
            }
        };
        picked.push(ordo_exec::pick::PickRule { pick, by, when });
    }
    let MovedColumns {
        columns,
        cleared,
        expand,
        close,
    } = move_columns(c, schema, e, live, from, moved, merge, false)?;
    if !choices.one_way {
        let why = if merge {
            format!(
                "`{from}` is gone, and several `{from}` rows may name one `{into}` row: the \
                 rule picks one, and the values of the rows it leaves out stay only in the \
                 orphaned `{from}` table until `ordo evolve --prune {from}`. The new version \
                 writes nothing back, so a revert in the soak could lose its writes. Accept \
                 this one way merge with `--one-way`; revert then requires this or manual \
                 intervention"
            )
        } else {
            format!(
                "`{from}` stays, and a value the new version gives a `{into}` row has no place \
                 in the version before, so a revert in the soak could lose it. Accept this one \
                 way change with `--one-way`; revert then requires this or manual intervention"
            )
        };
        return Err(refuse("one_way_unconfirmed", why));
    }
    let pick = ordo_exec::pick::PickMove {
        one: one.clone(),
        many: many.clone(),
        link: link.column(),
        into_many,
        columns: columns.clone(),
        cleared: cleared
            .iter()
            .filter_map(|v| Some((v[0].as_str()?.to_string(), v[1].as_str()?.to_string())))
            .collect(),
        rules: picked,
    };
    let step = |table: &str, sql: String| Step {
        code: c.code(),
        phase: Phase::Alter,
        sql,
        index: None,
        constraint: None,
        table: table.to_string(),
    };
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let shape = serde_json::json!({
        "key": source.key, "columns": columns, "cleared": cleared, "merge": merge,
        "pick": pick.to_json(),
    })
    .to_string();
    let mut out: Vec<Step> = [
        format!("{};\n", ordo_exec::overlay::RENAMES_DDL),
        "ALTER TABLE \"$renames\" ADD COLUMN IF NOT EXISTS \"split\" text;\n".to_string(),
        "LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n".to_string(),
        format!(
            "INSERT INTO \"$renames\" (\"entity\", \"from\", \"field\", \"column\", \
             \"version\", \"split\") VALUES ({}, {}, {}, {}, {}, {}) ON CONFLICT (\"entity\", \
             \"from\") DO UPDATE SET \"version\" = EXCLUDED.\"version\", \
             \"split\" = EXCLUDED.\"split\";\n",
            lit(from),
            lit(into),
            lit(ordo_exec::overlay::MERGE_FIELD),
            lit(&link.column()),
            lit(version),
            lit(&shape)
        ),
    ]
    .into_iter()
    .map(|sql| step(into, sql))
    .collect();
    out.extend(expand.into_iter().map(|sql| step(into, sql)));
    // After a merge the new version deletes a row of `into` with no
    // knowledge of `from`, whose rows are part of it (`owned`): its link
    // takes them with it until the close drops the link.
    if merge {
        let fk = ordo_schema::ddl::q(&format!("{from}${link_name}$fk"));
        let t = ordo_schema::ddl::q(from);
        out.push(step(
            from,
            format!("ALTER TABLE {t} DROP CONSTRAINT IF EXISTS {fk};\n"),
        ));
        out.push(step(
            from,
            format!(
                "ALTER TABLE {t} ADD CONSTRAINT {fk} FOREIGN KEY ({sp}, {l}) REFERENCES {i} \
                 ({sp}, \"id\") ON DELETE CASCADE NOT VALID;\n",
                sp = ordo_schema::ddl::q(ordo_schema::SPACE_COLUMN),
                l = ordo_schema::ddl::q(&link.column()),
                i = ordo_schema::ddl::q(into),
            ),
        ));
    }
    let copy = vec![BackfillStep {
        code: c.code(),
        entity: into.clone(),
        field: from.clone(),
        column: columns.first().cloned().unwrap_or_default(),
        column_ty: String::new(),
        mapping: FillMapping::Merge {
            from: from.clone(),
            link: link.column(),
            key: source.key.clone(),
            columns,
            merge,
            pick: Some(pick.to_json().to_string()),
        },
        sql: None,
        audit: ordo_commandlog::BackfillAudit::Summarised,
        sealing_from: None,
        kept_plaintext: None,
        fallback_sql: None,
        indexing_from: None,
    }];
    let after = close.into_iter().map(|sql| step(into, sql)).collect();
    Ok((out, copy, after))
}

/// What a move's fields come to: the moved columns, each with what it
/// holds when no row gives it a value, the statements that add them, and
/// the `NOT NULL`s that land at the close.
struct MovedColumns {
    columns: Vec<String>,
    cleared: Vec<serde_json::Value>,
    expand: Vec<String>,
    close: Vec<String>,
}

/// Each moved field checked and its column made, for a move into `e` from
/// `from` (B14): refused, each naming the fix, as `move_sealed`,
/// `move_ref_owned`, `move_reshaped`, `move_column_orphaned`,
/// `move_default_required`.
///
/// **A moved link** (owner, 2026-11-29): a link that is not `owned` moves
/// like any field. Its new column gets its index and its reference, checked
/// at commit while both shapes are written, so the overlay that clears it
/// runs first, and validated at the close. When the new version writes
/// nothing back (`writes_back` false: a one way move), the old column's
/// reference sets it to null when its row goes, so the stale value never
/// holds back a delete; the column is orphaned at the close.
#[allow(clippy::too_many_arguments)]
fn move_columns(
    c: &Change,
    schema: &Schema,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    from: &str,
    moved: &[ordo_schema::Field],
    merge: bool,
    writes_back: bool,
) -> Result<MovedColumns, Box<Refused>> {
    let refuse = |class: &'static str, why: String| -> Box<Refused> {
        Box::new(Refused {
            change: c.clone(),
            class,
            why,
            run: None,
        })
    };
    let into = &e.name;
    let still = schema.native(from);
    let mut columns = Vec::new();
    let mut cleared = Vec::new();
    let mut expand = Vec::new();
    let mut close = Vec::new();
    let t = ordo_schema::ddl::q(into);
    for was in moved {
        let name = &was.name;
        let Some(f) = e.field(name) else {
            return Err(refuse(
                "mapping_invalid",
                format!("`{into}.{name}` is not declared"),
            ));
        };
        if f.sealed || f.private || was.sealed || was.private || f.is_content() {
            return Err(refuse(
                "move_sealed",
                format!(
                    "`{from}.{name}` is sealed or a file. A sealed value is bound to its entity, \
                     and a file's handle to its row, so neither moves into `{into}`. Keep it in \
                     `{from}`"
                ),
            ));
        }
        if let ordo_schema::FieldTy::Ref { owned, tree, .. } = &f.ty {
            // An owned link makes its row part of the row it names, so its
            // access follows that row: moved, it would change who reads
            // `into`, which is no copy of values.
            if *owned || *tree {
                return Err(refuse(
                    "move_ref_owned",
                    format!(
                        "`{from}.{name}` is an owned link, which makes a `{from}` row part of \
                         the row it names, and its access follow that row. Moved, it would \
                         change who reads `{into}`. Declare it `{name}: -> <entity>` (not \
                         owned) in a version before this one, or add it to `{into}` as a new \
                         field and fill it with an op"
                    ),
                ));
            }
        }
        let ty = |x: &ordo_schema::Field| {
            (
                ordo_schema::ddl::column_ty(x),
                x.text_max,
                x.optional,
                x.ty.clone(),
            )
        };
        if ty(f) != ty(was) || f.unique {
            return Err(refuse(
                "move_reshaped",
                format!(
                    "`{into}.{name}` is not declared as `{from}.{name}` was (its type, whether \
                     it is optional, or a new `unique`). A move takes fields as they are; change \
                     them in the next version"
                ),
            ));
        }
        // An orphaned column of the same name, left by an earlier step,
        // holds values nobody keeps current: the move would read them as
        // its own for every row no source row names.
        if live
            .table(into)
            .is_some_and(|t| t.columns.contains_key(&f.column()))
        {
            return Err(refuse(
                "move_column_orphaned",
                format!(
                    "`{into}` still holds a column `{}`, orphaned by an earlier step, so the \
                     moved values would land beside stale ones. Prune it first: `ordo evolve \
                     --prune {into}.{name}`, or move the field under another name",
                    f.column()
                ),
            ));
        }
        if still.is_some_and(|s| s.field(name).is_some()) {
            return Err(refuse(
                "move_reshaped",
                format!(
                    "`{from}.{name}` is still declared, so `{into}.{name}` would copy it, not \
                     move it. Remove it from `{from}`"
                ),
            ));
        }
        let default = ordo_schema::ddl::column_default(f)
            .map_err(|x| refuse("mapping_invalid", format!("{}: {}", x.code, x.message)))?;
        if !f.optional && default.is_none() {
            return Err(refuse(
                "move_default_required",
                format!(
                    "`{into}.{name}` is required with no default. A `{into}` row no `{from}` row \
                     names, and one the version before adds, has no value for it. Give it a \
                     default: `{name}: {} = <value> prev({from}.{name})`",
                    ordo_schema::ddl::column_ty(f)
                ),
            ));
        }
        if !merge && !was.optional {
            let old_default = ordo_schema::ddl::column_default(was)
                .map_err(|x| refuse("mapping_invalid", format!("{}: {}", x.code, x.message)))?;
            if old_default.is_none() {
                return Err(refuse(
                    "move_default_required",
                    format!(
                        "`{from}.{name}` is required with no default, and `{from}` stays: the \
                         new version's inserts of `{from}` do not name it, and the version \
                         before would read a value nobody wrote. Give it a default, or make it \
                         optional, in a version before this one"
                    ),
                ));
            }
        }
        let col = f.column();
        expand.push(format!(
            "ALTER TABLE {t} ADD COLUMN IF NOT EXISTS {} {}{};\n",
            ordo_schema::ddl::q(&col),
            ordo_schema::ddl::column_ty(f),
            default
                .as_ref()
                .map(|d| format!(" DEFAULT {d}"))
                .unwrap_or_default()
        ));
        if !f.optional {
            close.push(format!(
                "ALTER TABLE {t} ALTER COLUMN {} SET NOT NULL;\n",
                ordo_schema::ddl::q(&col)
            ));
        }
        if let Some(fk_sql) = ordo_schema::ddl::foreign_key(schema, e, f) {
            let ddl_err = |x: ordo_schema::SchemaError| {
                refuse("mapping_invalid", format!("{}: {}", x.code, x.message))
            };
            if let Some(ix) =
                ordo_schema::ddl::index(e, std::slice::from_ref(name), false).map_err(ddl_err)?
            {
                expand.push(ix);
            }
            let fk = ordo_schema::ddl::q(&format!("{into}${name}$fk"));
            expand.push(format!("ALTER TABLE {t} DROP CONSTRAINT IF EXISTS {fk};\n"));
            expand.push(format!(
                "{} DEFERRABLE INITIALLY DEFERRED NOT VALID;\n",
                fk_sql.trim_end().trim_end_matches(';')
            ));
            close.push(format!("ALTER TABLE {t} VALIDATE CONSTRAINT {fk};\n"));
            close.push(format!(
                "ALTER TABLE {t} ALTER CONSTRAINT {fk} NOT DEFERRABLE;\n"
            ));
            if !writes_back {
                if let ordo_schema::FieldTy::Ref { target, .. } = &f.ty {
                    let old_t = ordo_schema::ddl::q(from);
                    let old_fk = ordo_schema::ddl::q(&format!("{from}${}$fk", was.name));
                    let sp = ordo_schema::ddl::q(ordo_schema::SPACE_COLUMN);
                    let old_col = ordo_schema::ddl::q(&was.column());
                    expand.push(format!(
                        "ALTER TABLE {old_t} DROP CONSTRAINT IF EXISTS {old_fk};\n"
                    ));
                    expand.push(format!(
                        "ALTER TABLE {old_t} ADD CONSTRAINT {old_fk} FOREIGN KEY ({sp}, \
                         {old_col}) REFERENCES {} ({sp}, \"id\") ON DELETE SET NULL ({old_col}) \
                         NOT VALID;\n",
                        ordo_schema::ddl::q(target)
                    ));
                    // Orphaned at the close, the old column names nothing.
                    close.push(format!(
                        "ALTER TABLE {old_t} DROP CONSTRAINT IF EXISTS {old_fk};\n"
                    ));
                }
            }
        }
        cleared.push(serde_json::json!([
            col,
            default.unwrap_or_else(|| "NULL".into())
        ]));
        columns.push(col);
    }
    Ok(MovedColumns {
        columns,
        cleared,
        expand,
        close,
    })
}

/// An entity rename's statements, its copy when a stored step runs it with
/// the backfill worker, and what lands after the copy.
type EntityRenameParts = (Vec<Step>, Vec<BackfillStep>, Vec<Step>);

/// Each reference another entity of `schema` holds into `entity`, as
/// `(table, constraint)`. The constraint is named for the referring field,
/// so it is the same name before and after a rename of `entity`.
pub fn references_into(schema: &Schema, entity: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for g in schema.entities.iter().filter(|g| g.name != entity) {
        for f in &g.fields {
            if matches!(&f.ty, ordo_schema::FieldTy::Ref { target, .. } if target == entity) {
                out.push((g.name.clone(), format!("{}${}$fk", g.name, f.name)));
            }
        }
    }
    out
}

/// An entity rename recorded in `$renames`: `entity` the new table, `from`
/// the old one, `field` and `column` empty. `shared`, when a split in the
/// same step takes some of the old table's columns, names the columns both
/// tables hold, in `split` (`ordo_exec::overlay::entity_mirrors`).
fn entity_rename_recorded(
    entity: &str,
    from: &str,
    version: &str,
    shared: Option<&[String]>,
) -> Vec<String> {
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let mut out = vec![format!("{};\n", ordo_exec::overlay::RENAMES_DDL)];
    let Some(columns) = shared else {
        out.extend([
            "LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n".to_string(),
            format!(
                "INSERT INTO \"$renames\" (\"entity\", \"from\", \"field\", \"column\", \
                 \"version\") VALUES ({}, {}, '', '', {}) ON CONFLICT (\"entity\", \"from\") DO \
                 UPDATE SET \"version\" = EXCLUDED.\"version\";\n",
                lit(entity),
                lit(from),
                lit(version)
            ),
        ]);
        return out;
    };
    let shape = serde_json::json!({ "columns": columns }).to_string();
    out.extend([
        "ALTER TABLE \"$renames\" ADD COLUMN IF NOT EXISTS \"split\" text;\n".to_string(),
        "LOCK TABLE \"$renames\" IN EXCLUSIVE MODE;\n".to_string(),
        format!(
            "INSERT INTO \"$renames\" (\"entity\", \"from\", \"field\", \"column\", \
             \"version\", \"split\") VALUES ({}, {}, '', '', {}, {}) ON CONFLICT (\"entity\", \
             \"from\") DO UPDATE SET \"version\" = EXCLUDED.\"version\", \
             \"split\" = EXCLUDED.\"split\";\n",
            lit(entity),
            lit(from),
            lit(version),
            lit(&shape)
        ),
    ]);
    out
}

/// **An entity rename lands** (`(prev: from)`): the old table is no longer
/// written. In one transaction, under `$renames`' exclusive lock: the
/// rename leaves `$renames`, so no write copies into the old table again;
/// every reference into the old table moves to the new one, `NOT VALID`,
/// then validated; the old table's own references go, so a row it keeps
/// never holds back a delete elsewhere. The caller records the old table
/// in `$orphans`. Nothing when the rename is not recorded there (already
/// landed). Answers whether it landed now.
pub async fn land_entity_rename(
    pool: &Pool,
    schema: &Schema,
    entity: &str,
    from: &str,
) -> Result<bool, String> {
    let recorded = match pool
        .rows(&format!(
            "SELECT 1 FROM \"$renames\" WHERE \"entity\" = {} AND \"from\" = {} \
             AND \"field\" = ''",
            ordo_exec::sql_lit(entity),
            ordo_exec::sql_lit(from)
        ))
        .await
    {
        Ok(r) => !r.is_empty(),
        Err(e) if e.is_missing_table() => false,
        Err(e) => return Err(format!("$renames: {e}")),
    };
    if !recorded {
        return Ok(false);
    }
    let q = ordo_schema::ddl::q;
    let pg = pool.schema().to_string();
    // The references into the old table and its own, from the catalog.
    let fks = pool
        .rows(&format!(
            "SELECT r.relname::text, c.conname::text, \
             CASE WHEN c.confrelid = o.oid THEN 'in' ELSE 'out' END \
             FROM pg_constraint c \
             JOIN pg_class r ON r.oid = c.conrelid \
             JOIN pg_class o ON o.relname = {} \
             JOIN pg_namespace n ON n.oid = o.relnamespace AND n.nspname = {} \
             WHERE c.contype = 'f' AND (c.confrelid = o.oid OR c.conrelid = o.oid) \
             AND r.relnamespace = n.oid",
            ordo_exec::sql_lit(from),
            ordo_exec::sql_lit(&pg)
        ))
        .await
        .map_err(|e| format!("reading the references of `{from}`: {e}"))?;
    let mut sql = vec![
        "LOCK TABLE \"$renames\" IN EXCLUSIVE MODE".to_string(),
        format!(
            "DELETE FROM \"$renames\" WHERE \"entity\" = {} AND \"from\" = {} AND \"field\" = ''",
            ordo_exec::sql_lit(entity),
            ordo_exec::sql_lit(from)
        ),
    ];
    let mut validate = Vec::new();
    for r in fks {
        let mut it = r.into_iter();
        let (Some(Some(table)), Some(Some(name)), Some(Some(way))) =
            (it.next(), it.next(), it.next())
        else {
            continue;
        };
        sql.push(format!(
            "ALTER TABLE {} DROP CONSTRAINT {}",
            q(&table),
            q(&name)
        ));
        if way != "in" || table == from {
            continue;
        }
        // The same reference, onto the new table, as the program declares it.
        let declared = schema.native(&table).and_then(|g| {
            g.fields
                .iter()
                .find(|f| format!("{}${}$fk", g.name, f.name) == name)
                .and_then(|f| ordo_schema::ddl::foreign_key(schema, g, f))
        });
        if let Some(add) = declared {
            sql.push(format!(
                "{} NOT VALID",
                add.trim_end().trim_end_matches(';')
            ));
            validate.push(format!(
                "ALTER TABLE {} VALIDATE CONSTRAINT {}",
                q(&table),
                q(&name)
            ));
        }
    }
    let fail = |e: PoolError| format!("landing `{from}` renamed `{entity}`: {e}");
    let tx = pool.begin().await.map_err(fail)?;
    for s in &sql {
        if let Err(e) = tx.rows(s).await {
            let _ = tx.rollback().await;
            return Err(fail(e));
        }
    }
    tx.commit().await.map_err(fail)?;
    for v in validate {
        pool.rows(&v)
            .await
            .map_err(|e| format!("validating a reference into `{entity}`: {e}"))?;
    }
    Ok(true)
}

/// Whether a step's statement is one of a rename's records in `$renames`,
/// or a seal's in `$seals`: each runs first in its transaction, the order
/// every write takes the lock in.
pub fn is_rename_record(sql: &str) -> bool {
    sql.contains("\"$renames\"") || sql.contains("\"$seals\"")
}

/// The old column of a rename keeps its `NOT NULL`, so an insert by the
/// new version, which does not name it, needs a default there. A column
/// with none gets the new field's; the dual writes then set the real value
/// in the same transaction. Nothing when the old column is optional or
/// has a default of its own.
fn rename_old_default(
    e: &ordo_schema::Entity,
    f: &ordo_schema::Field,
    live: &LiveShape,
    from: &str,
) -> Result<Vec<String>, String> {
    let old_live = live.table(&e.name).and_then(|lt| lt.columns.get(from));
    if !old_live.is_some_and(|c| !c.nullable && !c.has_default) {
        return Ok(Vec::new());
    }
    match ordo_schema::ddl::column_default(f).map_err(|x| format!("{}: {}", x.code, x.message))? {
        Some(d) => Ok(vec![format!(
            "ALTER TABLE {} ALTER COLUMN {} SET DEFAULT {d};\n",
            ordo_schema::ddl::q(&e.name),
            ordo_schema::ddl::q(from)
        )]),
        None => Err(format!(
            "prev_default_required: `{}.{from}` is required and has no default, and \
             `{}.{}` declares none, so an insert by the new version could not leave it \
             empty. Give `{}` a default (`= <value>`)",
            e.name, e.name, f.name, f.name
        )),
    }
}

/// **The rows a split's or a merge's mapping does not parse** (15b): for
/// A move's rule, when it moves through a link that is not unique and
/// renders: what the pre-check and the preview read.
pub fn move_pick(
    c: &Change,
    schema: &Schema,
    live: &LiveShape,
    choices: &Choices,
) -> Option<ordo_exec::pick::PickMove> {
    let Change::MoveFields {
        entity,
        fields,
        merge,
        source,
        ..
    } = c
    else {
        return None;
    };
    let e = schema.native(entity)?;
    let mut c2 = choices.clone();
    c2.renames_backfill = true;
    let (_, bfs, _) = move_steps(c, schema, e, live, source, fields, *merge, "", &c2).ok()?;
    bfs.first().and_then(BackfillStep::pick)
}

/// **The rows a move's rules leave out** (`forward-gaps` ask 7): each row
/// of the many side that meets no rule, listed as `space/id` (never its
/// values), up to [`SAMPLE`], with the count. The move does not start
/// while any remain.
pub async fn unmatched(
    pool: &Pool,
    p: &ordo_exec::pick::PickMove,
) -> Result<Probe, ordo_exec::PoolError> {
    let what = format!(
        "rows of `{}` that meet no rule of the correspondence",
        p.many
    );
    let rows = pool.rows(&p.unmatched_sql(SAMPLE)).await?;
    if rows.is_empty() {
        return Ok(Probe::Clean(format!(
            "every row of `{}` meets a rule of the correspondence",
            p.many
        )));
    }
    let g = |r: &Vec<Option<String>>, i: usize| r.get(i).cloned().flatten().unwrap_or_default();
    let count: usize = rows
        .first()
        .and_then(|r| g(r, 2).parse().ok())
        .unwrap_or(rows.len());
    let ids: Vec<String> = rows
        .iter()
        .map(|r| format!("{}/{}", g(r, 0), g(r, 1)))
        .collect();
    Ok(Probe::Dirty {
        what,
        lines: vec![format!(
            "`{}`: {count} row(s) meet no rule: {}{}",
            p.many,
            ids.join(", "),
            if count > ids.len() { ", ..." } else { "" }
        )],
    })
}

/// each new field the program requires, the rows whose mapping is null,
/// listed as `space/id` (never their values), up to [`SAMPLE`] per field,
/// with the count.
pub async fn unparsed(
    pool: &Pool,
    schema: &Schema,
    backfills: &[BackfillStep],
) -> Result<Probe, ordo_exec::PoolError> {
    let mut lines = Vec::new();
    let mut asked = Vec::new();
    for b in backfills.iter().filter(|b| b.code == "B12") {
        let required = schema
            .native(&b.entity)
            .and_then(|e| e.field(&b.field))
            .is_some_and(|f| !f.optional);
        let Some(sql) = b.sql.as_ref().filter(|_| required) else {
            continue;
        };
        asked.push(format!("`{}.{}`", b.entity, b.field));
        let t = ordo_schema::ddl::q(&b.entity);
        let count = pool
            .rows(&format!(
                "SELECT count(*)::text FROM {t} WHERE ({sql}) IS NULL"
            ))
            .await?
            .first()
            .and_then(|r| r.first().cloned().flatten())
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0);
        if count == 0 {
            continue;
        }
        let rows = pool
            .rows(&format!(
                "SELECT \"$space\", \"id\"::text FROM {t} WHERE ({sql}) IS NULL \
                 ORDER BY \"$space\", \"id\" LIMIT {SAMPLE}"
            ))
            .await?;
        let ids: Vec<String> = rows
            .iter()
            .map(|r| {
                format!(
                    "{}/{}",
                    r.first().cloned().flatten().unwrap_or_default(),
                    r.get(1).cloned().flatten().unwrap_or_default()
                )
            })
            .collect();
        lines.push(format!(
            "`{}.{}`: {count} row(s) the mapping `{}` does not parse: {}{}",
            b.entity,
            b.field,
            b.mapping.text(),
            ids.join(", "),
            if count as usize > ids.len() {
                ", ..."
            } else {
                ""
            }
        ));
    }
    let what = format!(
        "rows the split or merge does not parse, under {}",
        asked.join(", ")
    );
    Ok(if lines.is_empty() {
        Probe::Clean(what)
    } else {
        Probe::Dirty { what, lines }
    })
}

/// The parts of a split or merge in a stored plan: the expand, one
/// backfill per new field, the `NOT NULL`s that land at the close, and the
/// map.
pub type MapParts = (Vec<String>, Vec<BackfillStep>, Vec<String>, MapStep);

/// **A split or merge in a stored plan** (B12, increment 15b; `forward-gaps`
/// asks 8 and 18, owner: *"expand on prev"*).
///
/// - Each new field is added open to nulls and filled by the backfill
///   worker with its `--fill` expression, which reads the old fields. A
///   required one gets its `NOT NULL` at the close. A row the expression
///   does not parse (null) under a required field is listed by the
///   pre-check, and the step waits for it.
/// - Each old column is kept with its `NOT NULL`, so the version before
///   still loads. Its `--reverse` expression, over the new fields, keeps it
///   current while the new version writes; a required one with no default
///   takes a placeholder default its type's zero, which the reverse
///   replaces in the same write.
/// - An old field with no `--reverse` makes the step one way: refused
///   unless `--one-way` accepts it.
/// - Without a stored plan (`ordo apply`) it is refused: the mapping is a
///   plan option, never guessed.
pub fn map_step(
    c: &Change,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    from: &[ordo_schema::Field],
    to: &[String],
    choices: &Choices,
) -> Result<MapParts, Box<Refused>> {
    let old_names = from
        .iter()
        .map(|f| f.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    // The new fields' mappings read the old fields and every field the
    // two versions share, never another new one.
    let mut over: Vec<ordo_schema::Field> = e
        .fields
        .iter()
        .filter(|x| !to.contains(&x.name))
        .cloned()
        .collect();
    over.extend(from.iter().cloned());
    let cx = MapCx {
        c,
        e,
        from,
        to,
        choices,
        old_names,
        t: ordo_schema::ddl::q(&e.name),
        over,
    };
    cx.refuse_unstored()?;
    let mut out = MapOut::default();
    for name in to {
        cx.map_field(name, &mut out)?;
    }
    let (reverse, missing) = cx.reverse_sets()?;
    cx.refuse_one_way(&missing)?;
    cx.placeholder_defaults(live, &missing, &mut out.expand)?;
    let MapOut { expand, close, bfs } = out;
    let m = MapStep {
        entity: e.name.clone(),
        from: from.iter().map(|f| f.name.clone()).collect(),
        to: to.to_vec(),
        reverse,
        one_way: !missing.is_empty(),
    };
    Ok((expand, bfs, close, m))
}

/// What every part of [`map_step`] reads: the change, its entity, the
/// old fields and the new, the developer's choices, the old fields'
/// names as a refusal lists them, the quoted table, and the fields the
/// new fields' mappings read.
struct MapCx<'a> {
    c: &'a Change,
    e: &'a ordo_schema::Entity,
    from: &'a [ordo_schema::Field],
    to: &'a [String],
    choices: &'a Choices,
    old_names: String,
    t: String,
    over: Vec<ordo_schema::Field>,
}

/// What [`map_step`] gathers over the new fields: the expand, the
/// `NOT NULL`s that land at the close, and one backfill per new field.
#[derive(Default)]
struct MapOut {
    expand: Vec<String>,
    close: Vec<String>,
    bfs: Vec<BackfillStep>,
}

impl MapCx<'_> {
    /// A refusal of this split or merge.
    fn refuse(&self, class: &'static str, why: String) -> Box<Refused> {
        Box::new(Refused {
            change: self.c.clone(),
            class,
            why,
            run: None,
        })
    }

    /// Without a stored plan (`ordo apply`) it is refused: the mapping is
    /// a plan option, never guessed.
    fn refuse_unstored(&self) -> Result<(), Box<Refused>> {
        let (e, to, old_names) = (self.e, self.to, &self.old_names);
        if !self.choices.stored {
            return Err(self.refuse(
                "map_needs_stored_plan",
                format!(
                    "a split, a merge or a type change needs a mapping for each new field, which is a stored \
                     plan's option. Render it with `ordo evolve --from <version> --to <version> \
                     --fill {}.{}=<expression over {old_names}>`",
                    e.name, to[0]
                ),
            ));
        }
        Ok(())
    }

    /// One new field: its column added open to nulls, its `NOT NULL` at
    /// the close when required, and its backfill by the `--fill` given.
    fn map_field(&self, name: &String, out: &mut MapOut) -> Result<(), Box<Refused>> {
        let (e, from, to, old_names) = (self.e, self.from, self.to, &self.old_names);
        let refuse = |class: &'static str, why: String| self.refuse(class, why);
        let Some(f) = e.field(name) else {
            return Err(refuse(
                "mapping_invalid",
                format!("`{}.{name}` is not declared", e.name),
            ));
        };
        let example = if from.len() == 1 && to.len() == 1 {
            convert_example(&from[0], f)
        } else if from.len() == 1 {
            format!("before({}, \" \")", from[0].name)
        } else {
            from.iter()
                .map(|x| x.name.clone())
                .collect::<Vec<_>>()
                .join(" + \" \" + ")
        };
        let Some(fill) = self.choices.fill_for(&e.name, name) else {
            return Err(refuse(
                "map_fill_required",
                format!(
                    "`{}.{name}` takes its value from {old_names}, and Ordo does not guess how. \
                     State it: `--fill {}.{name}=<expression>`, for example \
                     `--fill {}.{name}={example}`",
                    e.name, e.name, e.name
                ),
            ));
        };
        // A part filled by a backend function (owner ruling 2026-11-30,
        // versions ask 1): the worker calls it over the old fields, with
        // build 1's list, cap, handles and `else`. The version before's
        // writes empty it, and the move's catch-up fills it again.
        if let FillMapping::Function { fallback, .. } = &fill.mapping {
            return self.map_by_function(name, f, fill, fallback, &example, out);
        }
        self.map_by_expression(name, f, fill, &example, out)
    }

    /// A new field filled by a backend function: always required, its
    /// fallback rendered when it has one.
    fn map_by_function(
        &self,
        name: &String,
        f: &ordo_schema::Field,
        fill: &Fill,
        fallback: &Option<String>,
        example: &str,
        out: &mut MapOut,
    ) -> Result<(), Box<Refused>> {
        let (c, e, t, old_names, over) = (self.c, self.e, &self.t, &self.old_names, &self.over);
        let refuse = |class: &'static str, why: String| self.refuse(class, why);
        if f.optional {
            return Err(refuse(
                "map_function_optional",
                format!(
                    "`{}.{name}` is optional, and a backend function's empty answer is \
                     listed as a failure, never kept. Fill it with an expression over \
                     {old_names} (`--fill {}.{name}={example}`), or make it required",
                    e.name, e.name
                ),
            ));
        }
        if f.sealed || f.is_content() {
            return Err(refuse(
                "map_function_not_built",
                format!(
                    "`{}.{name}` is sealed or a file: a split's part filled by a function \
                     is built for plain fields. Fill it with an expression over {old_names}",
                    e.name
                ),
            ));
        }
        let fallback_sql = match fallback {
            Some(src) => {
                let expr = ordo_syntax::parse_expr(src).map_err(|err| {
                    refuse(
                        "mapping_invalid",
                        format!("the fallback `{src}` does not parse: {err}"),
                    )
                })?;
                let sql =
                    ordo_schema::check::render_mapping(&e.name, over, &expr).map_err(|err| {
                        refuse("mapping_invalid", format!("{}: {}", err.code, err.message))
                    })?;
                Some(stored_sql(f, &sql))
            }
            None => None,
        };
        let col = f.column();
        let ty = ordo_schema::ddl::column_ty(f);
        out.expand.push(format!(
            "ALTER TABLE {t} ADD COLUMN IF NOT EXISTS {} {ty};\n",
            ordo_schema::ddl::q(&col)
        ));
        out.close.push(format!(
            "ALTER TABLE {t} ALTER COLUMN {} SET NOT NULL;\n",
            ordo_schema::ddl::q(&col)
        ));
        out.bfs.push(BackfillStep {
            code: c.code(),
            entity: e.name.clone(),
            field: name.clone(),
            column: col,
            column_ty: ty,
            mapping: fill.mapping.clone(),
            sql: None,
            audit: fill.audit,
            sealing_from: None,
            kept_plaintext: None,
            fallback_sql,
            indexing_from: None,
        });
        Ok(())
    }

    /// A new field filled by an expression over the old fields, checked
    /// against the field's type.
    fn map_by_expression(
        &self,
        name: &String,
        f: &ordo_schema::Field,
        fill: &Fill,
        example: &str,
        out: &mut MapOut,
    ) -> Result<(), Box<Refused>> {
        let (c, e, t, old_names, over) = (self.c, self.e, &self.t, &self.old_names, &self.over);
        let refuse = |class: &'static str, why: String| self.refuse(class, why);
        let FillMapping::Expr(src) = &fill.mapping else {
            return Err(refuse(
                "map_function_not_built",
                format!(
                    "`{}.{name}` is filled by `{}`, which is not a mapping. Write it as an \
                     expression over {old_names}",
                    e.name,
                    fill.mapping.text()
                ),
            ));
        };
        let expr = ordo_syntax::parse_expr(src).map_err(|err| {
            refuse(
                "mapping_invalid",
                format!("the mapping `{src}` does not parse: {err}"),
            )
        })?;
        let sql = ordo_schema::check::render_mapping(&e.name, over, &expr)
            .map_err(|err| refuse("mapping_invalid", format!("{}: {}", err.code, err.message)))?;
        if let Some((class, why)) = mapping_fits(&e.name, f, over, &expr, src, example) {
            return Err(refuse(class, why));
        }
        let sql = stored_sql(f, &sql);
        let col = f.column();
        let ty = ordo_schema::ddl::column_ty(f);
        out.expand.push(format!(
            "ALTER TABLE {t} ADD COLUMN IF NOT EXISTS {} {ty};\n",
            ordo_schema::ddl::q(&col)
        ));
        if !f.optional {
            out.close.push(format!(
                "ALTER TABLE {t} ALTER COLUMN {} SET NOT NULL;\n",
                ordo_schema::ddl::q(&col)
            ));
        }
        out.bfs.push(BackfillStep {
            code: c.code(),
            entity: e.name.clone(),
            field: name.clone(),
            column: col,
            column_ty: ty,
            mapping: fill.mapping.clone(),
            sql: Some(sql),
            audit: fill.audit,
            sealing_from: None,
            kept_plaintext: None,
            fallback_sql: None,
            indexing_from: None,
        });
        Ok(())
    }

    /// The reverses read the new version's fields. Answers each old
    /// field's reverse, and the old fields with none.
    fn reverse_sets(&self) -> Result<(Vec<ReverseSet>, Vec<String>), Box<Refused>> {
        let (e, from) = (self.e, self.from);
        let mut reverse = Vec::new();
        let mut missing = Vec::new();
        for old in from {
            let Some(src) = self
                .choices
                .reverses
                .get(&(e.name.clone(), old.name.clone()))
            else {
                missing.push(old.name.clone());
                continue;
            };
            reverse.push(self.reverse_set(old, src)?);
        }
        Ok((reverse, missing))
    }

    /// One old field's reverse, `src`: by a backend function, or by an
    /// expression over the new version's fields.
    fn reverse_set(
        &self,
        old: &ordo_schema::Field,
        src: &String,
    ) -> Result<ReverseSet, Box<Refused>> {
        let (e, to) = (self.e, self.to);
        let refuse = |class: &'static str, why: String| self.refuse(class, why);
        // A reverse by a backend function (D16: optional): a revert in the
        // soak calls it over the rows the new version wrote, before the pin
        // moves back. No per-write rule, so no SQL.
        if let Ok(FillMapping::Function { fallback, .. }) = FillMapping::parse(src) {
            if fallback.is_some() {
                return Err(refuse(
                    "mapping_invalid",
                    format!(
                        "the reverse of `{}.{}` declares `else`: a reverse function lists a \
                         row it fails on, and the revert waits for it. Drop `else`, or write \
                         the reverse as an expression",
                        e.name, old.name
                    ),
                ));
            }
            if old.sealed || old.is_content() {
                return Err(refuse(
                    "map_function_not_built",
                    format!(
                        "`{}.{}` is sealed or a file: a reverse function is built for plain \
                         fields. Write the reverse as an expression",
                        e.name, old.name
                    ),
                ));
            }
            return Ok(ReverseSet {
                field: old.name.clone(),
                column: old.column(),
                mapping: src.trim().to_string(),
                sql: String::new(),
                required: !old.optional,
            });
        }
        let expr = ordo_syntax::parse_expr(src).map_err(|err| {
            refuse(
                "mapping_invalid",
                format!("the reverse `{src}` does not parse: {err}"),
            )
        })?;
        let sql = ordo_schema::check::render_mapping(&e.name, &e.fields, &expr).map_err(|err| {
            refuse(
                "mapping_invalid",
                format!(
                    "the reverse of `{}.{}`: {}: {}",
                    e.name, old.name, err.code, err.message
                ),
            )
        })?;
        let back = if to.len() == 1 {
            e.field(&to[0])
                .map(|t| convert_example(t, old))
                .unwrap_or_default()
        } else {
            String::new()
        };
        if let Some((class, why)) = mapping_fits(&e.name, old, &e.fields, &expr, src, &back) {
            return Err(refuse(class, why.replace("--fill", "--reverse")));
        }
        let sql = stored_sql(old, &sql);
        Ok(ReverseSet {
            field: old.name.clone(),
            column: old.column(),
            mapping: src.clone(),
            sql,
            required: !old.optional,
        })
    }

    /// An old field with no `--reverse` makes the step one way: refused
    /// unless `--one-way` accepts it.
    fn refuse_one_way(&self, missing: &[String]) -> Result<(), Box<Refused>> {
        let (e, to) = (self.e, self.to);
        if !missing.is_empty() && !self.choices.one_way {
            let join = if to.len() > 1 {
                to.join(" + \" \" + ")
            } else {
                format!("before({}, \" \")", to[0])
            };
            return Err(self.refuse(
                "one_way_unconfirmed",
                format!(
                    "no reverse is given for {}, so a revert in the soak could not give the \
                     version before its values. Give one: `--reverse {}.{}={join}`, or accept this \
                     one way change with `--one-way`; revert then requires this or manual \
                     intervention",
                    missing
                        .iter()
                        .map(|m| format!("`{}.{m}`", e.name))
                        .collect::<Vec<_>>()
                        .join(", "),
                    e.name,
                    missing[0]
                ),
            ));
        }
        Ok(())
    }

    /// An old required column the new version's inserts do not name takes
    /// a placeholder its type's zero, only where the reverse sets the real
    /// value in the same write. With no reverse the placeholder would stay,
    /// where the version before can read it as data (a share read by a space
    /// on it, a later rollback), so it is refused by name.
    fn placeholder_defaults(
        &self,
        live: &LiveShape,
        missing: &[String],
        expand: &mut Vec<String>,
    ) -> Result<(), Box<Refused>> {
        let (e, from, t) = (self.e, self.from, &self.t);
        let refuse = |class: &'static str, why: String| self.refuse(class, why);
        for old in from.iter().filter(|o| !o.optional) {
            let held = live
                .table(&e.name)
                .and_then(|lt| lt.columns.get(&old.column()));
            if !held.is_some_and(|c| !c.nullable && !c.has_default) {
                continue;
            }
            if missing.contains(&old.name) {
                return Err(refuse(
                    "map_default_required",
                    format!(
                        "`{}.{}` is required with no default and has no reverse, so the new \
                         version's inserts would leave it a value nobody wrote, which the \
                         version before reads as data. Give a reverse (`--reverse {}.{}=<expression>`), \
                         or give `{}` a default in a version before this one",
                        e.name, old.name, e.name, old.name, old.name
                    ),
                ));
            }
            let zero = match ordo_schema::ddl::column_ty(old).as_str() {
                "text" => "''",
                "bigint" | "integer" | "smallint" | "numeric" => "0",
                "boolean" => "false",
                other => {
                    return Err(refuse(
                        "map_type_not_built",
                        format!(
                        "`{}.{}` is a required `{other}` with no default, and the new version's \
                             inserts do not name it. Give it a default in a version before this \
                             one, or make it optional there",
                        e.name, old.name
                    ),
                    ))
                }
            };
            expand.push(format!(
                "ALTER TABLE {t} ALTER COLUMN {} SET DEFAULT {zero};\n",
                ordo_schema::ddl::q(&old.column())
            ));
        }
        Ok(())
    }
}

/// The conversion a mapping from `from` into `to` would be written with,
/// for a refusal's example: `int(count)`, `text(count)`, or the field.
fn convert_example(from: &ordo_schema::Field, to: &ordo_schema::Field) -> String {
    use ordo_schema::check::Family;
    let (a, b) = (
        ordo_schema::check::field_type(from).map(|t| t.family),
        ordo_schema::check::field_type(to),
    );
    let n = &from.name;
    match (a, b) {
        (Some(x), Some(t)) if t.family == Family::Text && x != Family::Text => format!("text({n})"),
        (Some(Family::Text), Some(t)) if t.family == Family::Number => {
            format!("int({n})")
        }
        (Some(Family::Number), Some(t)) if t.family == Family::Number => {
            format!("round({n}, {})", t.places.unwrap_or(0))
        }
        (Some(Family::Text), Some(t)) if t.family == Family::Bool => format!("bool({n})"),
        (Some(Family::Text), Some(t)) if t.family == Family::Date => format!("date({n})"),
        (Some(Family::Text), Some(t)) if t.family == Family::Datetime => {
            format!("datetime({n})")
        }
        _ => n.clone(),
    }
}

/// Whether the mapping `src` gives what `f` holds (type casts on a rename,
/// `forward-gaps` asks 15 and 17): the same kind, and for a number no more
/// places than `f` keeps. `None` when it does, or when the kind cannot be
/// told without the database. Else the refusal, naming a conversion.
///
/// A conversion Ordo has no function for (text to a date) is refused as
/// `map_cast_not_built`; one that loses places as `map_cast_required`,
/// naming `round`, since Ordo never rounds unasked. A `money` field is
/// stored in minor units, and no mapping fills one yet.
fn mapping_fits(
    entity: &str,
    f: &ordo_schema::Field,
    over: &[ordo_schema::Field],
    expr: &ordo_syntax::Expr,
    src: &str,
    example: &str,
) -> Option<(&'static str, String)> {
    use ordo_schema::check::Family;
    let want = ordo_schema::check::field_type(f)?;
    let fix = if example.is_empty() || example == src {
        String::new()
    } else {
        format!(", for example `--fill {entity}.{}={example}`", f.name)
    };
    // A money field is stored in minor units and a mapping gives major
    // ones, converted exactly ([`stored_sql`]): only a value whose places
    // are known to fit converts without rounding.
    let money = money_places(f);
    let Some(got) = ordo_schema::check::mapping_type(over, expr) else {
        return money.map(|p| {
            (
                "map_cast_required",
                format!(
                    "`{entity}.{}` is money with {p} place(s), and Ordo cannot tell how many \
                     `{src}` gives. State it: `--fill {entity}.{}=round({src}, {p})`",
                    f.name, f.name
                ),
            )
        });
    };
    if want.family != got.family {
        let built = matches!(
            (got.family, want.family),
            (_, Family::Text)
                | (Family::Text, Family::Number)
                | (Family::Text, Family::Bool)
                | (Family::Text, Family::Date)
                | (Family::Text, Family::Datetime)
        );
        if !built {
            return Some((
                "map_cast_not_built",
                format!(
                    "`{entity}.{}` holds {} and `{src}` gives {}. Ordo has no conversion from {} to {} yet. Keep the type in this version, or fill `{}` with an op",
                    f.name,
                    want.family.as_str(),
                    got.family.as_str(),
                    got.family.as_str(),
                    want.family.as_str(),
                    f.name
                ),
            ));
        }
        return Some((
            "map_cast_required",
            format!(
                "`{entity}.{}` holds {} and `{src}` gives {}. Ordo does not convert unasked: state the conversion{fix}",
                f.name,
                want.family.as_str(),
                got.family.as_str()
            ),
        ));
    }
    if let (Some(keep), Some(has)) = (want.places, got.places) {
        if has > keep {
            return Some((
                "map_cast_required",
                format!(
                    "`{entity}.{}` keeps {keep} place(s) and `{src}` gives {has}. Ordo never \
                     rounds unasked: state it with `round`{fix}",
                    f.name
                ),
            ));
        }
    }
    if let (Some(p), None) = (money, got.places) {
        return Some((
            "map_cast_required",
            format!(
                "`{entity}.{}` is money with {p} place(s), and Ordo cannot tell how many `{src}` \
                 gives. State it: `--fill {entity}.{}=round({src}, {p})`",
                f.name, f.name
            ),
        ));
    }
    None
}

/// The places of a `money` field, or `None` for any other.
fn money_places(f: &ordo_schema::Field) -> Option<u8> {
    match f.ty {
        ordo_schema::FieldTy::Scalar(ordo_syntax::ScalarTy::Money(p)) if !f.sealed => Some(p),
        _ => None,
    }
}

/// A mapping's SQL as `f`'s column stores it. A mapping reads and gives
/// money in major units (`check` does too, 27ak); a `money(p)` column holds
/// minor ones, so the value is multiplied by `10^p`, which rounds nothing,
/// and stored as the column's integer. [`mapping_fits`] has already refused
/// a value with more places than `p`.
pub fn stored_sql(f: &ordo_schema::Field, sql: &str) -> String {
    match money_places(f) {
        Some(0) => format!("(({sql}))::bigint"),
        Some(p) => format!("(({sql}) * 1{})::bigint", "0".repeat(usize::from(p))),
        None => sql.to_string(),
    }
}

/// A declared rename in a stored plan (increment 11a): the statements of
/// the expand, the backfill that copies the old column into the new one,
/// and the new column's `NOT NULL`, which lands when the move closes.
///
/// The expand adds the new column open to nulls (with its default, if it
/// has one). The old column keeps its `NOT NULL`, so the version before
/// still loads over the database; when it has no default it gets the new
/// field's, so the new version's inserts, which do not name it, are taken
/// and the dual writes set its value in the same transaction. Until the
/// move closes, the new field's `required` is held by the host's guards on
/// every write (`ordo_exec::overlay`). A sealed or file field is not copied
/// this way: its copy needs the write path's custody.
type RenameParts = (Vec<String>, BackfillStep, Option<String>);

fn rename_backfill(
    c: &Change,
    e: &ordo_schema::Entity,
    live: &LiveShape,
    from: &str,
    field: &str,
    version: &str,
) -> Result<RenameParts, Box<Refused>> {
    let refuse = |class: &'static str, why: String| -> Box<Refused> {
        Box::new(Refused {
            change: c.clone(),
            class,
            why,
            run: None,
        })
    };
    let Some(f) = e.field(field) else {
        return Err(refuse(
            "mapping_invalid",
            format!("`{}.{field}` is not declared", e.name),
        ));
    };
    if f.sealed || f.indexed || f.is_content() {
        return Err(refuse(
            "rename_backfill_not_built",
            format!(
                "`{}.{field}` is sealed or a file, and the backfill worker copies neither: a \
                 sealed copy needs a key lease (increment 13), a file's handle the upload's \
                 custody. Apply the rename with `ordo apply`, which copies it in the step",
                e.name
            ),
        ));
    }
    let mut open = e.clone();
    for g in open.fields.iter_mut().filter(|g| g.name == field) {
        g.optional = true;
    }
    let of = open
        .field(field)
        .ok_or_else(|| refuse("mapping_invalid", format!("`{}.{field}`", e.name)))?;
    let mut expand = rename_recorded(e, f, from, version);
    expand.extend(
        ordo_schema::ddl::add_column(&open, of)
            .map_err(|x| refuse("mapping_invalid", format!("{}: {}", x.code, x.message)))?,
    );
    expand.extend(rename_old_default(e, f, live, from).map_err(|why| {
        let (class, why) = match why.split_once(": ") {
            Some(("prev_default_required", rest)) => ("prev_default_required", rest.to_string()),
            _ => ("mapping_invalid", why),
        };
        refuse(class, why)
    })?);
    let t = ordo_schema::ddl::q(&e.name);
    let close = (!f.optional).then(|| {
        format!(
            "ALTER TABLE {t} ALTER COLUMN {} SET NOT NULL;\n",
            ordo_schema::ddl::q(&f.column())
        )
    });
    Ok((
        expand,
        BackfillStep {
            code: c.code(),
            entity: e.name.clone(),
            field: field.to_string(),
            column: f.column(),
            column_ty: ordo_schema::ddl::column_ty(f),
            mapping: FillMapping::Expr(from.to_string()),
            sql: Some(ordo_schema::ddl::q(from)),
            audit: ordo_commandlog::BackfillAudit::Summarised,
            sealing_from: None,
            kept_plaintext: None,
            fallback_sql: None,
            indexing_from: None,
        },
        close,
    ))
}

/// The two steps a foreign key, an enum pin or a check takes onto a table
/// that exists (§3.7): `ADD CONSTRAINT … NOT VALID` in the transaction,
/// a moment's lock and no scan, then `VALIDATE CONSTRAINT` on its own,
/// scanning the rows under a lock that lets writes continue.
///
/// The change reaches the triage only for a table the live shape holds: a
/// constraint on a new table rides inside its `CREATE TABLE`
/// ([`Change::AddEntity`]), so the row count does not enter here. An
/// empty table pays an empty scan.
fn not_valid_then_validate(
    c: &Change,
    e: &ordo_schema::Entity,
    object: &str,
    sql: &str,
) -> [Step; 2] {
    let table = ordo_schema::ddl::q(&e.name);
    let name = ordo_schema::ddl::q(object);
    [
        Step {
            code: c.code(),
            phase: Phase::Alter,
            sql: format!("{} NOT VALID;\n", sql.trim_end().trim_end_matches(';')),
            index: None,
            constraint: None,
            table: e.name.clone(),
        },
        Step {
            code: c.code(),
            phase: Phase::Validate,
            sql: format!("ALTER TABLE {table} VALIDATE CONSTRAINT {name};\n"),
            index: None,
            constraint: Some(object.to_string()),
            table: e.name.clone(),
        },
    ]
}

/// The class-C rule for a unique: apply when it constrains no existing
/// data, refuse with the statement otherwise.
///
/// A unique has no `NOT VALID` form. Its index is built under the lock,
/// so over rows it is refused with the plain statement carried, until
/// §3.7's online form (an index built `CONCURRENTLY`, then
/// `ADD CONSTRAINT … USING INDEX`) is built.
#[allow(clippy::too_many_arguments)]
fn constraint(
    c: &Change,
    e: &ordo_schema::Entity,
    columns: &[String],
    live_rows: i64,
    arriving: &BTreeSet<(String, String)>,
    sql: String,
    steps: &mut Vec<Step>,
    refused: &mut Vec<Refused>,
) {
    let free = live_rows == 0
        || columns
            .iter()
            .all(|col| arriving.contains(&(e.name.clone(), col.clone())));
    if free {
        steps.push(Step {
            code: c.code(),
            phase: Phase::Alter,
            sql,
            index: None,
            constraint: None,
            table: e.name.clone(),
        });
        return;
    }
    refused.push(Refused {
        change: c.clone(),
        class: "constraint_over_existing_rows",
        why: format!(
            "`{}` holds {live_rows} row(s) and this unique names a column they already have. \
             A unique has no `NOT VALID` form, so it would scan every row under an ACCESS \
             EXCLUSIVE lock; its online form (§3.7) is not built yet. The probe is clean, so \
             the statement will succeed, and it is carried for the deployment owner who has \
             read the probe rather than run unasked.",
            e.name
        ),
        run: Some(sql.trim_end().to_string()),
    });
}

fn not_built(c: &Change) -> Refused {
    let why = match c.class() {
        Class::B => {
            "transforming: needs the write barrier, the chunked backfill and the verify pass \
             of increment 3 (sealed and blind-index forms: increment 4). Hand-written SQL \
             would lose the audit spine's record of it."
        }
        Class::C => {
            "a constraint drop is a one-way door (§5 C6): rows that violate the old rule \
             accumulate the instant it goes. It is also artifact-first, because the serving \
             artifact still declares it. Increment 5 owns drops."
        }
        Class::D => {
            "destructive: its own deploy and its own confirmation, with the undo-horizon \
             disclosure (§5 D, §7.2). Increment 5."
        }
        Class::A => "not applied by this increment",
    };
    Refused {
        change: c.clone(),
        class: "not_class_a",
        why: why.into(),
        run: None,
    }
}

/// What executing did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Executed {
    /// Statements committed in the one transaction.
    pub transactional: usize,
    /// Constraints added `NOT VALID` in it and validated after it.
    pub validated: usize,
    /// Indexes created concurrently after it, all valid.
    pub indexes: usize,
    /// How many times a statement waited out its lock and the apply
    /// backed off and tried again before this succeeded.
    pub retries: u32,
}

/// `ORDO_APPLY_LOCK_TIMEOUT_MS` when unset: how long one statement waits
/// for its lock. `plan-evolution-plans.md` §3.7's default.
pub const LOCK_TIMEOUT_MS: u64 = 2_000;
/// `ORDO_APPLY_LOCK_RETRIES` when unset: how many more times a statement
/// that waited out its lock is tried.
pub const LOCK_RETRIES: u32 = 5;
/// `ORDO_APPLY_LOCK_BACKOFF_MS` when unset: the pause before the first
/// retry. It doubles each retry after that.
pub const LOCK_BACKOFF_MS: u64 = 500;

/// How long a DDL statement waits for its lock, and how the apply tries
/// again when it does not get it (`plan-evolution-plans.md` §3.7).
///
/// A schema statement takes an `ACCESS EXCLUSIVE` lock on its table, and
/// without `lock_timeout` it queues behind every open transaction on that
/// table while every new one queues behind it: a long report holds the
/// apply, and the apply holds the site. With it, the statement gives up
/// after `lock_timeout`, the transaction rolls back, nothing has changed,
/// and the apply waits `backoff` (doubling) and tries again, `retries`
/// times. Then it fails naming the table it could not lock.
///
/// Settings with shipped defaults, read from `ORDO_APPLY_LOCK_TIMEOUT_MS`,
/// `ORDO_APPLY_LOCK_RETRIES` and `ORDO_APPLY_LOCK_BACKOFF_MS`
/// (`docs/settings.md` §7). With the defaults the longest an apply waits
/// is about 27 s: 6 attempts of 2 s and 15.5 s of backoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockPolicy {
    pub lock_timeout: Duration,
    pub retries: u32,
    pub backoff: Duration,
}

impl Default for LockPolicy {
    fn default() -> Self {
        LockPolicy {
            lock_timeout: Duration::from_millis(LOCK_TIMEOUT_MS),
            retries: LOCK_RETRIES,
            backoff: Duration::from_millis(LOCK_BACKOFF_MS),
        }
    }
}

impl LockPolicy {
    /// The environment's values, the defaults for what it leaves unset.
    ///
    /// A value that is not a number reads as unset here, which is the
    /// library's half of the bargain `ordo_exec::PoolLimits::from_env`
    /// strikes: the server's `RuntimeConfig::from_env` refuses the boot on
    /// the same variable, so a deployment never runs on a default it did
    /// not choose, and a tool or test that sets nothing still works.
    pub fn from_env() -> LockPolicy {
        let var = |k: &str| std::env::var(k).ok();
        LockPolicy::parse(
            var("ORDO_APPLY_LOCK_TIMEOUT_MS").as_deref(),
            var("ORDO_APPLY_LOCK_RETRIES").as_deref(),
            var("ORDO_APPLY_LOCK_BACKOFF_MS").as_deref(),
        )
    }

    /// [`LockPolicy::from_env`] over given values, so the reading is
    /// testable without touching the process environment.
    pub fn parse(
        timeout_ms: Option<&str>,
        retries: Option<&str>,
        backoff_ms: Option<&str>,
    ) -> LockPolicy {
        let num = |v: Option<&str>| v.and_then(|s| s.trim().parse::<u64>().ok());
        let d = LockPolicy::default();
        LockPolicy {
            lock_timeout: num(timeout_ms).map_or(d.lock_timeout, Duration::from_millis),
            retries: num(retries)
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(d.retries),
            backoff: num(backoff_ms).map_or(d.backoff, Duration::from_millis),
        }
    }

    /// The pause before retry number `retry` (from 1): `backoff` doubled
    /// `retry - 1` times.
    fn pause(&self, retry: u32) -> Duration {
        self.backoff
            .saturating_mul(2u32.saturating_pow(retry.saturating_sub(1).min(16)))
    }

    /// `SET [LOCAL] lock_timeout`, as Postgres spells the value.
    fn set(&self, local: bool) -> String {
        format!(
            "SET {}lock_timeout = '{}ms'",
            if local { "LOCAL " } else { "" },
            self.lock_timeout.as_millis()
        )
    }
}

/// Why executing stopped, and what state it left.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExecFailure {
    /// The transaction rolled back. Nothing changed.
    Transaction { sql: String, error: String },
    /// A statement waited [`LockPolicy::lock_timeout`] for a lock on
    /// `table` that another session holds, `attempts` times with backoff
    /// between, and never got it. Nothing changed: each attempt's
    /// transaction rolled back, and an index attempt dropped what it had
    /// begun.
    LockTimeout {
        table: String,
        sql: String,
        attempts: u32,
        lock_timeout: Duration,
        error: String,
    },
    /// The transaction committed with `constraint` added `NOT VALID`, and
    /// `VALIDATE CONSTRAINT` on `table` then failed: a row written between
    /// the plan's probe and the add breaks it, or (`lock_attempts` set) the
    /// table's lock never came. The constraint was dropped again, so the
    /// table holds what the transaction committed and nothing of the
    /// constraint, and the next apply plans it afresh; `dropped` says
    /// whether that drop went through. No index after it was built.
    // The four texts are `Box<str>` to keep `ExecFailure` under clippy's
    // `result_large_err` threshold, which CI's newer toolchain enforces.
    Validate {
        table: Box<str>,
        constraint: Box<str>,
        sql: Box<str>,
        error: Box<str>,
        /// `Some(n)`: the validate waited out its lock `n` times and never
        /// got it. `None`: the rows failed it.
        lock_attempts: Option<u32>,
        transactional: usize,
        validated_before: usize,
        dropped: Result<(), String>,
    },
    /// The transaction committed and a concurrent index after it did not
    /// become valid. Columns and constraints are live; this index is
    /// present by name and used by nothing, and must be dropped before a
    /// retry can create it.
    Index {
        name: String,
        error: Option<String>,
        transactional: usize,
        indexes_before: usize,
    },
}

impl std::fmt::Display for ExecFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExecFailure::Transaction { sql, error } => write!(
                f,
                "the transaction rolled back on `{}`: {error}",
                sql.trim()
            ),
            ExecFailure::LockTimeout {
                table,
                sql,
                attempts,
                lock_timeout,
                error,
            } => write!(
                f,
                "could not lock table `{table}`: another session holds a lock on it; gave up \
                 after {attempts} attempt{} of {} ms each (ORDO_APPLY_LOCK_TIMEOUT_MS, \
                 ORDO_APPLY_LOCK_RETRIES). Nothing changed. Statement: `{}`. Last error: {error}",
                if *attempts == 1 { "" } else { "s" },
                lock_timeout.as_millis(),
                sql.trim()
            ),
            ExecFailure::Validate {
                table,
                constraint,
                error,
                lock_attempts,
                dropped,
                ..
            } => {
                match lock_attempts {
                    Some(attempts) => write!(
                        f,
                        "could not lock table `{table}` to validate constraint `{constraint}`: \
                         another session holds a lock on it; gave up after {attempts} \
                         attempt{} (ORDO_APPLY_LOCK_TIMEOUT_MS, ORDO_APPLY_LOCK_RETRIES). \
                         Last error: {error}.",
                        if *attempts == 1 { "" } else { "s" },
                    )?,
                    None => write!(
                        f,
                        "constraint `{constraint}` on table `{table}` failed validation: \
                         existing rows break it ({error}).",
                    )?,
                }
                match dropped {
                    Ok(()) => write!(
                        f,
                        " The constraint was dropped again; the table's other changes are \
                         live. Fix the rows and apply again."
                    ),
                    Err(e) => write!(
                        f,
                        " Dropping the constraint again failed too ({e}); it is in place NOT \
                         VALID. Run `ALTER TABLE {} DROP CONSTRAINT {}` and apply again.",
                        ordo_schema::ddl::q(table),
                        ordo_schema::ddl::q(constraint)
                    ),
                }
            }
            ExecFailure::Index { name, error, .. } => write!(
                f,
                "index `{name}` is INVALID{}; run `DROP INDEX CONCURRENTLY {}` and apply again",
                error
                    .as_ref()
                    .map(|e| format!(" ({e})"))
                    .unwrap_or_default(),
                ordo_schema::ddl::q(name)
            ),
        }
    }
}

/// Send the steps: the tables and alters in one transaction, then each
/// constraint validation on its own, then each concurrent index on its
/// own, read back for validity. Lock waits are bounded by
/// [`LockPolicy::from_env`]; [`execute_with`] takes the policy.
pub async fn execute(pool: &Pool, steps: &[Step]) -> Result<Executed, ExecFailure> {
    execute_with(pool, steps, &LockPolicy::from_env()).await
}

/// [`execute`] under a given [`LockPolicy`] (§3.7).
///
/// Every statement runs with `lock_timeout` set. The transaction sets it
/// `LOCAL`, so it ends with the transaction; a validate and a concurrent
/// index set it for their session and reset it after, on the one
/// connection ([`Pool::rows_in_session`]). A statement that waits it out
/// is [`ordo_exec::PoolError::LockTimeout`], and on that error alone the
/// apply backs off and tries again: the whole transaction from the top,
/// because the server aborted it; the validate as it stands, because a
/// validate that did not finish changed nothing; the index after dropping
/// what the attempt had begun, because an interrupted `CREATE INDEX
/// CONCURRENTLY` leaves an INVALID index by that name and a retry would
/// then fail on the name. Any other error fails as it always did.
///
/// A validate that fails for good, on its rows or on its lock, drops the
/// constraint again before returning ([`ExecFailure::Validate`]).
pub async fn execute_with(
    pool: &Pool,
    steps: &[Step],
    locks: &LockPolicy,
) -> Result<Executed, ExecFailure> {
    // A rename's records in `$renames` first, before any table's lock: a
    // write takes `$renames` first too, so the two never wait on each
    // other in opposite orders (increment 11a).
    let (records, rest): (Vec<&Step>, Vec<&Step>) = steps
        .iter()
        .filter(|s| matches!(s.phase, Phase::Table | Phase::Alter))
        .partition(|s| is_rename_record(&s.sql));
    let tx_steps: Vec<&Step> = records.into_iter().chain(rest).collect();
    let validate_steps: Vec<&Step> = steps
        .iter()
        .filter(|s| s.phase == Phase::Validate)
        .collect();
    let idx_steps: Vec<&Step> = steps
        .iter()
        .filter(|s| s.phase == Phase::ConcurrentIndex)
        .collect();
    let attempts = locks.retries.saturating_add(1);
    let mut retries = 0u32;

    let mut transactional = 0usize;
    if !tx_steps.is_empty() {
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            match run_transaction(pool, &tx_steps, locks).await {
                Ok(n) => {
                    transactional = n;
                    break;
                }
                Err(Attempt::LockTimeout { .. }) if attempt < attempts => {
                    retries += 1;
                    tokio::time::sleep(locks.pause(attempt)).await;
                }
                Err(Attempt::LockTimeout { step, error }) => {
                    return Err(ExecFailure::LockTimeout {
                        table: step.table.clone(),
                        sql: step.sql.clone(),
                        attempts,
                        lock_timeout: locks.lock_timeout,
                        error,
                    });
                }
                Err(Attempt::Failed(f)) => return Err(f),
            }
        }
    }

    let mut validated = 0usize;
    for s in &validate_steps {
        let constraint = s.constraint.clone().unwrap_or_default();
        let mut attempt = 0u32;
        let (error, lock_attempts) = loop {
            attempt += 1;
            match pool
                .rows_in_session(&[&locks.set(false), &s.sql, "RESET lock_timeout"])
                .await
            {
                Ok(_) => break (None, None),
                // The validate changed nothing; the next attempt starts
                // where this one did.
                Err(PoolError::LockTimeout(_)) if attempt < attempts => {
                    retries += 1;
                    tokio::time::sleep(locks.pause(attempt)).await;
                }
                Err(PoolError::LockTimeout(error)) => {
                    break (Some(error.into_string()), Some(attempts))
                }
                Err(e) => break (Some(e.to_string()), None),
            }
        };
        let Some(error) = error else {
            validated += 1;
            continue;
        };
        // The constraint stays NOT VALID otherwise, and the live shape
        // would read it as present: no later apply would validate it. Drop
        // it, so the next apply plans it afresh and its probe names the
        // rows. The drop's own lock wait is bounded the same way.
        let dropped = pool
            .rows_in_session(&[
                &locks.set(false),
                &format!(
                    "ALTER TABLE {} DROP CONSTRAINT IF EXISTS {}",
                    ordo_schema::ddl::q(&s.table),
                    ordo_schema::ddl::q(&constraint)
                ),
                "RESET lock_timeout",
            ])
            .await
            .map(|_| ())
            .map_err(|e| e.to_string());
        return Err(ExecFailure::Validate {
            table: s.table.as_str().into(),
            constraint: constraint.into(),
            sql: s.sql.as_str().into(),
            error: error.into(),
            lock_attempts,
            transactional,
            validated_before: validated,
            dropped,
        });
    }

    let mut indexes = 0usize;
    for s in &idx_steps {
        let name = s.index.clone().unwrap_or_default();
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let sent = pool
                .rows_in_session(&[&locks.set(false), &s.sql, "RESET lock_timeout"])
                .await;
            if let Err(PoolError::LockTimeout(error)) = &sent {
                // What the interrupted build left behind, if anything, so
                // the next attempt (or the next apply) starts clean. Its
                // own lock wait is bounded the same way; if even the drop
                // cannot get in, the index stays and the failure says so.
                let drop = pool
                    .rows_in_session(&[
                        &locks.set(false),
                        &format!(
                            "DROP INDEX CONCURRENTLY IF EXISTS {}",
                            ordo_schema::ddl::q(&name)
                        ),
                        "RESET lock_timeout",
                    ])
                    .await;
                if let Err(e) = drop {
                    return Err(ExecFailure::Index {
                        name,
                        error: Some(format!(
                            "could not lock table `{}` ({error}), and dropping the index the \
                             attempt began failed too: {e}",
                            s.table
                        )),
                        transactional,
                        indexes_before: indexes,
                    });
                }
                if attempt < attempts {
                    retries += 1;
                    tokio::time::sleep(locks.pause(attempt)).await;
                    continue;
                }
                return Err(ExecFailure::LockTimeout {
                    table: s.table.clone(),
                    sql: s.sql.clone(),
                    attempts,
                    lock_timeout: locks.lock_timeout,
                    error: error.to_string(),
                });
            }
            let valid = migrate::index_valid(pool, pool.schema(), &name).await;
            match (sent, valid) {
                (Ok(_), Ok(Some(true))) => {
                    indexes += 1;
                    break;
                }
                (sent, valid) => {
                    return Err(ExecFailure::Index {
                        name,
                        error: sent
                            .err()
                            .map(|e| e.to_string())
                            .or_else(|| valid.err().map(|e| e.to_string())),
                        transactional,
                        indexes_before: indexes,
                    });
                }
            }
        }
    }
    Ok(Executed {
        transactional,
        validated,
        indexes,
        retries,
    })
}

/// One attempt at the transactional steps.
enum Attempt<'a> {
    /// `step` waited out `lock_timeout`. The server aborted the
    /// transaction; nothing of this attempt landed.
    LockTimeout { step: &'a Step, error: String },
    /// Anything else: the apply's failure as it stands.
    Failed(ExecFailure),
}

async fn run_transaction<'a>(
    pool: &Pool,
    steps: &[&'a Step],
    locks: &LockPolicy,
) -> Result<usize, Attempt<'a>> {
    let begin = |sql: &str, e: PoolError| {
        Attempt::Failed(ExecFailure::Transaction {
            sql: sql.into(),
            error: e.to_string(),
        })
    };
    let tx = pool.begin().await.map_err(|e| begin("BEGIN", e))?;
    let set = locks.set(true);
    tx.rows(&set).await.map_err(|e| begin(&set, e))?;
    let mut n = 0usize;
    for s in steps {
        match tx.rows(&s.sql).await {
            Ok(_) => n += 1,
            // Dropped without commit on both arms: the server aborts it.
            Err(PoolError::LockTimeout(error)) => {
                return Err(Attempt::LockTimeout {
                    step: s,
                    error: error.into_string(),
                });
            }
            Err(e) => {
                return Err(Attempt::Failed(ExecFailure::Transaction {
                    sql: s.sql.clone(),
                    error: e.to_string(),
                }));
            }
        }
    }
    tx.commit().await.map_err(|e| begin("COMMIT", e))?;
    Ok(n)
}

// ── the record ──────────────────────────────────────────────────────────

/// What one `$migrations` row and its event say.
pub struct Record<'a> {
    pub kind: &'a str,
    pub from: Option<&'a str>,
    pub to: &'a str,
    pub actor: &'a str,
    /// What the caller was: `ordo apply`, `std.deployment.evolve`, or the
    /// platform op that 18l adds.
    pub op: &'a str,
    pub changes: &'a str,
    pub ddl: &'a str,
    pub phase: &'a str,
    pub note: &'a str,
}

/// Write the `$migrations` row and its deployment-scoped security event.
/// Returns the row's `seq` and a one-line note about the event.
///
/// The event is recorded the way `ordo keys` records a custody action:
/// observed into a throwaway recorder, drained, appended in one
/// transaction. `space: None` routes it to `Scope::Deployment`, because
/// one set of tables holds every space and a schema change is nobody's
/// tenant record (§7.1). The row is written on its own connection, never
/// inside the DDL transaction, so a failed apply still leaves a row
/// saying it failed.
pub async fn record(pool: &Pool, r: &Record<'_>) -> Result<(i64, String), String> {
    migrate::ensure_migrations_table(pool)
        .await
        .map_err(|e| format!("$migrations: {e}"))?;
    let seq = migrate::record_migration(
        pool,
        &migrate::MigrationRecord {
            seq: 0,
            kind: r.kind.into(),
            from_version: r.from.map(str::to_string),
            to_version: r.to.into(),
            actor: r.actor.into(),
            at: now_ms(),
            changes: r.changes.into(),
            ddl: r.ddl.into(),
            phase: r.phase.into(),
            note: r.note.into(),
        },
    )
    .await
    .map_err(|e| format!("$migrations: {e}"))?;

    let recorder = ordo_secevent::Recorder::default();
    recorder.observe(
        ordo_secevent::Observation {
            space: None,
            subject: ordo_secevent::Subject::member(r.actor),
            op: r.op.into(),
            kind: ordo_secevent::EventKind::SchemaMigration {
                migration: format!("{seq}"),
                phase: r.phase.into(),
            },
            at: ordo_commandlog::Timestamp(now_ms()),
            correlation: ordo_secevent::correlation::adopt(&format!("mig_{seq}")),
        },
        ordo_secevent::Relationship::None,
    );
    let entries = recorder.drain_all(ordo_commandlog::Timestamp(now_ms()));
    let event = match pool.begin().await {
        Err(e) => format!("event NOT RECORDED ({e}); the apply still happened"),
        Ok(tx) => {
            let mut failed = None;
            for e in &entries {
                if let Err(err) = tx.append_security_entry(e).await {
                    failed = Some(err.to_string());
                    break;
                }
            }
            match failed {
                Some(err) => format!("event NOT RECORDED ({err}); the apply still happened"),
                None => match tx.commit().await {
                    Ok(()) => "event recorded on the deployment stream".into(),
                    Err(e) => format!("event NOT RECORDED ({e}); the apply still happened"),
                },
            }
        }
    };
    Ok((seq, event))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ── finishing a step ────────────────────────────────────────────────────

impl ExecFailure {
    /// The `$migrations` phase this failure is recorded under.
    pub fn phase(&self) -> &'static str {
        match self {
            // A lock that never came: every attempt rolled back, and
            // an index attempt dropped what it had started, so the
            // database is as it was.
            ExecFailure::Transaction { .. } | ExecFailure::LockTimeout { .. } => {
                migrate::phase::FAILED
            }
            // The transaction committed; the constraint was dropped
            // again, so the table holds the other changes and nothing
            // of it.
            ExecFailure::Validate { .. } => migrate::phase::VALIDATE_FAILED,
            ExecFailure::Index { .. } => migrate::phase::INDEX_INVALID,
        }
    }
}

/// Who sent a set of steps outside an apply, and what they were for. It is
/// what the `$migrations` row says when they fail.
pub struct Sent<'a> {
    pub actor: &'a str,
    pub op: &'a str,
    /// One line: `end of step 0.1.0 → 0.2.0`.
    pub what: &'a str,
}

/// [`execute`], and a `$migrations` row when it fails. An apply writes its
/// own row ([`apply_planned`]); every other sender of steps calls this, so
/// a failure of theirs is on the record too.
///
/// The row's version is the one the database already records: a failed
/// send never moves it, whatever the phase.
pub async fn execute_recorded(
    pool: &Pool,
    steps: &[Step],
    sent: &Sent<'_>,
) -> Result<Executed, ExecFailure> {
    let failure = match execute(pool, steps).await {
        Ok(done) => return Ok(done),
        Err(f) => f,
    };
    // With no recorded version there is nothing a row could keep in place,
    // and a row would give the database one. The failure is returned alone.
    if let Ok(ordo_exec::spacedb::TargetVersion::At(at)) =
        ordo_exec::spacedb::recorded_version(pool).await
    {
        let ddl: String = steps.iter().map(|s| s.sql.as_str()).collect();
        // The failure is what the caller is told. A row that could not be
        // written does not replace it.
        let _ = record(
            pool,
            &Record {
                kind: migrate::kind::ADDITIVE,
                from: Some(&at),
                to: &at,
                actor: sent.actor,
                op: sent.op,
                changes: sent.what,
                ddl: &ddl,
                phase: failure.phase(),
                note: &failure.to_string(),
            },
        )
        .await;
    }
    Err(failure)
}

/// **The rows checked against what a step held**, before the uniques and
/// checks land: one that would not land refuses, naming it and the first
/// rows that break it, `space/id`, with `fix`. Nothing lands then.
pub async fn check_held(pool: &Pool, held: &[Held], to: &str, fix: &str) -> Result<(), String> {
    for h in held {
        let rows = h.breaking(pool, 5).await?;
        if rows.is_empty() {
            continue;
        }
        let (rule, asks) = h.rule(to);
        return Err(format!(
            "`{}` {rule} ({asks}), and it cannot land: {} break{} it: {}. Nothing \
             landed. Change those rows, then {fix}",
            h.entity,
            if rows.len() >= 5 {
                "these rows and maybe more".to_string()
            } else if rows.len() == 1 {
                "1 row".to_string()
            } else {
                format!("{} rows", rows.len())
            },
            if rows.len() == 1 { "s" } else { "" },
            rows.join(", "),
        ));
    }
    Ok(())
}

/// **A held check leaves `$held`** once it has landed. Nothing when none
/// was recorded.
async fn forget_held(pool: &Pool, held: &[Held]) -> Result<(), PoolError> {
    for h in held {
        match pool
            .rows(&format!(
                "DELETE FROM \"$held\" WHERE \"entity\" = {} AND \"name\" = {}",
                ordo_exec::sql_lit(&h.entity),
                ordo_exec::sql_lit(&h.name)
            ))
            .await
        {
            Ok(_) => {}
            Err(e) if e.is_missing_table() => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// **A fill's record leaves `$fills`** once its `NOT NULL` has landed.
/// Nothing when none was recorded.
async fn forget_fills(pool: &Pool, fills: &[BackfillStep]) -> Result<(), PoolError> {
    for b in fills.iter().filter(|b| b.code != "B4") {
        match pool
            .rows(&format!(
                "DELETE FROM \"$fills\" WHERE \"entity\" = {} AND \"field\" = {}",
                ordo_exec::sql_lit(&b.entity),
                ordo_exec::sql_lit(&b.field)
            ))
            .await
        {
            Ok(_) => {}
            Err(e) if e.is_missing_table() => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// What a step's end lands, for [`land_step`].
pub struct Landing<'a> {
    /// The uniques and checks the step held to its end.
    pub held: &'a [Held],
    /// The statements kept for the end: each `NOT NULL`, each held
    /// constraint, each drop.
    pub after: &'a [Step],
    /// The fills whose `NOT NULL` lands here.
    pub fills: &'a [BackfillStep],
    /// The version the step leads to.
    pub to: &'a str,
    /// What to do after changing the rows that break a held constraint.
    pub fix: &'a str,
    pub sent: Sent<'a>,
}

/// Why a step's end did not land.
#[derive(Debug, Clone)]
pub enum NotLanded {
    /// Rows break a unique or a check the step held. Nothing landed.
    HeldBroken(String),
    /// The statements failed. `$migrations` holds a row saying so.
    ExecFailed(ExecFailure),
    /// The statements landed, and a record of the step could not be
    /// cleared. Running the end again clears it.
    Internal(String),
}

impl NotLanded {
    /// The greppable class, the one both callers always reported.
    pub fn class(&self) -> &'static str {
        match self {
            NotLanded::HeldBroken(_) => "held_constraint_broken",
            NotLanded::ExecFailed(_) => "execute_failed",
            NotLanded::Internal(_) => "internal",
        }
    }

    /// Asking again may succeed with nothing changed.
    pub fn transient(&self) -> bool {
        matches!(self, NotLanded::Internal(_))
    }
}

impl std::fmt::Display for NotLanded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotLanded::HeldBroken(why) | NotLanded::Internal(why) => f.write_str(why),
            NotLanded::ExecFailed(failure) => write!(f, "{failure}"),
        }
    }
}

/// **Land a step's end on one database.** The one way a step finishes,
/// for a step run there (`ordo evolve --run`) and for the close of a
/// dual-write move's soak:
///
/// 1. the rows are checked against each held unique and check;
/// 2. the end's statements are sent, and a failure is recorded;
/// 3. each fill and each held check leaves its record, having landed.
///
/// It does not record the version: the caller has its own leavings to
/// record first, then calls [`record_step`].
pub async fn land_step(pool: &Pool, l: &Landing<'_>) -> Result<(), NotLanded> {
    check_held(pool, l.held, l.to, l.fix)
        .await
        .map_err(NotLanded::HeldBroken)?;
    if !l.after.is_empty() {
        execute_recorded(pool, l.after, &l.sent)
            .await
            .map_err(NotLanded::ExecFailed)?;
    }
    forget_fills(pool, l.fills)
        .await
        .map_err(|e| NotLanded::Internal(format!("$fills: {e}")))?;
    forget_held(pool, l.held)
        .await
        .map_err(|e| NotLanded::Internal(format!("$held: {e}")))?;
    Ok(())
}

/// Why a finished step was not recorded.
#[derive(Debug, Clone)]
pub enum NotRecorded {
    /// The database does not hold the version the step leads to.
    StillBehind(SchemaState),
    Internal(String),
}

/// **Record that a database holds `to`**, once a step's end has landed.
/// What was applied is checked, not assumed: the database is read against
/// `schema` first, and one that lacks part of it is refused. Nothing is
/// written when the database already records `to`.
pub async fn record_step(
    pool: &Pool,
    schema: &Schema,
    from: &str,
    to: &str,
    sent: &Sent<'_>,
) -> Result<(), NotRecorded> {
    match schema_state(pool, schema).await {
        Ok(SchemaState::Matches { .. }) => {}
        Ok(other) => return Err(NotRecorded::StillBehind(other)),
        Err(e) => return Err(NotRecorded::Internal(e)),
    }
    match ordo_exec::spacedb::recorded_version(pool).await {
        Ok(ordo_exec::spacedb::TargetVersion::At(v)) if v == to => return Ok(()),
        Ok(_) => {}
        Err(e) => return Err(NotRecorded::Internal(e.to_string())),
    }
    record(
        pool,
        &Record {
            kind: migrate::kind::VERSION,
            from: Some(from),
            to,
            actor: sent.actor,
            op: sent.op,
            changes: sent.what,
            ddl: "",
            phase: migrate::phase::APPLIED,
            note: "",
        },
    )
    .await
    .map(|_| ())
    .map_err(NotRecorded::Internal)
}

// ── the whole apply, as one call ────────────────────────────────────────

/// What an apply did.
#[derive(Debug, Clone)]
pub enum Applied {
    /// The target was empty; the whole schema was created.
    Created(Created),
    /// The live schema already held everything the program declares.
    Nothing,
    /// Class-A statements landed.
    Additive {
        steps: Vec<Step>,
        executed: Executed,
        /// The `$migrations` row and the event note, or why recording
        /// failed (the DDL still landed).
        recorded: Result<(i64, String), String>,
        /// The backfills still to run, and what lands after them (10b).
        /// Empty unless a stored plan's fills were stated.
        backfills: Vec<BackfillStep>,
        after: Vec<Step>,
    },
}

/// Why an apply did not happen, or did not finish.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ApplyRefusal {
    /// The registry names a serving version and none of its tables exist.
    Ghost { serving: String },
    /// The plan refused: a ruling, a deploy-order violation, or a
    /// non-empty probe. `Plan::refusals` names each.
    Plan,
    /// The database does not hold what the serving version declares. The
    /// deployment is refusing to load it, and this program's changes are
    /// measured against a baseline that is not there.
    ServingDrifted { serving: String, drift: Vec<Change> },
    /// The triage refused some change; nothing was sent.
    NotApplied(Box<Triaged>),
    /// Creating the schema failed.
    CreateFailed(String),
    /// Executing failed. `recorded` says whether the failure was written.
    ///
    /// Boxed: this is the one variant carrying the steps, the failure and
    /// the record of it, and an unboxed 128-byte `Err` would be paid by
    /// every caller of every function in this module that returns one.
    ExecFailed(Box<ExecFailed>),
    /// Something before execution failed: a count, a DDL rendering.
    Internal(String),
    /// The declared `@` version is already applied with different content
    /// ([`NameRefusal::Taken`], rendered).
    VersionTaken(String),
}

/// What [`ApplyRefusal::ExecFailed`] carries: the statements that were
/// sent, how execution failed, and whether that failure reached
/// `$migrations`.
#[derive(Debug, Clone)]
pub struct ExecFailed {
    pub steps: Vec<Step>,
    pub failure: ExecFailure,
    pub recorded: Result<(i64, String), String>,
}

/// Plan, then apply. The plan comes back either way, because what was
/// applied or refused is what it says.
pub async fn apply(
    pool: &Pool,
    program: &Program,
    actor: &str,
    op: &str,
) -> (Result<Plan, String>, Result<Applied, ApplyRefusal>) {
    apply_with(pool, program, actor, op, &Choices::default()).await
}

/// [`apply`], with what the developer stated.
pub async fn apply_with(
    pool: &Pool,
    program: &Program,
    actor: &str,
    op: &str,
    choices: &Choices,
) -> (Result<Plan, String>, Result<Applied, ApplyRefusal>) {
    // The name `ordo apply` will store it under, so the `$migrations` row
    // written here names the same version (`name_version`). A real change
    // under a used `@` number is refused here as it is there (ask 13). A
    // database with no registry, or one no apply has touched since
    // 2026-11-03, keeps the declared name, and the next apply's own record
    // settles it.
    let named;
    let program = match name_version(pool, program).await {
        Ok(n) if n.version != program.version => {
            let mut p = program.clone();
            p.version = n.version;
            named = p;
            &named
        }
        Err(e @ (NameRefusal::Taken { .. } | NameRefusal::Behind { .. })) => {
            let e = e.to_string();
            return (Err(e.clone()), Err(ApplyRefusal::VersionTaken(e)));
        }
        _ => program,
    };
    let plan = match self::plan_with(pool, program, choices, None).await {
        Ok(p) => p,
        Err(e) => return (Err(e.clone()), Err(ApplyRefusal::Internal(e))),
    };
    let outcome = apply_planned(pool, &plan, actor, op).await;
    (Ok(plan), outcome)
}

/// The setting that lets `ordo apply` make safe additive changes itself.
pub const SAFE_CHANGES_SETTING: &str = "ORDO_APPLY_SAFE_CHANGES";

/// Whether [`SAFE_CHANGES_SETTING`] is on. On by default. `off`, `0`,
/// `false` and `no` turn it off. A value this does not know reads as on;
/// the boot refuses such a value (`runtime.rs`).
pub fn safe_changes_enabled() -> bool {
    safe_changes_value(std::env::var(SAFE_CHANGES_SETTING).ok().as_deref()).unwrap_or(true)
}

/// Parse the setting. `None` when the text is not a switch.
pub fn safe_changes_value(v: Option<&str>) -> Option<bool> {
    // The one on/off reader (AGENTS.md rule 9).
    ordo_env::switch_from(v, true).ok()
}

/// A change that cannot lose or reject data: class A, a foreign key
/// that arrives on a table this same plan creates (so it holds no rows), or
/// a field rename the program declares with `prev` (§5 B4,
/// `plan-syntax-additions.md` §5): the values are copied and the old column
/// is kept, so nothing is lost and a revert reads it again.
fn is_safe_change(c: &Change, all: &[&Change]) -> bool {
    match c {
        Change::RenameField { .. } => true,
        Change::AddForeignKey { entity, .. } => all
            .iter()
            .any(|o| matches!(o, Change::AddEntity { entity: e } if e == entity)),
        _ => c.class() == Class::A,
    }
}

/// Would [`apply_safe`] make this plan's changes itself, the setting
/// aside? True when the target holds the program's tables, nothing is
/// refused, and every change is safe. `std.deployment.plan` asks the same
/// question [`apply_safe`] does, so a preview and an apply cannot disagree.
pub fn all_safe(plan: &Plan) -> bool {
    let plan = without_drops(plan);
    let all: Vec<&Change> = plan.changes().collect();
    plan.present() > 0
        && plan.refusals.is_empty()
        && !all.is_empty()
        && all.iter().all(|c| is_safe_change(c, &all))
}

/// The plan without its dropped fields and entities, and without the
/// refusals they raised.
///
/// A drop is never executed by an apply: its column or table stays, and the
/// gate tolerates it (§8.2, "A dropped field"). A program that only drops
/// applies as `Matches { pending }`. Before 2026-11-23 a program that added
/// a field and dropped another was refused whole, because the drop's
/// `drop_read_by_active_op` (the serving version still reads it) counted
/// against the addition. Found by notes v3 (`plan-versions.md`, increment
/// 7a). The safe additions are judged and applied alone now, and the drop
/// stays pending as a drop alone does.
fn without_drops(plan: &Plan) -> std::borrow::Cow<'_, Plan> {
    let is_drop = |c: &Change| matches!(c, Change::DropField { .. } | Change::DropEntity { .. });
    if !plan.assessed.iter().any(|a| is_drop(&a.change)) {
        return std::borrow::Cow::Borrowed(plan);
    }
    let mut out = plan.clone();
    let (drops, kept): (Vec<Assessed>, Vec<Assessed>) =
        out.assessed.into_iter().partition(|a| is_drop(&a.change));
    out.assessed = kept;
    for a in &drops {
        if a.change.refusal().is_none() && a.change.class() == Class::D {
            out.destructive = out.destructive.saturating_sub(1);
        }
        for r in &a.refused {
            let class = r.split(" — ").next().unwrap_or(r);
            let line = format!("{class} on `{}`", a.change.entity());
            if let Some(at) = out.refusals.iter().position(|x| *x == line) {
                out.refusals.remove(at);
            }
        }
    }
    std::borrow::Cow::Owned(out)
}

/// What [`apply_safe`] did.
#[derive(Debug)]
pub enum SafeApply {
    /// Nothing was done: the setting is off, or a change needs more than
    /// class A. The caller refuses as it always did.
    NotSafe,
    /// The safe changes landed. The `$migrations` row and event note, and
    /// each change as `(code, text)`.
    Applied {
        changes: Vec<(String, String)>,
        migration: i64,
        event: String,
    },
}

/// Apply the program's changes over a database that is behind, when every
/// one of them is safe (see [`is_safe_change`]) and the setting is on.
/// The same path as `ordo evolve --run`: plan, triage, execute, record.
pub async fn apply_safe(
    pool: &Pool,
    program: &Program,
    actor: &str,
    op: &str,
    external: Option<crate::external_check::ExternalReport>,
) -> Result<SafeApply, String> {
    if !safe_changes_enabled() {
        return Ok(SafeApply::NotSafe);
    }
    let plan = plan_with_external(pool, program, &Choices::default(), None, external).await?;
    if !all_safe(&plan) {
        return Ok(SafeApply::NotSafe);
    }
    // A drop beside the additions is left pending, as a drop alone is.
    let plan = without_drops(&plan).into_owned();
    let all: Vec<&Change> = plan.changes().collect();
    let changes: Vec<(String, String)> = all
        .iter()
        .map(|c| (c.code().to_string(), c.to_string()))
        .collect();
    match apply_planned(pool, &plan, actor, op).await {
        Ok(Applied::Additive { recorded, .. }) => {
            let (migration, event) = recorded.unwrap_or((0, String::new()));
            Ok(SafeApply::Applied {
                changes,
                migration,
                event,
            })
        }
        Ok(_) => Ok(SafeApply::NotSafe),
        Err(ApplyRefusal::ExecFailed(f)) => Err(format!(
            "the safe schema changes did not finish: {}",
            f.failure
        )),
        Err(ApplyRefusal::Internal(e)) => Err(e),
        Err(_) => Ok(SafeApply::NotSafe),
    }
}

/// [`apply_planned_tables`], then the grants of the program's `reader`
/// lines (owner ruling 2026-11-18, `ordo_exec::peer::grant_readers`): a
/// table this apply creates is granted in the same apply, and a table taken
/// off a line is revoked.
pub async fn apply_planned(
    pool: &Pool,
    plan: &Plan,
    actor: &str,
    op: &str,
) -> Result<Applied, ApplyRefusal> {
    let applied = apply_planned_tables(pool, plan, actor, op).await?;
    if let Err(e) = ordo_exec::peer::grant_readers(pool, &plan.program.schema).await {
        return Err(ApplyRefusal::Internal(format!(
            "the change was applied, and the reader grants were not: {e}"
        )));
    }
    Ok(applied)
}

async fn apply_planned_tables(
    pool: &Pool,
    plan: &Plan,
    actor: &str,
    op: &str,
) -> Result<Applied, ApplyRefusal> {
    // An external whose table is gone, changed or unreadable refuses the
    // apply first, on a first apply too: a program that reads a table that is
    // not there is not one to create a schema for.
    if !plan.external.problems.is_empty() {
        return Err(ApplyRefusal::Plan);
    }
    // The target's state first: a first apply is a create, and a registry
    // over no tables is a refusal, before any change is weighed.
    if plan.present() == 0 {
        if let Some(a) = &plan.deployed {
            return Err(ApplyRefusal::Ghost {
                serving: a.version.clone(),
            });
        }
        return create_schema(pool, &plan.program, actor, op)
            .await
            .map(Applied::Created)
            .map_err(ApplyRefusal::CreateFailed);
    }
    if !plan.refusals.is_empty() {
        return Err(ApplyRefusal::Plan);
    }
    // The serving version's own schema must be what the database holds:
    // every column, constraint and index it asserts, present. Extra live
    // objects are not drift (a staged expand); missing ones are, and a
    // class-A apply over a database the deployment is already refusing to
    // load would make a second problem out of the first.
    if let (Some(prior), Some(a)) = (&plan.prior, &plan.deployed) {
        // A change of places is not drift here: once applied, the amounts
        // are at the new program's places until it is activated, and the
        // load gate is what refuses the serving one meanwhile.
        let drift: Vec<Change> = ordo_schema::diff(&plan.live, None, prior)
            .into_iter()
            .filter(|c| !matches!(c, Change::ChangePlaces { .. }))
            .collect();
        if !drift.is_empty() {
            return Err(ApplyRefusal::ServingDrifted {
                serving: a.version.clone(),
                drift,
            });
        }
    }
    if plan.assessed.is_empty() {
        return Ok(Applied::Nothing);
    }
    let triaged = triage_with(
        pool,
        &plan.program.schema,
        &plan.live,
        &plan.assessed,
        &plan.choices,
        &plan.program.version,
    )
    .await
    .map_err(ApplyRefusal::Internal)?;
    if !triaged.refused.is_empty() {
        return Err(ApplyRefusal::NotApplied(Box::new(triaged)));
    }

    let changes = plan
        .changes()
        .map(|c| match c {
            Change::ChangePlaces { entity, field, .. } => format!(
                "{} — {c} · stated: {}",
                c.code(),
                plan.choices
                    .places_for(entity, field)
                    .map(PlacesChoice::as_str)
                    .unwrap_or("nothing")
            ),
            _ => format!("{} — {c}", c.code()),
        })
        .collect::<Vec<_>>()
        .join("\n");
    let ddl: String = triaged.steps.iter().map(|s| s.sql.as_str()).collect();
    let from = plan.deployed.as_ref().map(|a| a.version.as_str());
    let (outcome, phase, note) = match execute(pool, &triaged.steps).await {
        Ok(executed) => (Ok(executed), migrate::phase::APPLIED, String::new()),
        Err(failure) => {
            let phase = failure.phase();
            let note = failure.to_string();
            (Err(failure), phase, note)
        }
    };
    // A step with backfills (10b) has only expanded here: the database
    // still holds the version before it until each backfill verifies and
    // its `NOT NULL` lands, so the record names that version, and the stale
    // check of a run again finds the step still to finish.
    let expanded_only = !triaged.backfills.is_empty();
    let note = if expanded_only && note.is_empty() {
        format!(
            "expand of {}; {} backfill(s) to run before it is recorded",
            plan.program.version,
            triaged.backfills.len()
        )
    } else {
        note
    };
    let recorded = record(
        pool,
        &Record {
            kind: migrate::kind::ADDITIVE,
            from,
            to: match (expanded_only, from) {
                (true, Some(f)) => f,
                _ => &plan.program.version,
            },
            actor,
            op,
            changes: &changes,
            ddl: &ddl,
            phase,
            note: &note,
        },
    )
    .await;
    match outcome {
        Ok(executed) => Ok(Applied::Additive {
            steps: triaged.steps,
            executed,
            recorded,
            backfills: triaged.backfills,
            after: triaged.after,
        }),
        Err(failure) => Err(ApplyRefusal::ExecFailed(Box::new(ExecFailed {
            steps: triaged.steps,
            failure,
            recorded,
        }))),
    }
}

impl ApplyRefusal {
    /// The greppable class, on `apply_op::ApplyRefused::class`'s
    /// precedent and for its reason: an operator reading a per-target
    /// summary needs one word per target that they can search for, and a
    /// `Debug` dump of a rich enum is not that. This is the lower-level
    /// refusal; the wire-facing one is `apply_op`'s.
    pub fn class(&self) -> &'static str {
        match self {
            ApplyRefusal::Ghost { .. } => "registry_over_no_tables",
            ApplyRefusal::Plan => "plan_refused",
            ApplyRefusal::ServingDrifted { .. } => "serving_schema_drifted",
            ApplyRefusal::NotApplied(_) => "not_class_a",
            ApplyRefusal::CreateFailed(_) => "create_failed",
            ApplyRefusal::ExecFailed(_) => "execute_failed",
            ApplyRefusal::Internal(_) => "internal",
            ApplyRefusal::VersionTaken(_) => "version_taken",
        }
    }
}

// ── bringing one tenant's database to the serving version ───────────────

/// What bringing one database to the serving version did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Forward {
    /// The database already records this version. Nothing was written.
    Current,
    /// The database now records this version. `statements` is how many DDL
    /// steps ran to get there: none when it already held everything and only
    /// its record moved, which is what a program that stopped declaring a
    /// field asks of it.
    Advanced { statements: usize },
}

/// Why a database was not brought to the serving version.
#[derive(Debug, Clone)]
pub struct ForwardRefused {
    /// The greppable class: `plan_refused`, `not_class_a`, `unreachable`.
    pub class: &'static str,
    /// What was refused and why, for `/health/ready`, the log and the
    /// apply's report. Never shown to the person calling the tenant.
    pub why: String,
    /// The database could not be asked, or an error came back that says
    /// nothing about the change. Asking again may succeed. A refusal by name
    /// (`not_class_a`, a non-empty probe) says the same thing every time.
    pub transient: bool,
}

impl std::fmt::Display for ForwardRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.why)
    }
}

fn forward_refusal(r: ApplyRefusal, plan: &Plan) -> ForwardRefused {
    let (class, why, transient) = match r {
        ApplyRefusal::Ghost { serving } => (
            "registry_over_no_tables",
            format!("the registry says {serving} is serving and none of its tables exist"),
            false,
        ),
        ApplyRefusal::Plan => (
            "plan_refused",
            plan.refusals.join("; "),
            plan.assessed
                .iter()
                .flat_map(|a| a.refused.iter())
                .any(|r| r.starts_with("probe_unavailable")),
        ),
        ApplyRefusal::ServingDrifted { serving, drift } => (
            "serving_schema_drifted",
            format!(
                "the database lacks {} thing(s) version {serving} declares",
                drift.len()
            ),
            false,
        ),
        ApplyRefusal::NotApplied(t) => (
            "not_class_a",
            t.refused
                .iter()
                .map(|r| format!("{} ({}): {}", r.class, r.change, r.why))
                .collect::<Vec<_>>()
                .join("; "),
            false,
        ),
        ApplyRefusal::CreateFailed(e) => ("create_failed", e, true),
        ApplyRefusal::ExecFailed(f) => ("execute_failed", f.failure.to_string(), false),
        ApplyRefusal::Internal(e) => ("internal", e, true),
        ApplyRefusal::VersionTaken(e) => ("version_taken", e, false),
    };
    ForwardRefused {
        class,
        why,
        transient,
    }
}

/// **Bring one database, a tenant's, to the version this deployment
/// serves.**
///
/// The same plan and triage the deployment's own apply uses, so a safe
/// additive change lands and anything else is refused by name with nothing
/// sent. Two things differ from [`apply`], and both come from a tenant's
/// database holding no registry to compare against:
///
/// - **A field the program stopped declaring is left where it is.** That is
///   what the deployment's own database does with a drop
///   ([`SchemaState::Matches`]'s `pending`: the gate tolerates the extra
///   column and the contract phase that removes it is not built), so a
///   tenant is treated the same way. Nothing here deletes a column.
/// - **The version is recorded when there was nothing to run.** Without it a
///   database that already holds everything would keep saying it is at the
///   old version and stay closed for ever. It is written only after the live
///   schema is checked to hold everything the version declares.
///
/// A database already at the version is answered without a write, so the
/// walk can be repeated freely.
pub async fn bring_forward(
    pool: &Pool,
    program: &Program,
    actor: &str,
    op: &str,
) -> Result<Forward, ForwardRefused> {
    bring_forward_from(pool, None, program, actor, op).await
}

/// [`bring_forward`], reading what a tenant's database cannot say from the
/// deployment's own (`registry`): the program its stored amounts were
/// written under (the artifact of the version it records), and the places
/// choices stated when the deployment's own database made the same change
/// (`$places`). Without `registry`, a change of places on a tenant's money
/// field is invisible, which is what 25aa found.
pub async fn bring_forward_from(
    pool: &Pool,
    registry: Option<&Pool>,
    program: &Program,
    actor: &str,
    op: &str,
) -> Result<Forward, ForwardRefused> {
    let internal = |e: String| ForwardRefused {
        class: "internal",
        why: e,
        transient: true,
    };
    let before = match ordo_exec::spacedb::recorded_version(pool).await {
        Ok(ordo_exec::spacedb::TargetVersion::At(v)) if v == program.version => {
            return Ok(Forward::Current)
        }
        Ok(ordo_exec::spacedb::TargetVersion::At(v)) => Some(v),
        Ok(ordo_exec::spacedb::TargetVersion::Unknown) => None,
        Err(e) => return Err(internal(e.to_string())),
    };
    let (written, choices) = match registry {
        None => (None, Choices::default()),
        Some(registry) => {
            let written = match &before {
                Some(v) => crate::versions::Versions::on(registry)
                    .get(v)
                    .await
                    .ok()
                    .flatten()
                    .as_ref()
                    .and_then(recompile),
                None => None,
            };
            let stated = migrate::stated_places(registry)
                .await
                .map_err(|e| internal(e.to_string()))?;
            let mut choices = Choices::default();
            for e in &program.schema.entities {
                for f in e.declared() {
                    let Some((_, places)) = ordo_schema::diff::declared_places(f) else {
                        continue;
                    };
                    let key = (e.name.clone(), f.name.clone(), places);
                    if let Some(c) = stated.get(&key).and_then(|c| PlacesChoice::parse(c)) {
                        choices.places.insert((e.name.clone(), f.name.clone()), c);
                    }
                }
            }
            (written, choices)
        }
    };
    // **Back across B10, or forward again** (increment 13): a blind index
    // this database keeps under the normalization `program` declares is
    // whole, so the change of `normalize` needs no reindex. The diff reads
    // it as declared already; the node trades the index in before it
    // serves the tenant on `program` ([`restore_kept_indexes`]), under the
    // epoch of the pin that follows, so nothing written before the pin
    // moves reads or writes the other one.
    let written = match written {
        Some(w) => {
            let kept = kept_indexes_due(pool, &program.schema)
                .await
                .map_err(|e| internal(e.to_string()))?;
            Some(as_kept(&w, &program.schema, &kept))
        }
        None => None,
    };
    let plan = self::plan_with(pool, program, &choices, written.as_ref())
        .await
        .map_err(internal)?;
    // A drop is left pending here as on the deployment's own database.
    let plan = without_drops(&plan).into_owned();
    let statements = match apply_planned(pool, &plan, actor, op).await {
        Ok(Applied::Additive { steps, .. }) => steps.len(),
        Ok(Applied::Created(c)) => c.tables,
        Ok(Applied::Nothing) => 0,
        Err(r) => return Err(forward_refusal(r, &plan)),
    };
    // What was just applied is checked rather than assumed, because the
    // record written below says the database holds this version.
    match schema_state(pool, &program.schema).await {
        Ok(SchemaState::Matches { .. }) => {}
        Ok(other) => {
            return Err(ForwardRefused {
                class: "still_behind",
                why: format!(
                    "the database still lacks part of this version after the apply: {other:?}"
                ),
                transient: false,
            })
        }
        Err(e) => return Err(internal(e)),
    }
    match ordo_exec::spacedb::recorded_version(pool).await {
        Ok(ordo_exec::spacedb::TargetVersion::At(v)) if v == program.version => {}
        Ok(_) => {
            record(
                pool,
                &Record {
                    kind: migrate::kind::VERSION,
                    from: before.as_deref(),
                    to: &program.version,
                    actor,
                    op,
                    changes: "no change to run: this database already held everything \
                              this version declares",
                    ddl: "",
                    phase: migrate::phase::APPLIED,
                    note: "",
                },
            )
            .await
            .map_err(internal)?;
        }
        Err(e) => return Err(internal(e.to_string())),
    }
    // What the version left behind here (§2.7). Read against the version
    // this database held, when the deployment's own database could say it.
    if let Some(prior) = &written {
        record_orphans(pool, prior, program, before.as_deref(), actor)
            .await
            .map_err(internal)?;
    }
    Ok(Forward::Advanced { statements })
}

/// Record that the deployment's own database is at this version when it
/// already held everything the program declares and no row says so.
///
/// The control database's half of [`bring_forward`]'s second rule. A program
/// that only stops declaring a field applies no DDL, so no `$migrations` row
/// moves, and a space routed to this database would read as behind the
/// serving version for ever.
pub async fn record_version_if_behind(
    pool: &Pool,
    program: &Program,
    actor: &str,
    op: &str,
) -> Result<bool, String> {
    let before = match ordo_exec::spacedb::recorded_version(pool)
        .await
        .map_err(|e| e.to_string())?
    {
        ordo_exec::spacedb::TargetVersion::At(v) if v == program.version => return Ok(false),
        ordo_exec::spacedb::TargetVersion::At(v) => Some(v),
        // Version unknown is not behind, and is not written over: a row
        // written now would be a guess about tables some earlier artifact
        // made.
        ordo_exec::spacedb::TargetVersion::Unknown => return Ok(false),
    };
    record(
        pool,
        &Record {
            kind: migrate::kind::VERSION,
            from: before.as_deref(),
            to: &program.version,
            actor,
            op,
            changes: "no change to run: this database already held everything this version \
                      declares",
            ddl: "",
            phase: migrate::phase::APPLIED,
            note: "",
        },
    )
    .await
    .map(|_| true)
}

// ── every target, not just the one we were handed (18d T7, R-S3) ────────

/// One target's outcome from an [`apply_everywhere`] walk.
#[derive(Debug)]
pub struct TargetApply {
    /// Where it is, as [`ordo_exec::route::Target::label`] renders it:
    /// `default`, or `host:port/db`. Never a credential.
    pub label: String,
    /// Whether this database took the program. A target that could not be
    /// **reached** lands here too, as a refusal rather than an absence,
    /// for the reason `targets()` names an unreachable target rather than
    /// leaving it out: a target silently missing from an apply is a tenant
    /// whose database is a version behind and nobody knows.
    pub outcome: Result<Applied, ApplyRefusal>,
    /// **What this target's own `$migrations` said after the apply**, which
    /// is what the fleet view caches (R-S2).
    ///
    /// Read from the target rather than assumed to be the program's
    /// version, because R-S2 makes the target's row the authority and the
    /// control database's row a copy of it. Asserting the program's version
    /// here would make `$fleet` a second claim about the target rather than
    /// a cache of the target's own, and the two could then disagree with
    /// nothing to arbitrate them.
    ///
    /// `None` for a target that was not reached, or whose row could not be
    /// read: the fleet view records observations and there was none.
    pub confirmed: Option<String>,
}

/// What an apply across every database did.
#[derive(Debug)]
pub struct Everywhere {
    /// Per target, **in the order they were applied**: every attached
    /// target first, then the control database.
    pub applied: Vec<TargetApply>,
}

impl Everywhere {
    /// Did every target take it?
    ///
    /// **This is what the activation is gated on** (R-S3). `$artifacts`
    /// and `$activations` are deployment-wide, so a program activated
    /// while one target is behind is a program whose tables that tenant's
    /// database does not have, and every request in that tenant fails per
    /// statement, late, and differently each time.
    pub fn all_succeeded(&self) -> bool {
        self.applied.iter().all(|t| t.outcome.is_ok())
    }

    /// The targets that did not take it, for the caller that has to say so.
    pub fn failures(&self) -> Vec<&TargetApply> {
        self.applied.iter().filter(|t| t.outcome.is_err()).collect()
    }

    /// One line per target, for the operator surface and the event.
    pub fn summary(&self) -> String {
        self.applied
            .iter()
            .map(|t| match &t.outcome {
                Ok(a) => format!("{}: {}", t.label, applied_word(a)),
                Err(e) => format!("{}: refused ({})", t.label, e.class()),
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
}

fn applied_word(a: &Applied) -> &'static str {
    match a {
        Applied::Created(_) => "created",
        Applied::Nothing => "already held it",
        Applied::Additive { .. } => "applied",
    }
}

/// **Apply a program to every database this deployment serves from**, in
/// the order R-S3 requires.
///
/// # The order, and why the control database is last
///
/// `PoolResolver::targets` lists the default **first**, which is the right
/// order for a reader and the wrong one for an apply. The control database
/// holds `$artifacts`, `$activations` and the fleet's own record, so
/// applying it first would mean the database that records the fleet's
/// state is ahead of the fleet for the duration of the walk. If the
/// process died in that window, recovery would read a control database
/// claiming a version that some tenant's database had never received.
/// Attached targets first, control last, so the record is never ahead of
/// the thing it records.
///
/// The default is identified by its label, which is the contract
/// [`ordo_exec::route::Target`] states in its own doc. A resolver that
/// emits no target by that name is applied in the order it gave, because
/// the alternative is guessing which of its databases is the control one.
///
/// # What a failure does, and does not do
///
/// Nothing is rolled back, and nothing can be: no transaction spans N+1
/// databases, which is the fact this whole design is arranged around. So
/// a target that refuses leaves the targets before it holding the new
/// schema, and the caller's remedy is that **the activation does not
/// land** ([`Everywhere::all_succeeded`]). A deployment in that state is
/// serving the old program against databases that have the new schema,
/// which every class-A change tolerates by construction: additive
/// statements leave the old program's reads working.
///
/// The walk continues past a failure rather than stopping at it. An
/// operator repairing this needs to know whether one target is broken or
/// all of them, and a walk that stopped at the first would make them find
/// that out one deploy at a time.
/// One tenant database's outcome from [`apply_everywhere_except_default`].
#[derive(Debug)]
pub struct TenantApply {
    /// Where it is: `host:port/db`. Never a credential.
    pub label: String,
    pub outcome: Result<Forward, ForwardRefused>,
    /// What the target's own `$migrations` said after the walk (R-S2).
    /// `None` for a target that was not reached or would not answer.
    pub confirmed: Option<String>,
}

/// What the walk over the tenant databases did.
#[derive(Debug, Default)]
pub struct Forwarded {
    pub applied: Vec<TenantApply>,
}

impl Forwarded {
    /// The databases that were not brought forward.
    pub fn failures(&self) -> Vec<&TenantApply> {
        self.applied.iter().filter(|t| t.outcome.is_err()).collect()
    }

    /// The databases that were behind and now are not.
    pub fn advanced(&self) -> usize {
        self.applied
            .iter()
            .filter(|t| matches!(t.outcome, Ok(Forward::Advanced { .. })))
            .count()
    }

    /// The databases that were already at the version.
    pub fn current(&self) -> usize {
        self.applied
            .iter()
            .filter(|t| matches!(t.outcome, Ok(Forward::Current)))
            .count()
    }

    /// Did any database fail in a way that asking again may fix?
    pub fn any_transient(&self) -> bool {
        self.applied
            .iter()
            .any(|t| matches!(&t.outcome, Err(r) if r.transient))
    }
}

/// Bring one target forward, bounded, and read back what it says it is at.
///
/// One database gets `evolve.forward_timeout_secs` before the walk leaves
/// it and moves on; what it did not finish is retried by the catch-up
/// (`crate::tenant_forward`). A walk works on
/// `evolve.forward_concurrency` databases at once, so a slow one holds one
/// of these, not the walk ([`crate::evolve_settings`]).
pub async fn forward_target(
    target: ordo_exec::route::Target,
    registry: &Pool,
    program: &Program,
    actor: &str,
    op: &str,
) -> TenantApply {
    let outcome = match &target.pool {
        Ok(pool) => {
            let settings = crate::evolve_settings::EvolveSettings::current();
            match tokio::time::timeout(
                settings.forward_timeout(),
                bring_forward_from(pool, Some(registry), program, actor, op),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => Err(ForwardRefused {
                    class: "timed_out",
                    why: format!(
                        "no answer within {}s, so the walk moved on; it is retried. A database \
                         that needs longer: `ordo versions set {} <secs> --reason \"...\"`",
                        settings.forward_timeout_secs,
                        crate::evolve_settings::FORWARD_TIMEOUT_SETTING,
                    ),
                    transient: true,
                }),
            }
        }
        Err(why) => Err(ForwardRefused {
            class: "unreachable",
            why: format!("target `{}` could not be reached: {why}", target.label),
            transient: true,
        }),
    };
    let confirmed = match (&target.pool, outcome.is_ok()) {
        (Ok(pool), true) => match ordo_exec::spacedb::recorded_version(pool).await {
            Ok(ordo_exec::spacedb::TargetVersion::At(v)) => Some(v),
            Ok(ordo_exec::spacedb::TargetVersion::Unknown) => {
                Some(ordo_exec::fleet::UNKNOWN.to_string())
            }
            Err(_) => None,
        },
        _ => None,
    };
    TenantApply {
        label: target.label,
        outcome,
        confirmed,
    }
}

/// **Every target except the control database**, for the caller that has
/// already applied to it.
///
/// `apply_op::sequence` applies the deployment's own database through the
/// schema step, because that is where `$artifacts` and `$activations`
/// live and it has to be reachable before anything else is attempted.
/// This brings the rest to the same version ([`bring_forward`]), a few at a
/// time, each bounded, so one slow or unreachable database costs the walk
/// its own timeout and nothing else. The outcome per database is the
/// answer; nothing is rolled back and nothing here decides whether the
/// activation lands.
///
/// Separate from [`apply_everywhere`] rather than a flag on it: applying
/// the control database twice would write a second `$migrations` row for
/// one apply.
pub async fn apply_everywhere_except_default(
    resolver: &dyn ordo_exec::route::PoolResolver,
    // The deployment's own database: where a tenant's database finds the
    // artifact of the version it records and the places choices stated
    // there ([`bring_forward_from`]).
    registry: &Pool,
    program: &Program,
    actor: &str,
    op: &str,
    // **Proof the caller holds the apply lock** (18d R-S5), not a thing
    // this function uses. A parameter rather than something taken here,
    // for a reason the type then enforces: `ChangeLock` is
    // `pg_advisory_xact_lock` on a dedicated connection, so taking it
    // inside a caller that already holds it would block on itself.
    _lock: &crate::change_lock::ChangeLock,
) -> Result<Forwarded, String> {
    use futures::StreamExt;
    let targets = resolver
        .targets()
        .await
        .map_err(|e| format!("could not list the deployment's databases: {e}"))?;
    let applied = futures::stream::iter(
        targets
            .into_iter()
            .filter(|t| t.label != ordo_exec::route::DEFAULT_LABEL),
    )
    .map(|t| forward_target(t, registry, program, actor, op))
    .buffer_unordered(crate::evolve_settings::EvolveSettings::current().forward_concurrency)
    .collect::<Vec<_>>()
    .await;
    Ok(Forwarded { applied })
}

pub async fn apply_everywhere(
    resolver: &dyn ordo_exec::route::PoolResolver,
    program: &Program,
    actor: &str,
    op: &str,
    // **Proof the caller holds the apply lock** (18d R-S5), not a thing
    // this function uses. A parameter rather than something taken here,
    // for a reason the type then enforces: `ChangeLock` is
    // `pg_advisory_xact_lock` on a dedicated connection, so taking it
    // inside a caller that already holds it would block on itself. And
    // `DeploymentOps::sequence` must hold it wider than this walk — across the
    // activation too — so it could not live in here even if it were
    // re-entrant. As an argument, no caller can forget it.
    _lock: &crate::change_lock::ChangeLock,
) -> Result<Everywhere, String> {
    let targets = resolver
        .targets()
        .await
        .map_err(|e| format!("could not list the deployment's databases: {e}"))?;

    // Attached first, control last. Stable within each group, so the order
    // is the resolver's beyond the one move this makes.
    let (control, attached): (Vec<_>, Vec<_>) =
        targets.into_iter().partition(|t| t.label == "default");
    let ordered: Vec<ordo_exec::route::Target> = attached.into_iter().chain(control).collect();

    let mut applied = Vec::with_capacity(ordered.len());
    for target in ordered {
        let outcome = match &target.pool {
            // Reached: the ordinary per-target sequence, unchanged. Each
            // target writes its own `$migrations` row, because that row
            // describes that database's shape (R-S2).
            Ok(pool) => self::apply(pool, program, actor, op).await.1,
            // Not reached. An outcome, not a panic.
            Err(why) => Err(ApplyRefusal::Internal(format!(
                "target `{}` could not be reached: {why}",
                target.label
            ))),
        };
        // Observed after the apply, from the target itself. Failure to read
        // it is not a failure of the apply: the DDL either landed or it did
        // not, and that is `outcome`'s business.
        let confirmed = match (&target.pool, outcome.is_ok()) {
            (Ok(pool), true) => match ordo_exec::spacedb::recorded_version(pool).await {
                Ok(ordo_exec::spacedb::TargetVersion::At(v)) => Some(v),
                Ok(ordo_exec::spacedb::TargetVersion::Unknown) => {
                    Some(ordo_exec::fleet::UNKNOWN.to_string())
                }
                Err(_) => None,
            },
            _ => None,
        };
        applied.push(TargetApply {
            label: target.label,
            outcome,
            confirmed,
        });
    }
    Ok(Everywhere { applied })
}
