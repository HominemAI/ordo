use super::choices::FillMapping;
use super::statement::{Refused, Step};
use super::steps::BackfillStep;
use super::triaging::alter_step;
use crate::creator_grants::CreatorGrants;
use ordo_schema::ddl::q;
use ordo_schema::diff::Change;
use ordo_schema::{Entity, LiveShape, Schema};
use ordo_write::creator_access::CreatorAccess;

// ── an entity with rows gains `acl` (A6) ────────────────────────────────

/// The access entity's column that is open to nulls until the step has
/// given out the rows. Every access row names its level, so nothing is ever
/// null there: it keeps a database whose rows have not been given out from
/// reading as one that holds the version (`Change::RequireField`).
const LEVEL: &str = "level";

/// The entity that gains `acl` by the change that makes `link` its access
/// entity, when the database holds that entity already. A new entity
/// arrives with its access entity and has no rows.
pub fn gained_acl(schema: &Schema, live: &LiveShape, link: &str) -> Option<CreatorGrants> {
    let root = ordo_schema::acl_link_root(schema, link)?;
    live.table(&root)?;
    Some(CreatorGrants {
        access: CreatorAccess::of(schema, &root)?,
        entity: root,
        origins: Vec::new(),
    })
}

/// Whether `field` of access entity `e` is the one the step requires last.
pub(super) fn opens(schema: &Schema, e: &Entity, field: &str) -> bool {
    field == LEVEL && ordo_schema::acl_link_root(schema, &e.name).is_some()
}

/// The backfill, what opens the level before it and what requires it after.
///
/// The access table's reference to its row takes the access rows with a
/// deleted row (`ON DELETE CASCADE`) until the end: the version before
/// still deletes rows, with no knowledge of their access rows. A merge's
/// link does the same (`split_move`).
pub(super) fn acl_steps(
    c: &Change,
    schema: &Schema,
    e: &Entity,
    grants: CreatorGrants,
) -> (Vec<Step>, BackfillStep, Vec<Step>) {
    let level = |what: &str| {
        alter_step(
            c,
            e,
            format!(
                "ALTER TABLE {} ALTER COLUMN {} {what} NOT NULL;\n",
                q(&e.name),
                q(LEVEL)
            ),
        )
    };
    let back = e.fields.iter().find(|f| f.column() == grants.access.back);
    let plain = back.and_then(|f| ordo_schema::ddl::foreign_key(schema, e, f));
    let (mut open, mut close) = (vec![level("DROP")], vec![level("SET")]);
    if let (Some(f), Some(plain)) = (back, plain) {
        let gone = format!(
            "ALTER TABLE {} DROP CONSTRAINT IF EXISTS {};\n",
            q(&e.name),
            q(&format!("{}${}$fk", e.name, f.name))
        );
        let cascading = format!(
            "{} ON DELETE CASCADE;\n",
            plain.trim_end().trim_end_matches(';')
        );
        open.extend([gone.clone(), cascading].map(|sql| alter_step(c, e, sql)));
        close.extend([gone, plain].map(|sql| alter_step(c, e, sql)));
    }
    let backfill = BackfillStep {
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
    };
    (open, backfill, close)
}

/// `acl` over rows by a plain `ordo apply`, which runs no backfill.
pub(super) fn acl_needs_stored_plan(c: &Change, entity: &str, rows: i64) -> Refused {
    Refused {
        change: c.clone(),
        class: "acl_needs_stored_plan",
        why: format!(
            "`{entity}` gains `acl`, and it holds {rows} row(s) that would have no access row, so \
             only the tenant's owners could reach them. A stored plan gives each row to the \
             person who made it, read from the tenant's command log, which `ordo apply` does not \
             do. Store the version with `ordo apply --no-activate`, then run the step with `ordo \
             evolve --from <version> --to <version> --run`"
        ),
        run: None,
    }
}

/// `acl` on an entity this same step renames.
pub(super) fn acl_with_rename(c: &Change, entity: &str) -> Refused {
    Refused {
        change: c.clone(),
        class: "acl_with_rename",
        why: format!(
            "`{entity}` is renamed and gains `acl` in one version. Its rows are given to the \
             people who made them once they hold their new name: rename it in this version, and \
             add `acl` in the next"
        ),
        run: None,
    }
}
