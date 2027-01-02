//! The trigger layer, §7 — the half that is a mechanism rather than a
//! spelling.
//!
//! 5d built the job queue, `$schedules`, LISTEN/NOTIFY and clock leadership,
//! and left them **substrate**: only `enqueue` had a production caller (cache
//! invalidation), nothing drained the queue, nothing wrote `$schedules`, and
//! no `routine:` principal ran anything. This is what sits on top: event
//! derivation from the command log, listener matching, the `$trigger`
//! context, at-least-once delivery with a dead-letter path, `debounce` /
//! `coalesce`, and the clock.
//!
//! The declaration form is **not** here and is not owed — see
//! `ordo_syntax::trigger` for the reading of §7 against §8's `[lean]` pin
//! that this module is built on. A listener is registered through
//! [`Listener`], which is a value, not a keyword.
//!
//! # The event bus is the command log, and that is not an accident
//!
//! §7: "The command log serves as the event bus today: ordered, attributed,
//! per-space — an implementation choice, not a permanent promise." Every
//! fact a listener may pattern on is already in the envelope of an appended
//! group, and none of them is a value:
//!
//! | §7 pattern position | command-log field |
//! |---|---|
//! | space | `$commandlog.space` |
//! | entity | `Command.entity` |
//! | kind | `Command.kind` narrowed by `CommandGroup.actor` |
//! | actor | `CommandGroup.actor` |
//!
//! So the derivation below reads nothing but the skeleton, which is what
//! makes the trigger layer blind by construction rather than by discipline.
//!
//! # At-least-once IS the floor rule
//!
//! §7 states the delivery guarantee and the pruning floor as one fact seen
//! from two sides: "the archive floor never passes the slowest registered
//! consumer, and a listener cursor is never evicted from that calculation …
//! At-least-once is not a separate promise from the floor rule — it *is* the
//! floor rule, seen from the routine's side."
//!
//! There is therefore no delivery bookkeeping here beyond a cursor.
//! [`prune::ConsumerKind::Listener`] already exists and is already
//! non-evictable; a listener registers one, reads forward from it, and
//! advances it only after its runs are durably enqueued. A listener that
//! stops making progress dead-letters (an operator alert, which loses
//! nothing); a listener that should stop pinning the floor is deregistered,
//! explicitly and attributably — `prune::deregister_consumer`, which is
//! already the only way a non-evictable kind leaves the calculation.

use std::collections::BTreeSet;
use std::sync::Arc;

use ordo_commandlog::{
    read_group, Actor, CommandGroup, CommandKind, CorrelationId, SpaceId, REVERT_PREFIX,
};
use ordo_env::{Number, Unit};
use ordo_syntax::trigger::{EventKind, KindPos, ListenerPattern, Modifiers, Schedule};
use sha2::{Digest, Sha256};

use ordo_write::write::WriteDb;

use ordo_pool::clock::DB_NOW;
use ordo_pool::lease::{Claim, KeyColumn, Lease, Leases, Queue, Settle};

use crate::skips::{missed_key, record_missed, unqueued_key, SKIP_LATE, SKIP_MISSED};
use crate::{prune, sql_lit, Pool, PoolError, SecurityLogTx, TxConn};

pub use ordo_pool::platform_ddl::TRIGGERS_DDL;

// ── event derivation ─────────────────────────────────────────────────────

/// One row's worth of history, classified.
///
/// A single command raises **several** kinds at once, because §7's
/// vocabulary is not a partition: `written` is the union of three, and
/// `ingested`/`fed` are narrowings of `created`/`written` by actor kind
/// rather than events of their own. A listener on `written` therefore sees
/// feed copies too, "which is what makes feeds locally reactive".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub space: SpaceId,
    pub entity: String,
    pub row_id: String,
    pub kinds: BTreeSet<EventKind>,
    /// The command-group id — `$trigger`'s "command-group id".
    pub group: String,
    /// The per-command id — `$trigger`'s "batched event ids".
    pub event_id: String,
    pub at: u64,
}

/// The prefix that makes a `source:` principal a **feed** rather than an
/// ordinary mail slot — §7's `source:feed-*`.
const FEED_PREFIX: &str = "feed-";

/// Which of §7's seven kinds this command raises.
///
/// The whole table, and nothing outside it:
///
/// - `created` / `converged` / `deleted` follow `CommandKind` exactly. The
///   write language's whole verb family already compiles down to those
///   three, so there is no fourth case to miss and a `subtree` cascade's
///   per-row deletes are `deleted` for free — they are per-row commands.
/// - `written` is on every command, always. It is the union, and §7 calls it
///   "the common case, one word".
/// - `ingested` is a **create** attributed to a `source:` principal.
/// - `fed` is any **write** attributed to `source:feed-*`. Note the two
///   asymmetries, both of them §7's: `ingested` is creates only while `fed`
///   is any write, and `fed` implies `ingested` on a create because
///   `source:feed-x` is a `source:` principal.
/// - `reverted` is decided by the **group**, not the command: a revert's
///   correlation is `rev-<original>` and nothing else produces that shape,
///   so "a group revert touching the entity" is answerable from the envelope
///   without a flag column anyone could forget to set.
pub fn classify(kind: CommandKind, actor: &Actor, correlation: &str) -> BTreeSet<EventKind> {
    let mut out = BTreeSet::new();
    out.insert(match kind {
        CommandKind::Create => EventKind::Created,
        CommandKind::Converge => EventKind::Converged,
        CommandKind::Delete => EventKind::Deleted,
    });
    out.insert(EventKind::Written);
    if let Actor::Source(name) = actor {
        if kind == CommandKind::Create {
            out.insert(EventKind::Ingested);
        }
        if name.starts_with(FEED_PREFIX) {
            out.insert(EventKind::Fed);
        }
    }
    if correlation.starts_with(REVERT_PREFIX) {
        out.insert(EventKind::Reverted);
    }
    out
}

/// Every event an appended group raises, in the group's own command order.
///
/// None for a checkpoint that a key-change entry names: that is the log's own
/// record about its signing key, and a routine on `*.*.written` must not run
/// for it.
pub fn events_of(group: &CommandGroup) -> Vec<Event> {
    group
        .commands
        .iter()
        .filter(|c| c.entity != crate::undo::CHECKPOINTS)
        .map(|c| Event {
            space: c.space.clone(),
            entity: c.entity.clone(),
            row_id: c.row_id.clone(),
            kinds: classify(c.kind, &group.actor, &group.correlation.0),
            group: group.correlation.0.clone(),
            event_id: c.id.0.clone(),
            at: c.at.0,
        })
        .collect()
}

// ── listeners ────────────────────────────────────────────────────────────

/// A registered listener: a pattern, the routine it wakes, and the
/// modifiers.
///
/// `routine` and `version` are two fields rather than one string because
/// §7's run identity is "batch id × **routine version**" — a version bump is
/// a different run of the same batch, on purpose, and joining them here
/// would make that a string-splitting problem later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listener {
    /// The domain the pattern's first position is matched against. Entity
    /// names are unqualified in a compiled program; the domain comes from
    /// the program header.
    pub domain: String,
    pub pattern: ListenerPattern,
    pub routine: String,
    pub version: String,
    pub modifiers: Modifiers,
}

impl Listener {
    /// The name this listener registers its log cursor and its batches
    /// under. Stable across versions **on purpose**: a routine's version
    /// changes what a run does, not where in history it has got to, and
    /// resetting a cursor on deploy would replay the whole chain.
    pub fn key(&self) -> String {
        format!("{}:{}", self.routine, self.pattern.render())
    }

    /// Does this event wake this listener?
    ///
    /// All three positions, and the kind position matches if the pattern's
    /// kind is **among** the event's kinds — not equal to one of them.
    /// `ingested` and `fed` are narrowings, so an ingest raises `created`,
    /// `written` and `ingested` together and a listener on any of the three
    /// is woken by it.
    pub fn matches(&self, event: &Event) -> bool {
        self.pattern.domain.matches(&self.domain)
            && self.pattern.entity.matches(&event.entity)
            && match self.pattern.kind {
                KindPos::Any => true,
                KindPos::Kind(k) => event.kinds.contains(&k),
            }
    }
}

// ── `$trigger` ───────────────────────────────────────────────────────────

/// §7's **blind but addressable** run context.
///
/// "the run receives an opaque `$trigger` context — command-group id,
/// **affected row ids**, batched event ids, timestamp. All plaintext-skeleton
/// data (no field values), so trigger blindness is intact — but rules can
/// scope to what changed (`events(id in $trigger.ids and …)`) instead of
/// rescanning history."
///
/// There is deliberately no field-value accessor and no place to add one. A
/// routine that must see a value reads it in its first line, under a grant,
/// with its key release logged — that is §7's own answer, and it is why this
/// struct is as thin as it is.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TriggerContext {
    /// The command-group id, when one wake-up came from one group. `None`
    /// for a debounced batch spanning several groups, and for every clock
    /// firing.
    pub group: Option<String>,
    /// The entity the events landed on. `None` for a clock firing.
    pub entity: Option<String>,
    /// Affected row ids. **Empty for a clock-fired run** — §7: "Clock-fired
    /// runs get an empty id set." Empty is not "unbounded": under R-G20 a
    /// clock run is bounded by guards passing, and a *listener* run with an
    /// empty id set can reach nothing at all, which is the correct answer
    /// for a listener that matched no rows.
    pub ids: Vec<String>,
    /// Batched event ids — the per-command ids the batch accumulated.
    pub events: Vec<String>,
    pub at: u64,
}

impl TriggerContext {
    /// The context a clock firing hands its run: no group, no entity, no
    /// ids. Spelled as a constructor so that "clock runs get an empty id
    /// set" is a thing the code says rather than a thing it happens to do.
    pub fn clock(at: u64) -> TriggerContext {
        TriggerContext {
            at,
            ..TriggerContext::default()
        }
    }
}

// ── batching: debounce and coalesce ──────────────────────────────────────

/// An accumulating batch, before it becomes a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    pub space: SpaceId,
    pub listener: String,
    pub batch: String,
    pub first_at: u64,
    pub last_at: u64,
    pub ids: Vec<String>,
    pub events: Vec<String>,
}

/// Fold an event into the space's open batch for this listener.
///
/// Called **inside the write transaction that produced the event**, for the
/// property `jobs.rs` opens with: an aborted write accumulates nothing
/// because the upsert rolls back with everything else, and a committed one
/// publishes work and effect in the same instant. There is no outbox and no
/// delivery bookkeeping because there is no window for one to cover.
///
/// **The batch id is unique**: `b-<listener>-<opened at>-<uuid>`, drawn as
/// the batch opens and kept while it is open. The time alone is not enough.
/// 2 batches opened in the same second had one id and so one run key, and
/// [`fire_due`] dropped the second while the first run was queued. It is not
/// derived from the first event either: a replayed window can open with the
/// same event and carry newer ones. A transaction that is retried rolled its
/// batch back, so nothing needs the id to come out the same.
pub async fn accumulate(
    tx: &TxConn,
    listener: &Listener,
    event: &Event,
    now: u64,
) -> Result<(), PoolError> {
    let key = listener.key();
    let batch = format!("b-{key}-{now}-");
    tx.rows(&format!(
        "INSERT INTO \"$triggerbatches\" \
           (\"space\", \"listener\", \"batch\", \"first_at\", \"last_at\", \"ids\", \"events\") \
         VALUES ({space}, {lk}, {b} || gen_random_uuid(), {now}, {now}, {ids}, {evs}) \
         ON CONFLICT (\"space\", \"listener\") DO UPDATE SET \
           \"last_at\" = {now}, \
           \"ids\" = CASE WHEN position({id_probe} in \"$triggerbatches\".\"ids\") > 0 \
                          THEN \"$triggerbatches\".\"ids\" \
                          ELSE \"$triggerbatches\".\"ids\" || {id_app} END, \
           \"events\" = \"$triggerbatches\".\"events\" || {ev_app}",
        space = sql_lit(&event.space.0),
        lk = sql_lit(&key),
        b = sql_lit(&batch),
        ids = sql_lit(&pack(std::slice::from_ref(&event.row_id))),
        evs = sql_lit(&pack(std::slice::from_ref(&event.event_id))),
        // Row ids are a SET: a burst that touches one row ten times is one
        // row in `$trigger.ids`, because `$trigger.ids` is what the run
        // scopes to and a duplicate there is a repeated scan, not a second
        // row. Event ids are a LIST, because "batched event ids" is the
        // audit answer to "what was in this batch" and deduplicating it
        // would lose the count.
        id_probe = sql_lit(&pack(std::slice::from_ref(&event.row_id))),
        id_app = sql_lit(&pack(std::slice::from_ref(&event.row_id))),
        ev_app = sql_lit(&pack(std::slice::from_ref(&event.event_id))),
    ))
    .await
    .map(|_| ())
}

/// The separator for the packed id lists. `\u{1f}` (unit separator) for the
/// same reason the conformance harness uses it: it cannot occur in an
/// identifier, so containment testing a packed list is exact rather than a
/// prefix accident.
const SEP: char = '\u{1f}';

fn pack(items: &[String]) -> String {
    let mut out = String::new();
    for i in items {
        out.push(SEP);
        out.push_str(i);
    }
    out.push(SEP);
    out
}

fn unpack(s: &str) -> Vec<String> {
    s.split(SEP)
        .filter(|p| !p.is_empty())
        .map(String::from)
        .collect()
}

/// Is this batch due to fire?
///
/// §7: "`debounce` is trailing-edge — the run fires 5 minutes after the last
/// event in the burst, with a declared max-wait".
///
/// Both clauses, and the second is not optional. A trailing edge alone means
/// a steady stream arriving faster than the window defers the run **forever**
/// — a listener that compiles and never fires, which is the failure
/// `unknown_event_kind` exists to prevent, reached through the other door.
/// `Modifiers` sets window and max-wait together precisely so this function
/// cannot be written with only the first half.
pub fn batch_due(m: &Modifiers, b: &Batch, now: u64) -> bool {
    match (m.debounce, m.max_wait) {
        // No window: the first event is the burst.
        (None, _) => true,
        (Some(window), max) => {
            let quiet = now.saturating_sub(b.last_at) >= window;
            let waited = max.is_some_and(|w| now.saturating_sub(b.first_at) >= w);
            quiet || waited
        }
    }
}

/// Close every due batch and enqueue its run.
///
/// Returns the run keys enqueued. Three §7 rules meet here:
///
/// - **at-least-once**: the batch row is deleted and the run row inserted in
///   one transaction, so a crash between them is impossible; a crash before
///   leaves the batch open (and due again), a crash after leaves the run
///   queued.
/// - **redelivery is a no-op**: the run key is `batch × routine@version` and
///   the insert is `ON CONFLICT DO NOTHING` on it.
/// - **`coalesce` caps pending runs at one**: with `coalesce` set, a batch
///   whose listener already has an unfinished run **stays open** rather than
///   queueing a second. It keeps accumulating and fires when the in-flight
///   run has finished, which is what "at most one pending run" has to mean
///   for a trailing-edge window — dropping the batch instead would lose
///   events, and at-least-once is not negotiable against a modifier.
pub async fn fire_due(
    tx: &TxConn,
    listeners: &[Listener],
    now: u64,
) -> Result<Vec<String>, PoolError> {
    fire_due_holding(tx, listeners, now, &[]).await?.keys()
}

/// What firing did for the tenants it had work for. One tenant's failure
/// undoes its own rows and no other's.
#[derive(Debug, Default)]
pub struct Fired {
    /// The tenant and the key of each run enqueued.
    pub runs: Vec<(SpaceId, String)>,
    /// Each tenant whose run could not be enqueued, with why. Its batch is
    /// kept and tried again. Its tick of a schedule is not, once another
    /// tenant's was queued: the schedule is one row for them all, and the
    /// tick is written down as missed.
    pub failed: Vec<(SpaceId, PoolError)>,
    /// Each schedule found so late that runs of it were not started, with
    /// how many and why ([`crate::skips::SKIP_MISSED`],
    /// [`crate::skips::SKIP_LATE`]). They are in `$routineskips`.
    pub missed: Vec<(String, u64, &'static str)>,
}

impl Fired {
    /// The keys alone, for a caller that serves one tenant: its failure is
    /// the caller's.
    fn keys(self) -> Result<Vec<String>, PoolError> {
        match self.failed.into_iter().next() {
            Some((_, e)) => Err(e),
            None => Ok(self.runs.into_iter().map(|(_, k)| k).collect()),
        }
    }
}

/// [`fire_due`], with the batches of `held` spaces left where they are: a
/// due batch in a held space neither fires nor is dropped, and fires on the
/// first pass after the hold lifts. A paused tenant is held
/// (`plan-tenant-pause.md` §5): nothing new happens inside, and nothing
/// accumulated is lost.
pub async fn fire_due_holding(
    tx: &TxConn,
    listeners: &[Listener],
    now: u64,
    held: &[SpaceId],
) -> Result<Fired, PoolError> {
    let mut fired = Fired::default();
    for l in listeners {
        let key = l.key();
        let rows = tx
            .rows(&format!(
                "SELECT \"space\", \"batch\", \"first_at\", \"last_at\", \"ids\", \"events\" \
                 FROM \"$triggerbatches\" WHERE \"listener\" = {} ORDER BY \"space\" \
                 FOR UPDATE SKIP LOCKED",
                sql_lit(&key)
            ))
            .await?;
        for r in rows {
            let Some(b) = batch_of(&key, &r) else {
                continue;
            };
            if held.contains(&b.space) {
                continue;
            }
            if !batch_due(&l.modifiers, &b, now) {
                continue;
            }
            match tx.attempt(enqueue_batch(tx, l, &b)).await? {
                Ok(Some(run_key)) => fired.runs.push((b.space, run_key)),
                Ok(None) => {}
                Err(e) => fired.failed.push((b.space, e)),
            }
        }
    }
    Ok(fired)
}

/// Turn the batch `b` of `l` into a run. `None` when `l` coalesces and a run
/// of it is still queued: the batch stays.
async fn enqueue_batch(tx: &TxConn, l: &Listener, b: &Batch) -> Result<Option<String>, PoolError> {
    let key = l.key();
    if l.modifiers.coalesce && pending_run(tx, &b.space, &key).await? {
        return Ok(None);
    }
    let run_key = format!("{}:{}@{}", b.batch, l.routine, l.version);
    enqueue(tx, &b.space, &run_key, &key, &encode_payload(b)).await?;
    tx.rows(&format!(
        "DELETE FROM \"$triggerbatches\" WHERE \"space\" = {} AND \"listener\" = {}",
        sql_lit(&b.space.0),
        sql_lit(&key),
    ))
    .await?;
    Ok(Some(run_key))
}

/// Queue one run in `space`. A run already queued under `run_key` stands.
async fn enqueue(
    tx: &TxConn,
    space: &SpaceId,
    run_key: &str,
    listener: &str,
    payload: &str,
) -> Result<(), PoolError> {
    tx.rows(&format!(
        "INSERT INTO \"$triggerruns\" \
           (\"space\", \"run_key\", \"listener\", \"payload\", \"next_attempt\") \
         VALUES ({}, {}, {}, {}, {DB_NOW}) \
         ON CONFLICT (\"space\", \"run_key\") DO NOTHING",
        sql_lit(&space.0),
        sql_lit(run_key),
        sql_lit(listener),
        sql_lit(payload),
    ))
    .await
    .map(drop)
}

async fn pending_run(tx: &TxConn, space: &SpaceId, listener: &str) -> Result<bool, PoolError> {
    let rows = tx
        .rows(&format!(
            "SELECT 1 FROM \"$triggerruns\" WHERE \"space\" = {} AND \"listener\" = {} LIMIT 1",
            sql_lit(&space.0),
            sql_lit(listener),
        ))
        .await?;
    Ok(!rows.is_empty())
}

fn batch_of(listener: &str, r: &[Option<String>]) -> Option<Batch> {
    Some(Batch {
        space: SpaceId(r.first()?.clone()?),
        listener: listener.to_string(),
        batch: r.get(1)?.clone()?,
        first_at: r.get(2)?.clone()?.parse().ok()?,
        last_at: r.get(3)?.clone()?.parse().ok()?,
        ids: unpack(&r.get(4)?.clone()?),
        events: unpack(&r.get(5)?.clone()?),
    })
}

fn encode_payload(b: &Batch) -> String {
    format!(
        "{}{SEP}{}{SEP}{}",
        b.batch,
        b.ids.join(","),
        b.events.join(",")
    )
}

// ── runs: claim, settle, dead-letter ──────────────────────────────

/// One unit of routine work, claimed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub space: SpaceId,
    pub run_key: String,
    pub listener: String,
    /// Which attempt this is, from 1. Claims that never began, and ones that
    /// were spared, are not among them.
    pub attempts: i32,
    pub batch: String,
    pub ids: Vec<String>,
    pub events: Vec<String>,
}

/// **The correlation of the one command group a run may commit**: `run-`
/// and 32 hex digits, the start of the SHA-256 of the tenant's id, a newline
/// and the run key.
///
/// The chain holds a correlation once in a tenant, so a run executed twice
/// commits once. Every attempt has the same key and so the same correlation.
/// The tenant is in it because a clock run has one key in every tenant, and
/// a correlation names one group of the deployment.
///
/// A digest and not the key, because a key holds `:` and `@` and passes 64
/// bytes, and `ordo_secevent::correlation::adopt` replaces such an id: the
/// key release of a revert (`rev-run-...`) would no longer name the revert.
///
/// `None` for a key that may name more than 1 run ([`names_one_run`]). Such
/// a run is logged under a minted correlation, as every run once was: the
/// chain must not refuse the second run's own changes.
pub fn run_correlation(space: &SpaceId, run_key: &str) -> Option<CorrelationId> {
    if !names_one_run(run_key) {
        return None;
    }
    let digest = Sha256::digest(format!("{}\n{run_key}", space.0));
    Some(CorrelationId(format!(
        "run-{}",
        &ordo_crypto::hex(&digest)[..32]
    )))
}

/// Whether `run_key` can never be another run's too.
///
/// A clock run's cannot: a schedule fires at most once a second. A batch's
/// cannot when its id ends in the uuid [`accumulate`] draws. A replica of
/// the version before opens batches whose id ends in the second, and 2 of
/// those can share one key while a rollout goes on.
fn names_one_run(run_key: &str) -> bool {
    if run_key.starts_with("clock-") {
        return true;
    }
    let Some((batch, _routine)) = run_key.rsplit_once(':') else {
        return false;
    };
    let id = batch.as_bytes();
    let Some(at) = id.len().checked_sub(37) else {
        return false;
    };
    id[at] == b'-'
        && id[at + 1..].iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

impl Run {
    /// [`run_correlation`] of this run.
    pub fn correlation(&self) -> Option<CorrelationId> {
        run_correlation(&self.space, &self.run_key)
    }

    /// The `$trigger` this run hands its body.
    pub fn context(&self, at: u64) -> TriggerContext {
        TriggerContext {
            group: Some(self.batch.clone()),
            entity: None,
            ids: self.ids.clone(),
            events: self.events.clone(),
            at,
        }
    }
}

/// How many counted attempts a run gets before it dead-letters, when nothing
/// sets it. §7 says "failures retry with backoff, then dead-letter" and
/// gives no number.
pub const MAX_ATTEMPTS: i32 = 5;

/// The longest wait between attempts, in seconds, when nothing sets it.
pub const BACKOFF_MAX_SECS: u64 = 64;

/// Exponential, capped at `max` seconds. Attempt 1 waits 2 seconds, attempt
/// 4 waits 16.
pub fn backoff_secs(attempts: i32, max: u64) -> u64 {
    (1u64 << attempts.clamp(0, 62)).min(max)
}

/// How often a failed run is tried, and how long it waits in between
/// (`ORDO_TRIGGERS_MAX_ATTEMPTS`, `ORDO_TRIGGERS_BACKOFF_MAX_SECS`), and how
/// many rounds one gets that loses every try to other writes, or that
/// Postgres has no room for ([`MAX_ROUNDS_ENV`], 0 for no end).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retries {
    pub max_attempts: i32,
    pub backoff_max_secs: u64,
    pub max_rounds: i32,
}

/// How many rounds a run may lose before it is dead-lettered.
pub const MAX_ROUNDS_ENV: &str = "ORDO_TRIGGERS_MAX_ROUNDS";
/// 20 rounds are about a quarter of an hour of waits with the default
/// backoff, and the rounds themselves: longer than a burst of writes.
pub const MAX_ROUNDS: i32 = 20;

impl Default for Retries {
    fn default() -> Retries {
        Retries {
            max_attempts: MAX_ATTEMPTS,
            backoff_max_secs: BACKOFF_MAX_SECS,
            max_rounds: MAX_ROUNDS,
        }
    }
}

/// `$triggerruns` as a queue of leases. Replicas of the version before
/// claimed its rows with a flag.
pub const RUNS: Queue = Queue {
    table: "$triggerruns",
    key: &[
        KeyColumn {
            name: "space",
            ty: "text",
        },
        KeyColumn {
            name: "run_key",
            ty: "text",
        },
    ],
    due: "next_attempt",
    tenant: "space",
    then_by: &["run_key"],
    payload: &["listener", "payload"],
    old_claims: true,
};

/// Claim up to `n` runs that are due for an attempt, none of a tenant in
/// `skip`, each with the lease that keeps it (`ordo_pool::lease`). A replica that stops leaves its runs
/// to come due again when their leases end.
///
/// A run past its last attempt is claimed too. [`past_last_attempt`] says so,
/// and it is dead-lettered without being run.
pub async fn claim_runs(
    leases: &Arc<Leases>,
    pool: &Pool,
    n: i64,
    skip: &[String],
) -> Result<Vec<(Run, Lease)>, PoolError> {
    Ok(leases
        .claim(pool, n, skip)
        .await?
        .into_iter()
        .filter_map(|(lease, payload)| Some((run_of(lease.claim(), &payload)?, lease)))
        .collect())
}

fn run_of(claim: &Claim, r: &[Option<String>]) -> Option<Run> {
    let payload = r.get(1)?.clone()?;
    let mut parts = payload.split(SEP);
    let batch = parts.next()?.to_string();
    let ids = parts.next().unwrap_or_default();
    let events = parts.next().unwrap_or_default();
    let [space, run_key] = claim.key.as_slice() else {
        return None;
    };
    Some(Run {
        space: SpaceId(space.clone()),
        run_key: run_key.clone(),
        listener: r.first()?.clone()?,
        attempts: claim.attempt(),
        batch,
        ids: split_csv(ids),
        events: split_csv(events),
    })
}

fn split_csv(s: &str) -> Vec<String> {
    s.split(',')
        .filter(|p| !p.is_empty())
        .map(String::from)
        .collect()
}

/// Why this run gets no other attempt, when it does not: the reason its
/// dead letter carries. The last attempt began and was never settled, so a
/// run that stops its replica every time still ends in the dead letters
/// ([`dead_letter`]).
pub fn past_last_attempt(claim: &Claim, retries: &Retries) -> Option<String> {
    let (made, max) = (claim.counted(), retries.max_attempts);
    match made.cmp(&max) {
        std::cmp::Ordering::Less => None,
        std::cmp::Ordering::Equal => Some(format!(
            "the replica running attempt {made} stopped; no attempt is left"
        )),
        // The limit was lowered since.
        std::cmp::Ordering::Greater => Some(format!(
            "{made} attempts were made and the limit is {max}; no attempt is left"
        )),
    }
}

/// How a failed run settles: back off, or dead-letter.
///
/// §7: "failures retry with backoff, then **dead-letter as an operator
/// alert**". Dead-lettering is deliberately not a silent drop and not an
/// infinite retry: an infinite retry is a listener that pins the floor
/// forever while doing nothing, and a drop is at-least-once quietly becoming
/// zero-times. The dead letter keeps the payload, so the batch's ids survive
/// for whoever replays it.
///
/// A run that succeeded settles as [`Settle::Finish`]. Its row goes away,
/// which is what frees a `coalesce`d listener to queue its next batch.
pub fn settle_failed(claim: &Claim, reason: &str, retries: &Retries) -> Settle {
    let attempt = claim.attempt();
    if attempt < retries.max_attempts {
        return Settle::Retry {
            wait_secs: backoff_secs(attempt, retries.backoff_max_secs),
        };
    }
    dead_letter(attempt, reason)
}

/// How a run settles that lost every try of its write to other writes, or was
/// over its hold on the tenant: another round after a wait that is twice as
/// long each time, with no attempt counted, or the dead letters when
/// [`Retries::max_rounds`] are spent (owner, 2026-12-27). The count is on the
/// row, so every replica adds to the same one.
pub fn settle_round(claim: &Claim, why: &str, retries: &Retries) -> Settle {
    let Some(round) = last_round(claim, retries) else {
        return another_round(claim, retries);
    };
    let reason = format!(
        "it could not finish beside the other writes of its tenant in {round} round(s), the most \
         {MAX_ROUNDS_ENV} allows. It finishes if its writes take less time, or with more of {}, \
         {} or {MAX_ROUNDS_ENV}. The last round: {why}",
        crate::WRITE_ALONE_MAX_ENV,
        crate::WRITE_RETRIES_ENV,
    );
    dead_letter(claim.attempt(), &reason)
}

/// [`settle_round`] for a run Postgres had no room for (SQLSTATE 53200). The
/// server's load passes; a run whose own transaction is too large meets it on
/// every try, so it has the same number of rounds.
pub fn settle_out_of_memory(claim: &Claim, why: &str, retries: &Retries) -> Settle {
    let Some(round) = last_round(claim, retries) else {
        return another_round(claim, retries);
    };
    let reason = format!(
        "Postgres had no room for it (SQLSTATE 53200) in {round} round(s), the most \
         {MAX_ROUNDS_ENV} allows. It finishes if it reads and writes less in one transaction, or \
         with a higher Postgres max_pred_locks_per_transaction (or max_locks_per_transaction, \
         as the Postgres log says). The last round: {why}"
    );
    dead_letter(claim.attempt(), &reason)
}

/// The number of the round just lost, when it is the last one allowed.
fn last_round(claim: &Claim, retries: &Retries) -> Option<i32> {
    let round = claim.rounds.saturating_add(1);
    (retries.max_rounds != 0 && round >= retries.max_rounds).then_some(round)
}

fn another_round(claim: &Claim, retries: &Retries) -> Settle {
    Settle::Round {
        wait_secs: backoff_secs(claim.rounds, retries.backoff_max_secs),
    }
}

/// How many queued runs have lost a round, in every tenant whose runs are
/// queued in `pool`.
pub async fn runs_losing(pool: &Pool) -> Result<u64, PoolError> {
    let rows = pool
        .rows("SELECT count(*) FROM \"$triggerruns\" WHERE \"rounds\" > 0")
        .await?;
    let n = rows
        .first()
        .and_then(|r| r.first()?.as_deref()?.parse().ok());
    Ok(n.unwrap_or(0))
}

/// Move the run to the dead letters, saying how many attempts it had: these,
/// and those before it was last replayed.
pub fn dead_letter(attempts: i32, reason: &str) -> Settle {
    Settle::Take {
        insert: format!(
            "INSERT INTO \"$deadletters\" \
               (\"space\", \"run_key\", \"listener\", \"payload\", \"attempts\", \"claims\", \
                \"at\", \"reason\") \
             SELECT \"space\", \"run_key\", \"listener\", \"payload\", \
                    {attempts} + \"before_replay\", \"attempts\", {DB_NOW}, {} \
             FROM \"gone\" ON CONFLICT (\"space\", \"run_key\") DO NOTHING",
            sql_lit(reason)
        ),
    }
}

/// One dead-lettered run, as an operator sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadLetter {
    pub space: SpaceId,
    pub run_key: String,
    pub listener: String,
    pub attempts: i32,
    pub at: u64,
    pub reason: String,
}

/// What became of one run, by its key ([`run_standing`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunStanding {
    /// Its write is in the tenant's command log. `reverted` is the entry
    /// that took it back, when one did and no later one put it back.
    Committed {
        entry: crate::commandlog::EntryPlace,
        reverted: Option<crate::commandlog::EntryPlace>,
    },
    /// It is waiting, or a replica has it. `attempts` have begun, and it lost
    /// `rounds` to other writes ([`settle_round`]).
    Queued { attempts: i32, rounds: i32 },
    /// It gave up, and wrote nothing.
    DeadLettered(DeadLetter),
    /// Neither the log nor the queue holds it. It changed nothing, was
    /// skipped, never existed, or was written by a version whose entries
    /// carry no run key. Entries before index `log_from` were pruned, and
    /// its own may have been one of them when that is not 0.
    NotFound { log_from: u64 },
    /// Its key may be another run's too ([`run_correlation`] is `None`), so
    /// the log cannot be asked about this one.
    KeyMayBeShared,
}

/// **Did this run commit?** Read from the tenant's command log by the run's
/// correlation ([`run_correlation`]), 1 indexed read, and only when it is not
/// there from the queue and the dead letters.
///
/// The log is asked first because it is the proof: a run whose write
/// committed can still be queued, its settle lost. It is asked again after
/// the queue, because a run can commit and leave the queue between the 2
/// reads. `log_pool` is the tenant's database and `runs_pool` the one its
/// runs are queued in.
pub async fn run_standing(
    log_pool: &Pool,
    runs_pool: &Pool,
    space: &SpaceId,
    run_key: &str,
) -> Result<RunStanding, PoolError> {
    let store =
        crate::commandlog::PgStore::new(log_pool.clone(), tokio::runtime::Handle::current());
    let Some(correlation) = run_correlation(space, run_key) else {
        return Ok(RunStanding::KeyMayBeShared);
    };
    if let Some(done) = committed_as(&store, space, &correlation).await? {
        return Ok(done);
    }
    let waiting = queued_or_dead(runs_pool, space, run_key).await?;
    if let Some(done) = committed_as(&store, space, &correlation).await? {
        return Ok(done);
    }
    Ok(match waiting {
        Some(standing) => standing,
        None => RunStanding::NotFound {
            log_from: prune::verifiable_from(log_pool, space).await?,
        },
    })
}

/// [`RunStanding::Committed`] when the log holds `correlation`. A revert's
/// correlation is made from the one it reverts, and a revert of that is a
/// redo, so the last of them says whether the run's write stands.
async fn committed_as(
    store: &crate::commandlog::PgStore,
    space: &SpaceId,
    correlation: &CorrelationId,
) -> Result<Option<RunStanding>, PoolError> {
    let Some(entry) = store.try_place_of(space, correlation).await? else {
        return Ok(None);
    };
    let mut reverted = None;
    let mut next = ordo_commandlog::revert_correlation(correlation);
    while let Some(place) = store.try_place_of(space, &next).await? {
        reverted = match reverted {
            None => Some(place),
            Some(_) => None,
        };
        next = ordo_commandlog::revert_correlation(&next);
    }
    Ok(Some(RunStanding::Committed { entry, reverted }))
}

/// The run in the queue, else in the dead letters.
async fn queued_or_dead(
    runs_pool: &Pool,
    space: &SpaceId,
    run_key: &str,
) -> Result<Option<RunStanding>, PoolError> {
    let key = format!(
        "\"space\" = {} AND \"run_key\" = {}",
        sql_lit(&space.0),
        sql_lit(run_key)
    );
    let queued = runs_pool
        .rows(&format!(
            // As JSON, because a table an older version made has fewer columns.
            "SELECT \"attempts\" - coalesce((to_jsonb(r)->>'spared')::int, 0), \
             coalesce((to_jsonb(r)->>'rounds')::int, 0) \
             FROM \"$triggerruns\" AS r WHERE {key}"
        ))
        .await?;
    if let Some(row) = queued.first() {
        let count = |n: usize| row.get(n)?.as_deref()?.parse().ok();
        return Ok(Some(RunStanding::Queued {
            attempts: count(0).unwrap_or(0),
            rounds: count(1).unwrap_or(0),
        }));
    }
    let dead = dead_letters_where(runs_pool, space, &key).await?;
    Ok(dead.into_iter().next().map(RunStanding::DeadLettered))
}

/// The operator surface. §7 calls a dead letter "an operator alert", and an
/// alert nobody can enumerate is a log line.
pub async fn dead_letters(pool: &Pool, space: &SpaceId) -> Result<Vec<DeadLetter>, PoolError> {
    dead_letters_where(pool, space, &format!("\"space\" = {}", sql_lit(&space.0))).await
}

/// The dead letters of `space` that `condition` picks.
async fn dead_letters_where(
    pool: &Pool,
    space: &SpaceId,
    condition: &str,
) -> Result<Vec<DeadLetter>, PoolError> {
    let rows = pool
        .rows(&format!(
            "SELECT \"run_key\", \"listener\", \"attempts\", \"at\", \"reason\" \
             FROM \"$deadletters\" WHERE {condition} ORDER BY \"at\", \"run_key\""
        ))
        .await?;
    Ok(letters_of(space, &rows))
}

/// Rows of run key, listener, attempts, time and reason.
fn letters_of(space: &SpaceId, rows: &[Vec<Option<String>>]) -> Vec<DeadLetter> {
    rows.iter()
        .filter_map(|r| {
            Some(DeadLetter {
                space: space.clone(),
                run_key: r.first()?.clone()?,
                listener: r.get(1)?.clone()?,
                attempts: r.get(2)?.clone()?.parse().ok()?,
                at: r.get(3)?.clone()?.parse().ok()?,
                reason: r.get(4)?.clone()?,
            })
        })
        .collect()
}

/// Which dead letters of a tenant a replay takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Letters<'a> {
    /// The one of this run.
    Run(&'a str),
    /// Every one under this listener key, the oldest first.
    Listener(&'a str),
}

impl Letters<'_> {
    fn condition(&self, space: &SpaceId) -> String {
        let (column, value) = match self {
            Letters::Run(key) => ("run_key", key),
            Letters::Listener(key) => ("listener", key),
        };
        format!(
            "\"space\" = {} AND \"{column}\" = {}",
            sql_lit(&space.0),
            sql_lit(value)
        )
    }
}

/// The dead letter of one run, if it has one.
pub async fn dead_letter_of(
    pool: &Pool,
    space: &SpaceId,
    run_key: &str,
) -> Result<Option<DeadLetter>, PoolError> {
    let which = Letters::Run(run_key).condition(space);
    Ok(dead_letters_where(pool, space, &which)
        .await?
        .into_iter()
        .next())
}

/// What [`replay_dead_letters`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replayed {
    /// The letters that are runs again, as they were.
    pub letters: Vec<DeadLetter>,
    /// How many that were asked for are still dead letters: past `limit`.
    pub left: u64,
}

/// **Queue dead-lettered runs again**, up to `limit` of them, due at once.
///
/// The letter goes and the run comes in one transaction, which locks the
/// letter, so of 2 callers one replays it and the other finds nothing. The
/// run keeps its key, and so its correlation ([`run_correlation`]): if an
/// execution of it ever commits, no other can.
///
/// It gets all its attempts and rounds again. What it had is kept in
/// `before_replay`, which the next dead letter adds ([`dead_letter`]).
///
/// `record` makes the security entries of the act from the letters taken.
/// They commit with it, in `pool`'s database.
pub async fn replay_dead_letters(
    pool: &Pool,
    space: &SpaceId,
    which: Letters<'_>,
    limit: u64,
    record: crate::undo::RecordOf<'_, Vec<DeadLetter>>,
) -> Result<Replayed, PoolError> {
    let condition = which.condition(space);
    let tx = pool.begin().await?;
    let rows = tx
        .rows(&format!(
            "WITH \"picked\" AS MATERIALIZED ( \
               SELECT \"space\", \"run_key\" FROM \"$deadletters\" WHERE {condition} \
               ORDER BY \"at\", \"run_key\" LIMIT {limit} FOR UPDATE), \
             \"gone\" AS ( \
               DELETE FROM \"$deadletters\" AS d USING \"picked\" AS p \
               WHERE d.\"space\" = p.\"space\" AND d.\"run_key\" = p.\"run_key\" \
               RETURNING d.*), \
             \"queued\" AS ( \
               INSERT INTO \"$triggerruns\" \
                 (\"space\", \"run_key\", \"listener\", \"payload\", \"next_attempt\", \
                  \"attempts\", \"spared\", \"before_replay\") \
               SELECT \"space\", \"run_key\", \"listener\", \"payload\", {DB_NOW}, \
                      greatest(\"claims\", \"attempts\"), greatest(\"claims\", \"attempts\"), \
                      \"attempts\" \
               FROM \"gone\" ON CONFLICT (\"space\", \"run_key\") DO NOTHING) \
             SELECT \"run_key\", \"listener\", \"attempts\", \"at\", \"reason\" \
             FROM \"gone\" ORDER BY \"at\", \"run_key\""
        ))
        .await?;
    let letters = letters_of(space, &rows);
    if letters.is_empty() {
        return Ok(Replayed { letters, left: 0 });
    }
    let left = tx
        .rows(&format!(
            "SELECT count(*) FROM \"$deadletters\" WHERE {condition}"
        ))
        .await?;
    let left = left
        .first()
        .and_then(|r| r.first()?.as_deref()?.parse().ok())
        .unwrap_or(0);
    tx.append_security_entries(&record(&letters))
        .await
        .map_err(|e| {
            PoolError::db(format!(
                "the record could not be written, so nothing was replayed: {e}"
            ))
        })?;
    tx.commit().await?;
    Ok(Replayed { letters, left })
}

// ── the listener cursor: reading history forward ─────────────────────────

/// Register a listener's cursor at the current head, so it pins the floor
/// from the moment it exists.
///
/// `ConsumerKind::Listener` and not `Mirror`, and the difference is the
/// guarantee: a mirror may be evicted when it stalls, "so one abandoned
/// device cannot pin a space's history forever"; a listener may not, because
/// "evicting one and resuming it at the current floor would silently turn
/// at-least-once into zero-times".
pub async fn register_listener(
    pool: &Pool,
    space: &SpaceId,
    listener: &Listener,
    position: u64,
    now: u64,
) -> Result<(), PoolError> {
    prune::register_consumer(
        pool,
        space,
        &listener.key(),
        prune::ConsumerKind::Listener,
        position,
        now,
    )
    .await
}

/// Where a listener has got to.
pub async fn cursor(pool: &Pool, space: &SpaceId, listener: &Listener) -> Result<u64, PoolError> {
    let key = listener.key();
    Ok(prune::consumers(pool, space)
        .await?
        .into_iter()
        .find(|c| c.name == key)
        .map(|c| c.position)
        .unwrap_or(0))
}

/// Where a listener has got to, or `None` when it has no cursor.
pub async fn registered_cursor(
    pool: &Pool,
    space: &SpaceId,
    listener: &Listener,
) -> Result<Option<u64>, PoolError> {
    let key = listener.key();
    Ok(prune::consumers(pool, space)
        .await?
        .into_iter()
        .find(|c| c.name == key)
        .map(|c| c.position))
}

/// The action the security stream carries when a listener cursor is
/// retired. Alerting keys off it.
pub const DEREGISTERED_ACTION: &str = "listener_deregistered";

/// Retire a listener cursor and record the act, in one transaction, so
/// there is no retirement without a record and no record without a
/// retirement. Returns the position the cursor held, or `None` when there
/// was no such cursor.
///
/// The one deregister path: `ordo triggers deregister` and the drain's
/// retirement of a routine's previous cursor (audit 2026-10-08 finding 7)
/// both come here. The record is a `CustodyAction` whose action string is
/// `listener_deregistered position=<n> forced=<bool> listener=<name>`.
/// `actor` is attribution: who or what retired it.
pub async fn retire_listener(
    pool: &Pool,
    space: &SpaceId,
    name: &str,
    actor: &str,
    op: &str,
    forced: bool,
    at: u64,
) -> Result<Option<u64>, String> {
    let tx = pool.begin().await.map_err(|e| e.to_string())?;
    let Some(position) = prune::deregister_consumer_in(&tx, space, name)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let at = ordo_commandlog::Timestamp(at);
    let recorder = ordo_secevent::Recorder::default();
    recorder.observe(
        ordo_secevent::Observation {
            space: Some(space.clone()),
            subject: ordo_secevent::Subject::member(actor),
            op: op.into(),
            kind: ordo_secevent::EventKind::CustodyAction {
                action: format!(
                    "{DEREGISTERED_ACTION} position={position} forced={forced} listener={name}"
                ),
            },
            at,
            correlation: ordo_secevent::correlation::mint(),
        },
        ordo_secevent::Relationship::Member,
    );
    tx.append_security_entries(&recorder.drain_all(at))
        .await
        .map_err(|e| format!("the record could not be written: {e}"))?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(Some(position))
}

/// Drain the log forward for one listener: accumulate every matching event
/// into the batch, then advance the cursor.
///
/// **The order matters and is the guarantee.** The cursor advances only
/// after the batch upsert has committed, so a crash mid-drain reads the
/// window again. Advancing first would lose it. What was already batched is
/// not batched again ([`open_window`]).
///
/// Ordering is **per space only**, which is §7's promise and also the only
/// one the chain can keep: `$commandlog` is a per-space total order and
/// there is no cross-space clock to sequence two of them against.
pub async fn drain_listener(
    pool: &Pool,
    store: &crate::commandlog::PgStore,
    space: &SpaceId,
    listener: &Listener,
    limit: usize,
    now: u64,
) -> Result<usize, PoolError> {
    drain_listener_to(pool, store, pool, space, listener, limit, now)
        .await
        .map_err(DrainFault::into_error)
}

/// Why a drain failed, by the database that refused it.
#[derive(Debug, Clone)]
pub enum DrainFault {
    /// The one the tenant's chain and cursors are in.
    Log(PoolError),
    /// The one the batches and runs are in.
    Runs(PoolError),
}

impl DrainFault {
    pub fn into_error(self) -> PoolError {
        match self {
            DrainFault::Log(e) | DrainFault::Runs(e) => e,
        }
    }
}

/// [`drain_listener`] for a tenant whose chain is in a database of its own
/// (checklist 12a).
///
/// The cursor and the chain are read on `log_pool`, the tenant's database,
/// because the cursor is what pins that database's pruning floor. The batch
/// is written on `runs_pool`, where the runs are claimed. The order is the
/// same guarantee: the batch commits first, the cursor advances after. The
/// 2 are in 2 databases, so the batch's side keeps its own position
/// ([`open_window`]): a crash between them, or a second replica that read
/// the same cursor, adds nothing twice.
///
/// A listener with no cursor reads nothing. Its cursor was retired, by a
/// person or by a newer version that took over its routine (audit
/// 2026-10-08 finding 7), and reading from 0 would replay the whole chain.
///
/// An entry a newer Ordo wrote stops the drain at that entry. What came
/// before it is delivered, the cursor moves up to it, and the drain answers
/// [`PoolError::NewerForm`]. Nothing is skipped, so an Ordo that reads the
/// entry goes on from it.
pub async fn drain_listener_to(
    log_pool: &Pool,
    store: &crate::commandlog::PgStore,
    runs_pool: &Pool,
    space: &SpaceId,
    listener: &Listener,
    limit: usize,
    now: u64,
) -> Result<usize, DrainFault> {
    use DrainFault::{Log, Runs};
    let Some(from) = registered_cursor(log_pool, space, listener)
        .await
        .map_err(Log)?
    else {
        return Ok(0);
    };
    let mut from = from;
    let mut rows = store.try_rows(space, from, limit).await.map_err(Log)?;
    // Until 2026-12-26 a cursor counted the rows still stored. When one lies
    // before the first stored entry it can only be such a count, because an
    // index cursor holds the prune's floor. It is that many rows past the
    // first. (0 means the first entry either way.)
    if from > 0 && rows.first().is_some_and(|(first, _)| *first > from) {
        let base = prune::verifiable_from(log_pool, space).await.map_err(Log)?;
        if from < base {
            from += base;
            rows = store.try_rows(space, from, limit).await.map_err(Log)?;
        }
    }
    let mut groups = Vec::with_capacity(rows.len());
    let mut next = from;
    let mut stopped = None;
    for (idx, row) in &rows {
        let stored = read_group(&row.body).map_err(|e| {
            Log(PoolError::db(format!(
                "chain entry {idx} will not decode: {e}"
            )))
        })?;
        match stored.understood() {
            Ok(group) => groups.push(group.clone()),
            Err(newer) => {
                stopped = Some(PoolError::NewerForm(newer));
                break;
            }
        }
        next = idx + 1;
    }
    if groups.is_empty() {
        return stopped.map_or(Ok(0), |e| Err(Log(e)));
    }
    let read = groups.len();
    let window: Vec<&CorrelationId> = groups.iter().map(|g| &g.correlation).collect();
    let (tx, seen) = open_window(
        store,
        runs_pool,
        space,
        &listener.key(),
        from,
        next,
        &window,
    )
    .await?;
    for group in groups.iter().skip(seen) {
        for event in events_of(group) {
            if listener.matches(&event) {
                accumulate(&tx, listener, &event, now).await.map_err(Runs)?;
            }
        }
    }
    tx.commit().await.map_err(Runs)?;
    prune::advance_consumer(log_pool, space, &listener.key(), next, now)
        .await
        .map_err(Log)?;
    stopped.map_or(Ok(read), |e| Err(Log(e)))
}

/// How far a listener's batches have read a tenant's log.
struct Drained {
    /// The chain index after its last window's last entry: what the cursor
    /// is moved to, and never a count of rows.
    position: u64,
    /// The correlation of that window's last entry, which names the entry
    /// whatever has become of the positions before it.
    last: CorrelationId,
}

/// Begin the transaction that batches one window of the log, and answer how
/// many of the window's entries, from its start, are batched already.
///
/// The listener's drained position is moved to `next` in that transaction,
/// from the value this drain read and from no other. So of 2 drains that
/// read one cursor, the second finds the position moved and starts after it.
/// A drain that died before it moved the cursor left the position moved too,
/// and the next one skips what it batched. In both cases the batch may have
/// fired by now, so the batch row itself cannot say.
///
/// The cursor and not this position says where to read. A tenant that was
/// restored or made again has an older cursor and a chain without the entry
/// named here, and then nothing in the window is batched.
async fn open_window(
    store: &crate::commandlog::PgStore,
    runs_pool: &Pool,
    space: &SpaceId,
    listener: &str,
    from: u64,
    next: u64,
    window: &[&CorrelationId],
) -> Result<(TxConn, usize), DrainFault> {
    use DrainFault::{Log, Runs};
    let Some(end) = window.last() else {
        return Ok((runs_pool.begin().await.map_err(Runs)?, 0));
    };
    let row = format!(
        "\"space\" = {} AND \"listener\" = {}",
        sql_lit(&space.0),
        sql_lit(listener)
    );
    loop {
        let held = runs_pool
            .rows(&format!(
                "SELECT \"position\", \"last\" FROM \"$triggerdrains\" WHERE {row}"
            ))
            .await
            .map_err(Runs)?;
        let held = held.first().map(|r| drained_of(r)).transpose();
        let held = held.map_err(Runs)?;
        let seen = match &held {
            None => 0,
            Some(d) => already_batched(store, space, d, from, window)
                .await
                .map_err(Log)?,
        };
        let tx = runs_pool.begin().await.map_err(Runs)?;
        if seen == window.len() {
            return Ok((tx, seen));
        }
        let moved = match &held {
            None => format!(
                "INSERT INTO \"$triggerdrains\" (\"space\", \"listener\", \"position\", \"last\") \
                 VALUES ({}, {}, {next}, {}) \
                 ON CONFLICT (\"space\", \"listener\") DO NOTHING RETURNING 1",
                sql_lit(&space.0),
                sql_lit(listener),
                sql_lit(&end.0)
            ),
            Some(d) => format!(
                "UPDATE \"$triggerdrains\" SET \"position\" = {next}, \"last\" = {} \
                 WHERE {row} AND \"position\" = {} AND \"last\" = {} RETURNING 1",
                sql_lit(&end.0),
                d.position,
                sql_lit(&d.last.0)
            ),
        };
        if !tx.rows(&moved).await.map_err(Runs)?.is_empty() {
            return Ok((tx, seen));
        }
        // Another drain moved it since it was read, and committed. Look
        // again: each turn here is a window some drain finished.
        tx.rollback().await.map_err(Runs)?;
    }
}

fn drained_of(r: &[Option<String>]) -> Result<Drained, PoolError> {
    let position = r.first().cloned().flatten().and_then(|p| p.parse().ok());
    let last = r.get(1).cloned().flatten();
    match (position, last) {
        (Some(position), Some(last)) => Ok(Drained {
            position,
            last: CorrelationId(last),
        }),
        _ => Err(PoolError::Db("a drained position is unreadable".into())),
    }
}

/// How many of `window`'s entries, from its start, are at or before the last
/// one batched.
async fn already_batched(
    store: &crate::commandlog::PgStore,
    space: &SpaceId,
    drained: &Drained,
    from: u64,
    window: &[&CorrelationId],
) -> Result<usize, PoolError> {
    if let Some(i) = window.iter().position(|c| **c == drained.last) {
        return Ok(i + 1);
    }
    // The ordinary case: this window starts where the last one ended.
    if drained.position == from {
        return Ok(0);
    }
    // The last one batched is after this window, before it, or in a chain
    // this tenant no longer has.
    let Some(last) = store.try_place_of(space, &drained.last).await? else {
        return Ok(0);
    };
    let end = match window.last() {
        Some(c) => store.try_place_of(space, c).await?,
        None => None,
    };
    Ok(match end {
        Some(end) if last.index > end.index => window.len(),
        _ => 0,
    })
}

// ── the clock ────────────────────────────────────────────────────────────

/// A clock-woken routine: a schedule and the routine it fires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClockRoutine {
    pub routine: String,
    pub version: String,
    pub schedule: Schedule,
}

impl ClockRoutine {
    /// The `$schedules` row name. The **version is not in it**, for the same
    /// reason it is not in a listener's cursor name: retiming or
    /// re-deploying a routine must not make it fire twice, and a name
    /// carrying the version would make every deploy a fresh, immediately-due
    /// schedule.
    pub fn key(&self) -> String {
        format!("routine:{}", self.routine)
    }
}

/// The name of the routine or function in a listener key: of
/// [`ClockRoutine::key`], or else of [`Listener::key`].
pub fn name_in_key(key: &str) -> &str {
    match key.strip_prefix("routine:") {
        Some(name) if !name.contains('.') => name,
        _ => key.split(':').next().unwrap_or_default(),
    }
}

/// Register every clock routine's schedule. Idempotent — `schedule` is `ON
/// CONFLICT DO NOTHING`, so a redeploy does not reset a `next_due` and a
/// pending firing survives it.
///
/// `now`, here and where the schedules are fired, is the database's clock
/// ([`Pool::now_secs`]): the lead moves between replicas, and one whose own
/// clock is ahead would call a run late that is on time.
pub async fn register_clock(
    pool: &Pool,
    routines: &[ClockRoutine],
    now: u64,
) -> Result<(), PoolError> {
    crate::skips::ensure_tables(pool).await?;
    let tx = pool.begin().await?;
    for r in routines {
        tx.schedule(&r.key(), r.schedule.next_due(now) as i64)
            .await?;
    }
    tx.commit().await
}

/// Fire every due clock routine, enqueueing one run each.
///
/// Claims each schedule **per routine** rather than `claim_due` for the
/// reason `jobs.rs` records: `claim_due` advances every due schedule by the
/// one period it was handed, which silently gives two routines with
/// different cadences whichever period won the race. Two routines with
/// different schedules is the ordinary case here, not the exotic one.
///
/// Leadership is the caller's business — [`TxConn::try_lead`] keeps a
/// hundred replicas from all trying at once, and the claim is what
/// makes firing exactly-once. §7 wants both and they are not the same
/// property.
pub async fn fire_clock(
    pool: &Pool,
    space: &SpaceId,
    routines: &[ClockRoutine],
    now: u64,
) -> Result<Vec<String>, PoolError> {
    fire_clock_in(pool, std::slice::from_ref(space), routines, now, None)
        .await?
        .keys()
}

/// Is any of `routines` due at `now`?
pub async fn clock_due(
    pool: &Pool,
    routines: &[ClockRoutine],
    now: u64,
) -> Result<bool, PoolError> {
    let first = clock_next_due(pool, routines).await?;
    Ok(first.is_some_and(|due| due <= now))
}

/// When the first of `routines` is due. One read of `$schedules`, so the
/// clock worker lists the tenants only when it has something to enqueue
/// for them (audit 2026-10-08 finding 7).
pub async fn clock_next_due(
    pool: &Pool,
    routines: &[ClockRoutine],
) -> Result<Option<u64>, PoolError> {
    if routines.is_empty() {
        return Ok(None);
    }
    let names: Vec<String> = routines.iter().map(|r| sql_lit(&r.key())).collect();
    let rows = pool
        .rows(&format!(
            "SELECT min(\"next_due\") FROM \"$schedules\" WHERE \"name\" IN ({})",
            names.join(", ")
        ))
        .await?;
    let first = rows.into_iter().next().and_then(|r| r.into_iter().next());
    Ok(first.flatten().and_then(|due| due.parse().ok()))
}

/// [`fire_clock`] for every tenant at once (checklist 12a): one claim of the
/// schedule, and one run per space, in the claim's transaction. A schedule
/// is a property of the program, so it fires once for the deployment, and
/// a run is a property of a tenant, so each tenant's run retries and
/// dead-letters on its own.
///
/// **A run is started on time or not at all.** A schedule found past due
/// runs for the last time it was due, when that is no more than
/// [`CLOCK_LATE`] ago. Every time before it is written down for each tenant
/// and never run late (owner, 2026-12-30).
///
/// `looked` is when the caller last looked, if it has been looking without a
/// break since. A run that fell due after that was passed over by a look that
/// came late ([`crate::skips::SKIP_LATE`]). Any other was due while nothing
/// could start it ([`crate::skips::SKIP_MISSED`]).
///
/// A tenant whose run cannot be queued does not keep the others from theirs,
/// and its run is written down as missed. When no tenant's can be, the
/// schedule is not claimed, so it stays due.
pub async fn fire_clock_in(
    pool: &Pool,
    spaces: &[SpaceId],
    routines: &[ClockRoutine],
    now: u64,
    looked: Option<u64>,
) -> Result<Fired, PoolError> {
    let mut fired = Fired::default();
    for r in routines {
        let tx = pool.begin().await?;
        let Some(due) = tx.due_schedule(&r.key(), now as i64).await? else {
            tx.commit().await?;
            continue;
        };
        let missed = Missed::of(
            due as u64,
            r.schedule.period_secs(),
            now,
            CLOCK_LATE.checked(),
        );
        let name = (r.routine.as_str(), r.version.as_str());
        let why = match looked {
            Some(at) if due as u64 > at => SKIP_LATE,
            _ => SKIP_MISSED,
        };
        if let Some((times, count)) = missed.times {
            let key = missed_key(why, name, times);
            record_missed(&tx, spaces.iter(), &key, (name.0, why), count, now).await?;
        }
        let passed_over = missed.times.map(|(_, n)| (r.key(), n, why));
        tx.advance_schedule(&r.key(), missed.next as i64, missed.run.is_some())
            .await?;
        if missed.run.is_none() {
            tx.commit().await?;
            fired.missed.extend(passed_over);
            continue;
        }
        let run_key = format!("clock-{now}:{}@{}", r.routine, r.version);
        let listener = r.key();
        // A clock run's payload has a batch id and no ids and no events:
        // §7's "Clock-fired runs get an empty id set", written down rather
        // than arrived at.
        let payload = format!("clock-{now}{SEP}{SEP}");
        let queue = |space| enqueue(&tx, space, &run_key, &listener, &payload);
        let all = async {
            for space in spaces {
                queue(space).await?;
            }
            Ok(())
        };
        let mut failed = Vec::new();
        // Together first, and one by one only when that fails: a savepoint
        // for each tenant is 2 statements more for each.
        if tx.attempt(all).await?.is_err() {
            for space in spaces {
                if let Err(e) = tx.attempt(queue(space)).await? {
                    failed.push((space.clone(), e));
                }
            }
        }
        if !failed.is_empty() && failed.len() == spaces.len() {
            tx.rollback().await?;
        } else {
            let lost = failed.iter().map(|(s, _)| s);
            let key = unqueued_key(name);
            record_missed(&tx, lost, &key, (name.0, SKIP_MISSED), 1, now).await?;
            tx.commit().await?;
            fired.missed.extend(passed_over);
            let queued = spaces
                .iter()
                .filter(|s| !failed.iter().any(|(f, _)| f == *s));
            fired
                .runs
                .extend(queued.map(|s| (s.clone(), run_key.clone())));
        }
        fired.failed.append(&mut failed);
    }
    Ok(fired)
}

/// How late a scheduled run may start. One found later than this is missed. 0
/// is never late, and then a run found within [`ON_TIME_SECS`] is on time.
pub const CLOCK_LATE: Number =
    Number::new("ORDO_TRIGGERS_CLOCK_LATE_SECS", Unit::Secs, 300).at_most(86_400);

/// The clock looks at each whole second, so a run it finds this many seconds after
/// its time was not kept waiting.
const ON_TIME_SECS: u64 = 2;

/// What is done about a schedule found past due.
#[derive(Debug, PartialEq, Eq)]
struct Missed {
    /// The time it was due that is run now.
    run: Option<u64>,
    /// The first and last of the times that are not run, and how many.
    times: Option<((u64, u64), u64)>,
    /// When it is due next.
    next: u64,
}

impl Missed {
    fn of(due: u64, period: u64, now: u64, late: u64) -> Missed {
        let period = period.max(1);
        let since = now.saturating_sub(due) / period;
        let last = due + since * period;
        let run = (now.saturating_sub(last) <= late.max(ON_TIME_SECS)).then_some(last);
        // The times before the one that runs, or all of them.
        let count = since + u64::from(run.is_none());
        Missed {
            run,
            times: (count > 0).then(|| ((due, due + (count - 1) * period), count)),
            next: last + period,
        }
    }
}

// ── reachability: resolving `$trigger.ids` into a row bound ──────────────

/// The rows a listener-woken run may touch, resolved against the database.
///
/// # What "reachable" means here, and what it does not
///
/// §8 bounds a listener-woken run to "rows reachable from `$trigger.ids`"
/// and never defines the relation. This resolves it as **one declared ref
/// hop, in either direction**, plus the trigger rows themselves:
///
/// - the trigger entity's own rows — `id in $trigger.ids`;
/// - a child row that *points at* a trigger row through a declared ref
///   (`taskNotes.task -> tasks`);
/// - a parent row a trigger row *points at* through a declared ref
///   (`tasks.project -> projects`).
///
/// Two hops and beyond are **not built**, and the consequence is that such
/// rows are invisible rather than visible. That is the safe direction and it
/// is deliberate: a bound that is tighter than the specification can never be
/// a confused deputy, while one that is looser is exactly the escalation
/// R-G20 exists to close. A routine that legitimately needs to range wider
/// already has §8's answer — `unguarded` on the run header, one greppable
/// word, a decision someone made on purpose.
///
/// Nothing here reads a value: it reads `id` and declared ref columns, which
/// are plaintext skeleton by construction (a sealed field can never be a
/// ref). Trigger blindness survives the walk.
pub fn reachable(
    db: &dyn WriteDb,
    schema: &ordo_schema::Schema,
    entity: &str,
    ids: &[String],
    wanted: &[String],
) -> Result<ordo_sema::TriggerRows, ordo_write::write::WriteFail> {
    let mut rows = ordo_sema::TriggerRows::default();
    if ids.is_empty() {
        // Every wanted entity resolves to nothing, which lowers to `false`.
        // Said explicitly so that "no trigger rows" and "never asked" are
        // the same visibility answer and not two code paths.
        return Ok(rows);
    }
    let list = ids
        .iter()
        .map(|i| sql_lit(i))
        .collect::<Vec<_>>()
        .join(", ");
    for want in wanted {
        if want == entity {
            rows = rows.with(want, ids.to_vec());
            continue;
        }
        let Some(e) = schema.entity(want) else {
            continue;
        };
        let mut found: BTreeSet<String> = BTreeSet::new();
        // Child side: `want` has a ref at the trigger entity.
        for f in &e.fields {
            if let ordo_schema::FieldTy::Ref { target, .. } = &f.ty {
                if target == entity {
                    let sql = format!(
                        "SELECT \"id\" FROM \"{}\" WHERE \"{}\" IN ({list})",
                        ident(want),
                        ident(&f.name)
                    );
                    for r in db.rows(&sql)? {
                        if let Some(Some(id)) = r.first() {
                            found.insert(id.clone());
                        }
                    }
                }
            }
        }
        // Parent side: the trigger entity has a ref at `want`.
        if let Some(te) = schema.entity(entity) {
            for f in &te.fields {
                if let ordo_schema::FieldTy::Ref { target, .. } = &f.ty {
                    if target == want {
                        let sql = format!(
                            "SELECT \"{}\" FROM \"{}\" WHERE \"id\" IN ({list})",
                            ident(&f.name),
                            ident(entity)
                        );
                        for r in db.rows(&sql)? {
                            if let Some(Some(id)) = r.first() {
                                found.insert(id.clone());
                            }
                        }
                    }
                }
            }
        }
        rows = rows.with(want, found.into_iter().collect());
    }
    Ok(rows)
}

/// Entity and field names come from a compiled schema and cannot contain a
/// quote; doubling one anyway costs nothing and means this function is safe
/// read in isolation.
fn ident(s: &str) -> String {
    s.replace('"', "\"\"")
}

/// How a run was woken — the only input R-G20 takes.
///
/// Named as a type rather than passed as a bool because the two arms are not
/// degrees of the same thing. "Guards pass" and "bounded to `$trigger.ids`"
/// are opposite answers, and the reason they differ is *who chose the
/// moment*, which a boolean cannot carry into a reader's head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Woken {
    /// `every …`
    Clock,
    /// `when …`, on rows of `entity`.
    Listener { entity: String },
}

/// **The authorization step of a routine run** — R-G20, resolved.
///
/// Everything above this line decides *when* a routine runs; this decides
/// *what it may touch* when it does, and the two are the same decision seen
/// twice, because the trigger is the input to both.
///
/// - **clock** → [`Provenance::Clock`]: guards pass. Nobody outside chose
///   the moment, there is no confused deputy to be, and a clock-driven rule
///   can never silently do nothing.
/// - **listener** → [`Provenance::Listener`] over the reachable set. A
///   listener fires on `ingested` and `fed`, both of which are outsiders,
///   and `$trigger.ids` is exactly the rows the outsider just wrote. Without
///   this bound a guard-exempt listener does work an outsider steered on
///   rows the outsider could never touch.
///
/// `wanted` is the entity list the run's body reads — its derived scope's
/// entities. Anything not in it, and anything in it the walk could not
/// reach, is invisible.
///
/// The `unguarded` half of the rule is deliberately **not** here: it lives
/// on the `run` header and is read by [`ordo_sema::bind_routine`], so that
/// the flag is consulted at the point where the bound is applied rather than
/// at the point where it is computed. That keeps one greppable word doing
/// one job, and keeps a lifted bound out of this function's answer — which
/// is what an audit surface wants to render.
pub fn bound_for(
    db: &dyn WriteDb,
    schema: &ordo_schema::Schema,
    woken: &Woken,
    ctx: &TriggerContext,
    wanted: &[String],
) -> Result<ordo_sema::Provenance, ordo_write::write::WriteFail> {
    match woken {
        Woken::Clock => Ok(ordo_sema::Provenance::Clock),
        Woken::Listener { entity } => Ok(ordo_sema::Provenance::Listener(reachable(
            db, schema, entity, &ctx.ids, wanted,
        )?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ordo_commandlog::{Command, CommandId, Image, Timestamp};

    fn cmd(entity: &str, row: &str, kind: CommandKind) -> Command {
        let img = Image::new();
        Command {
            id: CommandId(format!("cmd_{row}")),
            space: SpaceId("s".into()),
            entity: entity.into(),
            row_id: row.into(),
            kind,
            before: match kind {
                CommandKind::Create => None,
                _ => Some(img.clone()),
            },
            after: match kind {
                CommandKind::Delete => None,
                _ => Some(img),
            },
            at: Timestamp(10),
        }
    }

    #[test]
    fn written_is_on_every_command_and_the_base_kind_follows_the_mode() {
        for (mode, base) in [
            (CommandKind::Create, EventKind::Created),
            (CommandKind::Converge, EventKind::Converged),
            (CommandKind::Delete, EventKind::Deleted),
        ] {
            let k = classify(mode, &Actor::User("u".into()), "cg_1");
            assert!(k.contains(&base));
            assert!(k.contains(&EventKind::Written), "written is the union");
            assert_eq!(k.len(), 2, "a plain user write raises exactly two kinds");
        }
    }

    #[test]
    fn ingested_is_a_narrowing_of_created_not_a_separate_event() {
        let k = classify(
            CommandKind::Create,
            &Actor::Source("camera-hub".into()),
            "cg_1",
        );
        // §7: "`ingested` and `fed` are *narrowings* of `created`/`written`
        // by actor kind, not separate events".
        assert!(k.contains(&EventKind::Ingested));
        assert!(k.contains(&EventKind::Created));
        assert!(k.contains(&EventKind::Written));
        assert!(!k.contains(&EventKind::Fed), "not a feed principal");
        // A source CONVERGE is not an ingest — `ingested` is "a create
        // attributed to a `source:` principal", and a mail slot updating a
        // row it already created is not a new arrival.
        let k = classify(
            CommandKind::Converge,
            &Actor::Source("camera-hub".into()),
            "cg_1",
        );
        assert!(!k.contains(&EventKind::Ingested));
    }

    #[test]
    fn a_listener_on_written_sees_feed_copies_too() {
        // This is the sentence that makes feeds locally reactive, and it is
        // a property of the classification, not of the matcher.
        let k = classify(
            CommandKind::Converge,
            &Actor::Source("feed-partner".into()),
            "cg_1",
        );
        assert!(k.contains(&EventKind::Fed));
        assert!(k.contains(&EventKind::Written));
        assert!(k.contains(&EventKind::Converged));
        // A create through a feed is all four: fed narrows written, ingested
        // narrows created, and `source:feed-x` IS a `source:` principal.
        let k = classify(
            CommandKind::Create,
            &Actor::Source("feed-partner".into()),
            "cg_1",
        );
        assert!(k.contains(&EventKind::Fed));
        assert!(k.contains(&EventKind::Ingested));
    }

    /// The security stream takes a run's correlation, and its revert's, as
    /// given. 1 key in 2 tenants is 2 correlations.
    #[test]
    fn a_run_s_correlation_is_one_the_security_stream_keeps() {
        let uuid = "0b8f8a3e-6a0e-4c5e-9d0b-0123456789ab";
        let listener = "tally:market.orders.created".repeat(9);
        let key = format!("b-{listener}-100-{uuid}:tally@1");
        let (a, b) = (SpaceId("a".into()), SpaceId("b".into()));
        let of = |s: &SpaceId, k: &str| run_correlation(s, k).expect("a unique key");
        let c = of(&a, &key);
        assert_eq!(c, of(&a, &key));
        assert_ne!(c, of(&b, &key));
        assert_ne!(c, of(&a, "clock-100:tally@1"));
        let revert = ordo_commandlog::revert_correlation(&c);
        for id in [c, revert] {
            assert_eq!(ordo_secevent::correlation::adopt(&id.0), id);
        }
    }

    /// The keys a version before made can name 2 runs, so they name none.
    #[test]
    fn a_key_that_can_be_shared_has_no_correlation() {
        let a = SpaceId("a".into());
        for key in [
            "b-tally:market.orders.created-1766700000:tally@1",
            "b-tally:x-1766700000-0b8f8a3e:tally@1",
            "0b8f8a3e-6a0e-4c5e-9d0b-0123456789ab:tally@1",
            "early",
            "",
        ] {
            assert_eq!(run_correlation(&a, key), None, "{key}");
        }
    }

    #[test]
    fn reverted_is_decided_by_the_group_not_the_command() {
        // `revert_correlation` is `rev-<original>`; nothing else produces
        // that shape, so the envelope answers "a group revert touching the
        // entity" with no flag column to forget.
        let k = classify(CommandKind::Converge, &Actor::User("u".into()), "rev-cg_1");
        assert!(k.contains(&EventKind::Reverted));
        assert!(k.contains(&EventKind::Converged));
        let k = classify(CommandKind::Converge, &Actor::User("u".into()), "cg_1");
        assert!(!k.contains(&EventKind::Reverted));
        // A redo (`rev-rev-…`) is still a revert-shaped group.
        let k = classify(
            CommandKind::Converge,
            &Actor::User("u".into()),
            "rev-rev-cg_1",
        );
        assert!(k.contains(&EventKind::Reverted));
    }

    fn listener(pattern: &str) -> Listener {
        Listener {
            domain: "market".into(),
            pattern: ListenerPattern::parse(pattern).unwrap(),
            routine: "seedTaskNotes".into(),
            version: "1".into(),
            modifiers: Modifiers::default(),
        }
    }

    fn ingest_event() -> Event {
        let g = CommandGroup {
            correlation: ordo_commandlog::CorrelationId("cg_1".into()),
            actor: Actor::Source("hub".into()),
            commands: vec![cmd("tasks", "task_6", CommandKind::Create)],
            owner_administration: false,
            backfill: None,
            restored_unverified: false,
            restore: None,
        };
        events_of(&g).remove(0)
    }

    #[test]
    fn matching_is_three_positions_and_the_kind_is_membership() {
        let e = ingest_event();
        for hit in [
            "market.tasks.ingested",
            "market.tasks.created",
            "market.tasks.written",
            "market.*.ingested",
            "*.tasks.ingested",
            "*.*.*",
        ] {
            assert!(listener(hit).matches(&e), "{hit} must match an ingest");
        }
        for miss in [
            "market.tasks.deleted",
            "market.tasks.converged",
            "market.tasks.fed",
            "market.taskNotes.ingested",
            "finance.tasks.ingested",
        ] {
            assert!(!listener(miss).matches(&e), "{miss} must not match");
        }
    }

    #[test]
    fn a_debounce_window_is_trailing_edge_and_cannot_defer_forever() {
        let m = Modifiers::parse("debounce 10s").unwrap();
        let b = Batch {
            space: SpaceId("s".into()),
            listener: "l".into(),
            batch: "b".into(),
            first_at: 100,
            last_at: 100,
            ids: vec![],
            events: vec![],
        };
        assert!(!batch_due(&m, &b, 105), "still inside the window");
        assert!(
            batch_due(&m, &b, 110),
            "trailing edge: quiet for the window"
        );

        // A burst that never goes quiet: `last_at` keeps moving with the
        // clock, so the trailing edge never arrives — and the declared
        // max-wait is the only thing between this listener and never firing.
        // 10s window, so `DEFAULT_MAX_WAIT_FACTOR` × 10 = 100s of patience.
        let max = 10 * ordo_syntax::trigger::DEFAULT_MAX_WAIT_FACTOR;
        assert_eq!(m.max_wait, Some(max));
        let mut now = 100;
        while now < 100 + max {
            let busy = Batch {
                // Something landed a moment ago, every moment.
                last_at: now - 1,
                ..b.clone()
            };
            assert!(!batch_due(&m, &busy, now), "never quiet at {now}");
            now += 5;
        }
        let still_busy = Batch {
            last_at: 100 + max - 1,
            ..b.clone()
        };
        assert!(
            batch_due(&m, &still_busy, 100 + max),
            "the declared max-wait fires it anyway"
        );

        // No window at all: the first event is the burst.
        assert!(batch_due(&Modifiers::default(), &b, 100));
    }

    #[test]
    fn backoff_grows_and_stops_growing() {
        assert_eq!(backoff_secs(1, 64), 2);
        assert_eq!(backoff_secs(4, 64), 16);
        assert_eq!(backoff_secs(99, 64), backoff_secs(6, 64));
        assert_eq!(backoff_secs(20, 86_400), 86_400);
        assert_eq!(backoff_secs(3, 1), 1);
    }

    #[test]
    fn a_clock_run_gets_an_empty_id_set() {
        // §7, in as many words. Asserted rather than assumed, because an
        // empty id set is also what a listener bound reaching nothing looks
        // like, and the two must not drift into meaning different things.
        let t = TriggerContext::clock(42);
        assert!(t.ids.is_empty());
        assert!(t.group.is_none());
        assert!(t.entity.is_none());
        assert_eq!(t.at, 42);
    }

    #[test]
    fn packed_lists_round_trip_and_cannot_prefix_collide() {
        assert_eq!(unpack(&pack(&["a".into(), "ab".into()])), vec!["a", "ab"]);
        // The containment probe `accumulate` uses: a packed member is
        // delimited on both sides, so "task_1" does not match "task_10".
        let packed = pack(&["task_10".into()]);
        assert!(!packed.contains(&pack(&["task_1".into()])));
        assert!(packed.contains(&pack(&["task_10".into()])));
    }

    #[test]
    fn a_listener_key_is_stable_across_versions() {
        let a = Listener {
            version: "1".into(),
            ..listener("market.tasks.ingested")
        };
        let b = Listener {
            version: "2".into(),
            ..listener("market.tasks.ingested")
        };
        // A version bump changes what a run DOES, not where in history the
        // listener has got to. If this ever stops holding, every deploy
        // replays the whole chain.
        assert_eq!(a.key(), b.key());
    }
}

#[cfg(test)]
mod missed_tests {
    use super::*;

    #[test]
    fn a_schedule_runs_for_the_last_time_it_was_due_and_never_late() {
        const DAY: u64 = 86_400;
        let on_time = Missed {
            run: Some(1000),
            times: None,
            next: 1000 + DAY,
        };
        assert_eq!(Missed::of(1000, DAY, 1000, 300), on_time);
        assert_eq!(Missed::of(1000, DAY, 1300, 300), on_time, "a short restart");
        let late = Missed {
            run: None,
            times: Some(((1000, 1000), 1)),
            next: 1000 + DAY,
        };
        assert_eq!(Missed::of(1000, DAY, 1301, 300), late);
        // 0: never late, but for the clock's own look once a second.
        assert_eq!(Missed::of(1000, DAY, 1001, 0), on_time);
        assert_eq!(Missed::of(1000, DAY, 1003, 0), late);
        // Every minute, found 10 minutes on: the last of them is on time.
        let minutes = Missed {
            run: Some(1600),
            times: Some(((1000, 1540), 10)),
            next: 1660,
        };
        assert_eq!(Missed::of(1000, 60, 1630, 300), minutes);
        // The clock of the replica before was ahead.
        assert_eq!(Missed::of(1000, 60, 990, 300).run, Some(1000));
    }
}
