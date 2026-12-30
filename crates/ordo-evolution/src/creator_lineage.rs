//! **The fill that gives rows to who made them** (A6), which versions need
//! it, and the names those rows had before, from the stored plans. What
//! each row gets is `crate::creator_grants`.

use ordo_exec::{Pool, PoolError};
use ordo_schema::{Entity, Schema};
use ordo_write::creator_access::CreatorAccess;
use serde_json::Value;

use crate::creator_grants::CreatorGrants;
use crate::schema_apply::{self as sa, BackfillStep, FillMapping, Program};
use crate::stored_plans;

/// The fill of `grants`' entity.
pub(crate) fn creators_fill(grants: CreatorGrants) -> BackfillStep {
    BackfillStep {
        code: "A6",
        entity: grants.entity.clone(),
        field: "acl".to_string(),
        column: "id".to_string(),
        column_ty: "text".to_string(),
        mapping: FillMapping::Creator(grants),
        sql: None,
        fallback_sql: None,
        audit: ordo_commandlog::BackfillAudit::Summarised,
        sealing_from: None,
        indexing_from: None,
        kept_plaintext: None,
    }
}

/// **The fill for each entity that has `acl` in `y` and not in `x`**: a row
/// `x` writes there has no access row, so a space moving from `x` to `y`
/// has its rows given out first (`crate::tree_places`).
pub(crate) fn acls_new_in(x: &Schema, y: &Schema) -> Vec<(BackfillStep, Entity)> {
    let renames = ordo_schema::prev::renames(Some(x), y);
    y.entities
        .iter()
        .filter_map(|e| {
            let access = CreatorAccess::of(y, &e.name)?;
            let was = x.native(renames.entity_from(&e.name).unwrap_or(&e.name))?;
            let grants = CreatorGrants {
                access,
                entity: e.name.clone(),
                origins: Vec::new(),
            };
            was.acl_levels
                .is_none()
                .then(|| (creators_fill(grants), e.clone()))
        })
        .collect()
}

/// **What an `acl` step's rows were before** (A6): each name the entity had
/// and each entity it was split from, from the stored plans, newest first,
/// so a row's creation is found on the log under the name it had then. A
/// name `x`, the version before the step, declares again is another
/// entity's now and is left out, unless the rows were split from it.
/// Any other backfill is answered as it came.
pub(crate) async fn with_origins(
    registry: &Pool,
    x: &Program,
    mut backfills: Vec<sa::BackfillStep>,
) -> Result<Vec<sa::BackfillStep>, PoolError> {
    if !backfills.iter().any(|b| b.creator().is_some()) {
        return Ok(backfills);
    }
    let receipts: Vec<Value> = stored_plans::all(registry)
        .await?
        .iter()
        .rev()
        .filter_map(|p| serde_json::from_str(&p.receipt).ok())
        .collect();
    for bf in &mut backfills {
        let sa::FillMapping::Creator(g) = &mut bf.mapping else {
            continue;
        };
        let mut known = vec![ordo_exec::creators::Origin::named(&g.entity)];
        for r in &receipts {
            let renames = entity_renames(r)
                .into_iter()
                .map(|(new, old)| (new, old, None));
            let splits = r["backfills"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(sa::BackfillStep::from_json)
                .filter_map(|b| {
                    let (whole, _, key) = b.part_of()?;
                    Some((b.entity.clone(), whole.to_string(), Some(key.to_string())))
                });
            for (new, old, key) in renames.chain(splits) {
                let from: Vec<_> = known.iter().filter(|o| o.entity == new).cloned().collect();
                for o in from {
                    // A part of a part: `<key>_<key>_<id>`.
                    let key = match (&o.key, &key) {
                        (Some(a), Some(b)) => Some(format!("{a}_{b}")),
                        (a, b) => a.clone().or_else(|| b.clone()),
                    };
                    let was = ordo_exec::creators::Origin {
                        entity: old.clone(),
                        key,
                    };
                    let reused = was.key.is_none() && x.schema.native(&old).is_some();
                    if !reused && !known.contains(&was) {
                        known.push(was);
                    }
                }
            }
        }
        g.origins = known.split_off(1);
    }
    Ok(backfills)
}

/// Each entity a stored step renames, `(new name, old name)`, as its
/// receipt records it.
pub(crate) fn entity_renames(receipt: &Value) -> Vec<(String, String)> {
    receipt["entityRenames"]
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
