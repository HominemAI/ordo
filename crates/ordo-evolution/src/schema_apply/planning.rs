use super::assessed::{Assessed, Probe};
use super::choices::Choices;
use super::conversions::places_check;
use super::fail::{store_in, SchemaFail};
use super::map::{map_step, unparsed};
use super::naming::{deployed_artifact, recompile};
use super::probes::probe;
use super::program::Program;
use super::seal::{indexed_by, reindexes};
use super::split_move::{move_pick, unmatched};
use super::CHUNK;
use ordo_exec::migrate;
use ordo_exec::Pool;
use ordo_schema::diff::{Change, Class};
use ordo_schema::{LiveShape, Schema};
use std::collections::{BTreeMap, BTreeSet};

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
    /// A probe found the database busy: asking again may succeed, so the
    /// refused plan is transient rather than a refusal by ruling.
    pub fn probe_busy(&self) -> bool {
        self.assessed
            .iter()
            .any(|a| matches!(&a.probe, Some(Err(f)) if f.is_busy()))
    }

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
pub async fn plan(pool: &Pool, program: &Program) -> Result<Plan, SchemaFail> {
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
) -> Result<Plan, SchemaFail> {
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
) -> Result<Plan, SchemaFail> {
    let deployed = deployed_artifact(pool).await;
    let prior = deployed.as_ref().and_then(recompile);
    let prior_doc: Option<serde_json::Value> = deployed
        .as_ref()
        .and_then(|a| serde_json::from_str(&a.artifact).ok());
    let live = super::state::live_shape_with_enums(pool)
        .await
        .map_err(|e| store_in("reading the live schema", e))?;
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
        // A field that becomes optional rewrites nothing (B6): no freeze.
        if a.change.class() == Class::B && !matches!(a.change, Change::RelaxField { .. }) {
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
        if let Change::AddRequiredField { entity, field }
        | Change::AddExecutionTimeField { entity, field, .. }
        | Change::RequireField { entity, field } = &a.change
        {
            if let Some(fill) = choices.fill_for(entity, field) {
                let probed = probe(pool, schema, live, &a.change).await;
                a.probe = Some(match probed {
                    Ok(Probe::Dirty { what, .. }) => Ok(Probe::Clean(format!(
                        "{what}; the backfill fills them with `{}`",
                        fill.mapping.text()
                    ))),
                    other => other.map_err(ordo_exec::store_fault),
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
                    a.probe = Some(probed.map_err(ordo_exec::store_fault));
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
                a.probe = Some(probed.map_err(ordo_exec::store_fault));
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
                    Err(ordo_exec::store_fault(e))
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
        a.probe = Some(probed.map_err(ordo_exec::store_fault));
        out.push(a);
    }
    out
}

pub(super) async fn entity_extent(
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
