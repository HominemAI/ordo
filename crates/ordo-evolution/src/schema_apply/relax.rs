//! **A required field becomes optional** (B6), and the way back.
//!
//! Forward, the column loses its `NOT NULL` and the database records what
//! it gave up (`$held`, [`RELAXED_RULE`]). While two versions serve, the
//! version before still loads (`Pool::live_drift`), and the host holds its
//! writes to the field (`MoveOverlay::for_database`).
//!
//! Back is the optional to required change (B5) read from the older side:
//! refused while a row holds no value (owner, 2026-12-29). The rows are
//! counted by the function that change's own pre-check counts them with
//! ([`migrate::nulls`]), and the fix is its fix ([`crate::precheck::data_fix`]).

use ordo_exec::overlay::{HELD_DDL, RELAXED_RULE, RELAXED_SUFFIX};
use ordo_exec::{migrate, sql_lit, store_fault_in, Pool};
use ordo_fault::StoreFault;
use ordo_schema::ddl::q;
use ordo_schema::diff::Change;
use ordo_schema::Schema;

/// The statements: the record, then the constraint. One transaction.
pub(super) fn relax_steps(
    e: &ordo_schema::Entity,
    field: &str,
    version: &str,
) -> Result<Vec<String>, String> {
    let column = e
        .field(field)
        .ok_or_else(|| format!("`{}.{field}` is not declared", e.name))?
        .column();
    Ok(vec![
        format!("{HELD_DDL};\n"),
        format!(
            "INSERT INTO \"$held\" (\"entity\", \"name\", \"holds\", \"field\", \"rule\", \
             \"from\", \"to\") VALUES ({}, {}, {}, {}, {}, '', {}) \
             ON CONFLICT (\"entity\", \"name\") DO UPDATE SET \"to\" = EXCLUDED.\"to\";\n",
            sql_lit(&e.name),
            sql_lit(&format!("{column}{RELAXED_SUFFIX}")),
            sql_lit(&format!("{} IS NOT NULL", q(&column))),
            sql_lit(field),
            sql_lit(RELAXED_RULE),
            sql_lit(version),
        ),
        format!(
            "ALTER TABLE {} ALTER COLUMN {} DROP NOT NULL;\n",
            q(&e.name),
            q(&column)
        ),
    ])
}

/// The record leaves once a version requires the field again.
pub(super) fn forget_sql(entity: &str, column: &str) -> String {
    format!(
        "DELETE FROM \"$held\" WHERE \"entity\" = {} AND \"name\" = {}",
        sql_lit(entity),
        sql_lit(&format!("{column}{RELAXED_SUFFIX}"))
    )
}

/// The rows of one tenant that hold no value in a field `version` requires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoValue {
    pub version: String,
    pub entity: String,
    pub field: String,
    pub column: String,
    pub space: String,
    pub rows: i64,
}

impl std::fmt::Display for NoValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (e, field) = (&self.entity, &self.field);
        write!(
            f,
            "`{e}.{field}` is required in `{}`, and {} row(s) of tenant `{}` hold no value. To \
             list them: `SELECT \"id\" FROM {} WHERE \"$space\" = {} AND {} IS NULL`. Fix: {}",
            self.version,
            self.rows,
            self.space,
            q(e),
            sql_lit(&self.space),
            q(&self.column),
            crate::precheck::data_fix(
                &Change::RequireField {
                    entity: e.clone(),
                    field: field.clone(),
                },
                &self.version,
            ),
        )
    }
}

/// **What keeps a tenant from going back to `version`**: each field a step
/// made optional here (B6) that `schema` requires, with the rows that hold
/// no value. `space`: one tenant's rows, or every tenant's on this
/// database. Reads; empty where no step made a field optional.
pub async fn no_value_in(
    pool: &Pool,
    version: &str,
    schema: &Schema,
    space: Option<&str>,
) -> Result<Vec<NoValue>, StoreFault> {
    let read = |e| store_fault_in("reading the rows with no value", e);
    let mut out = Vec::new();
    for (entity, field) in migrate::relaxed_in(pool, pool.schema())
        .await
        .map_err(read)?
        .into_keys()
    {
        let Some(f) = schema
            .native(&entity)
            .and_then(|e| e.field(&field))
            .filter(|f| !f.optional)
        else {
            continue;
        };
        let column = f.column();
        let found = match migrate::nulls(pool, &entity, &column).await {
            Ok(n) => n,
            // Renamed or removed since: the version's own shape is what
            // the gate answers about.
            Err(e) if e.is_missing_table() || e.is_missing_column() => continue,
            Err(e) => return Err(read(e)),
        };
        out.extend(
            found
                .into_iter()
                .filter(|n| space.is_none_or(|s| s == n.space))
                .map(|n| NoValue {
                    version: version.to_string(),
                    entity: entity.clone(),
                    field: field.clone(),
                    column: column.clone(),
                    space: n.space,
                    rows: n.rows,
                }),
        );
    }
    Ok(out)
}

/// **The changes a stored version still finds missing.** A required field
/// over a column a later version made optional (B6) is left out, while
/// every row holds a value. For the version this deployment already
/// serves, on its own database, the rows are not asked: they are the rows
/// of tenants on the later version. `spaces`: only those tenants' rows are
/// asked, or everyone's here.
pub async fn still_missing(
    pool: &Pool,
    registry: &Pool,
    version: &str,
    spaces: Option<&[String]>,
    changes: Vec<Change>,
) -> Result<Vec<Change>, StoreFault> {
    if !changes
        .iter()
        .any(|c| matches!(c, Change::RequireField { .. }))
    {
        return Ok(changes);
    }
    let read = |e| store_fault_in("reading the fields made optional", e);
    let relaxed = migrate::relaxed_in(pool, pool.schema())
        .await
        .map_err(read)?;
    if relaxed.is_empty() {
        return Ok(changes);
    }
    let ordinals = ordo_exec::registry::ordinals(registry)
        .await
        .map_err(read)?;
    let serving = crate::dual_writes::same_database(pool, registry)
        && ordo_exec::registry::active_version(registry)
            .await
            .map_err(read)?
            .as_deref()
            == Some(version);
    let mut out = Vec::new();
    for c in changes {
        let Change::RequireField { entity, field } = &c else {
            out.push(c);
            continue;
        };
        let older = relaxed
            .get(&(entity.clone(), field.clone()))
            .and_then(|to| Some(ordinals.get(version)? < ordinals.get(to)?))
            .unwrap_or(false);
        let kept = older
            && (serving
                || migrate::nulls(pool, entity, field)
                    .await
                    .map_err(read)?
                    .iter()
                    .all(|n| spaces.is_some_and(|s| !s.contains(&n.space))));
        if !kept {
            out.push(c);
        }
    }
    Ok(out)
}
