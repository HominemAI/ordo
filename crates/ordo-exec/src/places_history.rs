//! The money rescales a database recorded in `$places`, as a revert reads
//! them, and the places its stored amounts are at now.
//!
//! Moved out of `crate::migrate` (2026-12-05) so `crate::undo` can read
//! them without naming the migration runner, which names `undo`'s
//! neighbours back. `crate::migrate` re-exports the items, so callers keep
//! their paths.

use crate::{Pool, PoolError, TextRow, TxConn};

/// One money rescale applied to this database, as a revert needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rescale {
    pub entity: String,
    pub field: String,
    pub from: u8,
    pub to: u8,
    /// `rescale` or `keep`.
    pub choice: String,
    /// This space's chain head when it was applied: `None` when the space
    /// had no group yet. `Err(())` when the row predates the column and
    /// cannot be placed against the chain.
    pub head: Result<Option<i64>, ()>,
}

/// Every change of places on a **money** field this database recorded,
/// oldest first, with `space`'s chain head at each. Empty when no places
/// change was ever applied. Read through `rows`, so a revert can ask inside
/// its own transaction.
pub async fn money_places_history<F, Fut>(rows: F, space: &str) -> Result<Vec<Rescale>, PoolError>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<crate::TextRow>, PoolError>>,
{
    let present = rows("SELECT to_regclass('\"$places\"') IS NOT NULL".to_string()).await?;
    if present
        .first()
        .and_then(|r| r.first())
        .and_then(|c| c.as_deref())
        != Some("t")
    {
        return Ok(Vec::new());
    }
    let got = rows(format!(
        "SELECT \"entity\", \"field\", \"from_places\", \"places\", \"choice\", \
                \"heads\" IS NULL, \"heads\" ->> {} \
         FROM \"$places\" WHERE \"money\" IS NOT FALSE ORDER BY \"seq\"",
        crate::sql_lit(space)
    ))
    .await?;
    let mut out = Vec::new();
    for r in got {
        let g = |i: usize| r.get(i).cloned().flatten();
        let (Some(entity), Some(field), Some(Ok(to)), Some(choice)) =
            (g(0), g(1), g(3).map(|p| p.parse::<u8>()), g(4))
        else {
            continue;
        };
        // A row with no `from_places` predates the column: its factor is
        // unknown, and so is its place in the chain.
        let from = g(2).and_then(|p| p.parse::<u8>().ok());
        let head = match (g(5).as_deref(), g(6)) {
            (Some("t"), _) => Err(()),
            (_, None) => Ok(None),
            (_, Some(idx)) => idx.parse::<i64>().map(Some).map_err(|_| ()),
        };
        let (from, head) = match from {
            Some(f) => (f, head),
            None => (to, Err(())),
        };
        out.push(Rescale {
            entity,
            field,
            from,
            to,
            choice,
            head,
        });
    }
    Ok(out)
}

/// The places each recorded field's stored amounts are held at now: the
/// latest `$places` row per `(entity, field)`. Empty when no places change
/// was ever applied here. Read from the deployment's own schema.
pub async fn held_places(
    pool: &Pool,
) -> Result<std::collections::BTreeMap<(String, String), u8>, PoolError> {
    held_places_in(pool, pool.schema()).await
}

pub(crate) async fn held_places_in(
    pool: &Pool,
    schema: &str,
) -> Result<std::collections::BTreeMap<(String, String), u8>, PoolError> {
    if !pool.table_exists_in(schema, "$places").await? {
        return Ok(Default::default());
    }
    let table = format!("{}.\"$places\"", ordo_schema::ddl::q(schema));
    Ok(places_of(pool.rows(&held_places_sql(&table)).await?))
}

fn held_places_sql(table: &str) -> String {
    format!(
        "SELECT DISTINCT ON (\"entity\", \"field\") \"entity\", \"field\", \"places\" \
         FROM {table} ORDER BY \"entity\", \"field\", \"seq\" DESC"
    )
}

fn places_of(rows: Vec<TextRow>) -> std::collections::BTreeMap<(String, String), u8> {
    let mut out = std::collections::BTreeMap::new();
    for r in rows {
        let g = |i: usize| r.get(i).cloned().flatten();
        if let (Some(e), Some(f), Some(Ok(p))) = (g(0), g(1), g(2).map(|p| p.parse::<u8>())) {
            out.insert((e, f), p);
        }
    }
    out
}

/// [`held_places`] in the snapshot of `tx`, so rows read there are judged by
/// the places they are at.
pub(crate) async fn held_places_at(
    tx: &TxConn,
) -> Result<std::collections::BTreeMap<(String, String), u8>, PoolError> {
    let there = tx
        .rows("SELECT to_regclass('\"$places\"') IS NOT NULL")
        .await?;
    if there
        .first()
        .and_then(|r| r.first().cloned().flatten())
        .as_deref()
        != Some("t")
    {
        return Ok(Default::default());
    }
    Ok(places_of(tx.rows(&held_places_sql("\"$places\"")).await?))
}

/// A money or decimal field whose stored amounts are at other places than a
/// version declares ([`places_moved`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacesMoved {
    pub entity: String,
    pub column: String,
    /// `money`, or `decimal`.
    pub money: bool,
    pub declared: u8,
    pub at: u8,
}

/// **Every field `schema` would read at the wrong places**, given where the
/// stored amounts are (`held`, [`held_places`]). Empty when no places
/// change was ever applied, or when every one agrees.
pub fn places_moved(
    schema: &ordo_schema::Schema,
    held: &std::collections::BTreeMap<(String, String), u8>,
) -> Vec<PlacesMoved> {
    let mut out = Vec::new();
    if held.is_empty() {
        return out;
    }
    for e in &schema.entities {
        for f in e.declared() {
            let Some((money, declared)) = ordo_schema::diff::declared_places(f) else {
                continue;
            };
            match held.get(&(e.name.clone(), f.name.clone())) {
                Some(&at) if at != declared => out.push(PlacesMoved {
                    entity: e.name.clone(),
                    column: f.column(),
                    money,
                    declared,
                    at,
                }),
                _ => {}
            }
        }
    }
    out
}
