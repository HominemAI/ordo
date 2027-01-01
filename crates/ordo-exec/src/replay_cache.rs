//! The durable replay cache, checklist 8q.
//!
//! `MemoryReplayCache` is correct for one node and **wrong for more than
//! one**, in a way that fails silently: two replicas hold two maps, so a
//! retry that lands on the other one misses, executes, and the "exactly
//! once" promise degrades to "at least once" with nothing to observe. It
//! does not survive a restart either — the same degradation, once per
//! deploy.
//!
//! Everything structural here is already ruled in
//! [`ordo_api::idempotency`]'s module documentation, down to the statements;
//! this is that design built, and the notes below are only the places where
//! building it decided something the design left open.
//!
//! # `claim` is one statement, and the constraint is the mutual exclusion
//!
//! ```sql
//! INSERT INTO "$idempotency" (…, state, reserved_at) VALUES (…, 'pending', now())
//! ON CONFLICT ("$space", principal, op, key) DO UPDATE
//!   SET reserved_at = now(), fingerprint = EXCLUDED.fingerprint
//!   WHERE ("$idempotency".state = 'pending'
//!          AND "$idempotency".reserved_at < now() - interval '…')
//!      OR (NOT "$idempotency".permanent
//!          AND coalesce("$idempotency".stored_at, "$idempotency".reserved_at)
//!              < now() - interval '…')
//! RETURNING 1
//! ```
//!
//! A returned row means this caller holds the reservation: it inserted, or
//! it took over one whose holder had gone quiet past the timeout, or it took
//! a row whose answer is past the window ([`WINDOW`]) and is not permanent.
//! **No row returned means the key is taken**, and only then does this read the
//! row to answer `Hit` / `InFlight` / `Mismatch` / `Applied`.
//!
//! A `SELECT` followed by an `INSERT` would be the Z-012 race one layer
//! down: two callers both see nothing, both insert, one gets a constraint
//! violation it must then interpret. The unique index is what makes the
//! decision, in the same statement that acts on it.
//!
//! The stale takeover is a **predicate on the conflicting row** rather than
//! a second statement, for the same reason: between a `SELECT` that finds a
//! stale reservation and an `UPDATE` that takes it, another caller can take
//! it too, and both would execute.
//!
//! # The key is stored as its hash
//!
//! `"key"` has the SHA-256 of the client's `Idempotency-Key` in hex, and
//! `"key_version"` says so ([`ordo_pool::stored_key`], which `$replay` uses
//! too).
//!
//! # Responses are sealed at rest
//!
//! A replay cache is a **plaintext mirror of every write response** — the
//! written row, post-defaults, sealed fields included, because the response
//! is what the caller saw after the executor opened them. Keeping that in
//! cleartext beside the data it was sealed away from would undo the sealing
//! for anything a caller ever wrote and retried. So the body is sealed
//! under the space's own key before it is stored, with the entity/field
//! binding `$idempotency:response` — a pseudo-entity, disjoint from every
//! real field's AAD, so a stored response cannot be swapped for a column's
//! payload or the reverse.
//!
//! **A response keeps the epoch it is sealed under.** A re-seal pass moves it
//! and `ordo keys destroy` counts it ([`crate::reseal::Population::Answers`]),
//! because one that does not open cannot be given again: the write was made, so
//! it is not run again, and the caller is told `InFlight` until the window is
//! over. [`PgReplayCache::put`] seals inside its transaction, as an ordinary
//! write does, so a destruction waits for it.
//!
//! # The window
//!
//! A response is given again for [`WINDOW`]. What its row is after that depends
//! on the key's binding ([`KeyBinding`]):
//!
//! - **Until expiry.** It is no answer: a request with its key reserves it as a
//!   key nobody sent, whether or not the row is still there or its response
//!   opens. [`forget_expired`] deletes it.
//! - **Permanent**, the key of an op that creates and of every platform op. It is never reserved again:
//!   the same payload is `Applied`, another one is a `Mismatch`.
//!   [`forget_expired`] drops its sealed response and keeps the row, so no pass
//!   has anything to move for it and it keeps no epoch.
//!
//! The host's `answers.sweep` job calls [`forget_expired`] for every database.
//!
//! The `$replay` journal is not touched: a write of the program that committed
//! is answered `idempotency_applied` however old its key is, whatever its
//! binding. So a function is all that runs again past the window.
//!
//! # What may still run twice
//!
//! The call that made a reservation keeps it alive while it runs
//! ([`ReplayCache::keep`], [`RESERVATION`]). The effect commits before the key is
//! marked. Where the mark is never made (the server stopped in between, the
//! caller hung up, or the statement that marks the key failed), the reservation
//! says nothing of the effect, and after the timeout the next caller takes it.
//!
//! The same can happen while the first call still runs. Its server is cut off
//! from this database for longer than the timeout, so no refresh arrives, and
//! another server takes the key and runs the op at the same time. The first
//! call's answer is then not stored, its caller still gets it, and the log warns
//! ([`ReplayCache::put`]).
//!
//! In both cases a write of the program is still answered by `$replay`. A
//! platform op or a function runs twice.
//!
//! # What this does NOT do, stated rather than discovered later
//!
//! - **`put` does not commit inside the write's transaction — by ruling,
//!   not by omission** (`docs/plan-idempotency.md` §2, owner-approved
//!   2026-09-06). The trait receives no transaction and runs after the
//!   executor has returned, and it will keep doing so. What that leaves
//!   open is **not a re-execution**: the effect's own transaction carries
//!   the `$replay` journal with it
//!   ([`crate::TxConn::claim_lease`] / [`crate::TxConn::complete_lease`]),
//!   so commit publishes the effect and the record of it or neither. A
//!   retry re-claims at the door, hands its lease to the executor, and the
//!   executor's in-transaction read answers `Applied`: the attempt rolls
//!   back untouched and the router **answers instead of executing**.
//!
//!   What a crash between that commit and this `put` loses is the
//!   **verbatim response body**, and only that. The retry is told so, in
//!   the field machines read: `idempotency_applied` (409, terminal) —
//!   *the effect committed, its body went with the process that ran it,
//!   stop retrying*. Nothing re-executes; nothing lies.
//!
//!   Folding `put` in was audited and **rejected**, for two costs it
//!   cannot avoid. Sealing takes a [`KeyProvider`] release, and inside the
//!   transaction it would have to *succeed before the effect could commit*
//!   — a custody outage would then stop every write, where today it loses
//!   only a replay convenience. And the per-space append lock is
//!   transaction-scoped, so any statement placed after the chain append
//!   runs with it held: an unbounded `INSERT` there (a `whole` read's
//!   response is the object graph) is precisely the widening
//!   `implementation.md` names as the write path's failure mode. Measured,
//!   not assumed — `ordo-host/tests/lock_wait.rs` puts a number on what
//!   the section costs and on what the journal's own UPDATE would cost if
//!   it were moved into it.
//! - **`KeyBinding::Permanent` is not a column on the created row.** It is one
//!   here, so the key stays bound when the row it created is deleted.

use std::time::Duration;

use crate::route::{PoolResolver, SinglePool};
use crate::{FaultClass, Pool, PoolError};
use ordo_api::idempotency::{
    keep_every, KeyBinding, ReplayCache, ReplayClaim, ReplayKey, RequestFingerprint, ReservedBy,
    StoredResponse,
};
use ordo_crypto::custody::{KeyProvider, Purpose, SpaceId};
use ordo_env::{Number, Unit};
use ordo_pool::stored_key::{matches_sql, stored_key, stored_keys};

/// DDL for the store. A platform table, like `$commandlog` and
/// `$sealedpayload`, so it is created at boot rather than generated.
///
/// The last statement converts the rows of an earlier Ordo, which have the
/// key's text, to version 1 of [`ordo_pool::stored_key`], as
/// [`ordo_pool::REPLAY_DDL`] does and for its reasons. `"key_version"` is 0 on
/// those alone, so a second run finds none.
///
/// `"sealed_version"` is the version of the key that `"response"` was sealed
/// at. It is `"key_version"` but on a converted row, which keeps 0: its answer
/// was sealed at the key's text, and the database cannot seal it again. A retry
/// has the text and opens it. A re-seal pass has only the row and leaves it
/// ([`crate::reseal`]). Like any answer it is dropped past [`WINDOW`], whatever
/// the key's binding, so none of them stays.
pub const IDEMPOTENCY_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS "$idempotency" (
    "$space"      text        NOT NULL,
    "principal"   text        NOT NULL,
    "op"          text        NOT NULL,
    "key"         text        NOT NULL,
    "fingerprint" text        NOT NULL,
    "state"       text        NOT NULL,
    "status"      int,
    "response"    bytea,
    "reserved_at" timestamptz NOT NULL,
    "stored_at"   timestamptz,
    "permanent"   boolean     NOT NULL DEFAULT false,
    "reserved_by"      text,
    "key_version"    smallint NOT NULL DEFAULT 0,
    "sealed_version" smallint NOT NULL DEFAULT 0,
    PRIMARY KEY ("$space", "principal", "op", "key")
);
ALTER TABLE "$idempotency" ADD COLUMN IF NOT EXISTS "permanent" boolean NOT NULL DEFAULT false;
ALTER TABLE "$idempotency" ADD COLUMN IF NOT EXISTS "reserved_by" text;
ALTER TABLE "$idempotency" ADD COLUMN IF NOT EXISTS "key_version" smallint NOT NULL DEFAULT 0;
ALTER TABLE "$idempotency" ADD COLUMN IF NOT EXISTS "sealed_version" smallint NOT NULL DEFAULT 0;
CREATE INDEX IF NOT EXISTS "$idempotency_sweep" ON "$idempotency"
    ((coalesce("stored_at", "reserved_at")))
    WHERE NOT "permanent" OR "state" = 'pending' OR "response" IS NOT NULL;
CREATE INDEX IF NOT EXISTS "$idempotency_plain" ON "$idempotency" ("key_version")
    WHERE "key_version" = 0;
WITH "plain" AS (DELETE FROM "$idempotency" WHERE "key_version" = 0 RETURNING *)
INSERT INTO "$idempotency"
    ("$space", "principal", "op", "key", "key_version", "sealed_version", "fingerprint",
     "state", "status", "response", "reserved_at", "stored_at", "permanent", "reserved_by")
SELECT "$space", "principal", "op", encode(sha256(convert_to("key", 'UTF8')), 'hex'), 1,
     "sealed_version", "fingerprint",
     "state", "status", "response", "reserved_at", "stored_at", "permanent", "reserved_by"
FROM "plain" ORDER BY "key"
ON CONFLICT DO NOTHING"#;

/// How long a stored answer is given to a request that is sent again.
///
/// The floor is 5 minutes: as long as the longest [`RESERVATION`], and longer
/// than a client goes on trying one call. The cap is 30 days: each answer is a
/// sealed copy of a whole response, and every key rotation moves all of them.
pub const WINDOW: Number = Number::new(
    "ORDO_IDEMPOTENCY_WINDOW_SECS",
    Unit::Secs,
    ordo_api::idempotency::DEFAULT_TTL_SECS,
)
.at_least(300)
.at_most(30 * 86_400);

/// How long a reservation stands without a refresh, before another caller may
/// take it over. The call that made it refreshes it every third of this.
///
/// The floor is 15 seconds: a refresh every 5, which a busy database may delay.
/// The cap is 5 minutes, the floor of [`WINDOW`]: the key of a server that
/// stopped answers `idempotency_in_flight` for this long.
pub const RESERVATION: Number = Number::new(
    "ORDO_IDEMPOTENCY_RESERVATION_SECS",
    Unit::Secs,
    ordo_api::idempotency::DEFAULT_RESERVATION_TIMEOUT_SECS,
)
.at_least(15)
.at_most(300);

/// Whether a row is past `window`, whatever its binding: its answer by when it was stored, a
/// reservation nobody completed by when it was made.
pub(crate) fn expired_sql(window: Duration) -> String {
    format!(
        "coalesce(\"$idempotency\".\"stored_at\", \"$idempotency\".\"reserved_at\") \
         < now() - interval '{} seconds'",
        window.as_secs()
    )
}

/// The rows [`forget_expired`] takes at once, oldest first, by
/// `$idempotency_sweep`: `which` of them, and at most `most`.
fn page_sql(which: &str, window: Duration, most: u64) -> String {
    format!(
        "SELECT ctid FROM \"$idempotency\" WHERE ({which}) AND {} \
         ORDER BY coalesce(\"stored_at\", \"reserved_at\") \
         LIMIT {most} FOR UPDATE SKIP LOCKED",
        expired_sql(window)
    )
}

/// Which rows [`forget_expired`] deletes, and which it keeps without their
/// answer. A reservation nobody kept is deleted whatever its binding.
const DELETED: &str = "NOT \"permanent\" OR \"state\" = 'pending'";
const STRIPPED: &str = "\"permanent\" AND \"response\" IS NOT NULL";

/// The 2 selections of a sweep, for a test of the index that serves them.
#[doc(hidden)]
pub fn sweep_pages(window: Duration, most: u64) -> [String; 2] {
    [DELETED, STRIPPED].map(|which| page_sql(which, window, most))
}

/// Drop the answers of `pool`'s database that are past `window`, and say how
/// many went: up to `most` rows are deleted, and up to `most` whose key is
/// bound for good keep the row without its response. 0 where no answer was ever
/// stored.
///
/// Any number of servers may do it at a time: a row another one is deleting,
/// or a request is taking, is passed over.
pub async fn forget_expired(pool: &Pool, window: Duration, most: u64) -> Result<u64, PoolError> {
    if !pool.table_exists(ANSWERS_TABLE).await? {
        return Ok(0);
    }
    let mut gone = 0;
    for (act, which) in [
        ("DELETE FROM \"$idempotency\"", DELETED),
        (
            "UPDATE \"$idempotency\" SET \"response\" = NULL, \"status\" = NULL",
            STRIPPED,
        ),
    ] {
        let rows = pool
            .rows(&format!(
                "{act} WHERE ctid = ANY(ARRAY({})) RETURNING 1",
                page_sql(which, window, most)
            ))
            .await?;
        gone += rows.len() as u64;
    }
    Ok(gone)
}

/// What a stored response is sealed at, beside [`anchor_of`].
pub(crate) const ANSWERS_TABLE: &str = "$idempotency";
pub(crate) const ANSWERS_FIELD: &str = "response";
/// Between the parts of [`anchor_of`].
pub(crate) const ANCHOR_SEPARATOR: char = '\u{1f}';

/// A Postgres-backed [`ReplayCache`].
///
/// **Its rows live with the space they are about** (`plan-space-routing.md`
/// §3): an idempotency record holds a sealed copy of a write's response,
/// which is tenant data under the tenant's custody, so each key's space is
/// resolved to the database that space lives in and the record is kept
/// there. The table is created in a database the first time this cache uses
/// it.
pub struct PgReplayCache {
    pools: std::sync::Arc<dyn PoolResolver>,
    /// Databases this cache has created its table in, so the DDL runs once
    /// per database rather than once per request.
    ensured: std::sync::Mutex<Vec<Pool>>,
    keys: std::sync::Arc<dyn KeyProvider>,
    ttl: Duration,
    reservation_timeout: Duration,
}

impl PgReplayCache {
    /// A cache over one database, for every space.
    pub fn new(pool: Pool, keys: std::sync::Arc<dyn KeyProvider>) -> Self {
        Self::routed(std::sync::Arc::new(SinglePool::new(pool)), keys)
    }

    /// A cache that keeps each space's records in the database `pools`
    /// resolves that space to.
    pub fn routed(
        pools: std::sync::Arc<dyn PoolResolver>,
        keys: std::sync::Arc<dyn KeyProvider>,
    ) -> Self {
        Self {
            pools,
            ensured: std::sync::Mutex::new(Vec::new()),
            keys,
            ttl: WINDOW.checked_duration(),
            reservation_timeout: RESERVATION.checked_duration(),
        }
    }

    /// Shorter windows, for tests that must observe a takeover without
    /// waiting a minute for one.
    pub fn with_bounds(mut self, ttl: Duration, reservation_timeout: Duration) -> Self {
        self.ttl = ttl;
        self.reservation_timeout = reservation_timeout;
        self
    }

    /// Create the table in every database the resolver lists, so a
    /// deployment can do it at boot rather than on a request.
    ///
    /// **Only the deployment's own database can refuse the boot.** Every
    /// tenant has a database of its own, so one tenant's cluster being down
    /// or its credential missing must not take the door down for every
    /// other tenant. A tenant database that cannot be reached is reported
    /// here and ensured on its first keyed request instead, which
    /// `pool_for` already does.
    pub async fn ensure_table(&self) -> Result<(), String> {
        let targets = self.pools.targets().await.map_err(|e| e.to_string())?;
        for (n, t) in targets.into_iter().enumerate() {
            let ensured = match t.pool {
                Ok(pool) => self.ensure_on(&pool).await.map_err(|e| e.to_string()),
                Err(e) => Err(e),
            };
            match ensured {
                Ok(()) => {}
                // The first target is the default, the deployment's own.
                Err(e) if n == 0 => return Err(format!("{}: {e}", t.label)),
                Err(e) => eprintln!(
                    "  idempotency table not ensured on {} at boot ({e}); it is ensured \
                     on that database's first keyed request",
                    t.label
                ),
            }
        }
        Ok(())
    }

    async fn ensure_on(&self, pool: &Pool) -> Result<(), PoolError> {
        if self
            .ensured
            .lock()
            .expect("ensured databases are not poisoned")
            .iter()
            .any(|p| p.same_handle(pool))
        {
            return Ok(());
        }
        pool.ensure_ddl(IDEMPOTENCY_DDL).await?;
        crate::reseal::restart_answers(pool).await?;
        self.ensured
            .lock()
            .expect("ensured databases are not poisoned")
            .push(pool.clone());
        Ok(())
    }

    /// The database `space`'s records live in, with the table present, or
    /// the fault class of why it cannot be reached.
    async fn pool_for(&self, space: &str) -> Result<Pool, FaultClass> {
        let pool = self
            .pools
            .resolve(&ordo_crypto::SpaceId(space.to_string()))
            .await
            .map_err(|e| e.class())?;
        self.ensure_on(&pool).await.map_err(|e| e.class())?;
        Ok(pool)
    }

    /// Sealed at the key as a new row has it ([`stored_key`]).
    fn seal_body(&self, key: &ReplayKey, body: &serde_json::Value) -> Option<Vec<u8>> {
        let space = SpaceId(key.space.clone());
        let lease = self
            .keys
            .release(&space, Purpose::Write, &correlation(key))
            .ok()?;
        self.keys
            .seal_at(
                &lease,
                ANSWERS_TABLE,
                ANSWERS_FIELD,
                ordo_crypto::Anchor::Key(&anchor(key, &stored_key(&key.key).text)),
                body.to_string().as_bytes(),
            )
            .ok()
    }

    /// `sealed_version` is the row's own ([`IDEMPOTENCY_DDL`]): 0 is the key's
    /// text.
    fn open_body(
        &self,
        key: &ReplayKey,
        sealed_version: &str,
        sealed: &[u8],
    ) -> Option<serde_json::Value> {
        let at = match sealed_version {
            "0" => key.key.clone(),
            v => {
                let of = |k: &ordo_pool::stored_key::StoredKey| k.version.to_string() == v;
                stored_keys(&key.key).into_iter().find(of)?.text
            }
        };
        let space = SpaceId(key.space.clone());
        let lease = self
            .keys
            .release(&space, Purpose::Read, &correlation(key))
            .ok()?;
        let plain = self
            .keys
            .open_at(
                &lease,
                ANSWERS_TABLE,
                ANSWERS_FIELD,
                ordo_crypto::Anchor::Key(&anchor(key, &at)),
                sealed,
            )
            .ok()?;
        serde_json::from_slice(&plain).ok()
    }
}

/// What a journalled response is sealed at: the record's own identity,
/// principal, op and key as the row has it, so a response moved to another
/// record does not open. The unit separator keeps one part from reading as another. The
/// space is not part of it, because the space's key already is.
fn anchor(key: &ReplayKey, stored: &str) -> String {
    anchor_of(&key.principal, &key.op, stored)
}

pub(crate) fn anchor_of(principal: &str, op: &str, key: &str) -> String {
    format!("{principal}{ANCHOR_SEPARATOR}{op}{ANCHOR_SEPARATOR}{key}")
}

/// The lease's correlation. It names the request this key belongs to and
/// carries no payload — a correlation is an audit breadcrumb, not a place
/// to smuggle the thing being sealed.
fn correlation(key: &ReplayKey) -> String {
    format!("idempotency:{}:{}", key.op, stored_key(&key.key).text)
}

/// The row of `key`.
fn row_sql(key: &ReplayKey) -> String {
    format!(
        "\"$space\" = {} AND \"principal\" = {} AND \"op\" = {} AND {}",
        lit(&key.space),
        lit(&key.principal),
        lit(&key.op),
        matches_sql(&key.key),
    )
}

/// The row of `key` while it is the reservation `reserved_by` made.
fn held_sql(key: &ReplayKey, reserved_by: &ReservedBy) -> String {
    format!(
        "{} AND \"state\" = 'pending' AND \"reserved_by\" = {}",
        row_sql(key),
        lit(&reserved_by.0),
    )
}

fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn hex_literal(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2 + 4);
    s.push_str("'\\x");
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s.push('\'');
    s
}

#[async_trait::async_trait]
impl ReplayCache for PgReplayCache {
    async fn claim(
        &self,
        key: &ReplayKey,
        fingerprint: &RequestFingerprint,
        binding: KeyBinding,
        reserved_by: &ReservedBy,
    ) -> ReplayClaim {
        let fp = fingerprint.hex();
        let pool = match self.pool_for(&key.space).await {
            Ok(pool) => pool,
            // The space's database cannot be reached: never reserved (see
            // below), and never in flight, because nobody holds the key.
            Err(class) => return ReplayClaim::Unavailable(class),
        };
        // One statement. The unique constraint decides who reserves, and the
        // stale-takeover test is a predicate on the conflicting row so the
        // takeover is atomic too. So is the test for an answer past the
        // window, which is no answer, whatever its payload was and whether or
        // not it opens. `RETURNING` a row at all means this caller
        // now holds the key.
        let stored = stored_key(&key.key);
        let insert = format!(
            "INSERT INTO \"$idempotency\" \
             (\"$space\", \"principal\", \"op\", \"key\", \"fingerprint\", \"state\", \"reserved_at\", \
              \"permanent\", \"reserved_by\", \"key_version\", \"sealed_version\") \
             VALUES ({sp}, {pr}, {op}, {k}, {fp}, 'pending', now(), {pm}, {by}, {v}, {v}) \
             ON CONFLICT (\"$space\", \"principal\", \"op\", \"key\") DO UPDATE \
               SET \"reserved_at\" = now(), \"fingerprint\" = EXCLUDED.\"fingerprint\", \
                   \"state\" = 'pending', \"response\" = NULL, \"status\" = NULL, \
                   \"stored_at\" = NULL, \"permanent\" = EXCLUDED.\"permanent\", \
                   \"reserved_by\" = EXCLUDED.\"reserved_by\", \
                   \"key_version\" = EXCLUDED.\"key_version\", \
                   \"sealed_version\" = EXCLUDED.\"sealed_version\" \
               WHERE (\"$idempotency\".\"state\" = 'pending' \
                 AND \"$idempotency\".\"reserved_at\" < now() - interval '{to} seconds') \
                 OR (NOT \"$idempotency\".\"permanent\" AND {expired}) \
             RETURNING 1",
            sp = lit(&key.space),
            pr = lit(&key.principal),
            op = lit(&key.op),
            k = lit(&stored.text),
            v = stored.version,
            fp = lit(&fp),
            pm = binding == KeyBinding::Permanent,
            by = lit(&reserved_by.0),
            to = self.reservation_timeout.as_secs(),
            expired = expired_sql(self.ttl),
        );
        match pool.rows(&insert).await {
            Ok(rows) if !rows.is_empty() => return ReplayClaim::Reserved,
            Ok(_) => {}
            // A cache that cannot be reached must not silently become no
            // cache at all: falling through to `Reserved` would execute a
            // request whose idempotency nothing is enforcing. It is not
            // `InFlight` either. That answer says an identical request is
            // still running, and a crashed database made the door say it to
            // a key sent once (reported fix `replay-down-reads-as-in-flight`).
            Err(e) => return ReplayClaim::Unavailable(e.class()),
        }

        // Somebody else holds it. Only now is a read correct, and it cannot
        // race: the row exists and its state only moves forward.
        let select = format!(
            "SELECT \"state\", \"fingerprint\", \"status\", \"response\", \
                    \"permanent\" AND (\"response\" IS NULL OR {expired}), \
                    \"sealed_version\" \
             FROM \"$idempotency\" WHERE {row}",
            expired = expired_sql(self.ttl),
            row = row_sql(key),
        );
        let rows = match pool.rows(&select).await {
            Ok(rows) => rows,
            Err(e) => return ReplayClaim::Unavailable(e.class()),
        };
        let Some(row) = rows.first() else {
            // It vanished between the two statements: an `abandon` or a sweep
            // landing in the gap. Nothing holds the key, and reporting in-flight
            // costs one retry rather than an unenforced execution.
            return ReplayClaim::InFlight;
        };
        let cell = |i: usize| row.get(i).cloned().flatten();
        let state = cell(0).unwrap_or_default();
        let stored_fp = cell(1).unwrap_or_default();

        // The payload check comes before the state check: same key with a
        // different payload is a mismatch whether the first attempt has
        // finished or not, and answering `InFlight` there would tell a
        // caller to retry a request that can never succeed under that key.
        if stored_fp != fp {
            return ReplayClaim::Mismatch;
        }
        if state != "done" {
            return ReplayClaim::InFlight;
        }
        // Bound for good, and past the window or without its answer already.
        if cell(4).as_deref() == Some("t") {
            return ReplayClaim::Applied;
        }
        let (Some(status), Some(sealed)) = (cell(2), cell(3)) else {
            return ReplayClaim::InFlight;
        };
        let Some(bytes) = decode_bytea(&sealed) else {
            return ReplayClaim::InFlight;
        };
        match self.open_body(key, &cell(5).unwrap_or_default(), &bytes) {
            // The write was made, so it is not run again, and its answer
            // cannot be given until the window is over. A pass keeps this from
            // happening (`reseal::Population::Answers`).
            None => ReplayClaim::InFlight,
            Some(body) => ReplayClaim::Hit(StoredResponse {
                status: status.parse().unwrap_or(200),
                body,
            }),
        }
    }

    async fn put(
        &self,
        key: ReplayKey,
        fingerprint: RequestFingerprint,
        response: StoredResponse,
        binding: KeyBinding,
        reserved_by: &ReservedBy,
    ) {
        // Sealed inside the transaction that stores it: `ordo keys destroy`
        // waits for the servers to have the new key, and then for every open
        // transaction (`reseal::destroy`).
        let Ok(pool) = self.pool_for(&key.space).await else {
            return;
        };
        let Ok(tx) = pool.begin().await else {
            return;
        };
        let permanent = binding == KeyBinding::Permanent;
        let sealed = self.seal_body(&key, &response.body);
        if sealed.is_none() && !permanent {
            let _ = tx.rollback().await;
            // Nothing storable. Leaving a `pending` marker behind would park
            // the key until the timeout, so release it: the retry re-runs,
            // which is the same answer the in-memory cache gives when an
            // entry is evicted.
            self.abandon(&key, reserved_by).await;
            return;
        }
        // A key that is bound for good is marked as used without its answer,
        // as one past its window is: the effect was made.
        //
        // An insert where no row is: the caller that took this reservation
        // over freed it, and this answer still counts. A row that is another
        // call's, or that has an answer, is left alone.
        let stored = stored_key(&key.key);
        let sql = format!(
            "INSERT INTO \"$idempotency\" AS i \
               (\"$space\", \"principal\", \"op\", \"key\", \"fingerprint\", \"state\", \
                \"status\", \"response\", \"reserved_at\", \"stored_at\", \"permanent\", \"reserved_by\", \
                \"key_version\", \"sealed_version\") \
             VALUES ({sp}, {pr}, {op}, {k}, {fp}, 'done', {st}, {resp}, now(), now(), {permanent}, {by}, \
                     {v}, {v}) \
             ON CONFLICT (\"$space\", \"principal\", \"op\", \"key\") DO UPDATE SET \
               \"state\" = 'done', \"status\" = excluded.\"status\", \
               \"response\" = excluded.\"response\", \"stored_at\" = now(), \
               \"fingerprint\" = excluded.\"fingerprint\", \
               \"permanent\" = excluded.\"permanent\", \
               \"key_version\" = excluded.\"key_version\", \
               \"sealed_version\" = excluded.\"sealed_version\" \
             WHERE i.\"state\" = 'pending' AND i.\"reserved_by\" = excluded.\"reserved_by\" \
             RETURNING 1",
            st = sealed
                .as_ref()
                .map_or("NULL".into(), |_| response.status.to_string()),
            resp = sealed.as_deref().map_or("NULL".into(), hex_literal),
            by = lit(&reserved_by.0),
            fp = lit(&fingerprint.hex()),
            sp = lit(&key.space),
            pr = lit(&key.principal),
            op = lit(&key.op),
            k = lit(&stored.text),
            v = stored.version,
        );
        if let Ok(marked) = tx.rows(&sql).await {
            let _ = tx.commit().await;
            if marked.is_empty() && response.status < 400 {
                eprintln!(
                    "WARNING: `{}` succeeded in space {}, but its idempotency key was taken over \
                     while it ran, so another request with the same key may have run it too. This \
                     server could not refresh the key within {}. Look for the effect twice",
                    key.op, key.space, RESERVATION.name
                );
            }
        }
    }

    async fn keep(&self, key: &ReplayKey, reserved_by: &ReservedBy) -> Result<bool, FaultClass> {
        let pool = self.pool_for(&key.space).await?;
        let kept = pool
            .rows(&format!(
                "UPDATE \"$idempotency\" SET \"reserved_at\" = now() WHERE {} RETURNING 1",
                held_sql(key, reserved_by)
            ))
            .await;
        kept.map(|r| !r.is_empty()).map_err(|e| e.class())
    }

    fn keep_every(&self) -> Duration {
        keep_every(self.reservation_timeout)
    }

    async fn abandon(&self, key: &ReplayKey, reserved_by: &ReservedBy) {
        let sql = format!(
            "DELETE FROM \"$idempotency\" WHERE {}",
            held_sql(key, reserved_by)
        );
        if let Ok(pool) = self.pool_for(&key.space).await {
            let _ = pool.rows(sql.as_str()).await;
        }
    }
}

/// Postgres renders `bytea` as `\x…` in text mode, which is how this pool
/// reads every column.
fn decode_bytea(s: &str) -> Option<Vec<u8>> {
    let hex = s.strip_prefix("\\x")?;
    (hex.len() % 2 == 0)
        .then(|| {
            (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
                .collect::<Option<Vec<u8>>>()
        })
        .flatten()
}
