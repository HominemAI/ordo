//! The durable replay journal (AA-004's third leg): which idempotency keys
//! have a committed effect, read and written inside the caller's
//! transaction.

use crate::{sql_lit, PoolError, TxConn};

/// The table recording which idempotency keys have a committed effect.
/// Created on demand; a deployment's migration story owns it for real.
pub const REPLAY_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$replay\" (\
  \"key\" text PRIMARY KEY, \
  \"fingerprint\" text NOT NULL, \
  \"generation\" bigint NOT NULL DEFAULT 1, \
  \"done\" boolean NOT NULL DEFAULT false\
)";

/// What the journal knew about a key, read inside the caller's transaction.
#[derive(Debug, PartialEq, Eq)]
pub enum LeaseState {
    /// No record: this attempt owns the work.
    Fresh,
    /// The effect already committed under an earlier attempt.
    Applied,
    /// The key exists with a different payload — the caller reused an
    /// idempotency key for a different request.
    Mismatch,
}

impl TxConn {
    /// Claim the key inside this transaction, taking a **fencing
    /// generation** with it (AA-005).
    ///
    /// A lease can outlive the process holding it: a node stalls, its
    /// reservation is taken over, and the original wakes up still believing
    /// it owns the work. Without a generation the late writer's completion
    /// is indistinguishable from the current holder's, and it can mark a
    /// key done for work the current holder is still doing — or, worse,
    /// overwrite the outcome that holder recorded.
    ///
    /// So a claim bumps the generation and returns it. Completion is
    /// conditional on that number ([`TxConn::complete_lease`]), which makes
    /// a superseded holder harmless: it cannot finish, and it finds out.
    pub async fn claim_lease(
        &self,
        key: &str,
        fingerprint: &str,
    ) -> Result<(LeaseState, i64), PoolError> {
        let rows = self
            .rows(&format!(
                "SELECT \"fingerprint\", \"generation\", \"done\" FROM \"$replay\" \
                 WHERE \"key\" = {} FOR UPDATE",
                sql_lit(key)
            ))
            .await?;
        let existing = rows.first().map(|r| {
            (
                r.first().cloned().flatten().unwrap_or_default(),
                r.get(1)
                    .cloned()
                    .flatten()
                    .and_then(|g| g.parse::<i64>().ok())
                    .unwrap_or(0),
                matches!(
                    r.get(2).cloned().flatten().as_deref(),
                    Some("t") | Some("true")
                ),
            )
        });
        match existing {
            Some((f, _, true)) if f == fingerprint => Ok((LeaseState::Applied, 0)),
            Some((_, _, true)) => Ok((LeaseState::Mismatch, 0)),
            // A reservation exists but is unfinished: its holder is stalled
            // or gone. Take it over by bumping the generation, which fences
            // that holder out of ever completing.
            Some((_, gen, false)) => {
                let next = gen + 1;
                self.rows(&format!(
                    "UPDATE \"$replay\" SET \"generation\" = {next}, \"fingerprint\" = {} \
                     WHERE \"key\" = {}",
                    sql_lit(fingerprint),
                    sql_lit(key)
                ))
                .await?;
                Ok((LeaseState::Fresh, next))
            }
            None => {
                self.rows(&format!(
                    "INSERT INTO \"$replay\" (\"key\", \"fingerprint\", \"generation\", \"done\") \
                     VALUES ({}, {}, 1, false)",
                    sql_lit(key),
                    sql_lit(fingerprint)
                ))
                .await?;
                Ok((LeaseState::Fresh, 1))
            }
        }
    }

    /// Mark the key done — **only if this holder is still the current
    /// one**. Answers `false` when a newer generation has taken the lease
    /// over, which is the fence: the caller must abort rather than commit
    /// an effect nobody will ever be able to attribute.
    ///
    /// This lands in the SAME transaction as the effect, so there is no
    /// window in which one exists without the other. A crash before commit
    /// loses both; a crash after loses neither.
    pub async fn complete_lease(&self, key: &str, generation: i64) -> Result<bool, PoolError> {
        let rows = self
            .rows(&format!(
                "UPDATE \"$replay\" SET \"done\" = true WHERE \"key\" = {} \
                 AND \"generation\" = {generation} RETURNING \"key\"",
                sql_lit(key)
            ))
            .await?;
        Ok(!rows.is_empty())
    }
}
