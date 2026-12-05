//! The money rescales a database recorded in `$places`, as a revert reads
//! them.
//!
//! Moved out of `crate::migrate` (2026-12-05) so `crate::undo` can read
//! them without naming the migration runner, which names `undo`'s
//! neighbours back. `crate::migrate` re-exports both items, so callers keep
//! their paths.

use crate::PoolError;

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
