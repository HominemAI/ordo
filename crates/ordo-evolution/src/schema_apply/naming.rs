use super::fail::SchemaFail;
use super::program::Program;
use super::rename::land_entity_rename;
use crate::name_refusal::NameRefusal;
use ordo_exec::migrate;
use ordo_exec::Pool;
use ordo_schema::diff::Change;
use ordo_schema::Schema;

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

pub(super) async fn name_version_with(
    pool: &Pool,
    program: &Program,
    rising: bool,
) -> Result<Naming, NameRefusal> {
    let versions = crate::versions::Versions::on(pool);
    let registry_err = |e: crate::versions::VersionRefusal| {
        NameRefusal::Registry(ordo_fault::StoreFault::caused_by(
            e.class(),
            e.to_string(),
            e,
        ))
    };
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
        .map_err(|e| NameRefusal::Registry(ordo_exec::store_fault(e)))?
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
            .map_err(|e| NameRefusal::Registry(ordo_exec::store_fault(e)))?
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
) -> Result<Vec<String>, SchemaFail> {
    let live = migrate::live_shape(pool, pool.schema())
        .await
        .map_err(|e| SchemaFail::store_in("reading the live schema", e))?;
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
        // An entity with `acl` took its link `<entity>Access` with it: that
        // rename lands with it.
        let mut pairs = vec![(m.entity.clone(), old.clone())];
        if program
            .schema
            .native(&m.entity)
            .is_some_and(|e| e.acl_levels.is_some())
        {
            pairs.push((
                ordo_schema::acl_link_names(&m.entity).0,
                ordo_schema::acl_link_names(old).0,
            ));
        }
        for (entity, from) in pairs {
            if land_entity_rename(pool, &program.schema, &entity, &from).await? {
                left.push(ordo_exec::orphans::Left {
                    entity: from,
                    field: None,
                    columns: Vec::new(),
                    sealed: false,
                });
            }
        }
    }
    let schema = &program.schema;
    ordo_exec::orphans::revive(pool, &|entity: &str, field: &str| {
        schema
            .native(entity)
            .is_some_and(|e| field.is_empty() || e.field(field).is_some())
    })
    .await
    .map_err(|e| SchemaFail::store_in("$orphans", e))?;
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
    .map_err(|e| SchemaFail::store_in("$orphans", e))?;
    Ok(if written == 0 { Vec::new() } else { names })
}

pub(super) fn recompile(a: &crate::versions::Artifact) -> Option<Schema> {
    ordo_conformance::Fixture::from_source(&a.source, "")
        .ok()
        .map(|f| f.schema)
}
