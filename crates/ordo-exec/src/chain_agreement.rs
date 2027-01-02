//! Does the stored chain agree with a record of a head at a position, and
//! the one-statement database seam the chain is read through.
//!
//! Moved out of `crate::undo` (2026-12-05) so `commandlog`, `cadence`,
//! `prune` and `webhook` can ask without naming the revert module, which
//! names them back. `crate::undo` re-exports every item here, so callers
//! keep their paths.

use ordo_commandlog::{ChainHash, SpaceId};

use crate::commandlog::chain_hash_of;
use crate::{sql_lit, Pool, PoolError, TxConn};

// ── the one-statement database seam ──────────────────────────────────────

/// Somewhere to run a statement: a pooled connection, or an open
/// transaction.
///
/// Verification runs on both — from the pool for `ordo verify`, and from
/// inside the checkpointing transaction, where the suffix must be checked
/// under the same append lock that will hold the head still while it is
/// signed. One reader, two venues, rather than two readers that could
/// disagree about what a chain row means.
#[derive(Clone, Copy)]
pub enum Db<'a> {
    Pool(&'a Pool),
    Tx(&'a TxConn),
}

impl Db<'_> {
    pub(crate) async fn rows(&self, sql: &str) -> Result<Vec<crate::TextRow>, PoolError> {
        match self {
            Db::Pool(p) => p.rows(sql).await,
            Db::Tx(t) => t.rows(sql).await,
        }
    }
}

// ── does the stored chain agree with a record? (R2b′) ───────────────────

/// What the stored chain says about a record of a head at a position —
/// a `$checkpoints` row, a `$chainwitness` row, or a receiver's
/// attestation. Ruled 2026-09-19 (`orphan-checkpoints`): a checkpoint
/// counts when the stored chain agrees with its head, and the position of
/// the newest restore marker has nothing to do with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agreement {
    /// The chain holds the record's head at its position: current history.
    Current,
    /// The chain holds another hash there, or nothing that far: orphaned
    /// by a restore.
    Orphaned,
    /// Both entries that could confirm it are pruned; the chain cannot
    /// say. Reported, never judged.
    BelowFloor,
}

/// Classify one record of "this chain reached `upto` with head `head`"
/// against the stored chain.
///
/// At most two row reads, because two positions can confirm a head. The
/// entry at `upto - 1` *is* the head the record names, so its stored hash
/// settles it outright. When that entry is pruned the entry at `upto`
/// still carries the same hash as its `prev`, which is the case a cut
/// exactly at a checkpoint leaves. With neither stored the chain has no
/// opinion to offer: below its first stored index the record is
/// [`Agreement::BelowFloor`], and above its head it is an orphan, which is
/// the truncation a hash chain cannot see on its own.
pub async fn agreement(
    db: Db<'_>,
    space: &SpaceId,
    upto: u64,
    head: ChainHash,
) -> Result<Agreement, PoolError> {
    // A record over an empty prefix names genesis or it names nothing.
    let Some(at) = upto.checked_sub(1) else {
        return Ok(if head == ChainHash::GENESIS {
            Agreement::Current
        } else {
            Agreement::Orphaned
        });
    };
    let rows = db
        .rows(&format!(
            "SELECT \"idx\", \"hash\", \"prev\" FROM \"$commandlog\" \
             WHERE \"space\" = {} AND \"idx\" IN ({at}, {upto})",
            sql_lit(&space.0)
        ))
        .await?;
    if let Some(stored) = stored_head(&rows, at, upto)? {
        return Ok(if stored == head {
            Agreement::Current
        } else {
            Agreement::Orphaned
        });
    }
    let first = first_stored(db, space).await?;
    Ok(match first {
        // An empty chain confirms nothing and is short of everything.
        None => Agreement::Orphaned,
        Some(f) if upto < f => Agreement::BelowFloor,
        Some(_) => Agreement::Orphaned,
    })
}

/// The head the chain holds at `upto`, from `rows` of its index, hash and
/// prev: the hash of the entry before, or the `prev` of the entry there.
fn stored_head(
    rows: &[crate::TextRow],
    at: u64,
    upto: u64,
) -> Result<Option<ChainHash>, PoolError> {
    let find = |want: u64| {
        rows.iter().find(|row| {
            row.first()
                .and_then(|c| c.as_deref())
                .and_then(|s| s.parse::<u64>().ok())
                == Some(want)
        })
    };
    if let Some(row) = find(at) {
        return chain_hash_of(row.get(1).and_then(|c| c.as_ref()))
            .map(Some)
            .ok_or_else(|| PoolError::db(format!("chain entry {at} has no hash")));
    }
    if let Some(row) = find(upto) {
        return chain_hash_of(row.get(2).and_then(|c| c.as_ref()))
            .map(Some)
            .ok_or_else(|| PoolError::db(format!("chain entry {upto} has no prev")));
    }
    Ok(None)
}

/// Which of `records` are [`Agreement::Current`], in their order and in one
/// statement. What [`agreement`] answers of each, for a caller with many.
pub async fn are_current(
    db: Db<'_>,
    space: &SpaceId,
    records: &[(u64, ChainHash)],
) -> Result<Vec<bool>, PoolError> {
    let mut wanted: Vec<u64> = records
        .iter()
        .flat_map(|(upto, _)| upto.checked_sub(1).into_iter().chain([*upto]))
        .collect();
    wanted.sort_unstable();
    wanted.dedup();
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let wanted: Vec<String> = wanted.iter().map(u64::to_string).collect();
    let rows = db
        .rows(&format!(
            "SELECT \"idx\", \"hash\", \"prev\" FROM \"$commandlog\" \
             WHERE \"space\" = {} AND \"idx\" IN ({})",
            sql_lit(&space.0),
            wanted.join(", ")
        ))
        .await?;
    records
        .iter()
        .map(|(upto, head)| match upto.checked_sub(1) {
            None => Ok(*head == ChainHash::GENESIS),
            Some(at) => Ok(stored_head(&rows, at, *upto)? == Some(*head)),
        })
        .collect()
}

/// Every value of `column` in `table`, in order, 1 index probe for each. A
/// `SELECT DISTINCT` reads the whole log to answer the 1 or 2 names in it.
/// `column` comes first in the table's key.
pub(crate) fn distinct_sql(table: &str, column: &str) -> String {
    format!(
        "WITH RECURSIVE v AS ( \
           (SELECT \"{column}\" AS n FROM \"{table}\" ORDER BY \"{column}\" LIMIT 1) \
           UNION ALL \
           SELECT (SELECT \"{column}\" FROM \"{table}\" WHERE \"{column}\" > v.n \
                   ORDER BY \"{column}\" LIMIT 1) \
           FROM v WHERE v.n IS NOT NULL) \
         SELECT n FROM v WHERE n IS NOT NULL"
    )
}

/// The chain's lowest stored index, or `None` on an empty chain.
pub(crate) async fn first_stored(db: Db<'_>, space: &SpaceId) -> Result<Option<u64>, PoolError> {
    let rows = db
        .rows(&format!(
            "SELECT \"idx\" FROM \"$commandlog\" WHERE \"space\" = {} ORDER BY \"idx\" LIMIT 1",
            sql_lit(&space.0)
        ))
        .await?;
    Ok(rows
        .first()
        .and_then(|row| row.first())
        .and_then(|c| c.as_deref())
        .and_then(|s| s.parse().ok()))
}
