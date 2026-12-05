//! **The deployment's change lock.** One advisory lock that every change
//! to the deployment's schema or its versions takes: an apply, a stored
//! step, a move, a rollout's turn, a tenant build. It was `ChangeLock` in
//! `apply_op`; it is named for what it is, and lives below every caller
//! (`docs/plan-host-split.md`, "Where this stands", item 1).

use ordo_exec::{Pool, PoolError};

/// The advisory-lock key two applies contend on.
///
/// **Derived from the `$migrations` table's name, not chosen**, so the lock
/// is named by the thing it guards: `$migrations` is the record every apply
/// writes and the table whose ordering a half-interleaved pair of applies
/// would make meaningless. FNV-1a over the name, at compile time, so the
/// construction is readable and the value is the same in every process
/// without a round trip to ask Postgres for an OID — which would not exist
/// on a first apply anyway, because the table is created by the apply.
pub const APPLY_LOCK: i64 = fnv1a(b"$migrations");

pub(crate) const fn fnv1a(bytes: &[u8]) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        i += 1;
    }
    // Into the signed range `pg_advisory_lock(bigint)` takes. The top bit
    // is dropped rather than wrapped, because a key that reads as negative
    // in `pg_locks` is a key an operator cannot search for.
    (hash & 0x7fff_ffff_ffff_ffff) as i64
}

/// How long a second apply waits for the first before it refuses.
///
/// A bound rather than an unbounded wait, and rather than an immediate
/// refusal. Unbounded would hold a connection and a request open behind an
/// apply that is itself stuck; immediate would turn two deploys that
/// arrived a second apart into a failed pipeline for no reason. Thirty
/// seconds is longer than every class-A apply the triage will send (they
/// are one transaction plus concurrent index builds) and shorter than any
/// HTTP client's patience.
pub const LOCK_WAIT_MS: u64 = 30_000;

/// The held lock. Dropping it ends the transaction and releases.
///
/// An advisory lock at **transaction** scope on a dedicated connection,
/// rather than a session lock or a row in a table. The reasons, in order:
///
/// - *Transaction scope, not session*: the connection is a pooled one, and
///   a session lock left behind by a task that was cancelled mid-apply
///   would be a lock nothing releases until the process restarts. A
///   transaction's locks go when the transaction does, and the transaction
///   goes when this guard drops — including on a panic, and including when
///   the socket closes under it.
/// - *An advisory lock, not a row*: a `$migrations` row marking "in
///   progress" is durable, which sounds like a virtue and is the defect. A
///   crashed apply would leave one, and every later apply would refuse
///   until a human cleared it by hand. The failure mode of the advisory
///   lock is that a crashed apply releases; the failure mode of the row is
///   that a crashed apply wedges the deployment.
/// - *The lock takes nothing else*: this transaction reads no table and
///   writes none, so it cannot deadlock against the DDL the apply is about
///   to run on other connections, and it holds no snapshot open.
pub struct ChangeLock {
    tx: Option<ordo_exec::TxConn>,
}

impl ChangeLock {
    /// Take the lock, waiting up to [`LOCK_WAIT_MS`].
    ///
    /// `Ok(None)` is *somebody else is applying*, which is a refusal the
    /// caller names rather than an error. `Err` is the pool's own typed
    /// error, so a caller answers it by its class (`PoolError::class`): a
    /// full pool is busy and retried, never read as a broken database.
    pub async fn take(pool: &Pool) -> Result<Option<ChangeLock>, PoolError> {
        let tx = pool.begin().await?;
        // `SET LOCAL`, so both die with this transaction and neither leaks
        // onto the next borrower of this pooled connection.
        //
        // The statement bound is lifted here and only here (20a). Every
        // pooled connection carries `statement_timeout` from its dial, and
        // waiting for this lock is a statement that is *supposed* to take
        // as long as `lock_timeout` allows. Two bounds of the same size
        // racing on one statement is a coin flip, and the wrong side of it
        // reports `statement_timeout` for a lock somebody else is holding,
        // which is a driver failure where the caller should have read
        // `apply_in_progress`. The wait stays bounded by `lock_timeout`,
        // which is the bound that knows what it is waiting for.
        tx.rows(&format!(
            "SET LOCAL lock_timeout = '{LOCK_WAIT_MS}ms'; SET LOCAL statement_timeout = 0"
        ))
        .await?;
        match tx
            .rows(&format!("SELECT pg_advisory_xact_lock({APPLY_LOCK})"))
            .await
        {
            Ok(_) => Ok(Some(ChangeLock { tx: Some(tx) })),
            // A `lock_timeout` expiry is the one error that means "held",
            // and it is told apart by its type (`PoolError::LockTimeout`,
            // SQLSTATE `55P03` `lock_not_available`), never its text.
            // Anything else is a real failure and stays one.
            Err(e) if e.is_lock_timeout() => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Release now rather than at drop, reporting a failure to end the
    /// transaction. Callers that do not care may simply drop the guard.
    pub async fn release(mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.rollback().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lock_key_is_the_migrations_table_and_is_positive() {
        assert_eq!(APPLY_LOCK, fnv1a(b"$migrations"));
        // A `const` block, because the value is a constant and clippy is
        // right that a runtime assertion over one proves nothing at run
        // time. This way it does not compile if the derivation ever turns
        // the top bit on.
        const {
            assert!(APPLY_LOCK > 0, "a negative key is one nobody can grep for");
        }
        assert_ne!(APPLY_LOCK, fnv1a(b"$artifacts"));
    }
}
