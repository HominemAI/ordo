//! What a developer does about rows a change would refuse, in Ordo's
//! terms. A leaf: the pre-check (`crate::precheck`) and the schema apply
//! (`crate::schema_apply`) both say it, and neither names the other for it.

use ordo_schema::diff::Change;

/// What a data issue's fix is, in Ordo's terms. Ordo never picks which row
/// survives, so every fix is the developer's act on their own data, or a
/// change to the version.
pub fn data_fix(c: &Change, to: &str) -> String {
    let to_version = to;
    match c {
        Change::AddUnique { entity, field, .. } => format!(
            "make `{entity}`.`{field}` distinct in each space listed, through the app's own \
             ops, or leave `unique` out of `{to}`. Ordo does not choose which row survives"
        ),
        Change::AddCompositeUnique { entity, key, .. } => format!(
            "make `{entity}` ({}) distinct in each space listed, through the app's own ops, \
             or leave the `unique` out of `{to}`",
            key.join(", ")
        ),
        Change::AddEnum {
            entity,
            field,
            values,
            ..
        } => format!(
            "map each listed value of `{entity}`.`{field}` to one of {}, or add it to the set \
             in `{to}`",
            values.join(", ")
        ),
        Change::AddForeignKey {
            entity,
            field,
            target,
            ..
        } => format!(
            "point the listed `{entity}` rows' `{field}` at a `{target}` that exists in the \
             same space, or clear it if the field is optional"
        ),
        Change::AddCheck { entity, source, .. } => format!(
            "change the listed `{entity}` rows so `check {source}` holds, or loosen the check \
             in `{to}`"
        ),
        Change::MakeTree { entity } => format!(
            "set the parent ref of the listed `{entity}` rows through the app's own ops: a row \
             with no parent is a root, and any other parent must lead to a root within {} \
             levels; or leave `tree` out of `{to}`",
            ordo_write::write::TREE_DEPTH_CAP
        ),
        Change::RequireField { entity, field }
        | Change::AddRequiredField { entity, field }
        | Change::AddExecutionTimeField { entity, field, .. } => {
            format!(
                "give every listed `{entity}` row a `{field}`, or keep `{field}` optional in \
                 `{to}`"
            )
        }
        Change::Normalize { entity, field, .. } => format!(
            "merge or rename the colliding `{entity}`.`{field}` values in each space listed"
        ),
        Change::ChangePlaces { entity, field, .. } => format!(
            "correct the listed `{entity}`.`{field}` amounts, or state the other choice: \
             `--places {entity}.{field}=rescale` or `--places {entity}.{field}=keep`"
        ),
        Change::MapFields { entity, to, .. } => format!(
            "change the listed `{entity}` rows so the mapping parses them, through the app's \
             own ops; or state another mapping (`--fill {entity}.<field>=<expression>`), or \
             declare {} optional in `{to}`. Ordo does not guess a value",
            to.iter()
                .map(|t| format!("`{t}`"))
                .collect::<Vec<_>>()
                .join(", "),
            to = to_version
        ),
        Change::MoveFields { entity, from, .. } => format!(
            "add a rule the listed rows meet (a last rule with no `where` meets every row), \
             or change the listed rows through the app's own ops, then render the step again; \
             Ordo does not guess where their values go between `{from}` and `{entity}`"
        ),
        _ => "correct the listed rows, or render the change in two versions".into(),
    }
}
