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
//! # What counts as an attempt
//!
//! A claim does not. It raises `attempts` for the fence and `spared` with it,
//! so `attempts - spared`, the count that ends in a dead letter, stays where
//! it was. [`Mark::begin`] takes the spared one back, in the database, before
//! the work executes. A claim that ends any other way than by work that began
//! (its process stopped, its task was dropped, it was refused as busy) has
//! spent nothing, and nobody has to give anything back. `spared` is always
//! written as a value worked out from the claim, never as one more or one
//! less, so a statement sent twice changes nothing the second time.
//!
//! `lost` counts, the same way, the times work began and nothing settled it:
//! its process stopped, or lost the claim. [`Mark::begin`] adds the one and
//! any settle takes it back. Work that began beside work that stops its
//! process loses an attempt with it and cannot be told from it, so a caller
//! runs what was lost more than once apart from the others.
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

use tokio::sync::{oneshot, watch};
use tokio::time::Instant;

use crate::clock::DB_NOW;
use crate::{sql_lit, Pool, PoolError, TextRow};

/// What `claimed_by` says on a row [`adopt`] gave an end to. No process is
/// named this, so nobody renews or settles the row under it.
pub const ADOPTED: &str = "adopted";

/// Keys one statement names. More go in several.
const KEYS: usize = 1000;

/// One column of a queue table's key, with the Postgres type its text form
/// is cast to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyColumn {
    pub name: &'static str,
    pub ty: &'static str,
}

/// A queue table, described. Its names are the platform's own constants.
///
/// The table has the integers `attempts`, `spared`, `lost` and `rounds` and a
/// text `claimed_by` beside what is named here.
#[derive(Debug, Clone, Copy)]
pub struct Queue {
    pub table: &'static str,
    pub key: &'static [KeyColumn],
    /// When the row is next due, in whole seconds. While claimed, the end of
    /// the lease.
    pub due: &'static str,
    /// The key column that names the tenant, for a claim that leaves some
    /// tenants' rows alone.
    pub tenant: &'static str,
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
    /// Claims of this row so far, this one included. The fence.
    pub attempts: i32,
    /// How many of those do not count toward giving up on the row. This one
    /// is among them until its work begins.
    pub spared: i32,
    /// How often work on this row began before this claim and was never
    /// settled.
    pub lost: i32,
    /// How often work on this row ended in [`Settle::Round`].
    pub rounds: i32,
}

impl Claim {
    /// The attempts made before this claim that count toward giving up.
    pub fn counted(&self) -> i32 {
        self.attempts.saturating_sub(self.spared)
    }

    /// Which attempt the work under this claim is, from 1.
    pub fn attempt(&self) -> i32 {
        self.counted() + 1
    }
}

/// How a claim ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settle {
    /// The work is done: the row goes.
    Finish,
    /// Due again this many seconds from now. The attempt counts, whether or
    /// not the work marked its beginning.
    Retry { wait_secs: u64 },
    /// Due again this many seconds from now, and the attempt does not count.
    Spare { wait_secs: u64 },
    /// As `Spare`, and it is one more round in which the work did all it could
    /// and did not finish ([`Claim::rounds`]).
    Round { wait_secs: u64 },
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

    /// `(VALUES ...) AS k(...)` over the claims, and the join to it. `k` has
    /// each claim's own `spared` and `lost` too.
    fn listed(&self, claims: &[Claim]) -> (String, String) {
        let rows: Vec<String> = claims
            .iter()
            .map(|c| {
                format!(
                    "({}, {}, {}, {})",
                    self.key_values(c).join(", "),
                    c.attempts,
                    c.spared,
                    c.lost
                )
            })
            .collect();
        let names: Vec<String> = self.key.iter().map(|k| col(k.name)).collect();
        let on: Vec<String> = names.iter().map(|n| format!("r.{n} = k.{n}")).collect();
        (
            format!(
                "(VALUES {}) AS k({}, \"attempts\", \"spared\", \"lost\")",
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

    /// The statement that claims up to `n` due rows, leaving the rows of the
    /// tenants in `skip`.
    ///
    /// The rows are chosen in a `MATERIALIZED` CTE, which runs once, so at
    /// most `n` are claimed whatever the plan (reported fix
    /// `outbox-claimed-not-sent`). The clock is read once too, in `"t"`.
    pub fn claim_sql(&self, by: &BootId, lease_secs: u64, n: i64, skip: &[String]) -> String {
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
        let skip = if skip.is_empty() {
            String::new()
        } else {
            let names: Vec<String> = skip.iter().map(|s| sql_lit(s)).collect();
            format!(" AND \"{}\" NOT IN ({})", self.tenant, names.join(", "))
        };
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
               WHERE {due} <= (SELECT \"now\" FROM \"t\"){only}{skip} \
               ORDER BY {order} LIMIT {n} FOR UPDATE SKIP LOCKED) \
             UPDATE \"{table}\" AS r SET \"attempts\" = r.\"attempts\" + 1, \
               \"spared\" = r.\"spared\" + 1, \"claimed_by\" = {by}{mark}, \
               {due} = (SELECT \"now\" FROM \"t\") + {lease_secs} + 1 \
             FROM \"next\" WHERE {on} \
             RETURNING {answer}, r.\"attempts\", r.\"spared\", r.\"lost\", r.\"rounds\"{payload}",
            keys = self.key_list(""),
            table = self.table,
            order = order.join(", "),
            by = sql_lit(by.as_str()),
            on = on.join(" AND "),
            answer = self.key_list("r."),
        )
    }
}

/// Claim up to `n` due rows for `lease_secs`, none of a tenant in `skip`.
/// Answers each claim with its payload columns. No attempt is counted.
pub async fn claim(
    pool: &Pool,
    q: &Queue,
    by: &BootId,
    lease_secs: u64,
    n: i64,
    skip: &[String],
) -> Result<Vec<(Claim, TextRow)>, PoolError> {
    let rows = pool.rows(&q.claim_sql(by, lease_secs, n, skip)).await?;
    let k = q.key.len();
    let count = |r: &TextRow, i: usize| r.get(i)?.as_deref()?.parse::<i32>().ok();
    Ok(rows
        .into_iter()
        .filter_map(|r| {
            let claim = Claim {
                key: q.key_of(&r)?,
                attempts: count(&r, k)?,
                spared: count(&r, k + 1)?,
                lost: count(&r, k + 2)?,
                rounds: count(&r, k + 3)?,
            };
            Some((claim, r[k + 4..].to_vec()))
        })
        .collect())
}

/// The work under these claims is about to execute: count the attempt of each
/// one that is still `by`'s, and answer their keys. The work of a claim not
/// answered must not run. Sent twice, it counts once.
pub async fn begin(
    pool: &Pool,
    q: &Queue,
    by: &BootId,
    claims: &[Claim],
) -> Result<HashSet<Vec<String>>, PoolError> {
    let mut begun = HashSet::new();
    for piece in claims.chunks(KEYS) {
        let (values, on) = q.listed(piece);
        let rows = pool
            .rows(&format!(
                "UPDATE \"{}\" AS r SET \"spared\" = k.\"spared\" - 1, \
                   \"lost\" = k.\"lost\" + 1 \
                 FROM {values} WHERE {on} AND r.\"claimed_by\" = {} RETURNING {}",
                q.table,
                sql_lit(by.as_str()),
                q.key_list("r."),
            ))
            .await?;
        begun.extend(rows.iter().filter_map(|r| q.key_of(r)));
    }
    Ok(begun)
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
    for piece in claims.chunks(KEYS) {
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

/// Give the row back, due `wait_secs` from now. The attempt counts.
pub async fn retry(
    pool: &Pool,
    q: &Queue,
    by: &BootId,
    claim: &Claim,
    wait_secs: u64,
) -> Result<Settled, PoolError> {
    put_back(
        pool,
        q,
        by,
        claim,
        (claim.spared - 1, claim.rounds),
        wait_secs,
    )
    .await
}

/// Give the row back, due `wait_secs` from now. The attempt does not count.
pub async fn spare(
    pool: &Pool,
    q: &Queue,
    by: &BootId,
    claim: &Claim,
    wait_secs: u64,
) -> Result<Settled, PoolError> {
    put_back(pool, q, by, claim, (claim.spared, claim.rounds), wait_secs).await
}

/// [`spare`], and count a round ([`Settle::Round`]).
pub async fn round(
    pool: &Pool,
    q: &Queue,
    by: &BootId,
    claim: &Claim,
    wait_secs: u64,
) -> Result<Settled, PoolError> {
    let counts = (claim.spared, claim.rounds.saturating_add(1));
    put_back(pool, q, by, claim, counts, wait_secs).await
}

async fn put_back(
    pool: &Pool,
    q: &Queue,
    by: &BootId,
    claim: &Claim,
    (spared, rounds): (i32, i32),
    wait_secs: u64,
) -> Result<Settled, PoolError> {
    let rows = pool
        .rows(&format!(
            "UPDATE \"{}\" SET {}, \"spared\" = {spared}, \"lost\" = {}, \
               \"rounds\" = {rounds}, \"{}\" = {DB_NOW} + {wait_secs} \
             WHERE {} RETURNING 1",
            q.table,
            q.unclaimed(),
            claim.lost,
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
/// attempt, begun or not. For a replica that is shutting down. Answers how many were
/// still `by`'s.
pub async fn release(
    pool: &Pool,
    q: &Queue,
    by: &BootId,
    claims: &[Claim],
) -> Result<usize, PoolError> {
    let mut released = 0;
    for piece in claims.chunks(KEYS) {
        let (values, on) = q.listed(piece);
        released += pool
            .rows(&format!(
                "UPDATE \"{}\" AS r SET {}, \"spared\" = k.\"spared\", \
                   \"lost\" = k.\"lost\", \"{}\" = {DB_NOW} \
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
    /// When the claim was sent.
    since: Instant,
    /// The work was marked as begun.
    begun: AtomicBool,
    /// The work waits behind other work of its tenant ([`Mark::in_line`]).
    lined: AtomicBool,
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
    /// Beginnings waiting to be written ([`Mark::begin`]).
    beginning: Mutex<Vec<Beginning>>,
    /// Held by a statement that names many rows. 2 of them over the same
    /// rows, in different orders, would deadlock.
    many: Arc<tokio::sync::Mutex<()>>,
}

/// One claim whose work is about to execute, and who waits to hear.
type Beginning = (Claim, oneshot::Sender<Result<Settled, PoolError>>);

impl Leases {
    /// `lease` is held to whole seconds, at least 1.
    pub fn new(queue: Queue, by: BootId, lease: Duration) -> Arc<Leases> {
        Arc::new(Leases {
            queue,
            by,
            lease: Duration::from_secs(lease.as_secs().max(1)),
            entries: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            beginning: Mutex::new(Vec::new()),
            many: Arc::default(),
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

    /// The claims that are younger than `young` and not being worked on: the
    /// work has not begun, or it ended and its settle has not landed. Another
    /// replica with room could have had them. An older one is held up by
    /// something of its own, and must not stop this process from claiming for
    /// everyone else. One that stands in its tenant's line is not here: see
    /// [`Leases::lines`].
    pub fn waiting(&self, young: Duration) -> usize {
        self.entries()
            .values()
            .filter(|e| {
                let working = e.begun.load(Ordering::SeqCst) && !e.settling.load(Ordering::SeqCst);
                !working && !e.lined.load(Ordering::SeqCst) && e.since.elapsed() < young
            })
            .count()
    }

    /// How many claims of each tenant wait behind that tenant's other work.
    /// More of its rows would only make the line longer.
    pub fn lines(&self) -> HashMap<String, usize> {
        let at = self
            .queue
            .key
            .iter()
            .position(|k| k.name == self.queue.tenant);
        let mut lines = HashMap::new();
        for e in self.entries().values() {
            if let Some(tenant) = at.and_then(|at| e.claim.key.get(at)) {
                if e.lined.load(Ordering::SeqCst) {
                    *lines.entry(tenant.clone()).or_default() += 1;
                }
            }
        }
        lines
    }

    /// Claim up to `n` due rows, none of a tenant in `skip`. Each comes with
    /// the [`Lease`] that keeps it.
    /// Nothing once [`Leases::release_all`] ran.
    pub async fn claim(
        self: &Arc<Self>,
        pool: &Pool,
        n: i64,
        skip: &[String],
    ) -> Result<Vec<(Lease, TextRow)>, PoolError> {
        if self.closed.load(Ordering::SeqCst) {
            return Ok(Vec::new());
        }
        // Before the statement is sent, so this deadline is never later
        // than the row's.
        let since = Instant::now();
        let deadline = since + self.lease;
        let rows = claim(pool, &self.queue, &self.by, self.lease.as_secs(), n, skip).await?;
        let mut entries = self.entries();
        Ok(rows
            .into_iter()
            .map(|(claim, payload)| {
                let entry = Arc::new(Entry {
                    term: watch::Sender::new(Term {
                        deadline,
                        gone: None,
                    }),
                    since,
                    begun: AtomicBool::new(false),
                    lined: AtomicBool::new(false),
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

    /// [`Leases::release_all`] ran.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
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
        let kept = bounded(self.lease / 6, "the renewal", async {
            let _many = self.many.lock().await;
            renew(pool, &self.queue, &self.by, self.lease.as_secs(), &claims).await
        })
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
        bounded(self.renew_every(), "the release", async {
            let _many = self.many.lock().await;
            release(pool, &self.queue, &self.by, claims).await
        })
        .await
    }

    /// Give back claims whose work never started, due at once elsewhere.
    pub async fn give_back(&self, pool: &Pool, unused: Vec<Lease>) -> Result<usize, PoolError> {
        let claims: Vec<Claim> = unused.iter().map(|l| l.claim().clone()).collect();
        self.release(pool, &claims).await
    }

    /// Write every beginning that waits, in 1 statement. Whoever waited
    /// while the statement before was in flight goes together, so the cost
    /// is 1 statement a round trip however many begin.
    async fn write_beginnings(self: Arc<Self>, pool: Pool) {
        let _many = self.many.clone().lock_owned().await;
        let mut sent: Vec<Beginning> = {
            let mut all = self.beginning.lock().unwrap_or_else(|p| p.into_inner());
            let n = all.len().min(KEYS);
            all.drain(..n).collect()
        };
        // Nobody waits for one whose work was dropped meanwhile.
        sent.retain(|(_, tell)| !tell.is_closed());
        if sent.is_empty() {
            return;
        }
        let claims: Vec<Claim> = sent.iter().map(|(c, _)| c.clone()).collect();
        // Shorter than a renewal's bound: one of these that hangs must leave
        // the renewal waiting behind it time to land.
        let begun = bounded(
            self.lease / 12,
            "marking runs as begun",
            begin(&pool, &self.queue, &self.by, &claims),
        )
        .await;
        for (claim, tell) in sent {
            let _ = tell.send(match &begun {
                Ok(keys) if keys.contains(&claim.key) => Ok(Settled::Done),
                Ok(_) => Ok(Settled::Lost),
                Err(e) => Err(e.clone()),
            });
        }
    }
}

/// Marks that the work under one claim begins. Outlives the [`Lease`]
/// without keeping it: work that was dropped and is still ending cannot keep
/// its claim renewed.
#[derive(Clone)]
pub struct Mark {
    leases: Arc<Leases>,
    entry: Arc<Entry>,
}

impl Mark {
    /// Count the attempt, and answer once the database has it. The work may
    /// execute only after `Settled::Done`. A claim that was lost says so
    /// here and to [`Lease::lost`]. Once it is done, later calls do nothing.
    pub async fn begin(&self, pool: &Pool) -> Result<Settled, PoolError> {
        if self.begun() {
            return Ok(Settled::Done);
        }
        let (tell, told) = oneshot::channel();
        self.leases
            .beginning
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((self.entry.claim.clone(), tell));
        // A task of its own, so that work dropped here does not cut the
        // statement others wait on.
        tokio::spawn(self.leases.clone().write_beginnings(pool.clone()));
        let marked = told
            .await
            .unwrap_or_else(|_| Err(PoolError::db("marking the run as begun was cut")))?;
        match marked {
            Settled::Done => self.entry.begun.store(true, Ordering::SeqCst),
            Settled::Lost => self.entry.lose(Gone::Claimed),
        }
        Ok(marked)
    }

    /// The work waits (or no longer waits) behind other work of its tenant,
    /// with nothing but its claim in hand.
    pub fn in_line(&self, waits: bool) {
        self.entry.lined.store(waits, Ordering::SeqCst);
    }

    pub fn begun(&self) -> bool {
        self.entry.begun.load(Ordering::SeqCst)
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

    /// What marks the work under this claim as begun.
    pub fn mark(&self) -> Mark {
        Mark {
            leases: self.leases.clone(),
            entry: self.entry.clone(),
        }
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
                Settle::Spare { wait_secs } => spare(pool, q, by, claim, *wait_secs).await,
                Settle::Round { wait_secs } => round(pool, q, by, claim, *wait_secs).await,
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
