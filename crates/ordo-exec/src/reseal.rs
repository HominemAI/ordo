//! K1: the re-seal pass, and K2: the destruction gate.
//!
//! `KeyProvider::rotate` mints a new epoch and re-seals nothing, so until
//! this module existed a rotation forced by an exposure rotated to a key
//! that still opened everything. This is the pass that moves every
//! ciphertext a space holds from one epoch to the next, and the gate that
//! refuses to destroy an epoch while anything is still under it.
//!
//! # What a pass moves, and what it never touches
//!
//! Five populations of the space's own rows, in this order
//! (`plan-production-ops.md` §1.3, §1.6), and 2 that are Ordo's:
//!
//! 1. **`$sealedpayload` rows** — the command images' payloads. Re-sealed
//!    **in place**: the chain hashes the sixteen-byte handle and never the
//!    payload, so a new envelope under the same `("$space","ref")` moves
//!    no hash (`corpus-rulings.md`, 2026-09-08).
//! 2. **Live sealed columns** — every `sealed` field that is not content,
//!    keyset-paged on `("$space","id")`, never `OFFSET`.
//! 3. **`$blobref` envelopes** — `mime`, `size`, `integrity`, re-sealed in
//!    place. The row's `epoch` column is the **object's** epoch and is left
//!    alone by this population.
//! 4. **Blob objects** — counted by `$blobref."epoch"`. An object's key is
//!    its handle and the store refuses to overwrite one, so an object is
//!    moved to a **new handle**: the bytes are opened under `n` and sealed
//!    under the current epoch into a new object, a new `$blobref` row is
//!    inserted, and the entity column is moved by CAS from the old hex
//!    handle to the new. The old row and object are **left alone**: a
//!    retained command image names the old handle, a revert resolves it
//!    through the old row, and `blobgc` collects the pair once no live row
//!    and no retained image names it. So this population clears by the
//!    blobgc floor, and a pass whose only remainder is objects nothing can
//!    move now (unreferenced old pairs, or no store wired) reports
//!    [`PassState::Blocked`] rather than re-opening; the gate still
//!    refuses by name until the count is zero.
//! 5. **Stored answers** — `$idempotency.response`, beside the space's rows
//!    ([`crate::replay_cache`]). Every answer counts until it is dropped,
//!    which the `answers.sweep` job does once it is past
//!    [`WINDOW`](crate::replay_cache::WINDOW). One that an earlier Ordo
//!    sealed at the text of its key is passed over: the row has only the hash,
//!    and the client alone has the text. It is sound, a request that is sent
//!    again is answered from it, and it is gone with the window.
//! 6. **A tenant's sign-in connections** ([`KEPT`]). Their client secrets are
//!    beside the tenant's rows, because their writer
//!    (`tenant_providers::TenantProviderStore`) is handed the tenant's own
//!    pool.
//! 7. **What Ordo keeps sealed for itself** ([`KEPT`]): stored secrets,
//!    authenticator secrets, the signing, rehearsal and clone keys. Their
//!    writers have the control database's pool, so this population is the one
//!    a pass can move for a tenant whose own database is away.
//!
//! Each value of the last 2 is stored through
//! [`crate::keystore::write_sealed_in`], as its writers store it.
//!
//! # A tenant with a database of its own
//!
//! Its keys and what Ordo keeps are in the control database, its rows in its
//! own ([`Databases`]). The pass over the rows commits its progress with each
//! chunk, so its `$reseal` rows are beside them. The control database has a row
//! for each of those too: `pending` is a pass that is owed and that the tenant's
//! database was not told of, `running` one that it has, and the end is written
//! back ([`Reseal::step`]). So one read of the control database says which
//! spaces are open, and a rotation needs nothing of the tenant's.
//!
//! # Columns of every version
//!
//! A tenant's database may hold sealed columns that the version it is at does
//! not declare: the one a change fills beside the plaintext, and one a version
//! let go. They are read from the database's own catalog ([`undeclared`]). What
//! such a value was sealed at is its table, its field and its row: a sealed
//! field and its entity cannot be renamed. An envelope opens at no other place,
//! so a value that opens there was sealed there, and one that does not is
//! passed over.
//!
//! **Blind-index columns are not a population.** The blind-index key is
//! SMK-derived and epoch-independent, and no statement in this module names
//! a `$bidx` column. A DEK rotation moves no digest, which is what keeps
//! `sealed indexed unique` continuous across the pass.
//!
//! # Why there is no write barrier
//!
//! Writes always seal under the newest epoch, so a row written during the
//! pass is already in the state the pass wanted. The only hazard is the
//! pass clobbering that newer write with a value it re-sealed from a stale
//! read, and every `UPDATE` here is a compare-and-set on the **old envelope
//! bytes**: every seal draws a fresh nonce, so those bytes are unique to
//! one write and a zero-row update means the row moved. It is counted as
//! skipped, never retried.
//!
//! # What is verified, and what is persisted
//!
//! Per row, in memory: open under `n`, seal under the current epoch, open
//! the result, compare, drop both. A mismatch is [`ResealError::Verify`]
//! and the chunk does not commit. What the `$reseal` row keeps is the
//! cursor, the counts, and a SHA-256 over `(ref ‖ new envelope)` for the
//! chunk. A digest over plaintext is never stored: it would be the
//! unsalted permanent equality index §7 rejects, and it would survive
//! crypto-erasure.
//!
//! # Completion is a count
//!
//! A row sealed under `n` inside a transaction that committed after the
//! chunk passed its keyset position is rare and real. When every
//! population's cursor is exhausted the pass re-counts, and a non-zero
//! population re-opens its cursor for a second sweep. What the count said is
//! stored with the end of the last population, by one server.
//! [`Step::Completed`] is returned once, when [`Remaining::total`] is zero.

use ordo_crypto::blobref::{BLOB_REF_TABLE, BLOB_SPACE_COLUMN};
use ordo_crypto::sealed::{SEALED_PAYLOAD_TABLE, SEALED_SPACE_COLUMN};
use ordo_crypto::{Epoch, KeyError, KeyLease, KeyProvider, Purpose, SpaceId};
use ordo_schema::Schema;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::replay_cache::{anchor_of, expired_sql, ANSWERS_FIELD, ANSWERS_TABLE, WINDOW};
use crate::{sql_lit, OpClass, Pool, PoolError, TextRow, TxConn};

/// The pass table. One row per `(space, from_epoch, population)`, with the
/// cursor, the attempt count and the state.
pub const RESEAL_TABLE: &str = "$reseal";

pub const RESEAL_DDL: &str = r#"CREATE TABLE IF NOT EXISTS "$reseal" (
  "space"        text   NOT NULL,
  "from_epoch"   int    NOT NULL,
  "to_epoch"     int    NOT NULL,
  "population"   text   NOT NULL,
  "cursor"       text,
  "rows_done"    bigint NOT NULL DEFAULT 0,
  "rows_skipped" bigint NOT NULL DEFAULT 0,
  "chunk_digest" text,
  "attempts"     int    NOT NULL DEFAULT 0,
  "state"        text   NOT NULL,
  "reason"       text   NOT NULL,
  "started_at"   bigint NOT NULL,
  "advanced_at"  bigint NOT NULL,
  "finished_at"  bigint,
  PRIMARY KEY ("space", "from_epoch", "population")
)"#;

/// Create `$reseal`. Idempotent, retried once for the reason
/// `Pool::ensure_platform_tables` gives: `CREATE TABLE IF NOT EXISTS` is
/// not race-free between two processes.
pub async fn ensure_tables(pool: &Pool) -> Result<(), PoolError> {
    if pool.rows(RESEAL_DDL).await.is_err() {
        pool.rows(RESEAL_DDL).await?;
    }
    Ok(())
}

/// Every pass over the answers of `pool`'s database forgets its place, and one
/// that is running begins again: what it moved is no longer under the epoch. For
/// [`crate::replay_cache`], once it has hashed the keys there. The place is a
/// key, and an earlier Ordo left the text of one, which is in no order with the
/// hashes.
pub(crate) async fn restart_answers(pool: &Pool) -> Result<(), PoolError> {
    if pool.table_exists(RESEAL_TABLE).await? {
        pool.rows(&format!(
            "UPDATE \"{RESEAL_TABLE}\" SET \"cursor\" = NULL \
             WHERE \"population\" = {} AND \"cursor\" IS NOT NULL",
            sql_lit(Population::Answers.as_str())
        ))
        .await?;
    }
    Ok(())
}

/// The populations, in the order a pass moves them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Population {
    /// `$sealedpayload` rows. First, because it is the population the
    /// horizon gate was written about.
    Payloads,
    /// Live sealed columns on entity tables.
    Columns,
    /// `$blobref`'s `mime`, `size` and `integrity` envelopes.
    BlobRefs,
    /// Stored objects, by `$blobref."epoch"`.
    Objects,
    /// The answers kept for a request that is sent again.
    Answers,
    /// A tenant's sign-in connections: the tables of [`KEPT`] that are beside
    /// the space's rows.
    Connections,
    /// What Ordo keeps sealed for itself in the control database: the other
    /// tables of [`KEPT`].
    Own,
}

impl Population {
    pub const ALL: [Population; 7] = [
        Population::Payloads,
        Population::Columns,
        Population::BlobRefs,
        Population::Objects,
        Population::Answers,
        Population::Connections,
        Population::Own,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Population::Payloads => "payloads",
            Population::Columns => "columns",
            Population::BlobRefs => "blobrefs",
            Population::Objects => "objects",
            Population::Answers => "answers",
            Population::Connections => "connections",
            Population::Own => "own",
        }
    }

    pub fn parse(s: &str) -> Option<Population> {
        Population::ALL.into_iter().find(|p| p.as_str() == s)
    }
}

impl std::fmt::Display for Population {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `pad`, not `write_str`, so a `{:<10}` in a table lines up.
        f.pad(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassState {
    /// Enqueued, not yet touched.
    Pending,
    /// A chunk has committed and the cursor is somewhere.
    Running,
    /// The cursor is exhausted and the re-count agreed.
    Done,
    /// Rows remain and nothing can move them now: old object pairs waiting
    /// on `blobgc`, objects with no store wired, or values that open under no
    /// key, of Ordo's own or in a column no version here declares. The gate
    /// still counts them, and `ordo keys reseal` re-opens the row for another
    /// sweep.
    Blocked,
}

impl PassState {
    pub fn as_str(self) -> &'static str {
        match self {
            PassState::Pending => "pending",
            PassState::Running => "running",
            PassState::Done => "done",
            PassState::Blocked => "blocked",
        }
    }
    fn parse(s: &str) -> Option<PassState> {
        [
            PassState::Pending,
            PassState::Running,
            PassState::Done,
            PassState::Blocked,
        ]
        .into_iter()
        .find(|p| p.as_str() == s)
    }
}

/// One `$reseal` row, as the operator surface and the worker read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassRow {
    pub space: String,
    pub from_epoch: Epoch,
    pub to_epoch: Epoch,
    pub population: Population,
    pub cursor: Option<String>,
    pub rows_done: i64,
    pub rows_skipped: i64,
    pub chunk_digest: Option<String>,
    pub attempts: i64,
    pub state: PassState,
    pub reason: String,
    pub started_at: u64,
    pub advanced_at: u64,
    pub finished_at: Option<u64>,
}

impl PassRow {
    /// Whether both are the pass over one population off one epoch.
    fn same_pass(&self, other: &PassRow) -> bool {
        (self.from_epoch, self.population) == (other.from_epoch, other.population)
    }

    /// Whether a chunk of it can move.
    fn is_open(&self) -> bool {
        matches!(self.state, PassState::Pending | PassState::Running)
    }

    fn of(r: &TextRow) -> Result<PassRow, PoolError> {
        let cell = |i: usize| r.get(i).and_then(|c| c.as_deref());
        let need = |i: usize| {
            cell(i).ok_or_else(|| PoolError::Db("$reseal: a NOT NULL column came back null".into()))
        };
        let num = |s: &str| {
            s.parse::<i64>()
                .map_err(|_| PoolError::db(format!("$reseal: `{s}` is not a number")))
        };
        let epoch = |s: &str| {
            u8::try_from(num(s)?)
                .map_err(|_| PoolError::db(format!("$reseal: epoch {s} is out of range")))
        };
        Ok(PassRow {
            space: need(0)?.to_string(),
            from_epoch: epoch(need(1)?)?,
            to_epoch: epoch(need(2)?)?,
            population: Population::parse(need(3)?)
                .ok_or_else(|| PoolError::Db("$reseal: unknown population".into()))?,
            cursor: cell(4).map(str::to_string),
            rows_done: num(need(5)?)?,
            rows_skipped: num(need(6)?)?,
            chunk_digest: cell(7).map(str::to_string),
            attempts: num(need(8)?)?,
            state: PassState::parse(need(9)?)
                .ok_or_else(|| PoolError::Db("$reseal: unknown state".into()))?,
            reason: need(10)?.to_string(),
            started_at: num(need(11)?)? as u64,
            advanced_at: num(need(12)?)? as u64,
            finished_at: cell(13).map(num).transpose()?.map(|n| n as u64),
        })
    }
}

const PASS_COLUMNS: &str = "\"space\", \"from_epoch\", \"to_epoch\", \"population\", \"cursor\", \
    \"rows_done\", \"rows_skipped\", \"chunk_digest\", \"attempts\", \"state\", \"reason\", \
    \"started_at\", \"advanced_at\", \"finished_at\"";

#[derive(Debug)]
#[non_exhaustive]
pub enum ResealError {
    Db(PoolError),
    Key(KeyError),
    /// A re-sealed value did not open back to what was read. The chunk
    /// was not committed. Names the row by population and handle, never
    /// by value.
    Verify {
        population: Population,
        at: String,
    },
    /// A pass over the epoch new writes seal under would never terminate.
    EpochIsCurrent(Epoch),
    /// The space's rows are in a database of its own that the caller did not
    /// hand in, so a count is 0 whatever the tenant holds. See [`countable`].
    RowsElsewhere {
        space: String,
        db: String,
    },
    /// Which columns the tenant's database holds sealed cannot be said, so
    /// what is in it cannot be counted.
    ProgramUnknown {
        why: String,
    },
    /// Its database still takes values under the epoch
    /// ([`crate::keystore::raise_fence`]).
    NotFenced {
        space: String,
        epoch: Epoch,
    },
    /// A stored value did not decode as Postgres hex, or an object's
    /// header did not decode as one.
    Malformed {
        at: String,
    },
    /// The object store refused or failed: its own typed error, so the
    /// class (`BlobError::class`) and the cause are kept.
    Store(ordo_blob::BlobError),
}

impl std::fmt::Display for ResealError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResealError::Db(e) => write!(f, "re-seal: {e}"),
            ResealError::Key(e) => write!(f, "re-seal: {e}"),
            ResealError::Verify { population, at } => write!(
                f,
                "re-seal: {population} row {at} did not open back to what was read; the chunk was \
                 not committed"
            ),
            ResealError::EpochIsCurrent(e) => write!(
                f,
                "re-seal: epoch {e} is the one new writes seal under; rotate first"
            ),
            ResealError::RowsElsewhere { space, db } => write!(
                f,
                "the rows of `{space}` are in its own database `{db}`, which was not read, so \
                 what is still under an old epoch there is not known. Keep every epoch"
            ),
            ResealError::ProgramUnknown { why } => write!(
                f,
                "which columns the tenant's database holds sealed is not known: {why}. Keep \
                 every epoch"
            ),
            ResealError::NotFenced { space, epoch } => write!(
                f,
                "refused: nothing was destroyed. The database of `{space}` still takes values \
                 under epoch {epoch}, or its fence was cleared meanwhile. Run `ordo keys destroy` \
                 again"
            ),
            ResealError::Malformed { at } => {
                write!(f, "re-seal: `{at}` does not decode as stored")
            }
            ResealError::Store(e) => write!(f, "re-seal: object store: {e}"),
        }
    }
}

impl std::error::Error for ResealError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ResealError::Db(e) => Some(e),
            ResealError::Store(e) => Some(e),
            _ => None,
        }
    }
}

/// The class of what failed under the pass. An object store that turns work
/// away is retryable here and not busy: busy is read as the database's.
impl ordo_fault::Faulty for ResealError {
    fn fault_class(&self) -> ordo_fault::FaultClass {
        use ordo_fault::FaultClass;
        match self {
            ResealError::Db(e) => e.class(),
            ResealError::Key(e) => e.class(),
            ResealError::Store(e) if e.class().is_busy() => FaultClass::Retryable,
            ResealError::Store(e) => e.class(),
            ResealError::RowsElsewhere { .. } | ResealError::ProgramUnknown { .. } => {
                FaultClass::Refused
            }
            _ => FaultClass::Broken,
        }
    }
}

impl From<PoolError> for ResealError {
    fn from(e: PoolError) -> Self {
        ResealError::Db(e)
    }
}

impl From<KeyError> for ResealError {
    fn from(e: KeyError) -> Self {
        ResealError::Key(e)
    }
}

// ── where the values are ─────────────────────────────────────────────────

/// The databases a space's sealed values are in.
#[derive(Clone, Copy)]
pub struct Databases<'a> {
    /// The deployment's: the keys, what Ordo keeps for itself, and the rows of a
    /// space with no database of its own.
    pub control: &'a Pool,
    /// The space's own, when it has one and it could be reached.
    pub tenant: Option<&'a Pool>,
}

impl<'a> From<&'a Pool> for Databases<'a> {
    fn from(control: &'a Pool) -> Databases<'a> {
        Databases {
            control,
            tenant: None,
        }
    }
}

impl<'a> Databases<'a> {
    /// The one the space's rows are in. Only believed after [`countable`].
    fn rows(&self) -> &'a Pool {
        self.tenant.unwrap_or(self.control)
    }

    /// The one that has the pass over `population`.
    fn of(&self, population: Population) -> &'a Pool {
        match population {
            Population::Own => self.control,
            _ => self.rows(),
        }
    }
}

/// The databases of a space, each as it was at one moment: one `REPEATABLE READ`
/// transaction in each. Every count of one database is of the same rows, so a
/// value that a write moves from a table counted later to one counted already
/// is found ([`destroy`]).
struct Snapshot {
    control: TxConn,
    tenant: Option<TxConn>,
}

impl Snapshot {
    async fn of(at: Databases<'_>) -> Result<Snapshot, PoolError> {
        Ok(Snapshot {
            control: at.control.begin_for(OpClass::SnapshotRead).await?,
            tenant: match at.tenant {
                Some(tenant) => Some(tenant.begin_for(OpClass::SnapshotRead).await?),
                None => None,
            },
        })
    }

    /// [`Databases::of`].
    fn has(&self, population: Population) -> &TxConn {
        match population {
            Population::Own => &self.control,
            _ => self.rows(),
        }
    }

    fn rows(&self) -> &TxConn {
        self.tenant.as_ref().unwrap_or(&self.control)
    }

    /// Give the connections back. Nothing was written.
    async fn end(self) -> Result<(), PoolError> {
        if let Some(tenant) = self.tenant {
            tenant.rollback().await?;
        }
        self.control.rollback().await
    }
}

/// Where `control` says the rows of `space` are, or `None` for itself, also
/// when the directory names it. A database with no directory has no tenant
/// elsewhere.
pub async fn attached(
    control: &Pool,
    space: &SpaceId,
) -> Result<Option<crate::spacedb::DbAttachment>, PoolError> {
    if !control.table_exists(crate::spacedb::SPACEDB_TABLE).await? {
        return Ok(None);
    }
    let own = crate::spacedb::lookup(control, space).await?;
    let here = control.config();
    Ok(own.filter(|own| !crate::dburl::same_database(&own.db, &own.host, own.port, &here)))
}

/// The schemas of the versions the tenants' databases are at, each built once.
#[derive(Default)]
pub struct Programs(std::sync::Mutex<BTreeMap<String, Arc<Schema>>>);

impl Programs {
    /// The schema `tenant`, a database of its own, says it is at. A database
    /// that says none, or one the registry in `control` cannot give, is
    /// [`ResealError::ProgramUnknown`]: an empty database at the same address
    /// would otherwise count 0.
    pub async fn of(&self, control: &Pool, tenant: &Pool) -> Result<Arc<Schema>, ResealError> {
        let unknown = |why: String| ResealError::ProgramUnknown { why };
        let version = match crate::spacedb::recorded_version(tenant).await? {
            crate::spacedb::TargetVersion::At(version) => version,
            crate::spacedb::TargetVersion::Unknown => {
                return Err(unknown("it records no version".into()))
            }
        };
        if let Some(schema) = self.kept().get(&version) {
            return Ok(schema.clone());
        }
        let stored = match crate::registry::get(control, &version).await {
            Err(e) if e.is_missing_table() => None,
            stored => stored?,
        };
        let stored = stored.ok_or_else(|| {
            unknown(format!(
                "it is at version `{version}`, which this deployment does not store"
            ))
        })?;
        let schema = schema_of(&stored.source)
            .map_err(|e| unknown(format!("version `{version}` does not load: {e}")))?;
        let schema = Arc::new(schema);
        self.kept().insert(version, schema.clone());
        Ok(schema)
    }

    fn kept(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Arc<Schema>>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

fn schema_of(source: &str) -> Result<Schema, String> {
    let program = ordo_syntax::parse_program(source).map_err(|e| e.to_string())?;
    let keys = ordo_schema::KeyTable::in_force()?;
    let caps = ordo_schema::function::FnCeilings::caps();
    ordo_schema::build_with_ceilings(&program, &keys, &caps).map_err(|e| e.message)
}

// ── enqueueing ───────────────────────────────────────────────────────────

/// Mint the next epoch and enqueue the pass that moves everything off the
/// one before it. The one production caller of `KeyProvider::rotate`.
///
/// Returns the new epoch. The `$reseal` rows are written after the
/// rotation commits, so a crash between the two leaves an epoch with no
/// pass, which `ordo keys reseal` repairs.
pub async fn enqueue_rotation(
    pool: &Pool,
    keys: &dyn KeyProvider,
    space: &SpaceId,
    reason: &str,
    now: u64,
) -> Result<Epoch, ResealError> {
    let to = keys.rotate(space, reason)?;
    // The epoch this rotation replaced, which is the one before its own.
    // Read before the rotation it could be older: another rotation may land
    // in between, and its epoch would be left with no pass.
    enqueue_pass(pool, space, to - 1, to, reason, now).await?;
    Ok(to)
}

/// Enqueue a pass from `from` to `to` for an epoch already minted.
///
/// Idempotent over an open pass: rows that are `pending` or `running` are
/// left exactly where they are. A `done` or `blocked` row is re-opened,
/// which is what makes this the forced re-encrypt an operator runs after
/// an exposure when the rotation already happened, and what gives a
/// blocked object population another sweep once `blobgc` has run. Returns
/// whether any row was created or re-opened.
///
/// `pool` is the control database, also for a space whose rows are in a
/// database of its own: the pass over them is owed until [`Reseal::step`]
/// reaches it.
pub async fn enqueue_pass(
    pool: &Pool,
    space: &SpaceId,
    from: Epoch,
    to: Epoch,
    reason: &str,
    now: u64,
) -> Result<bool, ResealError> {
    let mut touched = false;
    for p in Population::ALL {
        touched |= enqueue_one(pool, space, (from, to), p, reason, now).await?;
    }
    Ok(touched)
}

async fn enqueue_one(
    pool: &Pool,
    space: &SpaceId,
    (from, to): (Epoch, Epoch),
    p: Population,
    reason: &str,
    now: u64,
) -> Result<bool, PoolError> {
    let rows = pool
        .rows(&format!(
            "INSERT INTO \"{RESEAL_TABLE}\" (\"space\", \"from_epoch\", \"to_epoch\", \
                 \"population\", \"state\", \"reason\", \"started_at\", \"advanced_at\") \
                 VALUES ({s}, {from}, {to}, {p}, 'pending', {reason}, {now}, {now}) \
                 ON CONFLICT (\"space\", \"from_epoch\", \"population\") DO UPDATE SET \
                   \"state\" = 'pending', \"cursor\" = NULL, \"finished_at\" = NULL, \
                   \"to_epoch\" = EXCLUDED.\"to_epoch\", \"reason\" = EXCLUDED.\"reason\", \
                   \"advanced_at\" = EXCLUDED.\"advanced_at\" \
                 WHERE \"{RESEAL_TABLE}\".\"state\" IN ('done', 'blocked') \
                 RETURNING \"population\"",
            s = sql_lit(&space.0),
            p = sql_lit(p.as_str()),
            reason = sql_lit(reason),
        ))
        .await?;
    Ok(!rows.is_empty())
}

/// Every `$reseal` row for a space, oldest epoch first. For a tenant with a
/// database of its own, what is said of its rows is what that database says,
/// once it was told of the pass.
pub async fn passes<'a>(
    at: impl Into<Databases<'a>>,
    space: &SpaceId,
) -> Result<Vec<PassRow>, PoolError> {
    let at = at.into();
    let mut rows = pass_rows(at.control, space).await?;
    if let Some(tenant) = at.tenant {
        let theirs = tenant_rows(tenant, space).await?;
        for row in rows.iter_mut() {
            let told = row.population != Population::Own && row.state != PassState::Pending;
            let theirs = theirs.iter().find(|t| told && t.same_pass(row));
            // One that is closed here is closed, whatever a server that was
            // behind enqueued there again.
            if let Some(t) = theirs.filter(|t| row.is_open() || !t.is_open()) {
                *row = t.clone();
            }
        }
    }
    Ok(rows)
}

async fn pass_rows(pool: &Pool, space: &SpaceId) -> Result<Vec<PassRow>, PoolError> {
    let rows = pool
        .rows(&format!(
            "SELECT {PASS_COLUMNS} FROM \"{RESEAL_TABLE}\" WHERE \"space\" = {}",
            sql_lit(&space.0)
        ))
        .await?;
    let mut out = rows
        .iter()
        .map(PassRow::of)
        .collect::<Result<Vec<_>, _>>()?;
    out.sort_by_key(|r| (r.from_epoch, r.population));
    Ok(out)
}

/// [`pass_rows`] of a tenant's own database, which has no table before its
/// first pass.
async fn tenant_rows(tenant: &Pool, space: &SpaceId) -> Result<Vec<PassRow>, PoolError> {
    match tenant.table_exists(RESEAL_TABLE).await? {
        true => pass_rows(tenant, space).await,
        false => Ok(Vec::new()),
    }
}

/// The passes of a space that are not done. Oldest epoch first.
pub async fn unfinished<'a>(
    at: impl Into<Databases<'a>>,
    space: &SpaceId,
) -> Result<Vec<PassRow>, ResealError> {
    let mut rows = passes(at, space).await?;
    rows.retain(|r| r.state != PassState::Done);
    Ok(rows)
}

/// Whether any pass of any space is not done: the one read of an idle tick.
pub async fn any_unfinished(pool: &Pool) -> Result<bool, PoolError> {
    let sql = format!("SELECT 1 FROM \"{RESEAL_TABLE}\" WHERE \"state\" <> 'done' LIMIT 1");
    Ok(!pool.rows(&sql).await?.is_empty())
}

/// A space with a pass that is not done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenSpace {
    pub space: SpaceId,
    /// Whether a chunk of it can move. False: every pass left is
    /// [`PassState::Blocked`].
    pub waiting: bool,
}

/// Every space with a pass that is not done, in order of name. `pool` is the
/// control database, which knows of those in the tenants' own.
pub async fn open_spaces(pool: &Pool) -> Result<Vec<OpenSpace>, PoolError> {
    let rows = pool
        .rows(&format!(
            "SELECT \"space\", max(CASE WHEN \"state\" = 'blocked' THEN 0 ELSE 1 END) \
             FROM \"{RESEAL_TABLE}\" WHERE \"state\" <> 'done' GROUP BY 1"
        ))
        .await?;
    let mut open: Vec<OpenSpace> = rows
        .into_iter()
        .filter_map(|r| {
            let mut cells = r.into_iter().flatten();
            Some(OpenSpace {
                space: SpaceId(cells.next()?),
                waiting: cells.next()? == "1",
            })
        })
        .collect();
    open.sort_by(|a, b| a.space.0.cmp(&b.space.0));
    Ok(open)
}

/// Drop the pass rows of a space that was erased: it has no key, so nothing of
/// it is left to move. An erasure deletes the space's rows in the database
/// they are in, and the pass rows are beside the keys.
///
/// The caller's provider said the space is unknown. Where the keys are in this
/// database the rows go only if it holds none, so a server that has not yet
/// read the keys of a new space drops nothing.
pub async fn close_erased(pool: &Pool, space: &SpaceId) -> Result<(), PoolError> {
    let space = sql_lit(&space.0);
    let no_key = match pool.table_exists("$keycustody").await? {
        true => format!("AND NOT EXISTS (SELECT 1 FROM \"$keycustody\" WHERE \"space\" = {space})"),
        false => String::new(),
    };
    let sql = format!("DELETE FROM \"{RESEAL_TABLE}\" WHERE \"space\" = {space} {no_key}");
    pool.rows(&sql).await.map(|_| ())
}

// ── counting ─────────────────────────────────────────────────────────────

/// How much of a space is still under an epoch, per population.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Remaining {
    pub payloads: i64,
    pub columns: i64,
    pub blobrefs: i64,
    pub objects: i64,
    pub answers: i64,
    /// A tenant's sign-in connections. [`own_left`] has them by table.
    pub connections: i64,
    /// What Ordo keeps sealed for itself. [`own_left`] has it by table.
    pub own: i64,
}

impl Remaining {
    pub fn total(&self) -> i64 {
        Population::ALL.into_iter().map(|p| self.of(p)).sum()
    }

    pub fn of(&self, p: Population) -> i64 {
        match p {
            Population::Payloads => self.payloads,
            Population::Columns => self.columns,
            Population::BlobRefs => self.blobrefs,
            Population::Objects => self.objects,
            Population::Answers => self.answers,
            Population::Connections => self.connections,
            Population::Own => self.own,
        }
    }

    /// The first population still holding rows, in pass order.
    pub fn first_nonzero(&self) -> Option<(Population, i64)> {
        Population::ALL
            .into_iter()
            .map(|p| (p, self.of(p)))
            .find(|(_, n)| *n > 0)
    }
}

/// `length(c) > 0 AND get_byte(c, 0) = n`. Not `get_byte` alone: a sealed
/// column can hold zero bytes, and `get_byte` on an empty `bytea` is an
/// error rather than false.
fn under(col: &str, epoch: Epoch) -> String {
    format!("(length({col}) > 0 AND get_byte({col}, 0) = {epoch})")
}

fn q(name: &str) -> String {
    ordo_schema::ddl::q(name)
}

fn bytea(bytes: &[u8]) -> String {
    ordo_crypto::sealed::bytea_lit(bytes)
}

/// The number `sql` answers. One that does not read is not 0: nothing was
/// counted.
async fn count(tx: &TxConn, sql: &str) -> Result<i64, PoolError> {
    counted(&tx.rows(sql).await?)
}

fn counted(rows: &[TextRow]) -> Result<i64, PoolError> {
    let n = rows.first().and_then(|r| r.first()?.as_deref());
    n.and_then(|n| n.parse().ok())
        .ok_or_else(|| PoolError::db("a count came back that is not a number: not counted"))
}

/// Count every population under `epoch`. For a space whose rows are in one of
/// these databases ([`countable`]). The columns are those `schema` declares,
/// and [`undeclared`] has the others.
pub async fn remaining<'a>(
    at: impl Into<Databases<'a>>,
    schema: &Schema,
    keys: &dyn KeyProvider,
    space: &SpaceId,
    epoch: Epoch,
) -> Result<Remaining, ResealError> {
    let seen = Snapshot::of(at.into()).await?;
    let left = remaining_in(&seen, schema, keys, space, epoch).await?;
    seen.end().await?;
    Ok(left)
}

async fn remaining_in(
    seen: &Snapshot,
    schema: &Schema,
    keys: &dyn KeyProvider,
    space: &SpaceId,
    epoch: Epoch,
) -> Result<Remaining, ResealError> {
    let pool = seen.rows();
    let s = sql_lit(&space.0);
    let payloads = count(pool, &ordo_crypto::sealed::epoch_count_sql(space, epoch)).await?;
    let mut columns = 0;
    for c in columns_of(schema, pool.rows(COLUMNS_SQL).await?) {
        if c.declared {
            columns += count(pool, &c.count_sql(space, epoch)).await?;
        }
    }
    let blobrefs = count(
        pool,
        &format!(
            "SELECT count(*) FROM {} WHERE {} = {s} AND ({} OR {} OR {})",
            q(BLOB_REF_TABLE),
            q(BLOB_SPACE_COLUMN),
            under("\"mime\"", epoch),
            under("\"size\"", epoch),
            under("\"integrity\"", epoch),
        ),
    )
    .await?;
    let objects = count(pool, &ordo_crypto::blobref::epoch_count_sql(space, epoch)).await?;
    Ok(Remaining {
        payloads,
        columns,
        blobrefs,
        objects,
        answers: match pool.table_exists(ANSWERS_TABLE).await? {
            true => count(pool, &answers_sql("count(*)", space, epoch)).await?,
            false => 0,
        },
        connections: kept_count(seen, Population::Connections, keys, space, epoch).await?,
        own: kept_count(seen, Population::Own, keys, space, epoch).await?,
    })
}

/// The stored answers of `space` under `epoch`. One that is not there yet has
/// no bytes, and is not among them.
fn answers_sql(what: &str, space: &SpaceId, epoch: Epoch) -> String {
    format!(
        "SELECT {what} FROM {} WHERE \"$space\" = {} AND {}",
        q(ANSWERS_TABLE),
        sql_lit(&space.0),
        under("\"response\"", epoch)
    )
}

/// The columns of the table's key after the space, in its order.
const ANSWERS_KEY: &str = "\"principal\", \"op\", \"key\"";

/// Which stored answer of a space: its principal, its op and its key. Any of
/// them may hold any character, [`anchor_of`]'s separator included, so they are
/// never read back out of an anchor.
#[derive(Clone)]
struct AnswerKey([String; 3]);

impl AnswerKey {
    /// As a pass keeps its place. `None` from what is no such place, and the
    /// pass begins again: what it moved is no longer under the epoch.
    fn of_cursor(cursor: &str) -> Option<AnswerKey> {
        serde_json::from_str(cursor).ok().map(AnswerKey)
    }

    fn cursor(&self) -> String {
        serde_json::json!(self.0).to_string()
    }

    fn literals(&self) -> String {
        self.0.each_ref().map(|part| sql_lit(part)).join(", ")
    }

    /// The label of what the answer was sealed at.
    fn anchor(&self) -> String {
        let [principal, op, key] = &self.0;
        ordo_crypto::Anchor::Key(&anchor_of(principal, op, key)).label()
    }
}

/// A stored answer under the epoch that was asked for.
struct Answer {
    key: AnswerKey,
    sealed: Vec<u8>,
    /// Past [`WINDOW`].
    expired: bool,
    /// Sealed at the text of its key, which the row does not have
    /// ([`crate::replay_cache::IDEMPOTENCY_DDL`]).
    at_text: bool,
}

impl Answer {
    /// Whether a pass can open it. `Err` is a failure to ask.
    fn opens(&self, keys: &dyn KeyProvider, lease: &KeyLease) -> Result<bool, KeyError> {
        if self.at_text {
            return Ok(false);
        }
        let at = self.key.anchor();
        match open_label(keys, lease, ANSWERS_TABLE, ANSWERS_FIELD, &at, &self.sealed) {
            Err(KeyError::Seal) => Ok(false),
            opened => opened.map(|_| true),
        }
    }
}

/// Up to `chunk` answers of `space` under `epoch`, the ones after `after`, in
/// the order of the table's key.
async fn answers_page(
    tx: &TxConn,
    space: &SpaceId,
    epoch: Epoch,
    after: Option<&AnswerKey>,
    chunk: usize,
) -> Result<Vec<Answer>, ResealError> {
    if !tx.table_exists(ANSWERS_TABLE).await? {
        return Ok(Vec::new());
    }
    let after = after.map_or(String::new(), |k| {
        format!("AND ({ANSWERS_KEY}) > ({})", k.literals())
    });
    // A table no server of this Ordo has opened yet has the text in `"key"`.
    let versions = tx
        .rows(&format!(
            "SELECT 1 FROM pg_attribute WHERE attrelid = to_regclass({}) \
             AND attname = 'sealed_version' AND NOT attisdropped",
            sql_lit(&q(ANSWERS_TABLE))
        ))
        .await?;
    let at_text = match versions.is_empty() {
        true => "false",
        // A row that is not converted has the text, and a pass can open it.
        false => "\"sealed_version\" = 0 AND \"key_version\" <> 0",
    };
    let what = format!(
        "{ANSWERS_KEY}, encode(\"response\", 'hex'), \
         ({})::text, ({at_text})::text",
        expired_sql(WINDOW.checked_duration())
    );
    let page = tx
        .rows(&format!(
            "{} {after} ORDER BY {ANSWERS_KEY} LIMIT {}",
            answers_sql(&what, space, epoch),
            chunk.max(1)
        ))
        .await?;
    page.iter()
        .map(|r| {
            let cell = |i: usize| r.get(i).and_then(|c| c.as_deref()).unwrap_or("");
            Ok(Answer {
                key: AnswerKey([cell(0), cell(1), cell(2)].map(str::to_string)),
                sealed: unhex(cell(3))?,
                expired: matches!(cell(4), "true" | "t"),
                at_text: matches!(cell(5), "true" | "t"),
            })
        })
        .collect()
}

/// Stored answers that no pass can move. Each keeps its epoch's key.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShutAnswers {
    /// Those that no key opens.
    pub count: usize,
    /// Of them, those that no request is answered from any more ([`WINDOW`]).
    pub expired: usize,
    /// Not among `count`, and sound: an earlier Ordo sealed them at the text of
    /// their key, which only the client has. Requests are answered from them.
    pub at_text: usize,
}

/// The [`ShutAnswers`] of `space` under `epoch`. It opens every answer there,
/// `chunk` at a time.
pub async fn shut_answers<'a>(
    at: impl Into<Databases<'a>>,
    keys: &dyn KeyProvider,
    space: &SpaceId,
    epoch: Epoch,
    chunk: usize,
) -> Result<ShutAnswers, ResealError> {
    let tx = at.into().rows().begin_for(OpClass::Read).await?;
    let mut shut = ShutAnswers::default();
    let correlation = format!("reseal:{}:{epoch}:count", space.0);
    let lease = keys.release(space, Purpose::Reseal, &correlation)?;
    let mut after = None;
    loop {
        let page = answers_page(&tx, space, epoch, after.as_ref(), chunk).await?;
        let Some(last) = page.last() else {
            tx.rollback().await?;
            return Ok(shut);
        };
        after = Some(last.key.clone());
        for answer in &page {
            if answer.at_text {
                shut.at_text += 1;
            } else if !answer.opens(keys, &lease)? {
                shut.count += 1;
                shut.expired += usize::from(answer.expired);
            }
        }
    }
}

/// How many values of the tables of `population` are under `epoch`, in the
/// database that has them.
async fn kept_count(
    seen: &Snapshot,
    population: Population,
    keys: &dyn KeyProvider,
    space: &SpaceId,
    epoch: Epoch,
) -> Result<i64, ResealError> {
    let mut n = 0;
    for kept in KEPT.iter().filter(|k| k.population == population) {
        n += kept.count(seen.has(population), keys, space, epoch).await?;
    }
    Ok(n)
}

/// How much is left for the open pass off `epoch`, by population: all of them,
/// or for a space whose rows are not reached what Ordo keeps of it.
pub async fn left_to_move<'a>(
    at: impl Into<Databases<'a>>,
    schema: &Schema,
    keys: &dyn KeyProvider,
    space: &SpaceId,
    epoch: Epoch,
) -> Result<Vec<(Population, i64)>, ResealError> {
    let at = at.into();
    let reached = rows_are_reached(at, space).await?;
    let seen = Snapshot::of(at).await?;
    if !reached {
        let own = kept_count(&seen, Population::Own, keys, space, epoch).await?;
        seen.end().await?;
        return Ok(vec![(Population::Own, own)]);
    }
    let mut left = remaining_in(&seen, schema, keys, space, epoch).await?;
    let other = undeclared_in(&seen, schema, space, epoch).await?;
    seen.end().await?;
    left.columns += other.iter().map(|u| u.count).sum::<i64>();
    Ok(Population::ALL.map(|p| (p, left.of(p))).to_vec())
}

/// Values under an epoch in one of the tables Ordo keeps for itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnLeft {
    pub population: Population,
    pub table: &'static str,
    /// They open under the epoch, so a pass moves them.
    pub kept: usize,
    /// The rows whose value names the epoch and opens under no key there is, so
    /// no pass can. The row's name and never the value.
    pub unreadable: Vec<String>,
}

/// What of Ordo's own is under `epoch` of `space`, by table, each value
/// opened. A table that holds none is not in the answer. For a space whose rows
/// are not reached, neither are the tables beside them: the caller says that
/// they were not counted, as it does of the rows.
pub async fn own_left<'a>(
    at: impl Into<Databases<'a>>,
    keys: &dyn KeyProvider,
    space: &SpaceId,
    epoch: Epoch,
) -> Result<Vec<OwnLeft>, ResealError> {
    let at = at.into();
    let reached = rows_are_reached(at, space).await?;
    let seen = Snapshot::of(at).await?;
    let out = own_left_in(&seen, reached, keys, space, epoch).await?;
    seen.end().await?;
    Ok(out)
}

async fn own_left_in(
    seen: &Snapshot,
    reached: bool,
    keys: &dyn KeyProvider,
    space: &SpaceId,
    epoch: Epoch,
) -> Result<Vec<OwnLeft>, ResealError> {
    let mut out = Vec::new();
    for kept in KEPT.iter() {
        if kept.population != Population::Own && !reached {
            continue;
        }
        let left = kept
            .left(seen.has(kept.population), keys, space, epoch)
            .await?;
        if left.kept + left.unreadable.len() > 0 {
            out.push(left);
        }
    }
    Ok(out)
}

/// Values that begin with an epoch's number, in a `bytea` column the schema
/// does not declare. Sealed values begin so. Plain bytes may.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Undeclared {
    pub entity: String,
    pub column: String,
    pub count: i64,
}

/// A column of an entity table that may hold sealed values.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Column {
    entity: String,
    column: String,
    /// The field its values are sealed at.
    field: String,
    /// The schema says it is sealed. One that it does not say so of may hold
    /// values that open under no key, or that are not sealed.
    declared: bool,
}

impl Column {
    fn count_sql(&self, space: &SpaceId, epoch: Epoch) -> String {
        format!(
            "SELECT count(*) FROM {} WHERE {} = {} AND {}",
            q(&self.entity),
            q(ordo_schema::SPACE_COLUMN),
            sql_lit(&space.0),
            self.holds(epoch)
        )
    }

    /// Its value may be sealed under `epoch`. In a column that is not declared
    /// sealed, only one as long as the shortest envelope: a blob's handle is 16
    /// random bytes, and may begin with any number.
    fn holds(&self, epoch: Epoch) -> String {
        let column = q(&self.column);
        match self.declared {
            true => under(&column, epoch),
            false => format!(
                "({} AND length({column}) >= {})",
                under(&column, epoch),
                ordo_crypto::MIN_ENVELOPE
            ),
        }
    }
}

/// Every `bytea` column of the entity tables that are here, from the catalog.
/// So no other version has to be known, and a column a change has not made yet
/// is not asked for. Blind indexes are digests and are left out.
const COLUMNS_SQL: &str = "SELECT c.relname, a.attname FROM pg_class c \
     JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
     WHERE c.relkind IN ('r', 'p') AND pg_table_is_visible(c.oid) \
       AND a.atttypid = 'bytea'::regtype \
       AND left(c.relname, 1) <> '$' AND position('$bidx' in a.attname) = 0 \
       AND EXISTS (SELECT 1 FROM pg_attribute s WHERE s.attrelid = c.oid \
         AND s.attname = '$space' AND NOT s.attisdropped) \
     ORDER BY 1, 2";

/// What the answer to [`COLUMNS_SQL`] is by `schema`. Every column is in it,
/// also one that `schema` stores as plain bytes or that a version let go. The
/// version a database is at is recorded after its change, in another
/// transaction (`schema_apply::recording`), so what is written between the 2
/// may be sealed in a column that `schema` says is not.
///
/// A change fills `<field>$seal` until it takes the field's name
/// (`schema_apply::seal`), and what it holds is sealed at the field.
fn columns_of(schema: &Schema, rows: Vec<TextRow>) -> Vec<Column> {
    let mut known = BTreeMap::new();
    for e in &schema.entities {
        for f in &e.fields {
            known.insert((e.name.clone(), f.column()), f);
        }
    }
    rows.into_iter()
        .filter_map(|row| {
            let mut cells = row.into_iter().flatten();
            let at = (cells.next()?, cells.next()?);
            let declared = known.get(&at).filter(|f| f.sealed && !f.is_content());
            let (entity, column) = at;
            Some(Column {
                entity,
                field: match declared {
                    Some(f) => f.name.clone(),
                    None => column.split('$').next().unwrap_or_default().to_string(),
                },
                column,
                declared: declared.is_some(),
            })
        })
        .collect()
}

/// Values under `epoch` in columns [`remaining`] does not look at, because
/// `schema`, that of the version the rows are at, does not say they are sealed.
/// A pass moves those that open.
pub async fn undeclared<'a>(
    at: impl Into<Databases<'a>>,
    schema: &Schema,
    space: &SpaceId,
    epoch: Epoch,
) -> Result<Vec<Undeclared>, PoolError> {
    let seen = Snapshot::of(at.into()).await?;
    let out = undeclared_in(&seen, schema, space, epoch).await?;
    seen.end().await?;
    Ok(out)
}

async fn undeclared_in(
    seen: &Snapshot,
    schema: &Schema,
    space: &SpaceId,
    epoch: Epoch,
) -> Result<Vec<Undeclared>, PoolError> {
    let pool = seen.rows();
    let mut out = Vec::new();
    for c in columns_of(schema, pool.rows(COLUMNS_SQL).await?) {
        if c.declared {
            continue;
        }
        let count = count(pool, &c.count_sql(space, epoch)).await?;
        if count > 0 {
            out.push(Undeclared {
                entity: c.entity,
                column: c.column,
                count,
            });
        }
    }
    Ok(out)
}

/// [`countable`] as a yes or no, for a caller that has something to do either
/// way.
async fn rows_are_reached(at: Databases<'_>, space: &SpaceId) -> Result<bool, ResealError> {
    match countable(at, space).await {
        Ok(()) => Ok(true),
        Err(ResealError::RowsElsewhere { .. }) if at.tenant.is_none() => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether [`remaining`] over `at` can answer for `space`: `Ok` when the
/// space's rows are in one of those databases, [`ResealError::RowsElsewhere`]
/// when the tenant directory names another one.
///
/// Asked before a count is believed. Over the wrong database every count is 0,
/// which reads as "nothing is under this epoch" and would destroy the key of
/// live data.
pub async fn countable<'a>(
    at: impl Into<Databases<'a>>,
    space: &SpaceId,
) -> Result<(), ResealError> {
    let at = at.into();
    let elsewhere = |db: String| {
        Err(ResealError::RowsElsewhere {
            space: space.0.clone(),
            db,
        })
    };
    match (attached(at.control, space).await?, at.tenant) {
        (None, None) => Ok(()),
        (None, Some(_)) => elsewhere(at.control.config().db),
        (Some(own), None) => elsewhere(own.db),
        (Some(own), Some(tenant)) => {
            let to = tenant.config();
            match (&to.host, to.port, &to.db) == (&own.host, own.port, &own.db) {
                true => Ok(()),
                false => elsewhere(own.db),
            }
        }
    }
}

// ── the gate ─────────────────────────────────────────────────────────────

/// K2's answer to "may this epoch be destroyed".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    /// Nothing in the space is under the epoch. `resealed_at` is when the
    /// pass that emptied it finished, which is the date backups taken
    /// before it hold ciphertext this destruction will make unopenable.
    Clear { resealed_at: Option<u64> },
    /// Rows remain, and this is the first population that has any.
    Refused { population: Population, count: i64 },
    /// Values that may be sealed under it are in a column the version the rows
    /// are at does not declare ([`undeclared`]).
    Undeclared(Undeclared),
    /// Values Ordo itself keeps are under it, in the table named. A pass moves
    /// them ([`Population::Own`], [`Population::Connections`]).
    Kept { table: &'static str, count: usize },
    /// Values of such a table name the epoch and open under no key there is.
    /// Whose they are cannot be said, so they may be this space's. `rows` names
    /// them.
    Unreadable {
        table: &'static str,
        rows: Vec<String>,
    },
    /// The epoch new writes seal under. Rotate first.
    Current,
}

/// A table of Ordo's own that holds sealed values. `row` is what each value is
/// sealed at, and the table's name is its entity.
struct Kept {
    /// Which says the database it is in: that of the pool its writer has.
    population: Population,
    table: &'static str,
    row: &'static str,
    value: &'static str,
    /// The column is hex text and not `bytea`.
    hex: bool,
    field: &'static str,
    whose: Whose,
}

/// Whose key a value is under.
enum Whose {
    /// The system space's. `only` is the SQL for the rows that hold a value
    /// sealed at all.
    System { only: &'static str },
    /// The space this column names.
    Column(&'static str),
    /// The deployment's own space, which no row names: each value is opened to
    /// find out.
    Home,
}

/// Every one of them. The test `a_new_place_that_seals_has_to_be_listed` holds
/// the source to this list, and `what_each_writer_seals_keeps_its_epoch` of
/// `ordo-host` holds it to what the writers store.
const KEPT: [Kept; 6] = [
    Kept::new("$secrets", "name", "value", false, "value", Whose::Home),
    Kept::new("$rehearsal_key", "id", "sealed", false, "seed", Whose::Home),
    Kept::new("$clone_key", "id", "sealed", false, "secret", Whose::Home),
    Kept::new(
        "$secondfactor",
        "id",
        "secret",
        true,
        "secret",
        Whose::System {
            only: "\"kind\" = 'totp'",
        },
    ),
    Kept::new(
        "$securitykey",
        "name",
        "sealed",
        true,
        "seed",
        Whose::System { only: "true" },
    ),
    Kept::new(
        "$tenantconnection",
        "key",
        "secret",
        true,
        "client_secret",
        Whose::Column("$space"),
    ),
];

/// The tables of [`KEPT`] and the population each is of, for the test that
/// walks every place that seals.
pub fn kept_tables() -> Vec<(&'static str, Population)> {
    KEPT.iter().map(|k| (k.table, k.population)).collect()
}

impl Kept {
    const fn new(
        table: &'static str,
        row: &'static str,
        value: &'static str,
        hex: bool,
        field: &'static str,
        whose: Whose,
    ) -> Kept {
        Kept {
            // What names its space is one space's own, and is beside its rows.
            population: match whose {
                Whose::Column(_) => Population::Connections,
                Whose::System { .. } | Whose::Home => Population::Own,
            },
            table,
            row,
            value,
            hex,
            field,
            whose,
        }
    }

    /// The rows that can hold a value of `space`, as a condition. `None` when
    /// there are none: not its table, or no such table in this database.
    async fn whose(&self, tx: &TxConn, space: &SpaceId) -> Result<Option<String>, PoolError> {
        let mine = match &self.whose {
            Whose::System { .. } if space.0 != crate::erase::SYSTEM_SPACE => return Ok(None),
            Whose::System { only } => only.to_string(),
            Whose::Column(c) => format!("{} = {}", q(c), sql_lit(&space.0)),
            Whose::Home => "true".into(),
        };
        Ok(tx.table_exists(self.table).await?.then_some(mine))
    }

    /// The sealed bytes of a row that `mine` picks. `CASE`, because the rows
    /// left out may hold what is not hex, and the planner is free to look at
    /// the value first.
    fn bytes(&self, mine: &str) -> String {
        match self.hex {
            true => format!("CASE WHEN {mine} THEN decode({}, 'hex') END", q(self.value)),
            false => q(self.value),
        }
    }

    /// The values under `epoch` and what each is sealed at, in that order:
    /// all of them, or the first `most` after a place.
    async fn values(
        &self,
        tx: &TxConn,
        mine: &str,
        epoch: Epoch,
        page: Option<(&str, usize)>,
    ) -> Result<Vec<(String, Vec<u8>)>, ResealError> {
        let (row, value) = (format!("{}::text", q(self.row)), self.bytes(mine));
        let (after, limit) = match page {
            Some((after, most)) => (
                format!("AND {row} > {}", sql_lit(after)),
                format!("LIMIT {}", most.max(1)),
            ),
            None => (String::new(), String::new()),
        };
        let rows = tx
            .rows(&format!(
                "SELECT {row}, encode({value}, 'hex') FROM {} WHERE {mine} AND {} {after} \
                 ORDER BY {row} {limit}",
                q(self.table),
                under(&value, epoch)
            ))
            .await?;
        rows.into_iter()
            .map(|r| {
                let mut cells = r.into_iter().flatten();
                match (cells.next(), cells.next()) {
                    (Some(at), Some(sealed)) => Ok((at, unhex(&sealed)?)),
                    _ => Err(ResealError::Malformed {
                        at: self.table.to_string(),
                    }),
                }
            })
            .collect()
    }

    /// How many values are under `epoch` of `space`. Only a table that does
    /// not say whose they are has its values opened, and those hold few.
    async fn count(
        &self,
        tx: &TxConn,
        keys: &dyn KeyProvider,
        space: &SpaceId,
        epoch: Epoch,
    ) -> Result<i64, ResealError> {
        if matches!(self.whose, Whose::Home) {
            let left = self.left(tx, keys, space, epoch).await?;
            return Ok((left.kept + left.unreadable.len()) as i64);
        }
        let Some(mine) = self.whose(tx, space).await? else {
            return Ok(0);
        };
        let sql = format!(
            "SELECT count(*) FROM {} WHERE {mine} AND {}",
            q(self.table),
            under(&self.bytes(&mine), epoch)
        );
        Ok(count(tx, &sql).await?)
    }

    /// The values under `epoch` that have to keep it, each opened.
    ///
    /// Every space has an epoch 1, so a value that names the epoch may be
    /// another space's. **That has to be shown**: by the table, which says
    /// whose it is, or by opening the value under that other space's key. A
    /// value that only fails to open here proves nothing (it may be damaged,
    /// or looked for at the wrong place), and is [`OwnLeft::unreadable`].
    async fn left(
        &self,
        tx: &TxConn,
        keys: &dyn KeyProvider,
        space: &SpaceId,
        epoch: Epoch,
    ) -> Result<OwnLeft, ResealError> {
        let mut left = OwnLeft {
            population: self.population,
            table: self.table,
            kept: 0,
            unreadable: Vec::new(),
        };
        let Some(mine) = self.whose(tx, space).await? else {
            return Ok(left);
        };
        let rows = self.values(tx, &mine, epoch, None).await?;
        let mut others = None;
        for (at, sealed) in &rows {
            if self.opens(keys, space, at, sealed)? {
                left.kept += 1;
                continue;
            }
            let mut anothers = false;
            if matches!(self.whose, Whose::Home) {
                if others.is_none() {
                    others = Some(others_with(tx, space, epoch).await?);
                }
                for other in others.iter().flatten() {
                    anothers = anothers || self.opens(keys, other, at, sealed)?;
                }
            }
            if !anothers {
                left.unreadable.push(at.clone());
            }
        }
        Ok(left)
    }

    fn opens(
        &self,
        keys: &dyn KeyProvider,
        space: &SpaceId,
        at: &str,
        sealed: &[u8],
    ) -> Result<bool, ResealError> {
        let lease = keys.release(space, Purpose::Read, "keys-destroy")?;
        let at = ordo_crypto::Anchor::Row(at);
        match keys.open_at(&lease, self.table, self.field, at, sealed) {
            Ok(plain) => {
                drop(Zeroizing::new(plain));
                Ok(true)
            }
            Err(KeyError::Seal) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

/// The other spaces that have a key of this number.
async fn others_with(
    tx: &TxConn,
    space: &SpaceId,
    epoch: Epoch,
) -> Result<Vec<SpaceId>, PoolError> {
    let rows = tx
        .rows(&format!(
            r#"SELECT "space" FROM "$keycustody"
               WHERE "kind" = 'dek' AND "epoch" = {epoch} AND "space" <> {} ORDER BY "space""#,
            sql_lit(&space.0)
        ))
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|r| r.into_iter().next().flatten().map(SpaceId))
        .collect())
}

/// Count every population and resolve the gate. The check
/// `KeyProvider::destroy_epoch`'s doc says the caller owes.
///
/// With every population re-sealed, the §7 rule ("no command image within
/// the undo horizon is tagged with the epoch") is discharged by the count:
/// an image is tagged with an epoch through the payload row its handle
/// names, and a zero count means no such row exists, inside the horizon
/// or out of it. The horizon is therefore not consulted separately, and
/// the confirmation prints the one thing the pass cannot reach, which is
/// a backup taken before it finished.
///
/// A space whose rows are in a database that is not in `at` is refused
/// ([`countable`]).
pub async fn destroy_gate<'a>(
    at: impl Into<Databases<'a>>,
    schema: &Schema,
    keys: &dyn KeyProvider,
    space: &SpaceId,
    epoch: Epoch,
) -> Result<Gate, ResealError> {
    if keys.current_epoch(space)? == epoch {
        return Ok(Gate::Current);
    }
    let at = at.into();
    countable(at, space).await?;
    let seen = Snapshot::of(at).await?;
    let gate = gate_in(&seen, schema, keys, space, epoch).await?;
    seen.end().await?;
    if let Some(held) = gate {
        return Ok(held);
    }
    let resealed_at = passes(at, space)
        .await?
        .into_iter()
        .filter(|r| r.from_epoch == epoch)
        .filter_map(|r| r.finished_at)
        .max();
    Ok(Gate::Clear { resealed_at })
}

/// What holds `epoch` in one [`Snapshot`], or `None`.
async fn gate_in(
    seen: &Snapshot,
    schema: &Schema,
    keys: &dyn KeyProvider,
    space: &SpaceId,
    epoch: Epoch,
) -> Result<Option<Gate>, ResealError> {
    let left = remaining_in(seen, schema, keys, space, epoch).await?;
    match left.first_nonzero() {
        // Said by table below.
        None | Some((Population::Connections | Population::Own, _)) => {}
        Some((population, count)) => return Ok(Some(Gate::Refused { population, count })),
    }
    if let Some(found) = undeclared_in(seen, schema, space, epoch)
        .await?
        .into_iter()
        .next()
    {
        return Ok(Some(Gate::Undeclared(found)));
    }
    let own = own_left_in(seen, true, keys, space, epoch).await?;
    Ok(own.into_iter().next().map(|own| {
        let table = own.table;
        match own.kept {
            0 => Gate::Unreadable {
                table,
                rows: own.unreadable,
            },
            count => Gate::Kept { table, count },
        }
    }))
}

/// **The gate, and the destruction if it is clear, as one act.** The answer
/// is the gate's; the key is gone when it is [`Gate::Clear`].
///
/// The caller first makes sure that nothing seals under the epoch any more,
/// and that what did has ended, in this order:
///
/// 1. every server has read the keys since the rotation
///    ([`crate::nodes::keys_behind`]), so none begins to;
/// 2. every transaction that was open then has ended ([`open_transactions`]),
///    so what one sealed is in the count or was never written.
///
/// What was sealed before its transaction began holds the key itself: an
/// upload ([`crate::Executor::attach_write`]), a value Ordo keeps
/// ([`crate::keystore::write_sealed`]), a backfill's chunk. So does anything a
/// process seals that no server knows of.
///
/// **The count after that is one snapshot of each database, and a snapshot with
/// nothing under the epoch stays true.** A value under it can only come from a
/// transaction that is open at the snapshot or begins later, and such a one
///
/// - does not seal it: by 1 and 2 no server has the key as its newest, and what
///   was sealed before is stored by now, or is refused;
/// - may copy it from a row, into the image of an update, a delete or an undo.
///   It locks the row before it reads it (`SELECT ... FOR UPDATE`) and holds it
///   to its end, so nobody moves that value meanwhile and the snapshot still has
///   it in the row. With none in any row there is nothing to copy. Nothing
///   copies one out of an image: an undo opens it and seals it again.
///
/// Counted table by table, each by a statement of its own, such a write was
/// missed: it committed between 2 of them and took the value from the table
/// counted last to the one counted first.
///
/// A lock the writer takes on the key's row is not enough by itself: a
/// deletion that waited for the writer would still go on, on a count made
/// before it. Here the row is locked first and the count made after.
///
/// A writer in a tenant's own database has no key's row to hold. There the
/// caller raises the fence ([`crate::keystore::raise_fence`]) between 1 and 2,
/// and 2 is of both databases. `raised` is what that answered. Nothing is
/// destroyed unless that fence stands and was not lowered since, asked while the
/// key's row is locked ([`crate::keystore::clear_fence`] locks it too).
///
/// The caller lets go of the fence afterwards, whatever this answered.
pub async fn destroy<'a>(
    at: impl Into<Databases<'a>>,
    schema: &Schema,
    keys: &dyn KeyProvider,
    space: &SpaceId,
    epoch: Epoch,
    raised: Option<crate::keystore::Fence>,
) -> Result<Gate, ResealError> {
    let at = at.into();
    let ask = async {
        let gate = destroy_gate(at, schema, keys, space, epoch).await?;
        if let (Some(tenant), Gate::Clear { .. }) = (at.tenant, &gate) {
            let now = crate::keystore::fence_of(tenant, space).await?;
            let stands = now.zip(raised).is_some_and(|(now, raised)| {
                now.refuses(epoch) && raised.refuses(epoch) && now.cleared == raised.cleared
            });
            if !stands {
                return Err(ResealError::NotFenced {
                    space: space.0.clone(),
                    epoch,
                });
            }
        }
        Ok(gate)
    };
    let gate = crate::keystore::destroy_epoch_when(at.control, space, epoch, ask, |gate| {
        matches!(gate, Gate::Clear { .. })
    })
    .await?;
    // This process holds the key too.
    keys.forget(space);
    Ok(gate)
}

/// The transactions open in this database now, but for this connection's own.
/// Each has a name no later one is given. Read from the locks every
/// transaction holds on itself, which every role may see, as
/// `CREATE INDEX CONCURRENTLY` does.
pub async fn open_transactions(
    pool: &Pool,
) -> Result<std::collections::BTreeSet<String>, PoolError> {
    let rows = pool
        .rows(
            "SELECT l.\"virtualtransaction\" || ' (process ' || l.\"pid\" || ')' \
             FROM pg_locks l JOIN pg_stat_activity a ON a.\"pid\" = l.\"pid\" \
             WHERE l.\"locktype\" = 'virtualxid' AND l.\"granted\" \
               AND a.\"datname\" = current_database() AND a.\"usename\" IS NOT NULL \
               AND l.\"pid\" <> pg_backend_pid()",
        )
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|r| r.into_iter().next().flatten())
        .collect())
}

// ── the pass ─────────────────────────────────────────────────────────────

/// What one [`Reseal::step`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// No open pass for the space.
    Idle,
    /// One chunk committed. 0 and 0 when it moved nothing: a population closed
    /// with others still open, or another server had done this chunk first and
    /// nothing of it was stored here.
    Moved {
        from_epoch: Epoch,
        population: Population,
        done: u64,
        skipped: u64,
    },
    /// A population's cursor was exhausted, the re-count found rows, and
    /// the cursor was re-opened for another sweep.
    Reopened {
        from_epoch: Epoch,
        population: Population,
        count: i64,
    },
    /// Rows remain that nothing can move now (see [`PassState::Blocked`]).
    Blocked {
        from_epoch: Epoch,
        population: Population,
        count: i64,
    },
    /// Every population is at zero. Returned once per pass, by the one server
    /// that closed it.
    Completed { from_epoch: Epoch },
    /// What Ordo keeps of the space is at zero, and the pass over the space's
    /// rows, in a database of its own, is not over. Returned once per pass, and
    /// never says that the epoch is empty.
    OwnMoved { from_epoch: Epoch },
}

/// The pass engine. Holds references, because the worker builds one per
/// run over what its context holds and the CLI builds one per command.
pub struct Reseal<'a> {
    /// The control database.
    pub pool: &'a Pool,
    /// The space's own database, when it has one and it was reached. Without
    /// it only what Ordo keeps of such a space is moved.
    pub tenant: Option<&'a Pool>,
    pub keys: &'a dyn KeyProvider,
    /// Of the version the space's rows are at ([`Programs`]).
    pub schema: &'a Schema,
    pub space: &'a SpaceId,
    /// Rows per chunk. The throttle's other half is the worker's tick.
    pub chunk: usize,
    /// Where a space's objects are. `None` leaves the object population
    /// counted and blocked; the worker hands the deployment's resolver in,
    /// the CLI has none.
    pub stores: Option<&'a dyn ordo_blob::StoreResolver>,
}

/// [`KeyProvider::open_at`] at a stored anchor label. A label that names no
/// anchor never opens. The plaintext is overwritten when it is dropped.
fn open_label(
    keys: &dyn KeyProvider,
    lease: &KeyLease,
    entity: &str,
    field: &str,
    label: &str,
    sealed: &[u8],
) -> Result<Zeroizing<Vec<u8>>, KeyError> {
    let anchor = ordo_crypto::Anchor::parse(label).ok_or(KeyError::Seal)?;
    keys.open_at(lease, entity, field, anchor, sealed)
        .map(Zeroizing::new)
}

/// [`open_label`]'s sealing half.
fn seal_label(
    keys: &dyn KeyProvider,
    lease: &KeyLease,
    entity: &str,
    field: &str,
    label: &str,
    plain: &[u8],
) -> Result<Vec<u8>, KeyError> {
    let anchor = ordo_crypto::Anchor::parse(label).ok_or(KeyError::Seal)?;
    keys.seal_at(lease, entity, field, anchor, plain)
}

/// What a chunk of `row` did.
fn moved(row: &PassRow, done: u64, skipped: u64) -> Step {
    Step::Moved {
        from_epoch: row.from_epoch,
        population: row.population,
        done,
        skipped,
    }
}

/// What a tenant's own database has of a pass.
enum Told {
    /// The passes there with a chunk to move.
    Open(Vec<PassRow>),
    /// One had ended, and this step wrote it back.
    Over(Step),
}

/// The rows of the pass off `from`, locked until `tx` ends.
async fn locked(tx: &TxConn, space: &SpaceId, from: Epoch) -> Result<Vec<PassRow>, PoolError> {
    tx.rows(&format!(
        "SELECT {PASS_COLUMNS} FROM \"{RESEAL_TABLE}\" \
         WHERE \"space\" = {} AND \"from_epoch\" = {from} \
         ORDER BY \"population\" FOR UPDATE",
        sql_lit(&space.0)
    ))
    .await?
    .iter()
    .map(PassRow::of)
    .collect()
}

/// The write that ends a sweep of `population` in `state`.
fn set_state(
    space: &SpaceId,
    from: Epoch,
    population: Population,
    state: PassState,
    now: u64,
) -> String {
    let rest = match state {
        PassState::Done => format!("\"finished_at\" = coalesce(\"finished_at\", {now})"),
        PassState::Blocked => "\"finished_at\" = NULL".into(),
        _ => format!("\"cursor\" = NULL, \"finished_at\" = NULL, \"advanced_at\" = {now}"),
    };
    format!(
        "UPDATE \"{RESEAL_TABLE}\" SET \"state\" = {}, {rest} \
         WHERE \"space\" = {} AND \"from_epoch\" = {from} AND \"population\" = {}",
        sql_lit(state.as_str()),
        sql_lit(&space.0),
        sql_lit(population.as_str()),
    )
}

/// Whether the pass is over for every population. A pass an older Ordo enqueued
/// for a tenant has only the one of Ordo's own.
fn all_done(rows: &[PassRow]) -> bool {
    Population::ALL.iter().all(|p| {
        let mut of = rows.iter().filter(|r| r.population == *p);
        of.any(|r| r.state == PassState::Done)
    })
}

/// One row read from a population, before the crypto.
struct Item {
    /// The keyset position this row occupies, as the cursor will store it.
    at: String,
    entity: String,
    field: String,
    /// The label of the anchor the envelopes were sealed at: the row for a
    /// column, the row a payload images, the object for a reference.
    anchor: String,
    /// The envelopes to move. One for payloads and columns; up to three
    /// for a `$blobref` row, `None` where the column is already current.
    envelopes: Vec<Option<Vec<u8>>>,
}

/// One chunk's outcome, inside its transaction.
struct Chunk {
    done: u64,
    skipped: u64,
    /// The last keyset position read, or `None` when the read was empty.
    last: Option<String>,
    digest: String,
}

impl Reseal<'_> {
    /// Run one chunk. Never loops: the worker's tick is the inter-chunk
    /// delay, and a caller that wants the whole pass calls this until
    /// [`Step::Idle`].
    pub async fn step(&self, now: u64) -> Result<Step, ResealError> {
        let ours = pass_rows(self.pool, self.space).await?;
        let mut open: Vec<PassRow> = ours.iter().filter(|r| r.is_open()).cloned().collect();
        if open.is_empty() {
            return Ok(Step::Idle);
        }
        let elsewhere = attached(self.pool, self.space).await?.is_some();
        if elsewhere || self.tenant.is_some() {
            open.retain(|r| r.population == Population::Own);
            if rows_are_reached(self.at(), self.space).await? {
                match self.told(&ours, now).await? {
                    Told::Over(step) => return Ok(step),
                    Told::Open(theirs) => open.extend(theirs),
                }
            }
        }
        let Some(row) = open
            .into_iter()
            .min_by_key(|r| (r.from_epoch, r.population))
        else {
            return Ok(Step::Idle);
        };
        match self.keys.current_epoch(self.space) {
            Ok(current) if current == row.from_epoch => {
                return Err(ResealError::EpochIsCurrent(row.from_epoch))
            }
            Ok(_) => {}
            // The space was erased, and nothing of it is left to open.
            Err(KeyError::UnknownSpace) => {
                close_erased(self.pool, self.space).await?;
                return Ok(Step::Idle);
            }
            Err(e) => return Err(e.into()),
        }
        let moved = match row.population {
            Population::Connections | Population::Own => self.own_chunk(&row, now).await,
            _ => self.chunk_of(&row, now).await,
        };
        match moved {
            Ok(step) => Ok(step),
            Err(e) => {
                // Counted outside the chunk's transaction, which rolled
                // back: the count is the operator's evidence of a pass
                // that is trying and failing, which the stuck gauge
                // cannot tell from one that is not running.
                let _ = self
                    .at()
                    .of(row.population)
                    .rows(&format!(
                        "UPDATE \"{RESEAL_TABLE}\" SET \"attempts\" = \"attempts\" + 1 \
                         WHERE \"space\" = {} AND \"from_epoch\" = {} AND \"population\" = {}",
                        sql_lit(&self.space.0),
                        row.from_epoch,
                        sql_lit(row.population.as_str())
                    ))
                    .await;
                Err(e)
            }
        }
    }

    fn at(&self) -> Databases<'_> {
        Databases {
            control: self.pool,
            tenant: self.tenant,
        }
    }

    // ── a tenant's own database ──

    /// Bring the 2 databases to say the same of the passes over the tenant's
    /// rows: a pass that is owed is enqueued in the tenant's, and one that is
    /// over there is written back. Neither is one transaction with the other, so
    /// each may be done twice: a pass that is told of again is swept again, and
    /// finds nothing.
    async fn told(&self, ours: &[PassRow], now: u64) -> Result<Told, ResealError> {
        let tenant = self.at().rows();
        let mut theirs = tenant_rows(tenant, self.space).await?;
        let of_rows = |r: &&PassRow| r.population != Population::Own && r.is_open();
        let known = |theirs: &[PassRow], r: &PassRow| theirs.iter().any(|t| t.same_pass(r));
        // Also one that the tenant's database lost, which a restore can do.
        let owed: Vec<&PassRow> = ours
            .iter()
            .filter(of_rows)
            .filter(|r| r.state == PassState::Pending || !known(&theirs, r))
            .collect();
        if !owed.is_empty() {
            ensure_tables(tenant).await?;
            for r in &owed {
                let epochs = (r.from_epoch, r.to_epoch);
                enqueue_one(tenant, self.space, epochs, r.population, &r.reason, now).await?;
            }
            for r in owed {
                self.pool
                    .rows(&format!(
                        "UPDATE \"{RESEAL_TABLE}\" SET \"state\" = 'running' \
                         WHERE \"space\" = {} AND \"from_epoch\" = {} AND \"population\" = {} \
                           AND \"state\" = 'pending' AND \"advanced_at\" = {}",
                        sql_lit(&self.space.0),
                        r.from_epoch,
                        sql_lit(r.population.as_str()),
                        r.advanced_at,
                    ))
                    .await?;
            }
            theirs = tenant_rows(tenant, self.space).await?;
        }
        let mut epochs: Vec<Epoch> = ours.iter().filter(of_rows).map(|r| r.from_epoch).collect();
        epochs.dedup();
        for from in &epochs {
            let mut of = theirs
                .iter()
                .filter(|t| t.from_epoch == *from && t.population != Population::Own);
            if of.all(|t| !t.is_open()) {
                if let Some(step) = self.written_back(*from, &theirs, now).await? {
                    return Ok(Told::Over(step));
                }
            }
        }
        // Those the control database has closed are not gone on with.
        theirs.retain(|t| t.is_open() && ours.iter().filter(of_rows).any(|r| r.same_pass(t)));
        Ok(Told::Open(theirs))
    }

    /// Write in the control database how the pass over the tenant's rows ended.
    /// The step to answer, or `None` when another server wrote it first.
    async fn written_back(
        &self,
        from: Epoch,
        theirs: &[PassRow],
        now: u64,
    ) -> Result<Option<Step>, ResealError> {
        let tx = self.pool.begin().await?;
        let mut ours = locked(&tx, self.space, from).await?;
        let mut wrote = false;
        for r in ours.iter_mut().filter(|r| r.state == PassState::Running) {
            let ended = theirs.iter().find(|t| t.same_pass(r) && !t.is_open());
            let Some(ended) = ended.filter(|_| r.population != Population::Own) else {
                continue;
            };
            r.state = ended.state;
            tx.rows(&set_state(self.space, from, r.population, r.state, now))
                .await?;
            wrote = true;
        }
        if !wrote {
            tx.rollback().await?;
            return Ok(None);
        }
        tx.commit().await?;
        Ok(Some(match all_done(&ours) {
            true => Step::Completed { from_epoch: from },
            false => Step::Moved {
                from_epoch: from,
                population: Population::Objects,
                done: 0,
                skipped: 0,
            },
        }))
    }

    async fn chunk_of(&self, row: &PassRow, now: u64) -> Result<Step, ResealError> {
        let from = row.from_epoch;
        let correlation = format!("reseal:{}:{}:{}", self.space.0, from, row.population);
        let tx = self.at().rows().begin_for(OpClass::AddressedWrite).await?;

        let chunk = match row.population {
            Population::Payloads => {
                let items = self.read_payloads(&tx, from, row.cursor.as_deref()).await?;
                let lease = self.lease(&correlation)?;
                self.move_payloads(&tx, &lease, from, items).await?
            }
            Population::Columns => {
                let columns = columns_of(self.schema, tx.rows(COLUMNS_SQL).await?);
                match column_position(&columns, row.cursor.as_deref()) {
                    None => Chunk {
                        done: 0,
                        skipped: 0,
                        last: None,
                        digest: String::new(),
                    },
                    Some((i, after)) => {
                        let column = &columns[i];
                        let items = self.read_columns(&tx, from, column, &after).await?;
                        let lease = self.lease(&correlation)?;
                        let mut c = self.move_columns(&tx, &lease, column, items).await?;
                        // An exhausted column advances to the next one rather
                        // than ending the population.
                        if c.last.is_none() {
                            if let Some(next) = columns.get(i + 1) {
                                c.last = Some(column_cursor(&next.entity, &next.column, ""));
                            }
                        }
                        c
                    }
                }
            }
            Population::BlobRefs => {
                let items = self.read_blobrefs(&tx, from, row.cursor.as_deref()).await?;
                let lease = self.lease(&correlation)?;
                self.move_blobrefs(&tx, &lease, from, items).await?
            }
            Population::Objects => match self.stores {
                // No store wired: the population is closed and the re-count
                // below reports it blocked.
                None => Chunk {
                    done: 0,
                    skipped: 0,
                    last: None,
                    digest: String::new(),
                },
                Some(stores) => {
                    let items = self.read_objects(&tx, from, row.cursor.as_deref()).await?;
                    let lease = self.lease(&correlation)?;
                    self.move_objects(&tx, stores, &lease, from, items, now)
                        .await?
                }
            },
            Population::Answers => {
                let after = row.cursor.as_deref().and_then(AnswerKey::of_cursor);
                let items = self.read_answers(&tx, from, after.as_ref()).await?;
                let lease = self.lease(&correlation)?;
                self.move_answers(&tx, &lease, items).await?
            }
            Population::Connections | Population::Own => return self.own_chunk(row, now).await,
        };

        self.stored(tx, row, chunk, now).await
    }

    /// End a chunk: its values and its progress are one transaction, so a
    /// process that ends before the commit leaves neither.
    ///
    /// The progress is written only over the state and the cursor the chunk
    /// began from. Another server that moved the row since did the same
    /// chunk, and then nothing of this one is stored. A chunk that read
    /// nothing closes its population.
    async fn stored(
        &self,
        tx: TxConn,
        row: &PassRow,
        chunk: Chunk,
        now: u64,
    ) -> Result<Step, ResealError> {
        let Some(cursor) = &chunk.last else {
            tx.rollback().await?;
            return self.close(row, now).await;
        };
        let said = tx
            .rows(&format!(
                "UPDATE \"{RESEAL_TABLE}\" SET \"state\" = 'running', \"cursor\" = {}, \
                 \"rows_done\" = \"rows_done\" + {}, \"rows_skipped\" = \"rows_skipped\" + {}, \
                 \"chunk_digest\" = {}, \"advanced_at\" = {now} \
                 WHERE \"space\" = {} AND \"from_epoch\" = {} AND \"population\" = {} \
                   AND \"state\" = {} AND \"cursor\" IS NOT DISTINCT FROM {} RETURNING 1",
                sql_lit(cursor),
                chunk.done,
                chunk.skipped,
                sql_lit(&chunk.digest),
                sql_lit(&self.space.0),
                row.from_epoch,
                sql_lit(row.population.as_str()),
                sql_lit(row.state.as_str()),
                row.cursor.as_deref().map_or("NULL".into(), sql_lit),
            ))
            .await?;
        if said.is_empty() {
            tx.rollback().await?;
            return Ok(moved(row, 0, 0));
        }
        tx.commit().await?;
        Ok(moved(row, chunk.done, chunk.skipped))
    }

    // ── what Ordo keeps ──

    /// One chunk of [`Population::Connections`] or [`Population::Own`], from the
    /// first table at or after the cursor that has any, in the database those
    /// tables are in.
    ///
    /// Each value is stored as its writers store it
    /// ([`crate::keystore::write_sealed_in`]): while the new key is held, and
    /// only over the envelope that was read, so a value set again meanwhile
    /// stays as it was set. All of it is sealed before the transaction begins.
    ///
    /// A value that does not open is passed over, so one damaged value does
    /// not hold up the rest. [`Reseal::close`] says what it means.
    async fn own_chunk(&self, row: &PassRow, now: u64) -> Result<Step, ResealError> {
        let from = row.from_epoch;
        let pool = self.at().of(row.population);
        let mut chunk = Chunk {
            done: 0,
            skipped: 0,
            last: None,
            digest: String::new(),
        };
        let (first, mut after) = match row.cursor.as_deref().and_then(parse_column_cursor) {
            Some((table, _, at)) => match KEPT.iter().position(|k| k.table == table) {
                Some(i) => (i, at),
                None => (0, String::new()),
            },
            None => (0, String::new()),
        };
        let here = |k: &&Kept| k.population == row.population;
        for kept in KEPT[first..].iter().filter(here) {
            let after = std::mem::take(&mut after);
            let read = pool.begin_for(OpClass::Read).await?;
            let Some(mine) = kept.whose(&read, self.space).await? else {
                read.rollback().await?;
                continue;
            };
            let page = Some((after.as_str(), self.chunk));
            let values = kept.values(&read, &mine, from, page).await?;
            read.rollback().await?;
            if values.is_empty() {
                continue;
            }
            let lease = self.lease(&format!("reseal:{}:{from}:{}", self.space.0, kept.table))?;
            let mut sealed = Vec::with_capacity(values.len());
            for (at, old) in values {
                chunk.last = Some(column_cursor(kept.table, kept.field, &at));
                let anchor = ordo_crypto::Anchor::Row(&at).label();
                let place = format!("{}#{at}", kept.table);
                let new = match self.reseal_one(
                    &lease,
                    row.population,
                    &place,
                    kept.table,
                    kept.field,
                    &anchor,
                    &old,
                ) {
                    Err(ResealError::Key(KeyError::Seal)) => {
                        chunk.skipped += 1;
                        continue;
                    }
                    new => new?,
                };
                sealed.push((at, old, new));
            }
            let tx = pool.begin().await?;
            let mut hasher = Sha256::new();
            for (at, old, new) in sealed {
                let stored = match kept.hex {
                    true => sql_lit(&ordo_crypto::hex(&new)),
                    false => bytea(&new),
                };
                let update = format!(
                    "UPDATE {} SET {} = {stored} WHERE {mine} AND {}::text = {} AND {} = {} \
                     RETURNING 1",
                    q(kept.table),
                    q(kept.value),
                    q(kept.row),
                    sql_lit(&at),
                    kept.bytes(&mine),
                    bytea(&old),
                );
                let updated =
                    crate::keystore::write_sealed_in(&tx, self.space, &new, &update).await?;
                tally(&mut chunk, &mut hasher, updated.len(), &at, &new);
            }
            chunk.digest = ordo_crypto::hex(&hasher.finalize());
            return self.stored(tx, row, chunk, now).await;
        }
        self.close(row, now).await
    }

    /// Close a population that has nothing left to read. With others of the
    /// epoch still open that is all. For the last one everything is counted
    /// again, and what the count says is stored with it: done, blocked, or
    /// open for another sweep.
    ///
    /// One transaction, over the rows of the pass locked, and only from the
    /// state and the cursor `row` was read in. So a population is never left
    /// `done` over values the count would have found, and of 2 servers that
    /// get here one closes the pass and the other changes nothing.
    ///
    /// Where the space has a database of its own, "the others" are those of the
    /// same database: each has its part of the pass, and closes it.
    async fn close(&self, row: &PassRow, now: u64) -> Result<Step, ResealError> {
        let from = row.from_epoch;
        let split = self.tenant.is_some() || !rows_are_reached(self.at(), self.space).await?;
        let own = |p: Population| p == Population::Own;
        let part = |p: Population| !split || own(p) == own(row.population);
        let pool = self.at().of(row.population);
        let others = |rows: &[PassRow]| {
            rows.iter().any(|r| {
                r.from_epoch == from
                    && r.population != row.population
                    && part(r.population)
                    && r.is_open()
            })
        };
        let verdict = match others(&pass_rows(pool, self.space).await?) {
            true => None,
            false => {
                let mut all = self.verdict(from).await?;
                all.retain(|(p, _, _)| part(*p));
                Some(all)
            }
        };

        let tx = pool.begin().await?;
        let mut locked = locked(&tx, self.space, from).await?;
        let as_read = locked.iter().any(|r| {
            (r.population, r.state, &r.cursor) == (row.population, row.state, &row.cursor)
        });
        let others = others(&locked);
        // Moved by another server since, or the last other population closed
        // after the look above: the next step counts.
        if !as_read || (verdict.is_none() && !others) {
            tx.rollback().await?;
            return Ok(moved(row, 0, 0));
        }
        let set = |population: Population, state: PassState| {
            set_state(self.space, from, population, state, now)
        };
        let verdict = match verdict {
            Some(verdict) if !others => verdict,
            _ => {
                tx.rows(&set(row.population, PassState::Done)).await?;
                tx.commit().await?;
                return Ok(moved(row, 0, 0));
            }
        };
        for (population, state, _) in &verdict {
            tx.rows(&set(*population, *state)).await?;
            for r in locked.iter_mut().filter(|r| r.population == *population) {
                r.state = *state;
            }
        }
        tx.commit().await?;

        let first = |state: PassState| {
            let mut of = verdict.iter().filter(move |(_, s, _)| *s == state);
            of.next()
                .map(|(population, _, count)| (*population, *count))
        };
        Ok(
            match (first(PassState::Pending), first(PassState::Blocked)) {
                (Some((population, count)), _) => Step::Reopened {
                    from_epoch: from,
                    population,
                    count,
                },
                (None, Some((population, count))) => Step::Blocked {
                    from_epoch: from,
                    population,
                    count,
                },
                (None, None) if !split => Step::Completed { from_epoch: from },
                // The control database is told of it at the next step, which
                // says whether that was all.
                (None, None) if !own(row.population) => moved(row, 0, 0),
                (None, None) if all_done(&locked) => Step::Completed { from_epoch: from },
                (None, None) => Step::OwnMoved { from_epoch: from },
            },
        )
    }

    /// The state each population a pass can reach is in once all of them were
    /// read to the end, and how many values are left in it.
    async fn verdict(&self, from: Epoch) -> Result<Vec<(Population, PassState, i64)>, ResealError> {
        let left = left_to_move(self.at(), self.schema, self.keys, self.space, from).await?;
        let mut out = Vec::with_capacity(left.len());
        for (population, count) in left {
            // Objects are never re-opened by the pass itself: what an objects
            // sweep leaves behind is old pairs only `blobgc` can retire, and
            // re-opening would scan them once per tick forever. Neither are
            // values that open under no key, of Ordo's own or in a column the
            // schema does not declare. `ordo keys reseal` re-opens the row when
            // the deployment owner wants another sweep.
            let stays = match population {
                _ if count == 0 => false,
                Population::Objects => true,
                Population::Connections | Population::Own => {
                    own_left(self.at(), self.keys, self.space, from)
                        .await?
                        .iter()
                        .all(|own| own.population != population || own.kept == 0)
                }
                Population::Columns => !self.any_column_opens(from).await?,
                Population::Answers => !self.any_answer_opens(from).await?,
                _ => false,
            };
            let state = match (count > 0, stays) {
                (false, _) => PassState::Done,
                (true, true) => PassState::Blocked,
                (true, false) => PassState::Pending,
            };
            out.push((population, state, count));
        }
        Ok(out)
    }

    fn lease(&self, correlation: &str) -> Result<KeyLease, KeyError> {
        self.keys.release(self.space, Purpose::Reseal, correlation)
    }

    /// Open under `from`, seal under the current epoch, open the result,
    /// compare, and hand back only the new envelope. The plaintext never leaves
    /// this function, and is overwritten here.
    #[allow(clippy::too_many_arguments)]
    fn reseal_one(
        &self,
        lease: &KeyLease,
        population: Population,
        at: &str,
        entity: &str,
        field: &str,
        anchor: &str,
        old: &[u8],
    ) -> Result<Vec<u8>, ResealError> {
        // The value moves to a new epoch and stays at the anchor it was
        // sealed at: the label is read off the row (or the payload), never
        // made up here, so a reseal cannot quietly re-home a value.
        let plain = open_label(self.keys, lease, entity, field, anchor, old)?;
        let new = seal_label(self.keys, lease, entity, field, anchor, &plain)?;
        let back = match open_label(self.keys, lease, entity, field, anchor, &new) {
            // Said of the new envelope, never of the one that was read.
            Err(KeyError::Seal) => None,
            back => Some(back?),
        };
        if back.as_deref() != Some(&*plain)
            || ordo_crypto::envelope_epoch(&new) == ordo_crypto::envelope_epoch(old)
        {
            return Err(ResealError::Verify {
                population,
                at: at.to_string(),
            });
        }
        Ok(new)
    }

    // ── payloads ──

    async fn read_payloads(
        &self,
        tx: &TxConn,
        from: Epoch,
        cursor: Option<&str>,
    ) -> Result<Vec<Item>, ResealError> {
        let after = match cursor {
            Some(c) => format!("AND \"ref\" > {}", bytea(&unhex(c)?)),
            None => String::new(),
        };
        let rows = tx
            .rows(&format!(
                "SELECT encode(\"ref\", 'hex'), \"entity\", \"field\", encode(\"payload\", 'hex'), \
                 \"anchor\" \
                 FROM {} WHERE {} = {} AND \"epoch\" = {from} {after} \
                 ORDER BY \"ref\" LIMIT {}",
                q(SEALED_PAYLOAD_TABLE),
                q(SEALED_SPACE_COLUMN),
                sql_lit(&self.space.0),
                self.chunk.max(1)
            ))
            .await?;
        rows.iter()
            .map(|r| {
                let cell = |i: usize| r.get(i).and_then(|c| c.as_deref()).unwrap_or("");
                Ok(Item {
                    at: cell(0).to_string(),
                    entity: cell(1).to_string(),
                    field: cell(2).to_string(),
                    anchor: cell(4).to_string(),
                    envelopes: vec![Some(unhex(cell(3))?)],
                })
            })
            .collect()
    }

    async fn move_payloads(
        &self,
        tx: &TxConn,
        lease: &KeyLease,
        from: Epoch,
        items: Vec<Item>,
    ) -> Result<Chunk, ResealError> {
        let mut chunk = Chunk {
            done: 0,
            skipped: 0,
            last: None,
            digest: String::new(),
        };
        let mut hasher = Sha256::new();
        for item in items {
            let old = item.envelopes[0].as_deref().unwrap_or_default();
            let new = self.reseal_one(
                lease,
                Population::Payloads,
                &item.at,
                &item.entity,
                &item.field,
                &item.anchor,
                old,
            )?;
            let epoch = ordo_crypto::envelope_epoch(&new).unwrap_or(from);
            let updated = tx
                .rows(&format!(
                    "UPDATE {} SET \"payload\" = {}, \"epoch\" = {epoch} \
                     WHERE {} = {} AND \"ref\" = {} AND \"payload\" = {} RETURNING \"ref\"",
                    q(SEALED_PAYLOAD_TABLE),
                    bytea(&new),
                    q(SEALED_SPACE_COLUMN),
                    sql_lit(&self.space.0),
                    bytea(&unhex(&item.at)?),
                    bytea(old),
                ))
                .await?;
            tally(&mut chunk, &mut hasher, updated.len(), &item.at, &new);
            chunk.last = Some(item.at);
        }
        chunk.digest = ordo_crypto::hex(&hasher.finalize());
        Ok(chunk)
    }

    // ── columns ──

    async fn read_columns(
        &self,
        tx: &TxConn,
        from: Epoch,
        column: &Column,
        after: &str,
    ) -> Result<Vec<Item>, ResealError> {
        let rows = tx.rows(&self.column_page(from, column, after)).await?;
        column_items(column, &rows)
    }

    fn column_page(&self, from: Epoch, column: &Column, after: &str) -> String {
        format!(
            "SELECT \"id\", encode({f}, 'hex') FROM {e} WHERE {sp} = {s} AND {f} IS NOT NULL \
             AND {pred} AND \"id\" > {after} ORDER BY \"id\" LIMIT {n}",
            e = q(&column.entity),
            f = q(&column.column),
            sp = q(ordo_schema::SPACE_COLUMN),
            s = sql_lit(&self.space.0),
            pred = column.holds(from),
            after = sql_lit(after),
            n = self.chunk.max(1)
        )
    }

    /// Whether a sweep of the columns would move anything of what is left. A
    /// value of a declared column always counts: one that does not open there
    /// fails its chunk, and says so.
    async fn any_column_opens(&self, from: Epoch) -> Result<bool, ResealError> {
        let pool = self.at().rows();
        let lease = self.lease(&format!("reseal:{}:{from}:count", self.space.0))?;
        for column in columns_of(self.schema, pool.rows(COLUMNS_SQL).await?) {
            let mut after = String::new();
            loop {
                let rows = pool.rows(&self.column_page(from, &column, &after)).await?;
                let items = column_items(&column, &rows)?;
                let Some(last) = items.last() else { break };
                after = last.at.clone();
                for item in &items {
                    let old = item.envelopes[0].as_deref().unwrap_or_default();
                    let (entity, field) = (&column.entity, &column.field);
                    match open_label(self.keys, &lease, entity, field, &item.anchor, old) {
                        Err(KeyError::Seal) if !column.declared => {}
                        Err(e) if !column.declared => return Err(e.into()),
                        _ => return Ok(true),
                    }
                }
            }
        }
        Ok(false)
    }

    async fn move_columns(
        &self,
        tx: &TxConn,
        lease: &KeyLease,
        of: &Column,
        items: Vec<Item>,
    ) -> Result<Chunk, ResealError> {
        let mut chunk = Chunk {
            done: 0,
            skipped: 0,
            last: None,
            digest: String::new(),
        };
        let mut hasher = Sha256::new();
        for item in items {
            chunk.last = Some(column_cursor(&of.entity, &of.column, &item.at));
            let old = item.envelopes[0].as_deref().unwrap_or_default();
            let at = format!("{}.{}#{}", of.entity, of.column, item.at);
            let new = match self.reseal_one(
                lease,
                Population::Columns,
                &at,
                &of.entity,
                &of.field,
                &item.anchor,
                old,
            ) {
                // Plain bytes, or damaged. The count at the end keeps the key.
                Err(ResealError::Key(KeyError::Seal)) if !of.declared => {
                    chunk.skipped += 1;
                    continue;
                }
                new => new?,
            };
            let updated = tx
                .rows(&format!(
                    "UPDATE {e} SET {f} = {new} WHERE {sp} = {s} AND \"id\" = {id} AND {f} = {old} \
                     RETURNING \"id\"",
                    e = q(&of.entity),
                    f = q(&of.column),
                    new = bytea(&new),
                    sp = q(ordo_schema::SPACE_COLUMN),
                    s = sql_lit(&self.space.0),
                    id = sql_lit(&item.at),
                    old = bytea(old),
                ))
                .await?;
            tally(&mut chunk, &mut hasher, updated.len(), &item.at, &new);
        }
        chunk.digest = ordo_crypto::hex(&hasher.finalize());
        Ok(chunk)
    }

    // ── stored answers ──

    async fn read_answers(
        &self,
        tx: &TxConn,
        from: Epoch,
        after: Option<&AnswerKey>,
    ) -> Result<Vec<Answer>, ResealError> {
        answers_page(tx, self.space, from, after, self.chunk).await
    }

    /// Whether a sweep of the answers would move any of what is left.
    async fn any_answer_opens(&self, from: Epoch) -> Result<bool, ResealError> {
        let tx = self.at().rows().begin_for(OpClass::Read).await?;
        let lease = self.lease(&format!("reseal:{}:{from}:count", self.space.0))?;
        let mut after = None;
        loop {
            let page = self.read_answers(&tx, from, after.as_ref()).await?;
            let Some(last) = page.last() else {
                tx.rollback().await?;
                return Ok(false);
            };
            after = Some(last.key.clone());
            for answer in &page {
                if answer.opens(self.keys, &lease)? {
                    return Ok(true);
                }
            }
        }
    }

    /// An answer that does not open is passed over, and so is one sealed at the
    /// text of its key: the others still move, and the count at the end keeps
    /// the key.
    async fn move_answers(
        &self,
        tx: &TxConn,
        lease: &KeyLease,
        answers: Vec<Answer>,
    ) -> Result<Chunk, ResealError> {
        let mut chunk = Chunk {
            done: 0,
            skipped: 0,
            last: None,
            digest: String::new(),
        };
        let mut hasher = Sha256::new();
        for answer in answers {
            let at = answer.key.cursor();
            chunk.last = Some(at.clone());
            if answer.at_text {
                chunk.skipped += 1;
                continue;
            }
            let old = answer.sealed.as_slice();
            let new = match self.reseal_one(
                lease,
                Population::Answers,
                &at,
                ANSWERS_TABLE,
                ANSWERS_FIELD,
                &answer.key.anchor(),
                old,
            ) {
                Err(ResealError::Key(KeyError::Seal)) => {
                    chunk.skipped += 1;
                    continue;
                }
                new => new?,
            };
            let updated = tx
                .rows(&format!(
                    "UPDATE {} SET \"response\" = {} WHERE \"$space\" = {} \
                     AND ({ANSWERS_KEY}) = ({}) AND \"response\" = {} \
                     RETURNING 1",
                    q(ANSWERS_TABLE),
                    bytea(&new),
                    sql_lit(&self.space.0),
                    answer.key.literals(),
                    bytea(old),
                ))
                .await?;
            tally(&mut chunk, &mut hasher, updated.len(), &at, &new);
        }
        chunk.digest = ordo_crypto::hex(&hasher.finalize());
        Ok(chunk)
    }

    // ── blob references ──

    async fn read_blobrefs(
        &self,
        tx: &TxConn,
        from: Epoch,
        cursor: Option<&str>,
    ) -> Result<Vec<Item>, ResealError> {
        let after = match cursor {
            Some(c) => format!("AND \"ref\" > {}", bytea(&unhex(c)?)),
            None => String::new(),
        };
        let rows = tx
            .rows(&format!(
                "SELECT encode(\"ref\", 'hex'), \"entity\", \"field\", encode(\"mime\", 'hex'), \
                 encode(\"size\", 'hex'), encode(\"integrity\", 'hex') \
                 FROM {} WHERE {} = {} AND ({} OR {} OR {}) {after} \
                 ORDER BY \"ref\" LIMIT {}",
                q(BLOB_REF_TABLE),
                q(BLOB_SPACE_COLUMN),
                sql_lit(&self.space.0),
                under("\"mime\"", from),
                under("\"size\"", from),
                under("\"integrity\"", from),
                self.chunk.max(1)
            ))
            .await?;
        rows.iter()
            .map(|r| {
                let cell = |i: usize| r.get(i).and_then(|c| c.as_deref()).unwrap_or("");
                let env = |i: usize| -> Result<Option<Vec<u8>>, ResealError> {
                    let b = unhex(cell(i))?;
                    Ok((ordo_crypto::envelope_epoch(&b) == Some(from)).then_some(b))
                };
                Ok(Item {
                    at: cell(0).to_string(),
                    entity: cell(1).to_string(),
                    field: cell(2).to_string(),
                    // A reference's attributes are bound to the object they
                    // describe: the handle, which is the row's own key.
                    anchor: ordo_crypto::Anchor::Object(cell(0)).label(),
                    envelopes: vec![env(3)?, env(4)?, env(5)?],
                })
            })
            .collect()
    }

    async fn move_blobrefs(
        &self,
        tx: &TxConn,
        lease: &KeyLease,
        _from: Epoch,
        items: Vec<Item>,
    ) -> Result<Chunk, ResealError> {
        let mut chunk = Chunk {
            done: 0,
            skipped: 0,
            last: None,
            digest: String::new(),
        };
        let mut hasher = Sha256::new();
        for item in items {
            let mut sets = Vec::new();
            let mut cas = Vec::new();
            let mut digest_input = Vec::new();
            for (col, old) in ["mime", "size", "integrity"].iter().zip(&item.envelopes) {
                let Some(old) = old else { continue };
                let new = self.reseal_one(
                    lease,
                    Population::BlobRefs,
                    &format!("{}:{col}", item.at),
                    &item.entity,
                    &item.field,
                    &item.anchor,
                    old,
                )?;
                sets.push(format!("{} = {}", q(col), bytea(&new)));
                cas.push(format!("{} = {}", q(col), bytea(old)));
                digest_input.extend_from_slice(&new);
            }
            if sets.is_empty() {
                chunk.last = Some(item.at);
                continue;
            }
            let updated = tx
                .rows(&format!(
                    "UPDATE {} SET {} WHERE {} = {} AND \"ref\" = {} AND {} RETURNING \"ref\"",
                    q(BLOB_REF_TABLE),
                    sets.join(", "),
                    q(BLOB_SPACE_COLUMN),
                    sql_lit(&self.space.0),
                    bytea(&unhex(&item.at)?),
                    cas.join(" AND "),
                ))
                .await?;
            tally(
                &mut chunk,
                &mut hasher,
                updated.len(),
                &item.at,
                &digest_input,
            );
            chunk.last = Some(item.at);
        }
        chunk.digest = ordo_crypto::hex(&hasher.finalize());
        Ok(chunk)
    }
}

impl Reseal<'_> {
    // ── objects ──

    async fn read_objects(
        &self,
        tx: &TxConn,
        from: Epoch,
        cursor: Option<&str>,
    ) -> Result<Vec<ObjectItem>, ResealError> {
        let after = match cursor {
            Some(c) => format!("AND \"ref\" > {}", bytea(&unhex(c)?)),
            None => String::new(),
        };
        let rows = tx
            .rows(&format!(
                "SELECT encode(\"ref\", 'hex'), \"entity\", \"field\", encode(\"mime\", 'hex'), \
                 encode(\"size\", 'hex'), encode(\"integrity\", 'hex'), \"store\" \
                 FROM {} WHERE {} = {} AND \"epoch\" = {from} {after} \
                 ORDER BY \"ref\" LIMIT {}",
                q(BLOB_REF_TABLE),
                q(BLOB_SPACE_COLUMN),
                sql_lit(&self.space.0),
                self.chunk.max(1)
            ))
            .await?;
        rows.iter()
            .map(|r| {
                let cell = |i: usize| r.get(i).and_then(|c| c.as_deref()).unwrap_or("");
                Ok(ObjectItem {
                    at: cell(0).to_string(),
                    entity: cell(1).to_string(),
                    field: cell(2).to_string(),
                    mime: unhex(cell(3))?,
                    size: unhex(cell(4))?,
                    integrity: unhex(cell(5))?,
                    store: cell(6).to_string(),
                })
            })
            .collect()
    }

    /// Move each object to a new handle, or skip it when no live row names
    /// it (it retires through `blobgc`).
    ///
    /// The whole object is held in memory for the read-open-seal-write,
    /// which is the shape §1.3 names; a streaming re-seal would need the
    /// store to accept a body whose length it already knows, which it
    /// does, but at the cost of holding two leases across a network write.
    /// Objects are bounded by the blob policy's cap, so the memory is the
    /// cap, once, per chunk row.
    async fn move_objects(
        &self,
        tx: &TxConn,
        stores: &dyn ordo_blob::StoreResolver,
        lease: &KeyLease,
        from: Epoch,
        items: Vec<ObjectItem>,
        now: u64,
    ) -> Result<Chunk, ResealError> {
        use ordo_crypto::stream::{self, StreamHeader, HEADER, SEALED_CHUNK};

        let mut chunk = Chunk {
            done: 0,
            skipped: 0,
            last: None,
            digest: String::new(),
        };
        let mut hasher = Sha256::new();
        // The new object goes where the space writes now, and its row
        // records that name. The old one is read from where its own row
        // says it was written (ruled 2026-10-05, `detach-upload-race` ask
        // 2), which after a detach or a replace is not the same bucket.
        let (store, store_name) = stores
            .current(self.space)
            .await
            .map_err(ResealError::Store)?;
        for item in items {
            let from_store = stores
                .named(self.space, &item.store)
                .await
                .map_err(ResealError::Store)?;
            let old_handle = parse_handle(&item.at)?;
            let old_hex = ordo_crypto::hex(&old_handle);
            // Only a live reference is moved. An old pair nobody names is
            // `blobgc`'s to retire, and moving it would mint a second
            // orphan.
            let live = tx
                .rows(&format!(
                    "SELECT 1 FROM {e} WHERE {sp} = {s} AND {f} = {h} LIMIT 1",
                    e = q(&item.entity),
                    sp = q(ordo_schema::SPACE_COLUMN),
                    s = sql_lit(&self.space.0),
                    f = q(&item.field),
                    h = sql_lit(&old_hex),
                ))
                .await?;
            if live.is_empty() {
                chunk.skipped += 1;
                chunk.last = Some(item.at);
                continue;
            }

            let at = format!("{}.{}#{}", item.entity, item.field, item.at);
            let size = open_label(
                self.keys,
                lease,
                &item.entity,
                &item.field,
                &ordo_crypto::Anchor::Object(&old_hex).label(),
                &item.size,
            )?;
            let plain_len: u64 = std::str::from_utf8(&size)
                .ok()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| ResealError::Malformed { at: at.clone() })?;

            // Read and open under `n`.
            let stored = ordo_blob::collect(
                from_store
                    .get(self.space, &old_handle, None)
                    .await
                    .map_err(ResealError::Store)?,
            )
            .await
            .map_err(ResealError::Store)?;
            let header = StreamHeader::decode(stored.get(..HEADER).unwrap_or_default())
                .map_err(|_| ResealError::Malformed { at: at.clone() })?;
            if header.epoch != from {
                return Err(ResealError::Malformed { at });
            }
            let chunks = stream::chunk_count(plain_len);
            let mut plain = Zeroizing::new(Vec::with_capacity(plain_len as usize));
            let mut pos = HEADER;
            let mut counter = 0u32;
            while pos < stored.len() {
                let take = SEALED_CHUNK.min(stored.len() - pos);
                let last = counter as u64 + 1 == chunks;
                plain.extend_from_slice(&Zeroizing::new(self.keys.open_chunk(
                    lease,
                    &item.entity,
                    &item.field,
                    ordo_crypto::Anchor::Object(&old_hex),
                    from,
                    &header.base,
                    counter,
                    last,
                    &stored[pos..pos + take],
                )?));
                pos += take;
                counter += 1;
            }
            if plain.len() as u64 != plain_len {
                return Err(ResealError::Verify {
                    population: Population::Objects,
                    at,
                });
            }

            // Seal under the current epoch into a new object.
            let to = self.keys.current_epoch(self.space)?;
            let new_header = StreamHeader::new(to);
            let new_handle = self.keys.mint_blob_ref(lease, to)?;
            // The object moves to a new handle, so what is sealed for it
            // is sealed again at that handle: the chunks below and the
            // three attributes further down.
            let new_hex = ordo_crypto::hex(&new_handle);
            let mut out = Vec::with_capacity(stream::sealed_len(plain_len) as usize);
            out.extend_from_slice(&new_header.encode());
            let mut sealed_chunks = Vec::new();
            for (i, piece) in chunked(&plain, stream::CHUNK, chunks)
                .into_iter()
                .enumerate()
            {
                let last = i as u64 + 1 == chunks;
                let sealed = self.keys.seal_chunk(
                    lease,
                    &item.entity,
                    &item.field,
                    ordo_crypto::Anchor::Object(&new_hex),
                    to,
                    &new_header.base,
                    i as u32,
                    last,
                    piece,
                )?;
                sealed_chunks.push(sealed);
            }
            // Verify in memory before anything is written: every chunk
            // opens back to what was sealed.
            let mut back = Zeroizing::new(Vec::with_capacity(plain.len()));
            for (i, sealed) in sealed_chunks.iter().enumerate() {
                let last = i as u64 + 1 == chunks;
                back.extend_from_slice(&Zeroizing::new(self.keys.open_chunk(
                    lease,
                    &item.entity,
                    &item.field,
                    ordo_crypto::Anchor::Object(&new_hex),
                    to,
                    &new_header.base,
                    i as u32,
                    last,
                    sealed,
                )?));
                out.extend_from_slice(sealed);
            }
            if back != plain {
                return Err(ResealError::Verify {
                    population: Population::Objects,
                    at,
                });
            }
            drop(plain);
            drop(back);

            let bytes = out.len() as i64;
            store
                .put(
                    self.space,
                    &new_handle,
                    out.len() as u64,
                    ordo_blob::once(out),
                )
                .await
                .map_err(ResealError::Store)?;

            // The three envelopes move with the object. Each is opened at
            // the old handle and sealed at the new one, whichever epoch it
            // is under: the binding names the handle, so an envelope
            // carried over as it was would no longer open. The seal is
            // under the current epoch, which is where the new row sits.
            let old_label = ordo_crypto::Anchor::Object(&old_hex).label();
            let new_label = ordo_crypto::Anchor::Object(&new_hex).label();
            let mut envs = Vec::with_capacity(3);
            for (col, old) in [
                ("mime", &item.mime),
                ("size", &item.size),
                ("integrity", &item.integrity),
            ] {
                let plain =
                    open_label(self.keys, lease, &item.entity, &item.field, &old_label, old)?;
                let new = seal_label(
                    self.keys,
                    lease,
                    &item.entity,
                    &item.field,
                    &new_label,
                    &plain,
                )?;
                let back = open_label(
                    self.keys,
                    lease,
                    &item.entity,
                    &item.field,
                    &new_label,
                    &new,
                )?;
                if back != plain {
                    return Err(ResealError::Verify {
                        population: Population::Objects,
                        at: format!("{at}:{col}"),
                    });
                }
                envs.push(new);
            }
            tx.rows(&ordo_crypto::blobref::insert_sql(
                self.space,
                &new_handle,
                to,
                &item.entity,
                &item.field,
                &envs[0],
                &envs[1],
                &envs[2],
                bytes,
                now as i64,
                &store_name,
            ))
            .await?;
            let updated = tx
                .rows(&format!(
                    "UPDATE {e} SET {f} = {new} WHERE {sp} = {s} AND {f} = {old} RETURNING \"id\"",
                    e = q(&item.entity),
                    f = q(&item.field),
                    new = sql_lit(&ordo_crypto::hex(&new_handle)),
                    sp = q(ordo_schema::SPACE_COLUMN),
                    s = sql_lit(&self.space.0),
                    old = sql_lit(&old_hex),
                ))
                .await?;
            tally(
                &mut chunk,
                &mut hasher,
                updated.len(),
                &item.at,
                &new_handle,
            );
            chunk.last = Some(item.at);
        }
        chunk.digest = ordo_crypto::hex(&hasher.finalize());
        Ok(chunk)
    }
}

/// One `$blobref` row read for the object population.
struct ObjectItem {
    at: String,
    entity: String,
    field: String,
    mime: Vec<u8>,
    size: Vec<u8>,
    integrity: Vec<u8>,
    /// The store the old object was written to.
    store: String,
}

/// Plaintext in `size`-byte pieces, always at least one piece so an empty
/// object still seals its one (empty, last) chunk.
fn chunked(plain: &[u8], size: usize, chunks: u64) -> Vec<&[u8]> {
    let mut out: Vec<&[u8]> = plain.chunks(size).collect();
    while (out.len() as u64) < chunks {
        out.push(&[]);
    }
    out
}

fn parse_handle(hex: &str) -> Result<ordo_crypto::BlobHandle, ResealError> {
    ordo_crypto::blobref::parse_handle(hex).ok_or_else(|| ResealError::Malformed {
        at: hex.to_string(),
    })
}

/// Count one CAS outcome and feed the chunk digest. The digest is over
/// `(ref ‖ new envelope)`: fresh nonces make equal plaintexts contribute
/// unrelated bytes, which is what makes it storable.
fn tally(chunk: &mut Chunk, hasher: &mut Sha256, updated: usize, at: &str, new: &[u8]) {
    if updated == 0 {
        chunk.skipped += 1;
    } else {
        chunk.done += 1;
    }
    hasher.update(at.as_bytes());
    hasher.update(new);
}

/// The column cursor: `entity`, `field` and the last id, joined by a unit
/// separator no identifier can contain.
const SEP: char = '\u{1f}';

/// Which of `columns` the cursor is in, and the id to read after. A cursor in
/// one that is no longer there restarts from the first: rows already moved do
/// not match the predicate again, so a restart costs a scan and never a clobber.
fn column_position(columns: &[Column], cursor: Option<&str>) -> Option<(usize, String)> {
    let at = cursor.and_then(parse_column_cursor).and_then(|(e, c, id)| {
        let i = columns
            .iter()
            .position(|of| of.entity == e && of.column == c)?;
        Some((i, id))
    });
    at.or_else(|| (!columns.is_empty()).then(|| (0, String::new())))
}

fn column_items(column: &Column, rows: &[TextRow]) -> Result<Vec<Item>, ResealError> {
    rows.iter()
        .map(|r| {
            let cell = |i: usize| r.get(i).and_then(|c| c.as_deref()).unwrap_or("");
            Ok(Item {
                at: cell(0).to_string(),
                entity: column.entity.clone(),
                field: column.field.clone(),
                anchor: ordo_crypto::Anchor::Row(cell(0)).label(),
                envelopes: vec![Some(unhex(cell(1))?)],
            })
        })
        .collect()
}

fn column_cursor(entity: &str, field: &str, id: &str) -> String {
    format!("{entity}{SEP}{field}{SEP}{id}")
}

fn parse_column_cursor(c: &str) -> Option<(String, String, String)> {
    let mut it = c.splitn(3, SEP);
    Some((it.next()?.into(), it.next()?.into(), it.next()?.into()))
}

/// Postgres's hex `bytea` rendering under `encode(…, 'hex')`, which has
/// no `\x` prefix, unlike the bare-column rendering `sealed::unhex` reads.
fn unhex(hex: &str) -> Result<Vec<u8>, ResealError> {
    ordo_crypto::sealed::unhex(&format!("\\x{hex}")).ok_or_else(|| ResealError::Malformed {
        at: hex.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read as 0, an answer that is no number would let a key be destroyed.
    #[test]
    fn a_count_that_is_not_a_number_is_not_0() {
        let cell = |v: Option<&str>| vec![vec![v.map(String::from)]];
        assert_eq!(counted(&cell(Some("0"))).expect("counted"), 0);
        for rows in [
            cell(None),
            cell(Some("")),
            cell(Some("x")),
            vec![],
            vec![vec![]],
        ] {
            assert!(counted(&rows).is_err(), "{rows:?}");
        }
    }

    #[test]
    fn the_column_cursor_round_trips() {
        let c = column_cursor("orders", "memo", "ord_10");
        assert_eq!(
            parse_column_cursor(&c),
            Some(("orders".into(), "memo".into(), "ord_10".into()))
        );
        assert_eq!(
            parse_column_cursor(&column_cursor("a", "b", "")),
            Some(("a".into(), "b".into(), String::new()))
        );
    }

    /// The predicate never calls `get_byte` on an empty value, and no
    /// statement in this module names a blind-index column.
    #[test]
    fn the_predicate_guards_length_and_names_no_bidx() {
        let p = under("\"memo\"", 3);
        assert!(p.starts_with("(length(\"memo\") > 0 AND"));
        let src = include_str!("reseal.rs");
        assert!(
            !src.contains("$bidx\""),
            "a re-seal must not touch a blind-index column"
        );
    }

    /// The pass table's DDL is per space and keyed per population.
    #[test]
    fn the_pass_table_is_keyed_per_population() {
        assert!(RESEAL_DDL.contains("PRIMARY KEY (\"space\", \"from_epoch\", \"population\")"));
        for p in Population::ALL {
            assert_eq!(Population::parse(p.as_str()), Some(p));
        }
    }
}
