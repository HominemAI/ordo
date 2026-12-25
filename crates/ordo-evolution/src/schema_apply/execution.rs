use super::rename::is_rename_record;
use super::statement::{Phase, Step};
use ordo_exec::migrate;
use ordo_exec::{Pool, PoolError};
use std::time::Duration;

/// What executing did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Executed {
    /// Statements committed in the one transaction.
    pub transactional: usize,
    /// Constraints added `NOT VALID` in it and validated after it.
    pub validated: usize,
    /// Indexes created concurrently after it, all valid.
    pub indexes: usize,
    /// How many times a statement waited out its lock and the apply
    /// backed off and tried again before this succeeded.
    pub retries: u32,
}

/// `ORDO_APPLY_LOCK_TIMEOUT_MS` when unset: how long one statement waits
/// for its lock. `plan-evolution-plans.md` §3.7's default.
pub const LOCK_TIMEOUT_MS: u64 = 2_000;
/// `ORDO_APPLY_LOCK_RETRIES` when unset: how many more times a statement
/// that waited out its lock is tried.
pub const LOCK_RETRIES: u32 = 5;
/// `ORDO_APPLY_LOCK_BACKOFF_MS` when unset: the pause before the first
/// retry. It doubles each retry after that.
pub const LOCK_BACKOFF_MS: u64 = 500;

/// How long a DDL statement waits for its lock, and how the apply tries
/// again when it does not get it (`plan-evolution-plans.md` §3.7).
///
/// A schema statement takes an `ACCESS EXCLUSIVE` lock on its table, and
/// without `lock_timeout` it queues behind every open transaction on that
/// table while every new one queues behind it: a long report holds the
/// apply, and the apply holds the site. With it, the statement gives up
/// after `lock_timeout`, the transaction rolls back, nothing has changed,
/// and the apply waits `backoff` (doubling) and tries again, `retries`
/// times. Then it fails naming the table it could not lock.
///
/// Settings with shipped defaults, read from `ORDO_APPLY_LOCK_TIMEOUT_MS`,
/// `ORDO_APPLY_LOCK_RETRIES` and `ORDO_APPLY_LOCK_BACKOFF_MS`
/// (`docs/settings.md` §7). With the defaults the longest an apply waits
/// is about 27 s: 6 attempts of 2 s and 15.5 s of backoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockPolicy {
    pub lock_timeout: Duration,
    pub retries: u32,
    pub backoff: Duration,
}

impl Default for LockPolicy {
    fn default() -> Self {
        LockPolicy {
            lock_timeout: Duration::from_millis(LOCK_TIMEOUT_MS),
            retries: LOCK_RETRIES,
            backoff: Duration::from_millis(LOCK_BACKOFF_MS),
        }
    }
}

impl LockPolicy {
    /// The environment's values, the defaults for what it leaves unset.
    ///
    /// A value that is not a number reads as unset here, which is the
    /// library's half of the bargain `ordo_exec::PoolLimits::from_env`
    /// strikes: the server's `RuntimeConfig::from_env` refuses the boot on
    /// the same variable, so a deployment never runs on a default it did
    /// not choose, and a tool or test that sets nothing still works.
    pub fn from_env() -> LockPolicy {
        let var = |k: &str| std::env::var(k).ok();
        LockPolicy::parse(
            var("ORDO_APPLY_LOCK_TIMEOUT_MS").as_deref(),
            var("ORDO_APPLY_LOCK_RETRIES").as_deref(),
            var("ORDO_APPLY_LOCK_BACKOFF_MS").as_deref(),
        )
    }

    /// [`LockPolicy::from_env`] over given values, so the reading is
    /// testable without touching the process environment.
    pub fn parse(
        timeout_ms: Option<&str>,
        retries: Option<&str>,
        backoff_ms: Option<&str>,
    ) -> LockPolicy {
        let num = |v: Option<&str>| v.and_then(|s| s.trim().parse::<u64>().ok());
        let d = LockPolicy::default();
        LockPolicy {
            lock_timeout: num(timeout_ms).map_or(d.lock_timeout, Duration::from_millis),
            retries: num(retries)
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(d.retries),
            backoff: num(backoff_ms).map_or(d.backoff, Duration::from_millis),
        }
    }

    /// The pause before retry number `retry` (from 1): `backoff` doubled
    /// `retry - 1` times.
    fn pause(&self, retry: u32) -> Duration {
        self.backoff
            .saturating_mul(2u32.saturating_pow(retry.saturating_sub(1).min(16)))
    }

    /// `SET [LOCAL] lock_timeout`, as Postgres spells the value.
    fn set(&self, local: bool) -> String {
        format!(
            "SET {}lock_timeout = '{}ms'",
            if local { "LOCAL " } else { "" },
            self.lock_timeout.as_millis()
        )
    }
}

/// Why executing stopped, and what state it left.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExecFailure {
    /// The transaction rolled back. Nothing changed.
    Transaction { sql: String, error: String },
    /// A statement waited [`LockPolicy::lock_timeout`] for a lock on
    /// `table` that another session holds, `attempts` times with backoff
    /// between, and never got it. Nothing changed: each attempt's
    /// transaction rolled back, and an index attempt dropped what it had
    /// begun.
    LockTimeout {
        table: String,
        sql: String,
        attempts: u32,
        lock_timeout: Duration,
        error: String,
    },
    /// The transaction committed with `constraint` added `NOT VALID`, and
    /// `VALIDATE CONSTRAINT` on `table` then failed: a row written between
    /// the plan's probe and the add breaks it, or (`lock_attempts` set) the
    /// table's lock never came. The constraint was dropped again, so the
    /// table holds what the transaction committed and nothing of the
    /// constraint, and the next apply plans it afresh; `dropped` says
    /// whether that drop went through. No index after it was built.
    // The four texts are `Box<str>` to keep `ExecFailure` under clippy's
    // `result_large_err` threshold, which CI's newer toolchain enforces.
    Validate {
        table: Box<str>,
        constraint: Box<str>,
        sql: Box<str>,
        error: Box<str>,
        /// `Some(n)`: the validate waited out its lock `n` times and never
        /// got it. `None`: the rows failed it.
        lock_attempts: Option<u32>,
        transactional: usize,
        validated_before: usize,
        /// The drop's own failure, its class kept (boxed for the size).
        dropped: Result<(), Box<ordo_fault::StoreFault>>,
    },
    /// The transaction committed and a concurrent index after it did not
    /// become valid. Columns and constraints are live; this index is
    /// present by name and used by nothing, and must be dropped before a
    /// retry can create it.
    Index {
        name: String,
        error: Option<String>,
        transactional: usize,
        indexes_before: usize,
    },
}

impl std::fmt::Display for ExecFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExecFailure::Transaction { sql, error } => write!(
                f,
                "the transaction rolled back on `{}`: {error}",
                sql.trim()
            ),
            ExecFailure::LockTimeout {
                table,
                sql,
                attempts,
                lock_timeout,
                error,
            } => write!(
                f,
                "could not lock table `{table}`: another session holds a lock on it; gave up \
                 after {attempts} attempt{} of {} ms each (ORDO_APPLY_LOCK_TIMEOUT_MS, \
                 ORDO_APPLY_LOCK_RETRIES). Nothing changed. Statement: `{}`. Last error: {error}",
                if *attempts == 1 { "" } else { "s" },
                lock_timeout.as_millis(),
                sql.trim()
            ),
            ExecFailure::Validate {
                table,
                constraint,
                error,
                lock_attempts,
                dropped,
                ..
            } => {
                match lock_attempts {
                    Some(attempts) => write!(
                        f,
                        "could not lock table `{table}` to validate constraint `{constraint}`: \
                         another session holds a lock on it; gave up after {attempts} \
                         attempt{} (ORDO_APPLY_LOCK_TIMEOUT_MS, ORDO_APPLY_LOCK_RETRIES). \
                         Last error: {error}.",
                        if *attempts == 1 { "" } else { "s" },
                    )?,
                    None => write!(
                        f,
                        "constraint `{constraint}` on table `{table}` failed validation: \
                         existing rows break it ({error}).",
                    )?,
                }
                match dropped {
                    Ok(()) => write!(
                        f,
                        " The constraint was dropped again; the table's other changes are \
                         live. Fix the rows and apply again."
                    ),
                    Err(e) => write!(
                        f,
                        " Dropping the constraint again failed too ({e}); it is in place NOT \
                         VALID. Run `ALTER TABLE {} DROP CONSTRAINT {}` and apply again.",
                        ordo_schema::ddl::q(table),
                        ordo_schema::ddl::q(constraint)
                    ),
                }
            }
            ExecFailure::Index { name, error, .. } => write!(
                f,
                "index `{name}` is INVALID{}; run `DROP INDEX CONCURRENTLY {}` and apply again",
                error
                    .as_ref()
                    .map(|e| format!(" ({e})"))
                    .unwrap_or_default(),
                ordo_schema::ddl::q(name)
            ),
        }
    }
}

/// Send the steps: the tables and alters in one transaction, then each
/// constraint validation on its own, then each concurrent index on its
/// own, read back for validity. Lock waits are bounded by
/// [`LockPolicy::from_env`]; [`execute_with`] takes the policy.
pub async fn execute(pool: &Pool, steps: &[Step]) -> Result<Executed, ExecFailure> {
    execute_with(pool, steps, &LockPolicy::from_env()).await
}

/// [`execute`] under a given [`LockPolicy`] (§3.7).
///
/// Every statement runs with `lock_timeout` set. The transaction sets it
/// `LOCAL`, so it ends with the transaction; a validate and a concurrent
/// index set it for their session and reset it after, on the one
/// connection ([`Pool::rows_in_session`]). A statement that waits it out
/// is [`ordo_exec::PoolError::LockTimeout`], and on that error alone the
/// apply backs off and tries again: the whole transaction from the top,
/// because the server aborted it; the validate as it stands, because a
/// validate that did not finish changed nothing; the index after dropping
/// what the attempt had begun, because an interrupted `CREATE INDEX
/// CONCURRENTLY` leaves an INVALID index by that name and a retry would
/// then fail on the name. Any other error fails as it always did.
///
/// A validate that fails for good, on its rows or on its lock, drops the
/// constraint again before returning ([`ExecFailure::Validate`]).
pub async fn execute_with(
    pool: &Pool,
    steps: &[Step],
    locks: &LockPolicy,
) -> Result<Executed, ExecFailure> {
    // A rename's records in `$renames` first, before any table's lock: a
    // write takes `$renames` first too, so the two never wait on each
    // other in opposite orders (increment 11a).
    let (records, rest): (Vec<&Step>, Vec<&Step>) = steps
        .iter()
        .filter(|s| matches!(s.phase, Phase::Table | Phase::Alter))
        .partition(|s| is_rename_record(&s.sql));
    let tx_steps: Vec<&Step> = records.into_iter().chain(rest).collect();
    let validate_steps: Vec<&Step> = steps
        .iter()
        .filter(|s| s.phase == Phase::Validate)
        .collect();
    let idx_steps: Vec<&Step> = steps
        .iter()
        .filter(|s| s.phase == Phase::ConcurrentIndex)
        .collect();
    let attempts = locks.retries.saturating_add(1);
    let mut retries = 0u32;

    let mut transactional = 0usize;
    if !tx_steps.is_empty() {
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            match run_transaction(pool, &tx_steps, locks).await {
                Ok(n) => {
                    transactional = n;
                    break;
                }
                Err(Attempt::LockTimeout { .. }) if attempt < attempts => {
                    retries += 1;
                    tokio::time::sleep(locks.pause(attempt)).await;
                }
                Err(Attempt::LockTimeout { step, error }) => {
                    return Err(ExecFailure::LockTimeout {
                        table: step.table.clone(),
                        sql: step.sql.clone(),
                        attempts,
                        lock_timeout: locks.lock_timeout,
                        error,
                    });
                }
                Err(Attempt::Failed(f)) => return Err(f),
            }
        }
    }

    let mut validated = 0usize;
    for s in &validate_steps {
        let constraint = s.constraint.clone().unwrap_or_default();
        let mut attempt = 0u32;
        let (error, lock_attempts) = loop {
            attempt += 1;
            match pool
                .rows_in_session(&[&locks.set(false), &s.sql, "RESET lock_timeout"])
                .await
            {
                Ok(_) => break (None, None),
                // The validate changed nothing; the next attempt starts
                // where this one did.
                Err(PoolError::LockTimeout(_)) if attempt < attempts => {
                    retries += 1;
                    tokio::time::sleep(locks.pause(attempt)).await;
                }
                Err(PoolError::LockTimeout(error)) => {
                    break (Some(error.into_string()), Some(attempts))
                }
                Err(e) => break (Some(e.to_string()), None),
            }
        };
        let Some(error) = error else {
            validated += 1;
            continue;
        };
        // The constraint stays NOT VALID otherwise, and the live shape
        // would read it as present: no later apply would validate it. Drop
        // it, so the next apply plans it afresh and its probe names the
        // rows. The drop's own lock wait is bounded the same way.
        let dropped = pool
            .rows_in_session(&[
                &locks.set(false),
                &format!(
                    "ALTER TABLE {} DROP CONSTRAINT IF EXISTS {}",
                    ordo_schema::ddl::q(&s.table),
                    ordo_schema::ddl::q(&constraint)
                ),
                "RESET lock_timeout",
            ])
            .await
            .map(|_| ())
            .map_err(|e| Box::new(ordo_exec::store_fault(e)));
        return Err(ExecFailure::Validate {
            table: s.table.as_str().into(),
            constraint: constraint.into(),
            sql: s.sql.as_str().into(),
            error: error.into(),
            lock_attempts,
            transactional,
            validated_before: validated,
            dropped,
        });
    }

    let mut indexes = 0usize;
    for s in &idx_steps {
        let name = s.index.clone().unwrap_or_default();
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let sent = pool
                .rows_in_session(&[&locks.set(false), &s.sql, "RESET lock_timeout"])
                .await;
            if let Err(PoolError::LockTimeout(error)) = &sent {
                // What the interrupted build left behind, if anything, so
                // the next attempt (or the next apply) starts clean. Its
                // own lock wait is bounded the same way; if even the drop
                // cannot get in, the index stays and the failure says so.
                let drop = pool
                    .rows_in_session(&[
                        &locks.set(false),
                        &format!(
                            "DROP INDEX CONCURRENTLY IF EXISTS {}",
                            ordo_schema::ddl::q(&name)
                        ),
                        "RESET lock_timeout",
                    ])
                    .await;
                if let Err(e) = drop {
                    return Err(ExecFailure::Index {
                        name,
                        error: Some(format!(
                            "could not lock table `{}` ({error}), and dropping the index the \
                             attempt began failed too: {e}",
                            s.table
                        )),
                        transactional,
                        indexes_before: indexes,
                    });
                }
                if attempt < attempts {
                    retries += 1;
                    tokio::time::sleep(locks.pause(attempt)).await;
                    continue;
                }
                return Err(ExecFailure::LockTimeout {
                    table: s.table.clone(),
                    sql: s.sql.clone(),
                    attempts,
                    lock_timeout: locks.lock_timeout,
                    error: error.to_string(),
                });
            }
            let valid = migrate::index_valid(pool, pool.schema(), &name).await;
            match (sent, valid) {
                (Ok(_), Ok(Some(true))) => {
                    indexes += 1;
                    break;
                }
                (sent, valid) => {
                    return Err(ExecFailure::Index {
                        name,
                        error: sent
                            .err()
                            .map(|e| e.to_string())
                            .or_else(|| valid.err().map(|e| e.to_string())),
                        transactional,
                        indexes_before: indexes,
                    });
                }
            }
        }
    }
    Ok(Executed {
        transactional,
        validated,
        indexes,
        retries,
    })
}

/// One attempt at the transactional steps.
pub(super) enum Attempt<'a> {
    /// `step` waited out `lock_timeout`. The server aborted the
    /// transaction; nothing of this attempt landed.
    LockTimeout { step: &'a Step, error: String },
    /// Anything else: the apply's failure as it stands.
    Failed(ExecFailure),
}

pub(super) async fn run_transaction<'a>(
    pool: &Pool,
    steps: &[&'a Step],
    locks: &LockPolicy,
) -> Result<usize, Attempt<'a>> {
    let begin = |sql: &str, e: PoolError| {
        Attempt::Failed(ExecFailure::Transaction {
            sql: sql.into(),
            error: e.to_string(),
        })
    };
    let tx = pool.begin().await.map_err(|e| begin("BEGIN", e))?;
    let set = locks.set(true);
    tx.rows(&set).await.map_err(|e| begin(&set, e))?;
    let mut n = 0usize;
    for s in steps {
        match tx.rows(&s.sql).await {
            Ok(_) => n += 1,
            // Dropped without commit on both arms: the server aborts it.
            Err(PoolError::LockTimeout(error)) => {
                return Err(Attempt::LockTimeout {
                    step: s,
                    error: error.into_string(),
                });
            }
            Err(e) => {
                return Err(Attempt::Failed(ExecFailure::Transaction {
                    sql: s.sql.clone(),
                    error: e.to_string(),
                }));
            }
        }
    }
    tx.commit().await.map_err(|e| begin("COMMIT", e))?;
    Ok(n)
}
