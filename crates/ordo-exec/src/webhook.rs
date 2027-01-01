//! Layer 2: the attestation webhook — the sink, the owner-signed
//! destination, and the at-least-once delivery loop.
//!
//! `security-logging-design.md` §7 layer 2 promises a receiver three things,
//! and this module is built around which of the three is *guaranteed*:
//!
//! - **Cannot forge** — the payload carries the Ed25519 signature
//!   `ordo_exec::cadence::attest_due` already computed over
//!   `Checkpoint::signed_bytes`. This module copies those bytes; it never
//!   signs anything with the checkpoint key, and the crate that opens the
//!   socket cannot reach one. See `ordo-egress`'s `sign.rs`.
//! - **Cannot redirect** — [`consent_bytes`] is signed by the **owner**, with
//!   a key the platform does not hold, and [`AttestSink::verify_destination`]
//!   re-checks it **immediately before every send**, not only at setup. The
//!   limit of that promise is stated below rather than left to be discovered.
//! - **Cannot omit undetectably** — omission is not preventable and this
//!   module does not pretend otherwise. What it does is make the *cadence*
//!   part of the payload, so a receiver holding one delivery knows when the
//!   next one is due and silence is a thing they can alarm on without reading
//!   any documentation.
//!
//! # What "cannot redirect" actually buys, and where it stops
//!
//! The destination row is `(destination, owner_key, destination_sig)`. The
//! worker verifies the signature over the canonical destination before every
//! delivery, so **an attacker who can write to the database cannot redirect
//! deliveries** — they would need the owner's private key, which never
//! reaches this deployment. That is the threat this defends against, and it
//! is the realistic one: a compromised operator account, a SQL injection, a
//! backup restored from somewhere else.
//!
//! It does **not** stop a platform that rewrites the destination *and* the
//! owner key together, because a signature checked against a key the
//! attacker also chose proves nothing. No scheme with the verifying key
//! inside the perimeter can close that, and claiming otherwise would be the
//! kind of promise this corpus keeps striking out. Two things make the
//! remaining gap visible rather than silent, and both are built:
//!
//! - the owner key's **fingerprint travels in every payload**
//!   (`destinationKeyId`), so a receiver who recorded it once sees a swap on
//!   the next delivery — the same trust-on-first-use shape layer 1 uses;
//! - setting a destination is **owner-gated and step-up gated**, so it is in
//!   the security-event stream as a `CustodyAction` with a presence
//!   ceremony joined to it. A platform that changes it leaves the record, and
//!   a platform that changes it *without* the record has to have edited two
//!   chained artifacts.
//!
//! # At-least-once, and the cursor discipline it inherits
//!
//! `triggers.rs` established the rule and the reason: *the cursor advances
//! only after the work has durably committed; advancing first would be
//! at-most-once wearing the same code.* Here the work is a row in
//! [`ATTEST_DELIVERY_DDL`]'s outbox, keyed `(space, upto, head)` — so a redelivery
//! after a crash is `ON CONFLICT DO NOTHING`, enforced by the database rather
//! than by a read-then-write a race could straddle.
//!
//! One space's rows are delivered in the order they were put in, whichever
//! replica sends them ([`claim_deliveries`]): one that waits for its next try
//! holds the newer ones of its space back, and no other space's. A receiver
//! can also order what it has by `upto`.
//!
//! **A new sink starts at the current head, not at genesis.** §7's second
//! stated limit is that *"you can only verify from the point you started
//! watching"*, and backfilling a thousand historical attestations into a
//! receiver's log would make that false-looking: the receiver would hold
//! signed heads for times it was not watching, which anchors nothing and
//! reads like it does. [`register_sink`] sets the cursor to the latest
//! attestation at registration and says so on the consent surface.
//!
//! # Backoff and dead letters
//!
//! `$triggerruns` has `attempts` and `next_attempt`, and this module reuses
//! `triggers::backoff_secs` and `triggers::MAX_ATTEMPTS` rather than growing
//! a second backoff — `plan-runtime.md` R3's rule is *"one shape of backoff
//! in the platform, not two"*.

use std::time::{Duration, Instant};

use ordo_api::idempotency::ReservedBy;
use ordo_commandlog::{ChainHash, SpaceId};
use ordo_pool::clock::DB_NOW;

pub use crate::attest_sink::{
    consent_bytes, read_sink, reset_cursor, AttestSink, SinkRefusal, CONSENT_DOMAIN,
};
use crate::cadence::{Attestation, LogPolicy};
use crate::commandlog::{bytea_lit, chain_hash_of};
use crate::triggers::{backoff_secs, BACKOFF_MAX_SECS, MAX_ATTEMPTS};
use crate::{sql_lit, OpClass, Pool, PoolError, TxConn};

/// The published payload schema. Versioned, and in the payload, so a receiver
/// writes a verifier against a name rather than against a sample.
pub const PAYLOAD_SCHEMA: &str = "ordo.attestation/1";

/// `plan-runtime.md` R3's worker slot. `<subsystem>.<verb>`, `'static`,
/// simultaneously a metric label, a boot line and a `/health/deep` key.
pub const DELIVER_SLOT: &str = "attest.deliver";

/// One sink per space, and the primary key says so.
///
/// §7 layer 2 nominates *an* endpoint, singular. Keeping it singular is what
/// makes "the allowlist is exactly the owner-signed destination" true by
/// construction rather than by a join — the general multi-sink family is the
/// post-deployment egress rail and will carry its own allowlist table.
pub const ATTEST_SINK_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$attestsinks\" ( \
  \"space\" text PRIMARY KEY, \
  \"destination\" text NOT NULL, \
  \"owner_key_id\" text NOT NULL, \
  \"owner_key\" text NOT NULL, \
  \"destination_sig\" bytea NOT NULL, \
  \"secret\" text NOT NULL, \
  \"created_at\" bigint NOT NULL, \
  \"cursor\" bigint NOT NULL DEFAULT 0 \
); \
ALTER TABLE \"$attestsinks\" ADD COLUMN IF NOT EXISTS \"start_known\" boolean NOT NULL DEFAULT true";

/// The outbox. Shaped after `$triggerruns`; see the module
/// doc. `waits`, `away_since` and `away_kind` count the tries that found a
/// database away ([`Away`]), apart from `attempts`, which are the
/// destination's. `seq` is the order the rows were written in, which is the
/// order one space's heads are delivered in. `claimed_by` and `claimed_until`
/// are a claim's token and its end, by the database's clock.
pub const ATTEST_DELIVERY_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$attestdeliveries\" ( \
  \"space\" text NOT NULL, \
  \"upto\" bigint NOT NULL, \
  \"attempts\" int NOT NULL DEFAULT 0, \
  \"next_attempt\" bigint NOT NULL DEFAULT 0 \
); \
ALTER TABLE \"$attestdeliveries\" ADD COLUMN IF NOT EXISTS \"head\" bytea NOT NULL DEFAULT ''; \
ALTER TABLE \"$attestdeliveries\" ADD COLUMN IF NOT EXISTS \"waits\" int NOT NULL DEFAULT 0; \
ALTER TABLE \"$attestdeliveries\" ADD COLUMN IF NOT EXISTS \"away_since\" bigint; \
ALTER TABLE \"$attestdeliveries\" ADD COLUMN IF NOT EXISTS \"away_kind\" text; \
ALTER TABLE \"$attestdeliveries\" ADD COLUMN IF NOT EXISTS \"claimed_by\" text; \
ALTER TABLE \"$attestdeliveries\" ADD COLUMN IF NOT EXISTS \"claimed_until\" bigint; \
ALTER TABLE \"$attestdeliveries\" ADD COLUMN IF NOT EXISTS \"seq\" \
  bigint GENERATED BY DEFAULT AS IDENTITY; \
ALTER TABLE \"$attestdeliveries\" DROP CONSTRAINT IF EXISTS \"$attestdeliveries_pkey\"; \
CREATE UNIQUE INDEX IF NOT EXISTS \"$attestdeliveries_position_head\" \
  ON \"$attestdeliveries\" (\"space\", \"upto\", \"head\")";

/// Where a delivery goes when it has run out of attempts. Visible on the ops
/// surface; the row keeps the destination so an operator reading it does not
/// have to join against a sink that may since have been re-pointed.
pub const ATTEST_DEADLETTER_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$attestdeadletters\" ( \
  \"space\" text NOT NULL, \
  \"upto\" bigint NOT NULL, \
  \"destination\" text NOT NULL, \
  \"attempts\" int NOT NULL, \
  \"at\" bigint NOT NULL, \
  \"reason\" text NOT NULL \
); \
ALTER TABLE \"$attestdeadletters\" ADD COLUMN IF NOT EXISTS \"head\" bytea NOT NULL DEFAULT ''; \
ALTER TABLE \"$attestdeadletters\" DROP CONSTRAINT IF EXISTS \"$attestdeadletters_pkey\"; \
CREATE UNIQUE INDEX IF NOT EXISTS \"$attestdeadletters_position_head\" \
  ON \"$attestdeadletters\" (\"space\", \"upto\", \"head\")";

/// Create the three tables.
///
/// A worker's tables, so this follows `prune::ensure_tables` and
/// `cadence::ensure_tables` rather than going into
/// `Pool::ensure_platform_tables` — `plan-runtime.md` R3 §3.7 argues at
/// length that a table only workers use belongs in the supervisor's bootstrap
/// and not in every process that opens a pool. The retry-once shape is copied
/// for the reason it exists there: `CREATE TABLE IF NOT EXISTS` is not
/// race-free between two booting replicas.
pub async fn ensure_tables(pool: &Pool) -> Result<(), PoolError> {
    for ddl in [ATTEST_SINK_DDL, ATTEST_DELIVERY_DDL, ATTEST_DEADLETTER_DDL] {
        if pool.rows(ddl).await.is_err() {
            pool.rows(ddl).await?;
        }
    }
    Ok(())
}

/// Nominate a destination for a space.
///
/// The caller has already parsed and canonicalised the URL through
/// `ordo_egress::HttpsUrl` — this function takes the canonical form so that
/// the bytes stored, the bytes verified and the bytes the owner signed are
/// the same string by construction rather than by two parsers agreeing.
///
/// `ON CONFLICT … DO UPDATE`: re-pointing a sink is a legitimate act (an
/// endpoint moves), and it is owner-gated, step-up gated and recorded. The
/// cursor is **preserved** across a re-point, because the deliveries already
/// made were made, and resetting it would replay the whole series at a new
/// receiver as though it had been watching.
///
/// The sink is in the control database, `pool`. `chain` is the database the
/// space's own chain and its `$attestations` are in, which for a tenant is
/// its own. `None` is one that could not be reached: the destination is set all
/// the same, and where its series starts is read at the first signing
/// ([`settle_start`]).
#[allow(clippy::too_many_arguments)]
pub async fn register_sink(
    pool: &Pool,
    chain: Option<&Pool>,
    space: &SpaceId,
    canonical_url: &str,
    owner_key_id: &str,
    owner_key: &str,
    destination_sig: &[u8],
    secret_hex: &str,
    now: u64,
) -> Result<AttestSink, SinkRefusal> {
    let sink = AttestSink {
        space: space.clone(),
        destination: canonical_url.to_string(),
        owner_key_id: owner_key_id.to_string(),
        owner_key: owner_key.to_string(),
        destination_sig: destination_sig.to_vec(),
        secret: secret_hex.to_string(),
        created_at: now,
        cursor: 0,
        start_known: false,
    };
    // Before anything is stored. A destination the platform cannot verify is
    // a destination the platform must not hold, because holding it is what
    // makes a later "we had a signature" claim possible.
    sink.verify_destination()?;

    // Start watching from now. See the module doc: backfilling would hand a
    // receiver signed heads for a window it was not watching.
    let start = match chain {
        Some(chain) => match start_of(chain, space).await {
            Ok(start) => Some(start),
            // The database the sink is stored in too: nothing can be set.
            Err(e) if chain.same_database(pool) => return Err(SinkRefusal::Egress(e.to_string())),
            Err(_) => None,
        },
        None => None,
    };

    pool.rows(&format!(
        "INSERT INTO \"$attestsinks\" (\"space\", \"destination\", \"owner_key_id\", \
         \"owner_key\", \"destination_sig\", \"secret\", \"created_at\", \"cursor\", \
         \"start_known\") \
         VALUES ({}, {}, {}, {}, {}, {}, {}, {}, {}) \
         ON CONFLICT (\"space\") DO UPDATE SET \
           \"destination\" = EXCLUDED.\"destination\", \
           \"owner_key_id\" = EXCLUDED.\"owner_key_id\", \
           \"owner_key\" = EXCLUDED.\"owner_key\", \
           \"destination_sig\" = EXCLUDED.\"destination_sig\", \
           \"secret\" = EXCLUDED.\"secret\", \
           \"created_at\" = EXCLUDED.\"created_at\"",
        sql_lit(&space.0),
        sql_lit(canonical_url),
        sql_lit(owner_key_id),
        sql_lit(owner_key),
        ordo_crypto::sealed::bytea_lit(destination_sig),
        sql_lit(secret_hex),
        now,
        start.unwrap_or(0),
        start.is_some(),
    ))
    .await
    .map_err(|e| SinkRefusal::Egress(e.to_string()))?;

    read_sink(pool, space)
        .await
        .map_err(|e| SinkRefusal::Egress(e.to_string()))?
        .ok_or(SinkRefusal::NoSink)
}

/// Where a new sink's series starts: the latest attestation. A database that
/// was never signed in has no table of them, and starts at 0.
async fn start_of(chain: &Pool, space: &SpaceId) -> Result<u64, PoolError> {
    match crate::cadence::latest_attestation(chain, space).await {
        Ok(latest) => Ok(latest.map_or(0, |a| a.upto)),
        Err(e) if e.is_missing_table() => Ok(0),
        Err(e) => Err(e),
    }
}

/// Read where the series of `space` starts, when its database could not be
/// reached as its destination was set. Before the space is signed: what is
/// signed next is the first thing its receiver gets.
pub async fn settle_start(pool: &Pool, chain: &Pool, space: &SpaceId) -> Result<(), PoolError> {
    match read_sink(pool, space).await? {
        Some(sink) if !sink.start_known => {}
        _ => return Ok(()),
    }
    let start = start_of(chain, space).await?;
    pool.rows(&format!(
        "UPDATE \"$attestsinks\" SET \"cursor\" = {start}, \"start_known\" = true \
         WHERE \"space\" = {} AND NOT \"start_known\"",
        sql_lit(&space.0)
    ))
    .await
    .map(|_| ())
}

const SINKS: &str = "$attestsinks";
const DELIVERIES: &str = "$attestdeliveries";
const DEAD_LETTERS: &str = "$attestdeadletters";

/// Stop delivering. Returns whether there was one.
///
/// Deregistration is the supported way to stop — explicit, attributable, and
/// the same shape `triggers.rs` gives a listener. Outstanding outbox rows are
/// removed with it: a delivery to a destination the owner has withdrawn is
/// not a delivery anybody wants completed.
pub async fn deregister_sink(pool: &Pool, space: &SpaceId) -> Result<bool, PoolError> {
    clear(pool, space, &[SINKS, DELIVERIES]).await
}

/// Delete what `tables` hold of `space`, and answer whether the first held
/// anything.
///
/// One transaction, and the sink goes first. [`enqueue_due`] holds the sink's
/// row while it writes the outbox, and a failed delivery moves to the dead
/// letters only from its outbox row ([`fail_delivery`]), so each either
/// commits before the delete that follows and is deleted by it, or finds its
/// row gone and writes nothing.
async fn clear(pool: &Pool, space: &SpaceId, tables: &[&str]) -> Result<bool, PoolError> {
    let tx = pool.begin_for(OpClass::AddressedWrite).await?;
    let mut first = None;
    for table in tables {
        let gone = tx
            .rows(&format!(
                "DELETE FROM \"{table}\" WHERE \"space\" = {} RETURNING 1",
                sql_lit(&space.0)
            ))
            .await?;
        first.get_or_insert(!gone.is_empty());
    }
    tx.commit().await?;
    Ok(first.unwrap_or(false))
}

const SINK_SPACES: &str = "SELECT \"space\" FROM \"$attestsinks\" ORDER BY \"space\"";

/// Every space that has a sink, in order. The attestation writer signs the
/// tenants this names and visits no other.
pub async fn sink_spaces(pool: &Pool) -> Result<Vec<SpaceId>, PoolError> {
    match pool.rows(SINK_SPACES).await {
        Ok(rows) => Ok(spaces_of(rows)),
        Err(e) if e.is_missing_table() => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// [`sink_spaces`], in a transaction, which a missing table would end.
pub(crate) async fn sink_spaces_in(tx: &TxConn) -> Result<Vec<SpaceId>, PoolError> {
    if !tx.table_exists(SINKS).await? {
        return Ok(Vec::new());
    }
    Ok(spaces_of(tx.rows(SINK_SPACES).await?))
}

fn spaces_of(rows: Vec<crate::TextRow>) -> Vec<SpaceId> {
    rows.into_iter()
        .filter_map(|r| r.into_iter().next().flatten())
        .map(SpaceId)
        .collect()
}

/// Forget an erased space: its sink, its waiting deliveries and its dead
/// letters. They are in the control database, which erasing a tenant's own
/// database does not reach. A delivery still in hand writes nothing after
/// this.
pub async fn forget(pool: &Pool, space: &SpaceId) -> Result<(), PoolError> {
    let tables = tables_there(pool).await?;
    clear(pool, space, &tables).await.map(|_| ())
}

/// Every space the control database holds anything for: a sink, a waiting
/// delivery or a dead letter.
pub async fn known_spaces(pool: &Pool) -> Result<Vec<SpaceId>, PoolError> {
    let each: Vec<String> = tables_there(pool)
        .await?
        .iter()
        .map(|t| format!("SELECT \"space\" FROM \"{t}\""))
        .collect();
    if each.is_empty() {
        return Ok(Vec::new());
    }
    Ok(pool
        .rows(&each.join(" UNION "))
        .await?
        .into_iter()
        .filter_map(|r| r.into_iter().next().flatten())
        .map(SpaceId)
        .collect())
}

/// Those of the three tables that exist: a deployment that never set up
/// attestation has none.
async fn tables_there(pool: &Pool) -> Result<Vec<&'static str>, PoolError> {
    let mut there = Vec::new();
    for table in [SINKS, DELIVERIES, DEAD_LETTERS] {
        if pool.table_exists(table).await? {
            there.push(table);
        }
    }
    Ok(there)
}

/// Fan attestations at or after the sink's cursor into the outbox, then
/// advance the cursor.
///
/// The insert and the cursor commit together, under the sink's row lock. A
/// sink that is gone by then takes no row (an erased space gets none), and a
/// cursor that moved meanwhile (a restore, another replica) is read again.
///
/// The sink and the outbox are in the control database, `pool`; the
/// attestations are read from `chain`, the database the space's chain is in.
pub async fn enqueue_due(
    pool: &Pool,
    chain: &Pool,
    space: &SpaceId,
    now: u64,
) -> Result<usize, PoolError> {
    let mut cursor = match read_sink(pool, space).await? {
        Some(sink) if sink.start_known => sink.cursor,
        _ => return Ok(0),
    };
    // The cursor is still the window, and it is still at-least-once: what
    // R2e adds is two filters inside it (`orphan-checkpoints` applied to the
    // outbound side).
    //
    // - **A head the chain no longer holds at that position is not sent.**
    //   The orphan is kept as evidence of what was signed; it is not a
    //   statement about this chain any more, and re-delivering it would tell
    //   a receiver the deployment still stands behind it.
    // - **A dead letter is not resurrected.** It ran out of attempts under
    //   its own `(upto, head)`, and the operator's remedy is the ops
    //   surface, not a silent retry the next time the window reopens.
    //
    // What makes a *reused* position reach the receiver is the cursor going
    // back: `undo::record_restore` sets it to `restored_from + 1`, so the
    // window covers the positions the restore rewound through and the new
    // heads there are fanned out beside the old rows rather than instead of
    // them. That is why the outbox is keyed `(space, upto, head)`.
    let mut queued = 0;
    let mut after: Option<Attestation> = None;
    loop {
        let page =
            crate::cadence::attestations_after(chain, space, cursor, after.as_ref(), PAGE).await?;
        let Some(last) = page.last().cloned() else {
            return Ok(queued);
        };
        let full = page.len() == PAGE;
        let pending = to_send(pool, chain, space, page).await?;
        if !pending.is_empty() {
            match put_in_outbox(pool, space, &pending, cursor, now).await? {
                Window::Moved(to) => {
                    cursor = to;
                    queued += pending.len();
                }
                Window::Other(to) => {
                    cursor = to;
                    after = None;
                    continue;
                }
                Window::Gone => return Ok(queued),
            }
        }
        if !full {
            return Ok(queued);
        }
        after = Some(last);
    }
}

/// Attestations read in one statement. All of them are read, page by page, so
/// this changes only what one statement carries.
const PAGE: usize = 200;

/// What of `page` is sent: a head the chain holds, and that no dead letter
/// has given up on. A *pending* row needs no such question: the insert's `ON
/// CONFLICT` absorbs a repeat, and a landed delivery leaves no row because
/// the receiver holds the record.
async fn to_send(
    pool: &Pool,
    chain: &Pool,
    space: &SpaceId,
    page: Vec<Attestation>,
) -> Result<Vec<Attestation>, PoolError> {
    let (Some(first), Some(last)) = (page.first(), page.last()) else {
        return Ok(page);
    };
    let dead: Vec<(u64, ChainHash)> = pool
        .rows(&format!(
            "SELECT \"upto\", \"head\" FROM \"$attestdeadletters\" \
             WHERE \"space\" = {} AND \"upto\" BETWEEN {} AND {}",
            sql_lit(&space.0),
            first.upto,
            last.upto
        ))
        .await?
        .iter()
        .filter_map(|r| {
            let upto = r.first()?.as_deref()?.parse().ok()?;
            Some((upto, chain_hash_of(r.get(1).and_then(|c| c.as_ref()))?))
        })
        .collect();
    let records: Vec<(u64, ChainHash)> = page.iter().map(|a| (a.upto, a.head)).collect();
    let current = crate::undo::are_current(crate::undo::Db::Pool(chain), space, &records).await?;
    Ok(page
        .into_iter()
        .zip(current)
        .filter(|(a, current)| *current && !dead.contains(&(a.upto, a.head)))
        .map(|(a, _)| a)
        .collect())
}

/// What became of the window [`put_in_outbox`] was given.
enum Window {
    /// The rows are in the outbox and the cursor is here.
    Moved(u64),
    /// Nothing was written: the cursor is somewhere else now.
    Other(u64),
    /// Nothing was written: there is no sink any more.
    Gone,
}

async fn put_in_outbox(
    pool: &Pool,
    space: &SpaceId,
    pending: &[Attestation],
    cursor: u64,
    now: u64,
) -> Result<Window, PoolError> {
    let sp = sql_lit(&space.0);
    let tx = pool.begin_for(OpClass::AddressedWrite).await?;
    let held = tx
        .rows(&format!(
            "SELECT \"cursor\" FROM \"$attestsinks\" WHERE \"space\" = {sp} FOR UPDATE"
        ))
        .await?;
    let at: Option<u64> = held
        .first()
        .and_then(|r| r.first())
        .and_then(|c| c.as_deref())
        .and_then(|s| s.parse().ok());
    let other = match at {
        None => Some(Window::Gone),
        Some(at) if at != cursor => Some(Window::Other(at)),
        Some(_) => None,
    };
    if let Some(other) = other {
        tx.rollback().await?;
        return Ok(other);
    }
    let rows: Vec<String> = pending
        .iter()
        .map(|a| format!("({sp}, {}, {}, {now})", a.upto, bytea_lit(&a.head.0)))
        .collect();
    tx.rows(&format!(
        "INSERT INTO \"$attestdeliveries\" (\"space\", \"upto\", \"head\", \"next_attempt\") \
         VALUES {} ON CONFLICT (\"space\", \"upto\", \"head\") DO NOTHING",
        rows.join(", ")
    ))
    .await?;
    let high = pending.iter().map(|a| a.upto).fold(cursor, u64::max);
    tx.rows(&format!(
        "UPDATE \"$attestsinks\" SET \"cursor\" = {high} WHERE \"space\" = {sp}"
    ))
    .await?;
    tx.commit().await?;
    Ok(Window::Moved(high))
}

/// One claimed delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    pub space: SpaceId,
    pub upto: u64,
    /// The head this delivery is for. Part of the key since R2e, because a
    /// position can carry a pre-restore head and a post-restore one, and
    /// they are two deliveries.
    pub head: ChainHash,
    pub attempts: i32,
    /// How often in a row a database it needs was away.
    pub waits: i32,
    /// Since when it has been, and which.
    pub away: Option<(Away, u64)>,
    /// The claim's token. What became of the delivery is written only while
    /// its row still carries this.
    pub claimed_by: ReservedBy,
    /// When the claim ends, by this process's own clock. Counted from before
    /// the claim was sent, so never later than the row says.
    pub ends: Instant,
}

/// Whose deliveries a claim takes.
#[derive(Debug, Clone, Copy)]
pub enum Whose<'a> {
    Only(&'a SpaceId),
    AllBut(&'a SpaceId),
}

/// What one claim may take.
#[derive(Debug, Clone, Copy)]
pub struct Room<'a> {
    pub whose: Whose<'a>,
    /// At most this many in all.
    pub n: usize,
    /// Only the oldest this many of one space's deliveries may be under way,
    /// on all replicas together. With 1, they arrive in order.
    pub per_space: usize,
    /// How long a claim lasts. One that was not settled by then is anybody's
    /// again: its process died. Longer than one delivery may take.
    pub held_for: Duration,
}

/// Claim deliveries that are due, within `room`. Between spaces, what was
/// tried least goes first, so a destination that fails does not put its
/// retries before another's first try.
///
/// **The bound for one space is in the table, and holds for every replica.**
/// A row may be claimed only while it is one of the oldest
/// [`Room::per_space`] its space has here. A row that is claimed, or waits
/// for its next try, keeps its place, so it holds back the newer ones of its
/// space and none of another's. It leaves by landing, or as a dead letter.
/// Nothing is ever written before a row that is here, so a count read a
/// moment ago errs only toward claiming less.
///
/// `FOR UPDATE SKIP LOCKED` and `attempts = attempts + 1` at claim time, both
/// copied from `triggers::claim_runs` — incrementing at claim rather than at
/// failure is what makes a worker that dies mid-delivery still count its
/// attempt, so a destination that reliably kills the worker still reaches the
/// dead-letter cut instead of looping forever. A claim is for
/// [`Room::held_for`] by the database's clock, which is what lets another
/// worker take it up, whatever its own clock says.
pub async fn claim_deliveries(
    pool: &Pool,
    now: u64,
    room: &Room<'_>,
) -> Result<Vec<Delivery>, PoolError> {
    if room.n == 0 {
        return Ok(Vec::new());
    }
    let whose = match room.whose {
        Whose::Only(s) => format!("\"space\" = {}", sql_lit(&s.0)),
        Whose::AllBut(s) => format!("\"space\" <> {}", sql_lit(&s.0)),
    };
    let (n, per_space) = (room.n, room.per_space);
    let claimed_by = ReservedBy::unique();
    let ends = Instant::now() + room.held_for;
    let rows = pool
        .rows(&format!(
            // A MATERIALIZED CTE so at most `n` are claimed whatever the
            // plan, as `ordo_pool::lease` says. The ranking is a CTE of its
            // own, because a window takes no row lock; whether a row is free
            // is asked where the rows are locked. The end is rounded up by a
            // second, because the clock is rounded down.
            "WITH \"t\" AS MATERIALIZED (SELECT {DB_NOW} AS \"now\"), \
             \"ranked\" AS ( \
               SELECT \"space\", \"upto\", \"head\", \
                 row_number() OVER (PARTITION BY \"space\" ORDER BY \"seq\") AS \"nth\" \
               FROM \"$attestdeliveries\" WHERE {whose}), \
             \"next\" AS MATERIALIZED ( \
               SELECT q.\"space\", q.\"upto\", q.\"head\" FROM \"$attestdeliveries\" AS q \
               JOIN \"ranked\" AS r ON q.\"space\" = r.\"space\" AND q.\"upto\" = r.\"upto\" \
                 AND q.\"head\" = r.\"head\" \
               WHERE r.\"nth\" <= {per_space} AND q.\"next_attempt\" <= {now} \
                 AND (q.\"claimed_until\" IS NULL \
                   OR q.\"claimed_until\" <= (SELECT \"now\" FROM \"t\")) \
               ORDER BY q.\"attempts\" + q.\"waits\", q.\"next_attempt\", q.\"space\", q.\"seq\" \
               LIMIT {n} FOR UPDATE OF q SKIP LOCKED) \
             UPDATE \"$attestdeliveries\" AS d SET \"attempts\" = d.\"attempts\" + 1, \
               \"claimed_by\" = {by}, \
               \"claimed_until\" = (SELECT \"now\" FROM \"t\") + {held} + 1 \
             FROM \"next\" WHERE d.\"space\" = \"next\".\"space\" AND d.\"upto\" = \"next\".\"upto\" \
               AND d.\"head\" = \"next\".\"head\" \
             RETURNING d.\"space\", d.\"upto\", d.\"attempts\", d.\"head\", d.\"waits\", \
               d.\"away_since\", d.\"away_kind\"",
            by = sql_lit(&claimed_by.0),
            held = room.held_for.as_secs(),
        ))
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let since = row
            .get(5)
            .and_then(|c| c.as_deref())
            .and_then(|s| s.parse().ok());
        out.push(Delivery {
            space: SpaceId(
                row.first()
                    .and_then(|c| c.clone())
                    .ok_or_else(|| PoolError::Db("delivery has no space".into()))?,
            ),
            upto: row
                .get(1)
                .and_then(|c| c.as_deref())
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| PoolError::Db("delivery has no position".into()))?,
            attempts: row
                .get(2)
                .and_then(|c| c.as_deref())
                .and_then(|s| s.parse().ok())
                .unwrap_or(1),
            head: chain_hash_of(row.get(3).and_then(|c| c.as_ref())).unwrap_or(ChainHash::GENESIS),
            waits: row
                .get(4)
                .and_then(|c| c.as_deref())
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            away: row
                .get(6)
                .and_then(|c| c.as_deref())
                .and_then(Away::of)
                .zip(since),
            claimed_by: claimed_by.clone(),
            ends,
        });
    }
    Ok(out)
}

/// The outbox row of `d`, while its claim is still this one. A claim that
/// ended and was taken again has another token, so its first sender, late,
/// matches nothing.
fn claimed_row(d: &Delivery) -> String {
    format!(
        "\"space\" = {} AND \"upto\" = {} AND \"head\" = {} AND \"claimed_by\" = {}",
        sql_lit(&d.space.0),
        d.upto,
        bytea_lit(&d.head.0),
        sql_lit(&d.claimed_by.0)
    )
}

/// A delivery landed. The row goes away; the receiver holds the record.
/// `false` when it was no longer this claim's, and then it is left alone.
pub async fn finish_delivery(pool: &Pool, d: &Delivery) -> Result<bool, PoolError> {
    let gone = pool
        .rows(&format!(
            "DELETE FROM \"$attestdeliveries\" WHERE {} RETURNING 1",
            claimed_row(d)
        ))
        .await?;
    Ok(!gone.is_empty())
}

/// What a failure did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failed {
    Retrying {
        at: u64,
    },
    DeadLettered,
    /// Nothing was written: the delivery is not this claim's any more. Its
    /// destination was removed, its space erased, or its claim ended and was
    /// taken again, while it was tried.
    Withdrawn,
}

/// Move `d` to the dead letters, if it is still this claim's. One statement
/// that starts from its outbox row, so a space that was erased gets none.
async fn give_up(
    pool: &Pool,
    d: &Delivery,
    attempts: i32,
    destination: &str,
    reason: &str,
    now: u64,
) -> Result<Failed, PoolError> {
    let moved = pool
        .rows(&format!(
            "WITH \"gone\" AS ( \
               DELETE FROM \"$attestdeliveries\" WHERE {} \
               RETURNING \"space\", \"upto\", \"head\"), \
             \"kept\" AS ( \
               INSERT INTO \"$attestdeadletters\" \
               (\"space\", \"upto\", \"head\", \"destination\", \"attempts\", \"at\", \"reason\") \
               SELECT \"space\", \"upto\", \"head\", {}, {attempts}, {now}, {} FROM \"gone\" \
               ON CONFLICT (\"space\", \"upto\", \"head\") DO NOTHING) \
             SELECT 1 FROM \"gone\"",
            claimed_row(d),
            sql_lit(destination),
            sql_lit(reason),
        ))
        .await?;
    Ok(if moved.is_empty() {
        Failed::Withdrawn
    } else {
        Failed::DeadLettered
    })
}

/// Put `d` back in the outbox, due `at`, if it is still this claim's.
async fn put_back(pool: &Pool, d: &Delivery, at: u64, set: &str) -> Result<Failed, PoolError> {
    let back = pool
        .rows(&format!(
            "UPDATE \"$attestdeliveries\" SET \"claimed_by\" = NULL, \"claimed_until\" = NULL, \
             \"next_attempt\" = {at}, {set} WHERE {} RETURNING 1",
            claimed_row(d)
        ))
        .await?;
    Ok(if back.is_empty() {
        Failed::Withdrawn
    } else {
        Failed::Retrying { at }
    })
}

/// A delivery did not land.
///
/// `retryable` comes from `ordo_egress::Refusal::retryable`, and passing it in
/// rather than re-deciding here is the point: a destination pin failure is not
/// a transient, and five retries of "your host resolves to 127.0.0.1" are five
/// more DNS queries to a name somebody chose. A non-retryable refusal
/// dead-letters on its **first** attempt.
pub async fn fail_delivery(
    pool: &Pool,
    d: &Delivery,
    destination: &str,
    reason: &str,
    retryable: bool,
    now: u64,
) -> Result<Failed, PoolError> {
    if !retryable || d.attempts >= MAX_ATTEMPTS {
        return give_up(pool, d, d.attempts, destination, reason, now).await;
    }
    let at = now + backoff_secs(d.attempts, BACKOFF_MAX_SECS);
    let set = "\"waits\" = 0, \"away_since\" = NULL, \"away_kind\" = NULL";
    put_back(pool, d, at, set).await
}

/// How long a delivery waits for a database it needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AwayWait {
    /// The longest wait between two tries, in seconds.
    pub retry_max: u64,
    /// How long the database may be away before the delivery is a dead
    /// letter, in seconds.
    pub give_up_after: u64,
}

/// Which database did not answer a delivery, so that it was not tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Away {
    /// The tenant's own.
    Tenant,
    /// The control database, which has the destination, where each tenant's
    /// database is, and the deployment's own history. Never a tenant's fault.
    Control,
}

impl Away {
    /// The stable word: a metric label, and the kind of the dead letter of a
    /// delivery that waited for [`AwayWait::give_up_after`].
    pub const fn kind(self) -> &'static str {
        match self {
            Away::Tenant => "tenant_database_away",
            Away::Control => "control_database_away",
        }
    }

    fn of(kind: &str) -> Option<Away> {
        [Away::Tenant, Away::Control]
            .into_iter()
            .find(|a| a.kind() == kind)
    }
}

/// A claimed delivery was never tried, because the database `which` did not
/// answer. The attempt its claim counted is given back: that outage is not
/// the destination's. It waits 2, 4, 8 seconds and on, and is a dead letter of
/// its own kind once that one database was away for too long.
#[allow(clippy::too_many_arguments)]
pub async fn postpone_delivery(
    pool: &Pool,
    d: &Delivery,
    which: Away,
    destination: &str,
    reason: &str,
    wait: AwayWait,
    now: u64,
) -> Result<Failed, PoolError> {
    let since = match d.away {
        Some((before, since)) if before == which => since,
        _ => now,
    };
    let kind = which.kind();
    let give_up_at = since.saturating_add(wait.give_up_after);
    let (attempts, waits) = ((d.attempts - 1).max(0), d.waits.saturating_add(1));
    if now >= give_up_at {
        let reason = format!("{kind}: {reason}");
        return give_up(pool, d, attempts, destination, &reason, now).await;
    }
    let at = (now + backoff_secs(waits, wait.retry_max)).min(give_up_at);
    let set = format!(
        "\"attempts\" = {attempts}, \"waits\" = {waits}, \"away_since\" = {since}, \
         \"away_kind\" = '{kind}'"
    );
    put_back(pool, d, at, &set).await
}

/// A delivery that ran out of attempts. The ops surface reads these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadLetter {
    pub space: SpaceId,
    pub upto: u64,
    pub destination: String,
    pub attempts: i32,
    pub at: u64,
    pub reason: String,
}

/// Every dead-lettered delivery for a space, oldest position first.
pub async fn dead_letters(pool: &Pool, space: &SpaceId) -> Result<Vec<DeadLetter>, PoolError> {
    let rows = pool
        .rows(&format!(
            "SELECT \"upto\", \"destination\", \"attempts\", \"at\", \"reason\" \
             FROM \"$attestdeadletters\" WHERE \"space\" = {} ORDER BY \"upto\"",
            sql_lit(&space.0)
        ))
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(DeadLetter {
            space: space.clone(),
            upto: row
                .first()
                .and_then(|c| c.as_deref())
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            destination: row.get(1).and_then(|c| c.clone()).unwrap_or_default(),
            attempts: row
                .get(2)
                .and_then(|c| c.as_deref())
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            at: row
                .get(3)
                .and_then(|c| c.as_deref())
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            reason: row.get(4).and_then(|c| c.clone()).unwrap_or_default(),
        });
    }
    Ok(out)
}

/// The newest dead-lettered deliveries across every space, newest first, at
/// most `limit`, and how many there are in all. For the deployment owner's
/// supervisor overview, which lists them beside the trigger dead letters.
/// A deployment that never set up attestation has no table, and answers
/// none.
pub async fn recent_dead_letters(
    pool: &Pool,
    limit: usize,
) -> Result<(u64, Vec<DeadLetter>), PoolError> {
    if !pool.table_exists("$attestdeadletters").await? {
        return Ok((0, Vec::new()));
    }
    let total = pool
        .rows("SELECT count(*) FROM \"$attestdeadletters\"")
        .await?
        .first()
        .and_then(|r| r[0].as_deref())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let rows = pool
        .rows(&format!(
            "SELECT \"space\", \"upto\", \"destination\", \"attempts\", \"at\", \"reason\" \
             FROM \"$attestdeadletters\" ORDER BY \"at\" DESC, \"space\", \"upto\" DESC \
             LIMIT {limit}"
        ))
        .await?;
    let num = |row: &Vec<Option<String>>, i: usize| -> u64 {
        row.get(i)
            .and_then(|c| c.as_deref())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    };
    let recent = rows
        .iter()
        .map(|row| DeadLetter {
            space: SpaceId(row.first().and_then(|c| c.clone()).unwrap_or_default()),
            upto: num(row, 1),
            destination: row.get(2).and_then(|c| c.clone()).unwrap_or_default(),
            attempts: num(row, 3) as i32,
            at: num(row, 4),
            reason: row.get(5).and_then(|c| c.clone()).unwrap_or_default(),
        })
        .collect();
    Ok((total, recent))
}

/// How many deliveries are waiting, and how many have given up. The two
/// numbers `/health/deep` shows.
pub async fn outbox_depth(pool: &Pool) -> Result<(u64, u64), PoolError> {
    let count = |sql: &str| -> String { sql.to_string() };
    let pending = pool
        .rows(&count("SELECT count(*) FROM \"$attestdeliveries\""))
        .await?;
    let dead = pool
        .rows(&count("SELECT count(*) FROM \"$attestdeadletters\""))
        .await?;
    let read = |rows: &[crate::TextRow]| -> u64 {
        rows.first()
            .and_then(|r| r.first())
            .and_then(|c| c.as_deref())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    };
    Ok((read(&pending), read(&dead)))
}

/// The published payload, `ordo.attestation/1`.
///
/// Deterministic: `serde_json::Map` is a `BTreeMap`, so keys are emitted in
/// sorted order and two renderings of one attestation are byte-identical.
/// That matters because the bytes are inside the transport MAC — a payload
/// whose serialisation wobbled would produce a signature the receiver could
/// not reproduce from what they stored.
///
/// The fields, and why each is owed:
///
/// | field | why |
/// |---|---|
/// | `schema` | a receiver writes a verifier against a name, not a sample |
/// | `space`, `upto`, `head`, `at` | the four values inside the Ed25519 signature — a receiver reconstructs `signedBytes` from them |
/// | `keyId`, `signature` | *cannot forge* |
/// | `signedBytes` | the exact preimage, hex. Redundant on purpose: a receiver who gets the length-prefixing wrong finds out by comparison rather than by a failed verification they will blame on the key |
/// | `destinationKeyId` | *cannot redirect*, and the fingerprint whose change is a receiver's TOFU signal |
/// | `cadence` | *cannot omit undetectably* — the next delivery's due bound, in the payload, so silence is alarmable without reading the docs |
/// | `verifiableFrom` | the chain's first retained index, so a receiver knows what a `chainProof` could still cover. Outside the signature, exactly as layer 1's is, and for the identical reason: an unsigned floor cannot make anyone *accept* anything |
pub fn payload(
    a: &Attestation,
    sink: &AttestSink,
    policy: &LogPolicy,
    verifiable_from: u64,
) -> Vec<u8> {
    let signed = Attestation::signed_bytes(&a.space, a.upto, a.head, a.at);
    let doc = serde_json::json!({
        "schema": PAYLOAD_SCHEMA,
        "space": a.space.0,
        "upto": a.upto,
        "head": hex(&a.head.0),
        "at": a.at.0,
        "keyId": a.key_id,
        "signature": hex(&a.signature),
        "signedBytes": hex(&signed),
        "destinationKeyId": sink.owner_key_id,
        "cadence": {
            "everyCommands": policy.attest_every,
            "orSeconds": policy.attest_or.as_secs(),
        },
        "verifiableFrom": verifiable_from,
    });
    serde_json::to_vec(&doc).expect("a json document built from owned values")
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use ordo_commandlog::{ChainHash, Ed25519Signer, Signer, Timestamp};

    fn owner() -> Ed25519Signer {
        Ed25519Signer::from_seed("owner-2026", &[7u8; 32])
    }

    fn sink(space: &SpaceId, url: &str) -> AttestSink {
        let o = owner();
        AttestSink {
            space: space.clone(),
            destination: url.to_string(),
            owner_key_id: o.key_id().to_string(),
            owner_key: o.verifier().public_hex(),
            destination_sig: o.sign(&consent_bytes(space, url)),
            secret: "00ff".into(),
            created_at: 0,
            cursor: 0,
            start_known: true,
        }
    }

    #[test]
    fn an_owner_signed_destination_verifies() {
        let s = sink(&SpaceId("acme".into()), "https://hooks.example.com/attest");
        assert_eq!(s.verify_destination(), Ok(()));
    }

    #[test]
    fn rewriting_the_destination_breaks_the_signature() {
        // The hostile-platform test, at the unit level: change the column,
        // keep everything else, and the delivery path refuses.
        let mut s = sink(&SpaceId("acme".into()), "https://hooks.example.com/attest");
        s.destination = "https://attacker.example.net/attest".into();
        assert_eq!(s.verify_destination(), Err(SinkRefusal::NotSigned));
    }

    #[test]
    fn a_signature_for_one_space_does_not_move_to_another() {
        // The reason the space is inside `consent_bytes`. An owner of two
        // spaces would otherwise have signed a destination for both.
        let a = sink(&SpaceId("acme".into()), "https://hooks.example.com/attest");
        let moved = AttestSink {
            space: SpaceId("other".into()),
            ..a
        };
        assert_eq!(moved.verify_destination(), Err(SinkRefusal::NotSigned));
    }

    #[test]
    fn the_consent_domain_is_not_a_checkpoint() {
        // Cross-protocol: an owner signature is not interchangeable with any
        // other signed material in the platform.
        let space = SpaceId("acme".into());
        let c = consent_bytes(&space, "https://hooks.example.com/attest");
        let cp =
            ordo_commandlog::Checkpoint::signed_bytes(&space, 1, ChainHash::GENESIS, Timestamp(0));
        assert_ne!(c, cp);
        assert!(c.starts_with(&(CONSENT_DOMAIN.len() as u64).to_be_bytes()));
    }

    #[test]
    fn consent_parts_are_length_prefixed_so_they_cannot_slide() {
        assert_ne!(
            consent_bytes(&SpaceId("ab".into()), "https://x/"),
            consent_bytes(&SpaceId("a".into()), "bhttps://x/")
        );
    }

    #[test]
    fn the_payload_is_deterministic_and_carries_the_preimage() {
        let space = SpaceId("acme".into());
        let s = sink(&space, "https://hooks.example.com/attest");
        let a = Attestation {
            space: space.clone(),
            upto: 4242,
            head: ChainHash([0xab; 32]),
            at: Timestamp(1_757_000_000),
            key_id: "cp-2026".into(),
            signature: vec![0x11; 64],
        };
        let one = payload(&a, &s, &LogPolicy::DEFAULT, 40);
        assert_eq!(one, payload(&a, &s, &LogPolicy::DEFAULT, 40));

        let doc: serde_json::Value = serde_json::from_slice(&one).unwrap();
        assert_eq!(doc["schema"], PAYLOAD_SCHEMA);
        assert_eq!(doc["upto"], 4242);
        assert_eq!(doc["verifiableFrom"], 40);
        assert_eq!(doc["destinationKeyId"], "owner-2026");
        assert_eq!(doc["cadence"]["everyCommands"], 1000);
        assert_eq!(doc["cadence"]["orSeconds"], 3600);

        // A receiver reconstructing the preimage from the four fields must
        // get the bytes the platform signed. This is the assertion that makes
        // `signedBytes` a cross-check rather than a courtesy.
        let rebuilt = Attestation::signed_bytes(
            &space,
            4242,
            ChainHash([0xab; 32]),
            Timestamp(1_757_000_000),
        );
        assert_eq!(doc["signedBytes"], hex(&rebuilt));
    }
}
