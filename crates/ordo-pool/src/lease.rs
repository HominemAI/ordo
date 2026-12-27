//! **A claim on a queue row is a lease**: it ends by itself when the replica
//! that made it stops (`docs/plan-run-claims.md` section 5).
//!
//! # The shape
//!
//! A queue table has a due column. A row is claimable once that instant has
//! passed. A claim moves it forward by the lease and writes who claimed the
//! row, so the row is hidden for that long and then comes due again with no
//! other act. A replica that is still working renews it. One that stopped
//! renews nothing, and any replica claims the row next.
//!
//! # The fence
//!
//! `attempts` counts every claim and never goes down, and `claimed_by` names
//! the process that made the claim. Every renewal and every settle matches
//! both, so a replica that lost a claim changes nothing. That is a value,
//! [`Settled::Lost`], and never an error.
//!
//! # Whose clock
//!
//! Every instant in a row is the database's ([`crate::clock::DB_NOW`]),
//! computed inside the statement. A process keeps its own deadline on its
//! monotonic clock, counted from before it sent the claim, and the row's
//! lease end is rounded up by a second. The process gives up first.
//!
//! # Old claims
//!
//! `$triggerruns` was claimed with a `claimed` flag that nothing cleared when
//! its replica stopped. `claim_attempt = attempts` says a row was claimed as
//! a lease; a claimed row where they differ was claimed the old way, is never
//! taken for an ended lease, and is given an end by [`adopt`].

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use crate::clock::DB_NOW;
use crate::{sql_lit, Pool, PoolError, TextRow};

/// What `claimed_by` says on a row [`adopt`] gave an end to. No process is
/// named this, so nobody renews or settles the row under it.
pub const ADOPTED: &str = "adopted";

/// Keys one renewal statement names. More are renewed in several.
const RENEW_KEYS: usize = 1000;

/// One column of a queue table's key, with the Postgres type its text form
/// is cast to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyColumn {
    pub name: &'static str,
    pub ty: &'static str,
}

/// A queue table, described. Its names are the platform's own constants.
///
/// The table has an integer `attempts`, a text `claimed_by` and an integer
/// `spared` beside what is named here.
#[derive(Debug, Clone, Copy)]
pub struct Queue {
    pub table: &'static str,
    pub key: &'static [KeyColumn],
    /// When the row is next due, in whole seconds. While claimed, the end of
    /// the lease.
    pub due: &'static str,
    /// What rows due at the same second are ordered by.
    pub then_by: &'static [&'static str],
    /// The columns a claim answers beside the key.
    pub payload: &'static [&'static str],
    /// Whether the table has `claimed` and `claim_attempt`: older versions
    /// claimed its rows with a flag, and may be running beside this one.
    pub old_claims: bool,
}

/// One process start, as `claimed_by` names it: 128 random bits. A replica
/// that restarts is a different claimant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootId(String);

impl BootId {
    pub fn mint() -> BootId {
        BootId(format!(
            "{:016x}{:016x}",
            crate::random_u64(),
            crate::random_u64()
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One claimed row: its key and the counts its claim answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    /// The key columns' values, in [`Queue::key`]'s order, as text.
    pub key: Vec<String>,
    /// Claims of this row so far, this one included.
    pub attempts: i32,
    /// How many of those do not count toward giving up on the row.
    pub spared: i32,
}

impl Claim {
    /// The attempts that count toward giving up on the row.
    pub fn counted(&self) -> i32 {
        self.attempts.saturating_sub(self.spared)
    }
}

/// How a claim ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settle {
    /// The work is done: the row goes.
    Finish,
    /// Due again this many seconds from now.
    Retry { wait_secs: u64 },
    /// The row goes, and `insert` runs over it in the same statement. It
    /// reads the row from `"gone"`: `INSERT INTO ... SELECT ... FROM "gone"`.
    Take { insert: String },
}

/// Whether a settle found the claim still this process's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum Settled {
    Done,
    /// The row was claimed again, or is gone. Nothing was changed. A settle
    /// tried again after its answer was lost reads this way too.
    Lost,
}

impl Settled {
    fn of(rows: &[TextRow]) -> Settled {
        if rows.is_empty() {
            Settled::Lost
        } else {
            Settled::Done
        }
    }
}

// ── the statements ───────────────────────────────────────────────────────

fn col(name: &str) -> String {
    format!("\"{name}\"")
}

impl Queue {
    fn key_values(&self, claim: &Claim) -> Vec<String> {
        self.key
            .iter()
            .zip(&claim.key)
            .map(|(k, v)| format!("{}::{}", sql_lit(v), k.ty))
            .collect()
    }

    /// The key and the fence: this claim, and no later one.
    fn fenced(&self, by: &BootId, claim: &Claim) -> String {
        let mut terms: Vec<String> = self
            .key
            .iter()
            .zip(self.key_values(claim))
            .map(|(k, v)| format!("\"{}\" = {v}", k.name))
            .collect();
        terms.push(format!("\"attempts\" = {}", claim.attempts));
        terms.push(format!("\"claimed_by\" = {}", sql_lit(by.as_str())));
        terms.join(" AND ")
    }

    /// The columns a release clears.
    fn unclaimed(&self) -> &'static str {
        if self.old_claims {
            "\"claimed_by\" = NULL, \"claimed\" = false, \"claim_attempt\" = NULL"
        } else {
            "\"claimed_by\" = NULL"
        }
    }

    /// `(VALUES ...) AS k(...)` over the claims, and the join to it.
    fn listed(&self, claims: &[Claim]) -> (String, String) {
        let rows: Vec<String> = claims
            .iter()
            .map(|c| format!("({}, {})", self.key_values(c).join(", "), c.attempts))
            .collect();
        let names: Vec<String> = self.key.iter().map(|k| col(k.name)).collect();
        let on: Vec<String> = names.iter().map(|n| format!("r.{n} = k.{n}")).collect();
        (
            format!(
                "(VALUES {}) AS k({}, \"attempts\")",
                rows.join(", "),
                names.join(", ")
            ),
            format!("{} AND r.\"attempts\" = k.\"attempts\"", on.join(" AND ")),
        )
    }

    fn key_list(&self, of: &str) -> String {
        self.key
            .iter()
            .map(|k| format!("{of}\"{}\"", k.name))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn key_of(&self, row: &[Option<String>]) -> Option<Vec<String>> {
        row.get(..self.key.len())?.iter().cloned().collect()
    }

    /// The statement that claims up to `n` due rows.
    ///
    /// The rows are chosen in a `MATERIALIZED` CTE, which runs once, so at
    /// most `n` are claimed whatever the plan (reported fix
    /// `outbox-claimed-not-sent`). The clock is read once too, in `"t"`.
    pub fn claim_sql(&self, by: &BootId, lease_secs: u64, n: i64) -> String {
        let due = col(self.due);
        let order: Vec<String> = std::iter::once(self.due)
            .chain(self.then_by.iter().copied())
            .map(col)
            .collect();
        let on: Vec<String> = self
            .key
            .iter()
            .map(|k| format!("r.\"{0}\" = \"next\".\"{0}\"", k.name))
            .collect();
        let payload: String = self
            .payload
            .iter()
            .map(|p| format!(", r.\"{p}\""))
            .collect();
        let (only, mark) = if self.old_claims {
            (
                " AND (NOT \"claimed\" OR \"claim_attempt\" = \"attempts\")",
                ", \"claimed\" = true, \"claim_attempt\" = r.\"attempts\" + 1",
            )
        } else {
            ("", "")
        };
        format!(
            "WITH \"t\" AS MATERIALIZED (SELECT {DB_NOW} AS \"now\"), \
             \"next\" AS MATERIALIZED ( \
               SELECT {keys} FROM \"{table}\" \
               WHERE {due} <= (SELECT \"now\" FROM \"t\"){only} \
               ORDER BY {order} LIMIT {n} FOR UPDATE SKIP LOCKED) \
             UPDATE \"{table}\" AS r SET \"attempts\" = r.\"attempts\" + 1, \
               \"claimed_by\" = {by}{mark}, \
               {due} = (SELECT \"now\" FROM \"t\") + {lease_secs} + 1 \
             FROM \"next\" WHERE {on} \
             RETURNING {answer}, r.\"attempts\", r.\"spared\"{payload}",
            keys = self.key_list(""),
            table = self.table,
            order = order.join(", "),
            by = sql_lit(by.as_str()),
            on = on.join(" AND "),
            answer = self.key_list("r."),
        )
    }
}

/// Claim up to `n` due rows for `lease_secs`. Answers each claim with its
/// payload columns.
pub async fn claim(
    pool: &Pool,
    q: &Queue,
    by: &BootId,
    lease_secs: u64,
    n: i64,
) -> Result<Vec<(Claim, TextRow)>, PoolError> {
    let rows = pool.rows(&q.claim_sql(by, lease_secs, n)).await?;
    let k = q.key.len();
    let count = |r: &TextRow, i: usize| r.get(i)?.as_deref()?.parse::<i32>().ok();
    Ok(rows
        .into_iter()
        .filter_map(|r| {
            let claim = Claim {
                key: q.key_of(&r)?,
                attempts: count(&r, k)?,
                spared: count(&r, k + 1)?,
            };
            Some((claim, r[k + 2..].to_vec()))
        })
        .collect())
}

/// Extend the leases of exactly these claims, answering the keys that are
/// still `by`'s. A claim not listed runs out.
pub async fn renew(
    pool: &Pool,
    q: &Queue,
    by: &BootId,
    lease_secs: u64,
    claims: &[Claim],
) -> Result<HashSet<Vec<String>>, PoolError> {
    let mut kept = HashSet::new();
    for piece in claims.chunks(RENEW_KEYS) {
        let (values, on) = q.listed(piece);
        let rows = pool
            .rows(&format!(
                "UPDATE \"{}\" AS r SET \"{}\" = {DB_NOW} + {lease_secs} + 1 \
                 FROM {values} WHERE {on} AND r.\"claimed_by\" = {} RETURNING {}",
                q.table,
                q.due,
                sql_lit(by.as_str()),
                q.key_list("r."),
            ))
            .await?;
        kept.extend(rows.iter().filter_map(|r| q.key_of(r)));
    }
    Ok(kept)
}

/// The work is done: remove the row.
pub async fn finish(
    pool: &Pool,
    q: &Queue,
    by: &BootId,
    claim: &Claim,
) -> Result<Settled, PoolError> {
    let rows = pool
        .rows(&format!(
            "DELETE FROM \"{}\" WHERE {} RETURNING 1",
            q.table,
            q.fenced(by, claim)
        ))
        .await?;
    Ok(Settled::of(&rows))
}

/// Give the row back, due `wait_secs` from now. The attempt stays counted.
pub async fn retry(
    pool: &Pool,
    q: &Queue,
    by: &BootId,
    claim: &Claim,
    wait_secs: u64,
) -> Result<Settled, PoolError> {
    let rows = pool
        .rows(&format!(
            "UPDATE \"{}\" SET {}, \"{}\" = {DB_NOW} + {wait_secs} WHERE {} RETURNING 1",
            q.table,
            q.unclaimed(),
            q.due,
            q.fenced(by, claim)
        ))
        .await?;
    Ok(Settled::of(&rows))
}

/// Remove the row and run `insert` over it, in one statement
/// ([`Settle::Take`]). A claim that was lost inserts nothing.
pub async fn take(
    pool: &Pool,
    q: &Queue,
    by: &BootId,
    claim: &Claim,
    insert: &str,
) -> Result<Settled, PoolError> {
    let rows = pool
        .rows(&format!(
            "WITH \"gone\" AS (DELETE FROM \"{}\" WHERE {} RETURNING *), \
             \"kept\" AS ({insert}) SELECT 1 FROM \"gone\"",
            q.table,
            q.fenced(by, claim)
        ))
        .await?;
    Ok(Settled::of(&rows))
}

/// Give these claims back unfinished, due at once, and spare them the
/// attempt. For a replica that is shutting down. Answers how many were
/// still `by`'s.
pub async fn release(
    pool: &Pool,
    q: &Queue,
    by: &BootId,
    claims: &[Claim],
) -> Result<usize, PoolError> {
    let mut released = 0;
    for piece in claims.chunks(RENEW_KEYS) {
        let (values, on) = q.listed(piece);
        released += pool
            .rows(&format!(
                "UPDATE \"{}\" AS r SET {}, \"spared\" = r.\"spared\" + 1, \"{}\" = {DB_NOW} \
                 FROM {values} WHERE {on} AND r.\"claimed_by\" = {} RETURNING 1",
                q.table,
                q.unclaimed(),
                q.due,
                sql_lit(by.as_str()),
            ))
            .await?
            .len();
    }
    Ok(released)
}

/// Give an end to every row an older version claimed: due `grace_secs` from
/// now, unless the replica working on it settles it first. Answers how many.
///
/// Safe to run twice and on two replicas: a row given an end no longer
/// matches. An older replica that claims the row again raises `attempts`, and
/// the row then gets a fresh grace.
pub async fn adopt(pool: &Pool, q: &Queue, grace_secs: u64) -> Result<usize, PoolError> {
    if !q.old_claims {
        return Ok(0);
    }
    Ok(pool
        .rows(&format!(
            "UPDATE \"{}\" SET \"claim_attempt\" = \"attempts\", \"claimed_by\" = '{ADOPTED}', \
               \"{}\" = {DB_NOW} + {grace_secs} \
             WHERE \"claimed\" AND \"claim_attempt\" IS DISTINCT FROM \"attempts\" RETURNING 1",
            q.table, q.due,
        ))
        .await?
        .len())
}

// ── the claims one process has ───────────────────────────────────────────

/// Why a process no longer has a claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gone {
    /// A renewal did not find the claim: another replica has the row, or it
    /// is gone.
    Claimed,
    /// No renewal landed for a whole lease, by this process's own clock.
    Expired,
    /// This process is shutting down and gave the row back.
    Released,
}

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Gone::Claimed => "the row was claimed again",
            Gone::Expired => "no renewal landed before the lease ended",
            Gone::Released => "this replica is shutting down",
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct Term {
    deadline: Instant,
    gone: Option<Gone>,
}

struct Entry {
    claim: Claim,
    term: watch::Sender<Term>,
    /// The work ended and the claim is being settled. It is not renewed
    /// again, so a settle that never lands ends with the lease.
    settling: AtomicBool,
}

/// The claims on one queue that this process has, with its own deadline for
/// each.
///
/// Only what is in here is renewed. A row whose claim was answered on a
/// connection that broke is in the table and not here, so it runs out.
pub struct Leases {
    queue: Queue,
    by: BootId,
    lease: Duration,
    entries: Mutex<HashMap<Vec<String>, Arc<Entry>>>,
    closed: AtomicBool,
}

impl Leases {
    /// `lease` is held to whole seconds, at least 1.
    pub fn new(queue: Queue, by: BootId, lease: Duration) -> Arc<Leases> {
        Arc::new(Leases {
            queue,
            by,
            lease: Duration::from_secs(lease.as_secs().max(1)),
            entries: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
        })
    }

    pub fn boot_id(&self) -> &BootId {
        &self.by
    }

    /// How often to call [`Leases::renew`]: a third of the lease.
    pub fn renew_every(&self) -> Duration {
        self.lease / 3
    }

    /// How soon to call it again after it failed. Together with the bound on
    /// each call, two more tries fit before the lease ends.
    pub fn renew_retry(&self) -> Duration {
        (self.lease / 15).min(Duration::from_secs(1))
    }

    fn entries(&self) -> MutexGuard<'_, HashMap<Vec<String>, Arc<Entry>>> {
        self.entries.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The claims whose work has not ended.
    fn working(&self) -> Vec<Arc<Entry>> {
        self.entries()
            .values()
            .filter(|e| !e.settling.load(Ordering::SeqCst))
            .cloned()
            .collect()
    }

    /// Claim up to `n` due rows. Each comes with the [`Lease`] that keeps it.
    /// Nothing once [`Leases::release_all`] ran.
    pub async fn claim(
        self: &Arc<Self>,
        pool: &Pool,
        n: i64,
    ) -> Result<Vec<(Lease, TextRow)>, PoolError> {
        if self.closed.load(Ordering::SeqCst) {
            return Ok(Vec::new());
        }
        // Before the statement is sent, so this deadline is never later
        // than the row's.
        let deadline = Instant::now() + self.lease;
        let rows = claim(pool, &self.queue, &self.by, self.lease.as_secs(), n).await?;
        let mut entries = self.entries();
        Ok(rows
            .into_iter()
            .map(|(claim, payload)| {
                let entry = Arc::new(Entry {
                    term: watch::Sender::new(Term {
                        deadline,
                        gone: None,
                    }),
                    settling: AtomicBool::new(false),
                    claim,
                });
                entries.insert(entry.claim.key.clone(), entry.clone());
                let lease = Lease {
                    leases: self.clone(),
                    entry,
                };
                (lease, payload)
            })
            .collect())
    }

    /// Renew every claim whose work has not ended, and tell the ones this
    /// process no longer has. Answers how many were renewed.
    ///
    /// An error changes nothing: the next call tries again, and each claim's
    /// own deadline keeps counting. A call that hangs is cut at a sixth of
    /// the lease; see [`Leases::renew_retry`].
    pub async fn renew(&self, pool: &Pool) -> Result<usize, PoolError> {
        let sent = self.working();
        if sent.is_empty() {
            return Ok(0);
        }
        let claims: Vec<Claim> = sent.iter().map(|e| e.claim.clone()).collect();
        let deadline = Instant::now() + self.lease;
        let kept = bounded(
            self.lease / 6,
            "the renewal",
            renew(pool, &self.queue, &self.by, self.lease.as_secs(), &claims),
        )
        .await?;
        let mut renewed = 0;
        for e in &sent {
            if kept.contains(&e.claim.key) {
                e.term.send_modify(|t| t.deadline = deadline);
                renewed += 1;
            } else if !e.settling.load(Ordering::SeqCst) {
                e.lose(Gone::Claimed);
            }
        }
        Ok(renewed)
    }

    /// Give back everything still being worked on, due at once elsewhere
    /// with no attempt counted, and claim nothing more. Answers how many.
    ///
    /// The work is told first and given `wait` to stop, so another replica
    /// does not start a run this one is still executing.
    pub async fn release_all(&self, pool: &Pool, wait: Duration) -> Result<usize, PoolError> {
        self.closed.store(true, Ordering::SeqCst);
        let ending = self.working();
        for e in &ending {
            e.lose(Gone::Released);
        }
        let stop = Instant::now() + wait;
        while !self.working().is_empty() && Instant::now() < stop {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Work that ended while it was being told is settling: its row is
        // finished, not given back to run again.
        let claims: Vec<Claim> = ending
            .iter()
            .filter(|e| !e.settling.load(Ordering::SeqCst))
            .map(|e| e.claim.clone())
            .collect();
        if claims.is_empty() {
            return Ok(0);
        }
        self.release(pool, &claims).await
    }

    async fn release(&self, pool: &Pool, claims: &[Claim]) -> Result<usize, PoolError> {
        bounded(
            self.renew_every(),
            "the release",
            release(pool, &self.queue, &self.by, claims),
        )
        .await
    }
}

impl Entry {
    fn lose(&self, why: Gone) {
        self.term.send_modify(|t| {
            t.gone.get_or_insert(why);
        });
    }

    fn gone(&self) -> Option<Gone> {
        let t = *self.term.borrow();
        t.gone
            .or_else(|| (t.deadline <= Instant::now()).then_some(Gone::Expired))
    }
}

/// `f`, cut after `limit`. A broken connection can hold a statement far past
/// the server's own bound, and a lease does not wait for it. The statement's
/// connection is dropped with it.
async fn bounded<T>(
    limit: Duration,
    what: &str,
    f: impl std::future::Future<Output = Result<T, PoolError>>,
) -> Result<T, PoolError> {
    tokio::time::timeout(limit, f).await.unwrap_or_else(|_| {
        Err(PoolError::db(format!(
            "{what} had no answer within {} ms",
            limit.as_millis()
        )))
    })
}

/// One claim this process has. Dropping it stops its renewal, so a task that
/// ends without settling, by a panic included, leaves the row to run out.
pub struct Lease {
    leases: Arc<Leases>,
    entry: Arc<Entry>,
}

impl Lease {
    pub fn claim(&self) -> &Claim {
        &self.entry.claim
    }

    /// Why the claim is no longer this process's, or `None` while it is.
    pub fn gone(&self) -> Option<Gone> {
        self.entry.gone()
    }

    /// Resolves when the claim is no longer this process's: a renewal said
    /// so, its own deadline passed, or the process is shutting down.
    pub async fn lost(&self) -> Gone {
        let mut term = self.entry.term.subscribe();
        loop {
            if let Some(why) = self.entry.gone() {
                return why;
            }
            let deadline = term.borrow_and_update().deadline;
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {}
                // The sender is in `self.entry`, so this never errs.
                _ = term.changed() => {}
            }
        }
    }

    /// Settle the claim, one try. The claim is not renewed again.
    pub async fn settle(&self, pool: &Pool, how: &Settle) -> Result<Settled, PoolError> {
        self.entry.settling.store(true, Ordering::SeqCst);
        let (q, by, claim) = (&self.leases.queue, &self.leases.by, &self.entry.claim);
        bounded(self.leases.renew_every(), "the settle", async {
            match how {
                Settle::Finish => finish(pool, q, by, claim).await,
                Settle::Retry { wait_secs } => retry(pool, q, by, claim, *wait_secs).await,
                Settle::Take { insert } => take(pool, q, by, claim, insert).await,
            }
        })
        .await
    }

    /// [`Lease::settle`], tried again until it lands or the lease ends. The
    /// last error when it never landed: the row comes due and is claimed
    /// again.
    pub async fn settle_until_gone(&self, pool: &Pool, how: &Settle) -> Result<Settled, PoolError> {
        let mut wait = Duration::from_millis(100);
        loop {
            match self.settle(pool, how).await {
                Ok(s) => return Ok(s),
                Err(e) if self.gone().is_some() => return Err(e),
                Err(_) => {}
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(Duration::from_secs(1));
        }
    }

    /// Give back a claim whose work never started, as
    /// [`Leases::release_all`] does.
    pub async fn release(self, pool: &Pool) -> Result<(), PoolError> {
        self.leases
            .release(pool, std::slice::from_ref(self.claim()))
            .await
            .map(|_| ())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut entries = self.leases.entries();
        // A later claim of the same row by this process has its own entry.
        if entries
            .get(&self.entry.claim.key)
            .is_some_and(|e| Arc::ptr_eq(e, &self.entry))
        {
            entries.remove(&self.entry.claim.key);
        }
    }
}
