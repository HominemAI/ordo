//! The operator surface for the command log: **verify**, **checkpoint**,
//! **revert** — the three things `ordo-commandlog` could already compute
//! and nothing outside its unit tests could reach (8i).
//!
//! `ordo-commandlog` holds the arithmetic: the chain rules, the inversion
//! rules, the signed-checkpoint shape. This module is what makes them
//! happen *to a deployment* — one that has a Postgres `$commandlog`, a
//! schema, rows, and guards. It is the layer `ordo-cli` calls, and it is
//! deliberately small: every rule it applies is imported from the crate
//! that owns that rule, and what it adds is the database.
//!
//! # Verification must be able to say **where**
//!
//! [`verify`] streams the chain in keyset windows and reports the first
//! index that does not check out, with the kind of failure it was. Three
//! details are the difference between that sentence being true and being
//! decoration:
//!
//! - **The reported index is the stored `idx`, not a row offset.** A row
//!   deleted from the middle of `$commandlog` shifts every offset after
//!   it; a verification that counted rows would name the wrong position in
//!   exactly the case where the position matters most.
//! - **A read that fails is a failure.** [`crate::commandlog::PgStore`]'s
//!   `Store` accessors cannot report an error by signature, and its
//!   `verify_from` override already refuses to answer green on a chain it
//!   could not read — but it reports the *window's* start, because a batch
//!   is decoded as a batch. Here every row carries the `idx` the database
//!   gave it through decoding, so a body that will not decode names its own
//!   position rather than the 512-entry window it was in.
//! - **A checkpoint is a lower bound on length.** A verified checkpoint
//!   says the chain reached `upto`. If the stored chain does not reach it,
//!   the tail was truncated — the one rewrite a hash chain cannot notice on
//!   its own, and the reason [`verify`] checks it explicitly.
//!
//! # A revert is a write, and it is checked like one
//!
//! `security-logging-design.md` §7 settles the semantics: `revert_group`
//! returns inverse commands "which the platform applies **through the
//! normal gate** as a new attributed group. History is never rewritten; a
//! revert is more history." [`revert`] is that applier.
//!
//! There is no op to route it through — no author declares "restore this
//! row to this image", and the write protocol is driven by a declared op
//! and its statements — so what "through the normal gate" means here is
//! stated exactly, and it is the *checks*, not a shared code path:
//!
//! 1. **The row is locked** (`SELECT … FOR UPDATE`) before it is read, so
//!    the decision and the mutation share one snapshot.
//! 2. **The write guard must hold against the row as it stands**, built
//!    from `ordo_sema::guard_filter_query` — the same primitive the write
//!    protocol's own precondition uses, so there is one definition of "may
//!    this principal write this row" and this is a second caller of it,
//!    not a second copy.
//! 3. **The write guard must still hold against the row as the revert
//!    leaves it** — the post-image obligation. Without it a revert could
//!    re-point a ref and walk a row out of the reverter's own write view,
//!    which is the escalation 4a found on the ordinary write path.
//! 4. **The row must still be at the revision the group recorded.** The
//!    inverse is computed against a snapshot; if somebody has written the
//!    row since, restoring the old image would silently discard their
//!    write. This is `rev` used exactly as §6 rule 9 uses it — a stated
//!    belief about the row — and a mismatch is `cas_miss`, not a clobber.
//! 5. **Deletes refuse with their plain referrers**, in the platform's own
//!    vocabulary, rather than surfacing a foreign-key constraint name. Rows
//!    that reference the row through an `owned` ref are not referrers: they
//!    go with it, each recorded as its own command (owner ruling
//!    `owned-delete`, 2026-09-29), so undoing a create whose row has since
//!    gained owned rows is the same delete the write protocol performs.
//! 6. **The whole thing is one SERIALIZABLE transaction**, and the inverse
//!    group joins the chain *inside* it. A refused revert leaves neither an
//!    effect nor a link.
//!
//! What it does **not** check is who is asking: `principal` is what the
//! caller says it is. The door does that for `ordo revert`
//! (`std.deployment.revertGroup`, the deployment owner alone) before it
//! calls [`revert_served`].
//!
//! # What a revert refuses, and what it no longer refuses
//!
//! The rule is one sentence and it has not changed: a revert that cannot
//! reproduce the row it claims to be restoring is refused, never
//! approximated. What has changed is how much of the row the platform can
//! reproduce.
//!
//! - **Sealed fields resolve now (8j).** An image holds a `SealedRef`, and
//!   the sealed payload store holds the envelope that handle names. A
//!   revert opens the before-image's payload under a key release,
//!   **re-seals it under the current epoch with a fresh nonce**, and
//!   recomputes the blind index if the field carries one. It does not
//!   write the old envelope back: a revert is a write, so the value it
//!   leaves behind is sealed the way any write of that value today would
//!   seal it, which keeps rotation meaning what it says and keeps the
//!   store's no-deduplication rule true of reverts too.
//!
//!   The refusal narrows to the two cases where a payload is genuinely
//!   unreachable, and it names which:
//!   - **the payload was pruned** — its command group fell below a
//!     checkpoint and its payloads went with it;
//!   - **the epoch key was destroyed** — crypto-erasure, working. Design
//!     §7 gates destruction on the undo horizon precisely so this stays
//!     rare, and beyond the horizon it is the correct answer.
//!
//!   A caller with **no key custody** is a third case: nothing here can
//!   open a payload without a `KeyProvider`, so the answer is "this caller
//!   has no keys", not "the platform cannot do it". The door has them.
//! - **Blob objects are verified before they are restored (C6).** An
//!   image that names an external blob handle also names the digest the
//!   object had when it was uploaded (`"{field}$digest"`, C5), and a
//!   revert compares that digest against the object that is actually in
//!   the store, which is the owner's definition of verification in his
//!   own words. It happens in [`verify_restored_objects`], before any
//!   write, beside the sealed resolution that already refuses first.
//!
//!   **Absence is not a failed comparison**, and the two outcomes follow
//!   from that sentence. An object that is there and hashes differently
//!   refuses the revert (`blob_integrity`): that is proof of corruption
//!   or tampering. An object that is not there, or a store that does not
//!   answer, **restores the handle** and raises a security event: nothing
//!   was compared, so nothing was disproved, and the undo horizon must
//!   never come to depend on whether a bucket is up. An image written
//!   before the digest existed restores, raises nothing, and is recorded
//!   twice: transiently on [`Reverted::unverified`], for the caller that
//!   just ran the revert, and durably as `CommandGroup::restored_unverified`
//!   (`plan-opslog.md` D7), the trailer bit this revert's own group carries
//!   into the chain.
//! - **Tree entities are still refused outright.** The materialised
//!   `$path` column is physical, not a field, so it is not in any image.
//!   Restoring the fields would leave the path describing a parent the row
//!   no longer has. Nothing about the payload store touches this.

use std::collections::BTreeMap;

use ordo_commandlog::{
    chain::{ChainHash, TamperAt, TamperKind},
    invert_group, read_canonical, read_group, verify_rows, Actor, Checkpoint, CheckpointVerifier,
    Command, CommandGroup, CommandId, CommandKind, CorrelationId, Ed25519Signer, Image, NewerForm,
    RestoreMarker, RestoreSource, RevertError, Signer, SpaceId, StoredGroup, StoredRow, Timestamp,
    Unread, Value, VERIFY_BATCH,
};
use ordo_crypto::{KeyLease, Purpose, SpaceId as CryptoSpace};

/// Re-exported for the same reason [`KeyProvider`] is: a caller spells
/// `revert`'s two new optional handles without taking a dependency on
/// `ordo-blob` or `ordo-secevent` for one type name each.
pub use ordo_blob::BlobPipeline;
/// Re-exported so a caller can spell the `Option<&dyn KeyProvider>` this
/// module takes without depending on `ordo-crypto` for one type name.
pub use ordo_crypto::KeyProvider;
use ordo_schema::{Entity, FieldTy, Schema, SPACE_COLUMN};
pub use ordo_secevent::Recorder;
use ordo_sema::guard_filter_query;

pub use crate::chain_agreement::{agreement, are_current, Agreement, Db};
use crate::chain_agreement::{distinct_sql, first_stored};
use crate::commandlog::{bytea_of, chain_hash_of, space_lock_key, stored_row, APPEND_LOCK_NS};
use crate::key_change;
use crate::sealed::{self, Reader, Resolved};
use crate::{sql_lit, CommandLogTx, OpClass, Pool, PoolError, SecurityLogTx, TxConn};

// ── key custody, when the caller has any ─────────────────────────────────

/// The key custody a revert runs under.
///
/// `Option` rather than a required argument: opening a sealed payload is a
/// key use, and a caller may hold database credentials and no
/// `KeyProvider`. The absence is a value, and it produces a refusal that
/// says what is missing. [`revert_served`], which the door calls, always
/// passes the `Executor`'s own keys.
pub struct Custody<'a> {
    keys: &'a dyn KeyProvider,
    lease: KeyLease,
    space: CryptoSpace,
}

impl<'a> Custody<'a> {
    /// Take the release a caller opens and (for a revert) seals under.
    ///
    /// `purpose` is the caller's to choose, and the two calls in this
    /// module choose differently for reasons worth keeping apart:
    /// [`revert`] releases under `Purpose::Write`, because a revert is a
    /// write and the trait already documents that purpose as covering
    /// "opening for converge recipes" — a revert being the converge
    /// recipe the platform computes on your behalf. [`verify_objects`]
    /// releases under `Purpose::Read`, because it writes nothing and
    /// mints nothing; it only ever opens a digest to compare it, which
    /// is the use `Purpose::Read` is named for. The correlation is the
    /// caller's own id, so the release is countable against the act that
    /// caused it rather than against nothing.
    pub fn release(
        keys: &'a dyn KeyProvider,
        purpose: Purpose,
        space: &SpaceId,
        correlation: &CorrelationId,
    ) -> Result<Custody<'a>, RevertFailure> {
        let space = CryptoSpace(space.0.clone());
        let lease = keys
            .release(&space, purpose, &correlation.0)
            .map_err(|e| RevertFailure::Refused(format!("key release: {e}")))?;
        Ok(Custody { keys, lease, space })
    }
}

/// Sealed values a revert has resolved and is about to write back, by
/// field name — plaintext, held only for the length of one command.
type Plaintexts = BTreeMap<String, Vec<u8>>;

fn q_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// The tenancy predicate every row lookup in this module must carry.
///
/// Entity tables are `PRIMARY KEY ("$space", "id")`, and ids are minted
/// from a process counter with no space salt (`format!("{}_w{}", ...)` in
/// the write protocol), so two spaces in one deployment can mint the same
/// id. A `WHERE "id" = …` with no space conjunct answers with whichever
/// space's row Postgres happens to return, which is a different row than
/// the one this revert is running against as soon as a deployment serves
/// two spaces. Every statement here carries this predicate for the same
/// reason `Fixture::space_pred` carries it on the write path.
fn space_pred(space: &SpaceId) -> String {
    format!("{} = {}", q_ident(SPACE_COLUMN), sql_lit(&space.0))
}

// ── reading the chain ────────────────────────────────────────────────────

/// A stored chain entry, with the position the database gave it.
struct StoredEntry {
    idx: usize,
    row: StoredRow,
}

/// One keyset window of the chain: `idx >= from`, in order, at most
/// `limit`. Keyset rather than `OFFSET` because the index is the answer —
/// an offset into surviving rows is not a chain position once a row is
/// missing, which is precisely the case verification exists to name.
///
/// The error carries the position, because the position is the answer.
/// Every row is read carrying the `idx` the database gave it, so a
/// corrupt entry names itself rather than naming the window it was in; only
/// a failure of the read itself has no row to blame, and then the honest
/// answer is where the read started.
async fn window(
    db: Db<'_>,
    space: &SpaceId,
    from: usize,
    limit: usize,
) -> Result<Vec<StoredEntry>, usize> {
    let rows = db
        .rows(&format!(
            "SELECT \"idx\", \"prev\", \"hash\", \"body\" FROM \"$commandlog\" \
             WHERE \"space\" = {} AND \"idx\" >= {from} ORDER BY \"idx\" LIMIT {limit}",
            sql_lit(&space.0)
        ))
        .await
        .map_err(|_| from)?;
    let mut out = Vec::with_capacity(rows.len());
    for (offset, row) in rows.iter().enumerate() {
        // `idx` is `bigint NOT NULL`, so it parses or the read was not of
        // this table; the positional fallback keeps the answer bounded
        // either way.
        let idx: usize = row
            .first()
            .and_then(|c| c.as_deref())
            .and_then(|s| s.parse().ok())
            .unwrap_or(from + offset);
        let row = stored_row(row, 1).ok_or(idx)?;
        out.push(StoredEntry { idx, row });
    }
    Ok(out)
}

/// The head of a space's chain as `(last index, hash)`, or `None` when the
/// space has no history.
///
/// `max(idx)`, never `count(*)`: the two agree only on a chain that has
/// never been pruned, and a checkpoint that recorded a count as a position
/// would anchor verification at the wrong place the first time a prefix was
/// dropped — which is the operation checkpoints exist to make legal.
pub async fn head_of(db: Db<'_>, space: &SpaceId) -> Result<Option<(usize, ChainHash)>, PoolError> {
    let rows = db
        .rows(&format!(
            "SELECT \"idx\", \"hash\" FROM \"$commandlog\" WHERE \"space\" = {} \
             ORDER BY \"idx\" DESC LIMIT 1",
            sql_lit(&space.0)
        ))
        .await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let idx: usize = row
        .first()
        .and_then(|c| c.as_deref())
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| PoolError::Db("chain head has no index".into()))?;
    let hash = chain_hash_of(row.get(1).and_then(|c| c.as_ref()))
        .ok_or_else(|| PoolError::Db("chain head has no hash".into()))?;
    Ok(Some((idx, hash)))
}

/// The most recent stored checkpoint for a space, whatever the stored
/// chain says about it.
///
/// Position only, no judgement: this is the CLI's "a checkpoint is stored
/// but no key was supplied" note and `record_restore`'s last-resort
/// default. Every reader that *picks* a checkpoint to stand on goes
/// through [`agreement`] instead, because a stored row can now be an
/// orphan a restore left behind.
pub async fn latest_checkpoint(
    db: Db<'_>,
    space: &SpaceId,
) -> Result<Option<Checkpoint>, PoolError> {
    Ok(
        checkpoints_where(db, space, "ORDER BY \"upto\" DESC, \"head\" DESC LIMIT 1")
            .await?
            .pop(),
    )
}

/// Every stored checkpoint for a space, newest position first.
///
/// Two rows may share a position since the `checkpoint-key` ruling
/// (2026-09-20), so this reads rows rather than a row.
pub async fn stored_checkpoints(db: Db<'_>, space: &SpaceId) -> Result<Vec<Checkpoint>, PoolError> {
    checkpoints_where(db, space, "ORDER BY \"upto\" DESC, \"head\" DESC").await
}

/// The stored checkpoints matching `tail` (an `ORDER BY …`, with any extra
/// `AND …` in front of it).
async fn checkpoints_where(
    db: Db<'_>,
    space: &SpaceId,
    tail: &str,
) -> Result<Vec<Checkpoint>, PoolError> {
    signed_heads_where(db, CHECKPOINTS, space, tail).await
}

/// [`checkpoints_where`] over `table`, which is `$checkpoints` or
/// `$attestations`: both keep a signed head, in the same columns.
async fn signed_heads_where(
    db: Db<'_>,
    table: &str,
    space: &SpaceId,
    tail: &str,
) -> Result<Vec<Checkpoint>, PoolError> {
    let rows = db
        .rows(&format!(
            "SELECT \"upto\", \"head\", \"at\", \"key_id\", \"signature\" FROM \"{table}\" \
             WHERE \"space\" = {} {tail}",
            sql_lit(&space.0)
        ))
        .await?;
    rows.iter().map(|row| checkpoint_of(space, row)).collect()
}

/// One `$checkpoints` row as a [`Checkpoint`], given
/// `upto, head, at, key_id, signature` in that order.
fn checkpoint_of(space: &SpaceId, row: &crate::TextRow) -> Result<Checkpoint, PoolError> {
    let num = |i: usize| -> Result<u64, PoolError> {
        row.get(i)
            .and_then(|c| c.as_deref())
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| PoolError::Db("malformed checkpoint row".into()))
    };
    Ok(Checkpoint {
        space: space.clone(),
        upto: num(0)?,
        head: chain_hash_of(row.get(1).and_then(|c| c.as_ref()))
            .ok_or_else(|| PoolError::Db("checkpoint has no head".into()))?,
        at: Timestamp(num(2)?),
        key_id: row
            .get(3)
            .and_then(|c| c.clone())
            .ok_or_else(|| PoolError::Db("checkpoint has no key id".into()))?,
        signature: bytea_of(row.get(4).and_then(|c| c.as_ref()))
            .ok_or_else(|| PoolError::Db("checkpoint has no signature".into()))?,
    })
}

// ── restore markers (`plan-production-ops.md` R2b) ──────────────────────

/// The actor column's rendering of a restore marker's actor. A marker is
/// located by this plaintext column and confirmed by decoding its body.
const RESTORE_ACTOR: &str = "system:restore";

/// The restore markers in a space's stored chain, oldest first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Markers {
    /// The ones this Ordo reads, as `(index, marker)`.
    pub known: Vec<(usize, RestoreMarker)>,
    /// The first entry attributed to `system:restore` that a newer Ordo
    /// wrote in a form this one cannot read. What it attests is not known,
    /// so it explains nothing, and a caller that needed an explanation
    /// refuses with this instead of answering that there is none.
    pub unread: Option<(usize, NewerForm)>,
}

impl Markers {
    /// [`explained_by`] over the markers that can be read. `Err` when none
    /// of them explains the position and one could not be read.
    pub fn explain(&self, upto: u64) -> Result<Option<usize>, NewerForm> {
        match (explained_by(&self.known, upto), &self.unread) {
            (None, Some((_, newer))) => Err(newer.clone()),
            (by, _) => Ok(by),
        }
    }
}

/// Every restore marker in a space's stored chain.
///
/// Located by `$commandlog`'s plaintext `actor` column and confirmed by
/// reading the row's body. The actor is hashed through the body, so on an
/// untampered chain the two agree; a row whose column says
/// `system:restore` and whose body is another actor's, or carries no
/// marker, is refused, naming its index, rather than skipped.
/// `CommandGroup::validate` refuses a marker under any other actor, so the
/// column finds every marker the append gate admitted.
pub async fn read_markers(db: Db<'_>, space: &SpaceId) -> Result<Markers, PoolError> {
    markers_where(db, space, "ORDER BY \"idx\"").await
}

/// [`read_markers`] for a caller that needs all of them read: refused when
/// one is in a newer Ordo's form.
pub async fn restore_markers(
    db: Db<'_>,
    space: &SpaceId,
) -> Result<Vec<(usize, RestoreMarker)>, PoolError> {
    all_read(read_markers(db, space).await?)
}

/// The newest restore marker in a space's stored chain, as
/// `(index, marker)`; see [`read_markers`] for how it is found and
/// what is refused.
pub async fn latest_restore_marker(
    db: Db<'_>,
    space: &SpaceId,
) -> Result<Option<(usize, RestoreMarker)>, PoolError> {
    Ok(all_read(markers_where(db, space, "ORDER BY \"idx\" DESC LIMIT 1").await?)?.pop())
}

fn all_read(markers: Markers) -> Result<Vec<(usize, RestoreMarker)>, PoolError> {
    match markers.unread {
        Some((_, newer)) => Err(PoolError::NewerForm(newer)),
        None => Ok(markers.known),
    }
}

async fn markers_where(db: Db<'_>, space: &SpaceId, tail: &str) -> Result<Markers, PoolError> {
    let rows = db
        .rows(&format!(
            "SELECT \"idx\", \"body\" FROM \"$commandlog\" \
             WHERE \"space\" = {} AND \"actor\" = {} {tail}",
            sql_lit(&space.0),
            sql_lit(RESTORE_ACTOR)
        ))
        .await?;
    let mut out = Markers::default();
    for row in &rows {
        let idx: usize = row
            .first()
            .and_then(|c| c.as_deref())
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| PoolError::Db("restore marker row has no index".into()))?;
        let claims = || {
            PoolError::db(format!(
                "$commandlog index {idx} is attributed to `{RESTORE_ACTOR}` but its body \
                 carries no restore marker"
            ))
        };
        let body = bytea_of(row.get(1).and_then(|c| c.as_ref())).ok_or_else(claims)?;
        let stored = read_group(&body).map_err(|e| {
            PoolError::db(format!(
                "$commandlog index {idx} is attributed to `{RESTORE_ACTOR}` and its body \
                 does not decode: {e}"
            ))
        })?;
        match stored {
            StoredGroup::Known(group) => out.known.push((idx, group.restore.ok_or_else(claims)?)),
            StoredGroup::Opaque(o) if o.actor() == RESTORE_ACTOR => {
                out.unread.get_or_insert((idx, o.newer_form()));
            }
            StoredGroup::Opaque(_) => return Err(claims()),
        }
    }
    Ok(out)
}

/// Which stored marker vouches for an orphan at position `upto`, if any:
/// **the bound rule**.
///
/// A marker's `pre_restore_head` is the operator's attestation of what the
/// chain said before the restore, so a record at or below that head is one
/// the restore is known to have discarded, and the marker explains it:
/// `upto <= pre_restore_head.idx + 1`. A marker whose `pre_restore_head`
/// is `None` explains nothing — absent means unattested, and an orphan it
/// cannot bound is an orphan nobody vouched for.
///
/// Every marker is considered, not only the ones a walk passed, because
/// the anchor can sit above a marker. The lowest explaining marker index
/// is returned, so the answer does not move when a later restore is
/// recorded.
pub fn explained_by(markers: &[(usize, RestoreMarker)], upto: u64) -> Option<usize> {
    markers
        .iter()
        .filter(|(_, m)| {
            m.pre_restore_head
                .is_some_and(|(idx, _)| upto <= idx.saturating_add(1))
        })
        .map(|(idx, _)| *idx)
        .min()
}

/// A restore marker the verifier walked through: where it sits and what it
/// says. A lawful event, reported beside a green verification; it is not a
/// [`TamperKind`], because a lawful event must not share a type with an
/// alarm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discontinuity {
    pub idx: usize,
    pub marker: RestoreMarker,
}

/// Whether every record of this space's head is one the stored chain still
/// agrees with, and if not, whether a restore marker explains the ones it
/// contradicts. The boot assertion (R2d) refuses to serve `Rewound`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Continuity {
    /// Nothing recorded, or the chain agrees with everything recorded.
    Intact,
    /// The chain contradicts a recorded head, and a restore explains it.
    Explained {
        /// The marker's index. When the record was a witness row, this is
        /// the index the `restore` row names, which is its `upto` less one.
        marker_idx: usize,
        checkpoint_upto: u64,
        source: RecordSource,
    },
    /// The chain contradicts a recorded head that nothing attests: history
    /// moved backwards without saying so.
    Rewound {
        head: Option<usize>,
        checkpoint_upto: u64,
        checkpoint_head: ChainHash,
        source: RecordSource,
    },
}

/// Which database held the record the chain contradicts.
///
/// Printed, because the two are different findings with different remedies
/// and an operator has to know which table to look in. A `Stored` record is
/// in the space's own `$checkpoints` and survived a rewind that acted on
/// rows; a `Witness` record is in the control database, and it is the only
/// one that survives a point-in-time restore of the space's whole database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordSource {
    /// `$checkpoints`, in the space's own database.
    Stored,
    /// `$chainwitness`, in the control database.
    Witness,
}

impl std::fmt::Display for RecordSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            RecordSource::Stored => "the space's own $checkpoints",
            RecordSource::Witness => "the control database",
        })
    }
}

impl std::fmt::Display for Continuity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Continuity::Intact => f.write_str("intact"),
            Continuity::Explained {
                marker_idx,
                checkpoint_upto,
                source,
            } => write!(
                f,
                "the checkpoint at {checkpoint_upto} recorded in {source} is orphaned, and the \
                 restore at index {marker_idx} accounts for it"
            ),
            Continuity::Rewound {
                head,
                checkpoint_upto,
                checkpoint_head,
                source,
            } => write!(
                f,
                "{source} recorded a checkpoint at {checkpoint_upto} (head {checkpoint_head}) \
                 that this space no longer reaches; the head is {}. Record the restore \
                 (`ordo restore --record`) or restore the missing suffix",
                match head {
                    Some(idx) => idx.to_string(),
                    None => "nothing — the chain is empty".to_string(),
                }
            ),
        }
    }
}

/// Does the stored chain agree with every checkpoint stored beside it?
///
/// Ruled 2026-09-19 (`orphan-checkpoints`): every stored checkpoint is
/// classified by [`agreement`], and an orphan needs an explanation. A
/// marker's `pre_restore_head` is what explains one ([`explained_by`]); a
/// marker that attests nothing explains nothing. The highest unexplained
/// orphan is the `Rewound` answer, the highest explained one is
/// `Explained`, and a chain with no orphan at all is `Intact`.
/// `BelowFloor` rows are neither: the chain has no opinion to offer about
/// a position both of whose confirming entries are pruned.
///
/// The old rule read the newest checkpoint only, which is how a later
/// rewind below a post-restore checkpoint passed as explained.
///
/// No signature is checked here: this is the question "did the chain move
/// backwards unannounced", and a checkpoint row is evidence of a length
/// whoever signed it saw. `verify` is what checks signatures.
///
/// # The witness, and the two explanations (R2d-ii)
///
/// `$checkpoints` lives in the space's own database and rolls back with a
/// point-in-time restore of it, so reading it alone answers `Intact` on a
/// deployment that has just lost history. Every witness `checkpoint` row is
/// therefore classified too, and it is the one record such a restore cannot
/// reach.
///
/// The two kinds of record get the two explanations they can each support.
///
/// - **A witness row is explained by a `restore` row with a greater `seq`**
///   whose own `(upto, head)` the chain agrees with, which says the marker
///   that row names is in the chain now. This is the reading a bound rule
///   cannot give: a checkpoint witnessed *after* a restore was signed over
///   the history the chain holds now, so a later rewind below it is fresh,
///   however far below an old marker's attested head it sits.
/// - **A stored row is explained through its witness copy** when one exists,
///   matched on `(upto, head)`, and otherwise by the bound rule over the
///   markers. The fallback is what a control database restored to before the
///   row was witnessed leaves available.
pub async fn continuity(
    db: Db<'_>,
    witness: &crate::witness::Witness,
    space: &SpaceId,
) -> Result<Continuity, PoolError> {
    use crate::witness::WitnessKind;

    let stored = stored_checkpoints(db, space).await?;
    let witnessed = witness.rows(space).await?;
    if stored.is_empty() && witnessed.is_empty() {
        return Ok(Continuity::Intact);
    }
    // Read for the first record the chain contradicts, and not before: it
    // searches the whole log, and a log never restored has none.
    let mut markers: Option<Markers> = None;
    let head = head_of(db, space).await?.map(|(idx, _)| idx);

    // A `restore` row explains a witnessed checkpoint written before it,
    // provided the marker it names is in the chain now. Collected once,
    // because the same handful of rows answers for every record.
    let mut restores = Vec::new();
    for w in witnessed.iter().filter(|w| w.kind == WitnessKind::Restore) {
        if agreement(db, space, w.upto, w.head).await? == Agreement::Current {
            restores.push((w.seq, w.upto));
        }
    }

    // Every record, both tables, newest position first, so the first answer
    // either way is about the highest position.
    struct Record {
        upto: u64,
        head: ChainHash,
        source: RecordSource,
        seq: Option<u64>,
    }
    let mut records: Vec<Record> = stored
        .iter()
        // A stored row with a witness copy is one fact recorded twice, and
        // the copy is the stronger record. Judging it once, as the witness
        // row, is what makes the `seq` rule apply to it.
        .filter(|cp| {
            !witnessed.iter().any(|w| {
                w.kind == WitnessKind::Checkpoint && w.upto == cp.upto && w.head == cp.head
            })
        })
        .map(|cp| Record {
            upto: cp.upto,
            head: cp.head,
            source: RecordSource::Stored,
            seq: None,
        })
        // Every witness row, both kinds. A `restore` row states that the
        // chain reached the marker's position with the marker's hash, so a
        // chain that no longer holds the marker contradicts it, and that is
        // a rewind that took a recorded restore with it.
        .chain(witnessed.iter().map(|w| Record {
            upto: w.upto,
            head: w.head,
            source: RecordSource::Witness,
            seq: Some(w.seq),
        }))
        .collect();
    records.sort_by(|a, b| b.upto.cmp(&a.upto).then(b.head.0.cmp(&a.head.0)));

    let mut explained: Option<Continuity> = None;
    for r in &records {
        if agreement(db, space, r.upto, r.head).await? != Agreement::Orphaned {
            continue;
        }
        let markers = match &mut markers {
            Some(read) => &*read,
            none => none.insert(read_markers(db, space).await?),
        };
        // Both explanations name a marker index; the restore row's is its
        // `upto` less one.
        let by = match r.seq {
            Some(seq) => restores
                .iter()
                .filter(|(s, _)| *s > seq)
                .map(|(_, upto)| upto.saturating_sub(1) as usize)
                .min()
                .map(|idx| Ok(Some(idx)))
                .unwrap_or_else(|| {
                    // **The bound rule is available only until a restore is
                    // recorded after this head was witnessed.** A checkpoint
                    // whose `seq` is above a `restore` row was signed over
                    // the history that existed *after* that restore, so no
                    // recorded restore accounts for it, however far below
                    // some older marker's attested head it sits. That is the
                    // reading `seq` gives and a bound over the markers
                    // cannot. Below every restore row, or with none recorded
                    // at all, the marker is still the explanation, which is
                    // what a control database restored to before this row
                    // was witnessed leaves available.
                    let recorded_earlier = witnessed
                        .iter()
                        .any(|w| w.kind == WitnessKind::Restore && w.seq < seq);
                    if recorded_earlier {
                        Ok(None)
                    } else {
                        markers.explain(r.upto)
                    }
                }),
            None => markers.explain(r.upto),
        }
        // Neither "explained" nor "rewound" is known here: the marker that
        // may explain it is in a form this Ordo cannot read.
        .map_err(PoolError::NewerForm)?;
        match by {
            Some(marker_idx) => {
                explained.get_or_insert(Continuity::Explained {
                    marker_idx,
                    checkpoint_upto: r.upto,
                    source: r.source,
                });
            }
            None => {
                return Ok(Continuity::Rewound {
                    head,
                    checkpoint_upto: r.upto,
                    checkpoint_head: r.head,
                    source: r.source,
                })
            }
        }
    }
    Ok(explained.unwrap_or(Continuity::Intact))
}

// ── every record of a head, classified (R2d-iv) ──────────────────────────

/// Where a record of "this chain reached `upto` with head `head`" came
/// from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordOrigin {
    /// `$checkpoints`, in the space's own database.
    Stored,
    /// `$chainwitness`, in the control database.
    Witness { seq: u64 },
    /// An `ordo.attestation/1` document a receiver holds, supplied as a
    /// file. Its index in the order the operator gave them.
    Receiver { index: usize },
}

impl std::fmt::Display for RecordOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RecordOrigin::Stored => f.write_str("this space's $checkpoints"),
            RecordOrigin::Witness { seq } => write!(f, "the control database (seq {seq})"),
            RecordOrigin::Receiver { index } => write!(f, "receiver attestation {index}"),
        }
    }
}

/// What accounts for an orphaned record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Explanation {
    /// A restore marker in the chain attests a pre-restore head at or above
    /// this position.
    Marker { idx: usize },
    /// A `restore` row written after this record was witnessed, whose own
    /// marker the chain still holds.
    RestoreRow { seq: u64 },
}

impl std::fmt::Display for Explanation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Explanation::Marker { idx } => write!(f, "restore at index {idx}"),
            Explanation::RestoreRow { seq } => write!(f, "restore row {seq}"),
        }
    }
}

/// One record of a head, and what the stored chain says about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordVerdict {
    pub origin: RecordOrigin,
    pub upto: u64,
    pub head: ChainHash,
    pub agreement: Agreement,
    /// What accounts for an orphan. `None` on a `Current` or `BelowFloor`
    /// record, and on an orphan nothing accounts for — which is the finding
    /// `ordo verify` exits 3 on.
    pub explained_by: Option<Explanation>,
}

/// Classify every record of this space's head: the stored checkpoints, the
/// control database's copies, and the attestations the receivers hold.
///
/// **A receiver's record is explained by the bound rule only.** No `seq`
/// exists outside the deployment, and that asymmetry is the point rather
/// than a limitation: a receiver's head the chain has moved away from, with
/// no marker attesting a pre-restore head at or above it, is a restore
/// nobody recorded, whatever the deployment's own records say about each
/// other.
///
/// `witness` is `None` when the operator did not name a control database.
/// The answer then omits those rows and says so at the call site; it does
/// not pretend they agreed.
pub async fn classify_records(
    db: Db<'_>,
    witness: Option<&crate::witness::Witness>,
    space: &SpaceId,
    receivers: &[(u64, ChainHash)],
) -> Result<Vec<RecordVerdict>, PoolError> {
    use crate::witness::WitnessKind;

    let markers = read_markers(db, space).await?;
    let witnessed = match witness {
        Some(w) => w.rows(space).await?,
        None => Vec::new(),
    };
    let mut restores = Vec::new();
    for w in witnessed.iter().filter(|w| w.kind == WitnessKind::Restore) {
        if agreement(db, space, w.upto, w.head).await? == Agreement::Current {
            restores.push(w.seq);
        }
    }

    let mut out = Vec::new();
    for cp in stored_checkpoints(db, space).await? {
        out.push((RecordOrigin::Stored, cp.upto, cp.head, None));
    }
    for w in &witnessed {
        out.push((
            RecordOrigin::Witness { seq: w.seq },
            w.upto,
            w.head,
            Some(w.seq),
        ));
    }
    for (index, (upto, head)) in receivers.iter().enumerate() {
        out.push((RecordOrigin::Receiver { index }, *upto, *head, None));
    }

    let by_marker = |upto| {
        let by = markers.explain(upto)?;
        Ok(by.map(|idx| Explanation::Marker { idx }))
    };
    let mut verdicts = Vec::with_capacity(out.len());
    for (origin, upto, head, seq) in out {
        let agreement = agreement(db, space, upto, head).await?;
        let explained_by = if agreement == Agreement::Orphaned {
            match seq {
                Some(seq) => restores
                    .iter()
                    .copied()
                    .filter(|s| *s > seq)
                    .min()
                    .map(|seq| Ok(Some(Explanation::RestoreRow { seq })))
                    .unwrap_or_else(|| {
                        let recorded_earlier = witnessed
                            .iter()
                            .any(|w| w.kind == WitnessKind::Restore && w.seq < seq);
                        if recorded_earlier {
                            Ok(None)
                        } else {
                            by_marker(upto)
                        }
                    }),
                None => by_marker(upto),
            }
            .map_err(PoolError::NewerForm)?
        } else {
            None
        };
        verdicts.push(RecordVerdict {
            origin,
            upto,
            head,
            agreement,
            explained_by,
        });
    }
    Ok(verdicts)
}

// ── verify ───────────────────────────────────────────────────────────────

/// Where verification started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Anchor {
    /// From the beginning of history. Correct only while the whole prefix
    /// is still stored.
    Genesis,
    /// From a checkpoint whose signature was checked against a published
    /// verifying key. The suffix is verified; the prefix is taken on the
    /// signature.
    Checkpoint {
        upto: usize,
        at: Timestamp,
        key_id: String,
    },
}

impl std::fmt::Display for Anchor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Anchor::Genesis => f.write_str("genesis"),
            Anchor::Checkpoint { upto, at, key_id } => write!(
                f,
                "checkpoint upto={upto} at={} signed by `{key_id}` (signature verified)",
                at.0
            ),
        }
    }
}

/// What a green verification establishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    pub space: SpaceId,
    pub anchor: Anchor,
    /// Entries actually recomputed (0 when the anchor is already the head).
    pub checked: usize,
    /// The verified head, and its index — `None` for an empty chain.
    pub head: Option<(usize, ChainHash)>,
    /// Every restore marker the walk passed through, in chain order.
    pub discontinuities: Vec<Discontinuity>,
    /// Every stored checkpoint the chain contradicts at its position
    /// ([`Agreement::Orphaned`]), as `(upto, head)`: signed over history a
    /// restore discarded. Two rows may share a position since the
    /// `checkpoint-key` ruling, so the head is carried too. Classified on
    /// each run, listed, and kept; no column stores the verdict and
    /// nothing deletes the rows.
    ///
    /// Every entry here is one a restore marker explains: an orphan
    /// nothing attests fails verification rather than being listed.
    pub orphaned_checkpoints: Vec<(u64, ChainHash)>,
    /// The entries that are intact and hold a form this Ordo does not know.
    /// Not a failure, and not "all clear": they were hashed and not
    /// understood, so a caller says so apart from its green answer.
    pub unread: Unread,
    /// The checkpoints that key-change entries in the walk name, as they
    /// spell them (`key_change::spelling`). From the bodies that recomputed,
    /// never from a plain column, which could be changed after a signature.
    pub(crate) key_changes: Vec<String>,
}

/// Why verification did not come back green.
#[derive(Debug)]
#[non_exhaustive]
pub enum VerifyFailure {
    /// The chain is bad, and here is where and how.
    Tamper(TamperAt),
    /// A stored checkpoint's signature did not check out under the key the
    /// operator supplied. Not folded into `Tamper`: it is a statement about
    /// the *anchor*, and continuing from it would be verifying a suffix
    /// against a head nobody has vouched for.
    UnverifiedCheckpoint {
        upto: u64,
        key_id: String,
        /// Whether a key was supplied for `key_id`. `false` is a key nobody
        /// named, which an earlier signing key left out looks like.
        supplied: bool,
    },
    /// The chain does not start where it must and no anchor was supplied —
    /// the prefix was pruned (lawfully) or dropped (not), and from genesis
    /// the two are indistinguishable. Naming it separately is what keeps a
    /// lawful prune from reading as tampering.
    PrefixMissing {
        first_stored: usize,
    },
    /// A stored checkpoint was signed over a head the chain no longer
    /// holds at that position, and no restore marker attests a
    /// pre-restore head at or above it: a restore nobody recorded.
    ///
    /// Judgement reads `$checkpoints` as data rather than trusting it, so
    /// a forged row fails verification naming itself rather than passing
    /// quietly. Reported from any anchor, because an orphan at or below
    /// the head is invisible to the truncation check.
    UnexplainedOrphan {
        upto: u64,
        head: ChainHash,
    },
    /// The chain contradicts a stored checkpoint, no marker this Ordo reads
    /// explains it, and the restore marker at `index` is in a newer Ordo's
    /// form. It may be the explanation, so this is not
    /// [`VerifyFailure::UnexplainedOrphan`]; it is not known to be, so the
    /// chain does not pass.
    UnreadMarker {
        upto: u64,
        index: usize,
        newer: NewerForm,
    },
    Store(PoolError),
}

impl std::fmt::Display for VerifyFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VerifyFailure::Tamper(t) => write!(f, "{t}"),
            VerifyFailure::UnverifiedCheckpoint {
                upto,
                key_id,
                supplied,
            } => {
                write!(
                    f,
                    "the stored checkpoint at position {upto} does not verify under key \
                     `{key_id}` — it is not an anchor, and a suffix verified against it would \
                     prove nothing"
                )?;
                if !supplied {
                    write!(
                        f,
                        ". No public key was supplied for `{key_id}`. If this deployment signed \
                         with it before its key was changed, add `{key_id}:<public key>` to {} \
                         (`ordo verify` also takes it as one more --key-id and --public-key)",
                        ordo_commandlog::sign::EARLIER_PUBKEYS_ENV
                    )?;
                }
                Ok(())
            }
            VerifyFailure::PrefixMissing { first_stored } => write!(
                f,
                "the chain's first stored entry is {first_stored}, not 0 — verify from a signed \
                 checkpoint, or this is a prune that cannot be told from a deletion"
            ),
            VerifyFailure::UnexplainedOrphan { upto, head } => write!(
                f,
                "the stored checkpoint at position {upto} was signed over head {head}, which \
                 the chain no longer holds there, and no restore marker attests a pre-restore \
                 head at or above it — record the restore (`ordo restore --record`) or restore \
                 the missing history"
            ),
            VerifyFailure::UnreadMarker { upto, index, newer } => write!(
                f,
                "the chain no longer holds the stored checkpoint at position {upto}, and the \
                 restore marker at index {index} that may explain it could not be read: {newer}"
            ),
            VerifyFailure::Store(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for VerifyFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            VerifyFailure::UnreadMarker { newer, .. } => Some(newer),
            VerifyFailure::Store(e) => Some(e),
            _ => None,
        }
    }
}

/// The newest stored checkpoint the chain agrees with: the one a
/// verification starts from.
pub async fn newest_agreeing(db: Db<'_>, space: &SpaceId) -> Result<Option<Checkpoint>, PoolError> {
    Ok(newest_stored(db, space).await?.agreeing)
}

/// The newest of a space's stored checkpoints.
struct Newest {
    /// The newest the chain agrees with.
    agreeing: Option<Checkpoint>,
    /// The position of the newest, whatever the chain holds there.
    top: Option<u64>,
}

/// See [`Newest`]. One statement where the chain agrees with the newest one,
/// which it does unless the log was restored. Each more reads the next
/// [`OLDER_AT_ONCE`].
async fn newest_stored(db: Db<'_>, space: &SpaceId) -> Result<Newest, PoolError> {
    let (sid, mut top) = (sql_lit(&space.0), None);
    let (mut below, mut limit) = (String::new(), 1);
    loop {
        // The head the chain holds there, as `agreement` reads it.
        let rows = db
            .rows(&format!(
                "SELECT \"upto\", \"head\", \"at\", \"key_id\", \"signature\", \
                   coalesce( \
                     (SELECT \"hash\" FROM \"$commandlog\" \
                      WHERE \"space\" = {sid} AND \"idx\" = c.\"upto\" - 1), \
                     (SELECT \"prev\" FROM \"$commandlog\" \
                      WHERE \"space\" = {sid} AND \"idx\" = c.\"upto\")) \
                 FROM \"$checkpoints\" c WHERE \"space\" = {sid} {below} \
                 ORDER BY \"upto\" DESC, \"head\" DESC LIMIT {limit}"
            ))
            .await?;
        for row in &rows {
            let cp = checkpoint_of(space, row)?;
            top.get_or_insert(cp.upto);
            let stored = match cp.upto {
                0 => Some(ChainHash::GENESIS),
                _ => chain_hash_of(row.get(5).and_then(|c| c.as_ref())),
            };
            if stored == Some(cp.head) {
                let agreeing = Some(cp);
                return Ok(Newest { agreeing, top });
            }
            below = format!(
                "AND (\"upto\", \"head\") < ({}, {})",
                cp.upto,
                ordo_crypto::sealed::bytea_lit(&cp.head.0)
            );
        }
        if rows.len() < limit {
            let agreeing = None;
            return Ok(Newest { agreeing, top });
        }
        limit = OLDER_AT_ONCE;
    }
}

/// How many checkpoints one statement of [`newest_stored`] reads once the
/// newest is an orphan. The size of a batch, and no limit.
const OLDER_AT_ONCE: usize = 64;

/// The spaces with a stored checkpoint in this database, by name.
pub async fn checkpointed_spaces(db: Db<'_>) -> Result<Vec<SpaceId>, PoolError> {
    spaces_in(db, CHECKPOINTS).await
}

/// Where attestations are stored (`cadence`).
const ATTESTATIONS: &str = "$attestations";

async fn has_attestations(db: Db<'_>) -> Result<bool, PoolError> {
    let sql = format!("SELECT to_regclass('\"{ATTESTATIONS}\"') IS NOT NULL");
    let rows = db.rows(&sql).await?;
    Ok(rows.first().and_then(|r| r.first()?.as_deref()) == Some("t"))
}

/// The spaces with a signed head in this database, a checkpoint or an
/// attestation, by name.
pub async fn signed_spaces(db: Db<'_>) -> Result<Vec<SpaceId>, PoolError> {
    let mut all = checkpointed_spaces(db).await?;
    if has_attestations(db).await? {
        all.extend(spaces_in(db, ATTESTATIONS).await?);
    }
    all.sort_by(|a, b| a.0.cmp(&b.0));
    all.dedup();
    Ok(all)
}

async fn spaces_in(db: Db<'_>, table: &str) -> Result<Vec<SpaceId>, PoolError> {
    let rows = db.rows(&distinct_sql(table, "space")).await?;
    Ok(rows
        .into_iter()
        .filter_map(|r| r.first()?.clone())
        .map(SpaceId)
        .collect())
}

/// The checkpoint a pruned log begins at, which a prune checks before it cuts
/// further. `None` for a log that was never pruned.
pub async fn base_checkpoint(db: Db<'_>, space: &SpaceId) -> Result<Option<Checkpoint>, PoolError> {
    let Some(first) = first_stored(db, space).await?.filter(|first| *first > 0) else {
        return Ok(None);
    };
    for cp in checkpoints_where(db, space, &format!("AND \"upto\" = {first}")).await? {
        if agreement(db, space, cp.upto, cp.head).await? == Agreement::Current {
            return Ok(Some(cp));
        }
    }
    Ok(None)
}

/// The component a key-change entry is attributed to.
const CHECKPOINT_COMPONENT: &str = "checkpoint";

/// What a key-change entry's commands are about. A platform table and not an
/// entity, so a revert of the entry is refused, as for `$opaccess`.
pub(crate) const CHECKPOINTS: &str = "$checkpoints";

/// One space's log, for the rules of a changed key.
struct Chain<'a> {
    db: Db<'a>,
    space: &'a SpaceId,
}

impl key_change::Marker for Checkpoint {
    fn upto(&self) -> u64 {
        self.upto
    }
    fn head(&self) -> ChainHash {
        self.head
    }
    fn at(&self) -> Timestamp {
        self.at
    }
    fn key_id(&self) -> &str {
        &self.key_id
    }
    fn verifies(&self, verifier: &CheckpointVerifier) -> bool {
        verifier.verify_checkpoint(self)
    }
}

impl key_change::SignedLog for Chain<'_> {
    type Marker = Checkpoint;

    async fn holds_head(&self, cp: &Checkpoint) -> Result<bool, PoolError> {
        Ok(agreement(self.db, self.space, cp.upto, cp.head).await? == Agreement::Current)
    }

    async fn names(&self, cp: &Checkpoint, before: u64) -> Result<bool, PoolError> {
        let name = key_change::spelling(cp);
        let tail = format!(
            "AND \"idx\" < {before} AND position({}::bytea in \"body\") > 0",
            ordo_crypto::sealed::bytea_lit(name.as_bytes())
        );
        let entries = key_change_entries(self.db, self.space, &tail).await?;
        Ok(entries
            .iter()
            .any(|(_, g)| checkpoints_named(g).any(|n| *n == name)))
    }

    async fn stored_at(&self, upto: u64) -> Result<Vec<Checkpoint>, PoolError> {
        checkpoints_where(self.db, self.space, &format!("AND \"upto\" = {upto}")).await
    }
}

/// The SQL that finds what may be a key-change entry, by its stored body. A
/// plain column can be changed by whoever writes to the database, and a forged
/// entry hidden that way would not be reported.
fn names_a_checkpoint() -> String {
    let word = ordo_crypto::sealed::bytea_lit(CHECKPOINTS.as_bytes());
    format!("position({word}::bytea in \"body\") > 0")
}

/// What the correlation of a key-change entry begins with, before hex digits.
/// `$commandlog_correlation` finds every one of a space by it.
const KEY_CHANGE_CORRELATION: &str = "corkeychange";

/// The entries with such a correlation that match `tail`, with their indexes,
/// oldest first: a few in the life of a log. Whether one is a key-change entry
/// is for [`checkpoints_named`] to say.
async fn key_change_entries(
    db: Db<'_>,
    space: &SpaceId,
    tail: &str,
) -> Result<Vec<(u64, CommandGroup)>, PoolError> {
    // No hex digit sorts after `g`, in any collation.
    let rows = db
        .rows(&format!(
            "SELECT \"idx\", \"body\" FROM \"$commandlog\" WHERE \"space\" = {} \
             AND \"correlation\" >= '{KEY_CHANGE_CORRELATION}' \
             AND \"correlation\" < '{KEY_CHANGE_CORRELATION}g' {tail} ORDER BY \"idx\"",
            sql_lit(&space.0)
        ))
        .await?;
    let read = rows.iter().filter_map(|row| {
        let idx = row.first()?.as_ref()?.parse().ok()?;
        match read_group(&bytea_of(row.get(1)?.as_ref())?).ok()? {
            StoredGroup::Known(group) => Some((idx, *group)),
            StoredGroup::Opaque(_) => None,
        }
    });
    Ok(read.collect())
}

/// What the entry in `row`, a stored body, names as a key-change entry.
fn named_in(row: &crate::TextRow) -> Vec<String> {
    let body = bytea_of(row.first().and_then(|c| c.as_ref()));
    match body.as_deref().map(read_group) {
        Some(Ok(StoredGroup::Known(group))) => checkpoints_named(&group).cloned().collect(),
        _ => Vec::new(),
    }
}

/// Every checkpoint the key-change entries in `from..before` name.
async fn key_changes_stored(
    db: Db<'_>,
    space: &SpaceId,
    from: u64,
    before: u64,
) -> Result<Vec<String>, PoolError> {
    let mut out = Vec::new();
    let mut at = from;
    while at < before {
        let to = before.min(at.saturating_add(key_change::SEARCHED_AT_ONCE));
        let rows = db
            .rows(&format!(
                "SELECT \"body\" FROM \"$commandlog\" \
                 WHERE \"space\" = {} AND \"idx\" >= {at} AND \"idx\" < {to} AND {} \
                 ORDER BY \"idx\"",
                sql_lit(&space.0),
                names_a_checkpoint()
            ))
            .await?;
        out.extend(rows.iter().flat_map(named_in));
        at = to;
    }
    Ok(out)
}

/// The newest signed head the log agrees with, a checkpoint or an attestation.
/// `None` for a log nobody signed, and for one whose newest checkpoint does
/// not verify.
async fn newest_signed(
    db: Db<'_>,
    space: &SpaceId,
    verifier: &CheckpointVerifier,
) -> Result<Option<Checkpoint>, PoolError> {
    let newest = newest_agreeing(db, space).await?;
    let verifies = |cp: &Checkpoint| key_change::Marker::verifies(cp, verifier);
    if newest.as_ref().is_some_and(|cp| !verifies(cp)) {
        return Ok(None);
    }
    if !has_attestations(db).await? {
        return Ok(newest);
    }
    let tail = format!(
        "AND \"at\" <> {} ORDER BY \"upto\" DESC LIMIT 1",
        Checkpoint::PIN_TIME.0
    );
    let attested = signed_heads_where(db, ATTESTATIONS, space, &tail).await?;
    let attested = attested.into_iter().next().filter(verifies);
    let below = newest.as_ref().map_or(0, |cp| cp.upto);
    match attested.filter(|a| a.upto > below) {
        Some(a) if agreement(db, space, a.upto, a.head).await? == Agreement::Current => Ok(Some(a)),
        _ => Ok(newest),
    }
}

/// How a log stands with the key that signs it now, for its tenant.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyStanding {
    /// The newest signed head, if it verifies.
    pub signed: Option<Checkpoint>,
    /// The key ids the log still needs besides the current one.
    pub needs: Vec<String>,
    /// Whether each of them is accepted, so that the log can be linked. By the
    /// signature: another key under an accepted id is not that key.
    pub accepted: bool,
    /// The current key's first checkpoint over the entry that says the key was
    /// changed to it. The entry is stored, the chain holds the head, and the
    /// signature verifies.
    pub linked: Option<Checkpoint>,
}

/// See [`KeyStanding`]. A few indexed reads, whatever the length of the log.
pub async fn key_standing(
    db: Db<'_>,
    space: &SpaceId,
    verifier: &CheckpointVerifier,
) -> Result<KeyStanding, PoolError> {
    let needs = checkpoints_needing_another_key(db, space, Some(verifier)).await?;
    let verifies = |cp: &Checkpoint| key_change::Marker::verifies(cp, verifier);
    let next = Value::Text(verifier.key_id().to_string());
    let to_this_key = |group: &CommandGroup| {
        let says = |c: &Command| c.after.as_ref().and_then(|a| a.get("nextKey")) == Some(&next);
        checkpoints_named(group).next().is_some() && group.commands.iter().any(says)
    };
    let entries = key_change_entries(db, space, "").await?;
    let mut linked = None;
    if let Some((idx, _)) = entries.iter().find(|(_, group)| to_this_key(group)) {
        let mut from = *idx;
        // One, unless a restore left orphans in between.
        while linked.is_none() {
            let tail = format!(
                "AND \"at\" <> {} AND \"key_id\" = {} AND \"upto\" > {from} \
                 ORDER BY \"upto\", \"head\" LIMIT 1",
                Checkpoint::PIN_TIME.0,
                sql_lit(verifier.key_id())
            );
            let Some(above) = checkpoints_where(db, space, &tail).await?.pop() else {
                break;
            };
            from = above.upto;
            let chain = Chain { db, space };
            for cp in key_change::SignedLog::stored_at(&chain, above.upto).await? {
                let holds = agreement(db, space, cp.upto, cp.head).await? == Agreement::Current;
                if holds && verifier.is_current(&cp.key_id) && verifies(&cp) {
                    linked = Some(cp);
                    break;
                }
            }
        }
    }
    Ok(KeyStanding {
        signed: newest_signed(db, space, verifier).await?,
        linked: linked.filter(|_| needs.is_empty()),
        accepted: needs.iter().all(verifies),
        needs: needs.into_iter().map(|cp| cp.key_id).collect(),
    })
}

/// Why this log may not be signed, if an unsigned key-change entry names a
/// checkpoint nobody vouches for. For a report.
///
/// It looks from the newest signed head on. A log nobody ever signed is not
/// looked at, and neither is one whose newest checkpoint does not verify:
/// that one is reported as needing its key.
pub async fn refusal(
    db: Db<'_>,
    space: &SpaceId,
    verifier: &CheckpointVerifier,
) -> Result<Option<String>, PoolError> {
    let Some(signed) = newest_signed(db, space, verifier).await? else {
        return Ok(None);
    };
    let signed = signed.upto;
    let end = head_of(db, space)
        .await?
        .map_or(0, |(idx, _)| idx as u64 + 1);
    let named = key_changes_stored(db, space, signed, end).await?;
    let why = key_change::unvouched(&Chain { db, space }, &named, verifier).await?;
    Ok(why.map(|n| CheckpointFailure::WouldVouchForAnUnknownCheckpoint(n).to_string()))
}

/// The checkpoints `group` names as a key-change entry. None for any other.
fn checkpoints_named(group: &CommandGroup) -> impl Iterator<Item = &String> {
    let ours = matches!(&group.actor, Actor::System(c) if c == CHECKPOINT_COMPONENT);
    let named = group.commands.iter().filter(|c| c.entity == CHECKPOINTS);
    named.filter(move |_| ours).map(|c| &c.row_id)
}

/// The entry that says the signing key changed to `to` and names `earlier`,
/// the checkpoints the key before it signed last.
fn key_change_entry(
    space: &SpaceId,
    earlier: &[Checkpoint],
    to: &str,
    at: Timestamp,
) -> CommandGroup {
    let minted = ordo_secevent::correlation::mint().0;
    let digits = minted.rsplit('_').next().unwrap_or_default();
    let correlation = CorrelationId(format!("{KEY_CHANGE_CORRELATION}{digits}"));
    let commands = earlier.iter().enumerate().map(|(n, cp)| Command {
        id: CommandId(format!("{}_{n}", correlation.0)),
        space: space.clone(),
        entity: CHECKPOINTS.into(),
        row_id: key_change::spelling(cp),
        kind: CommandKind::Create,
        before: None,
        after: Some(Image::from([
            ("signedBy".to_string(), Value::Text(cp.key_id.clone())),
            ("nextKey".to_string(), Value::Text(to.to_string())),
        ])),
        at,
    });
    CommandGroup {
        commands: commands.collect(),
        correlation,
        actor: Actor::System(CHECKPOINT_COMPONENT.into()),
        owner_administration: false,
        restored_unverified: false,
        restore: None,
        backfill: None,
    }
}

/// The checkpoints of this log that keep a key other than `current` needed.
pub async fn checkpoints_needing_another_key(
    db: Db<'_>,
    space: &SpaceId,
    current: Option<&CheckpointVerifier>,
) -> Result<Vec<Checkpoint>, PoolError> {
    let base = base_checkpoint(db, space).await?;
    let newest = newest_agreeing(db, space).await?;
    key_change::needing(&Chain { db, space }, base, newest, current).await
}

/// Whether a prune may rely on `cp`, a checkpoint the chain agrees with. See
/// `key_change::vouched`. The caller verifies the log from where it begins.
pub(crate) async fn vouched(
    db: Db<'_>,
    space: &SpaceId,
    cp: &Checkpoint,
    verifier: &CheckpointVerifier,
) -> Result<bool, PoolError> {
    let newest = newest_agreeing(db, space).await?;
    key_change::vouched(&Chain { db, space }, cp, newest.as_ref(), verifier).await
}

/// Pick the anchor: a stored checkpoint if there is one and the operator
/// can verify it, genesis otherwise.
///
/// An *unverifiable* checkpoint is a failure rather than a shrug back to
/// genesis. A deployment that has one either has the wrong key or has been
/// handed a forged marker, and both are things the operator must be told
/// before they read a green line.
///
/// **The anchor rule**, as `orphan-checkpoints` (2026-09-19) rules it: the
/// anchor is the **newest stored checkpoint the chain agrees with**.
/// Positions descending, walked until one is [`Agreement::Current`], which
/// is the first row on any chain that has never been restored. A row the
/// chain contradicts was signed over history a restore discarded, so its
/// head is not a hash the stored chain holds and anchoring there would
/// report every lawful restore as a truncation.
///
/// The markers are not read here. They explain orphans, in [`verify`] and
/// [`continuity`]; what anchors is decided by the chain itself, which is
/// what survives a prune that took the marker with it.
///
/// An agreeing checkpoint whose signature does not verify is still
/// `UnverifiedCheckpoint`: agreement is about position, not authority.
/// `verifier` may hold the deployment's earlier keys too; a checkpoint naming
/// a key it does not hold is refused, never passed over for an older one.
pub async fn choose_anchor(
    db: Db<'_>,
    space: &SpaceId,
    verifier: Option<&CheckpointVerifier>,
) -> Result<(Anchor, ChainHash), VerifyFailure> {
    let newest = newest_agreeing(db, space).await;
    anchor_at(newest.map_err(VerifyFailure::Store)?, verifier)
}

/// [`choose_anchor`], given the newest checkpoint the chain agrees with.
fn anchor_at(
    newest: Option<Checkpoint>,
    verifier: Option<&CheckpointVerifier>,
) -> Result<(Anchor, ChainHash), VerifyFailure> {
    let Some(cp) = newest else {
        return Ok((Anchor::Genesis, ChainHash::GENESIS));
    };
    let Some(v) = verifier else {
        // No key: the checkpoint is data, not an anchor. Verify from
        // genesis and let the caller see which anchor was used.
        return Ok((Anchor::Genesis, ChainHash::GENESIS));
    };
    if !key_change::Marker::verifies(&cp, v) {
        return Err(VerifyFailure::UnverifiedCheckpoint {
            upto: cp.upto,
            supplied: v.holds(&cp.key_id),
            key_id: cp.key_id.clone(),
        });
    }
    Ok((
        Anchor::Checkpoint {
            upto: cp.upto as usize,
            at: cp.at,
            key_id: cp.key_id.clone(),
        },
        cp.head,
    ))
}

/// The entries stored before `upto` in a form this Ordo does not know.
///
/// For a caller of [`verify`] that reports its answer to a person. A walk
/// from a checkpoint starts after these, and a signature over them says
/// they were there, not that anyone here read them. They are counted from
/// the bytes and not from a figure kept beside the checkpoint: the Ordo that
/// signed may have been the newer one, which read them all.
///
/// Hashes are not checked here, and bytes that are no group are left to a
/// verification from genesis, as every entry before an anchor is.
pub async fn unread_before(db: Db<'_>, space: &SpaceId, upto: usize) -> Result<Unread, PoolError> {
    let mut unread = Unread::default();
    let mut next = 0usize;
    while next < upto {
        let batch = window(db, space, next, VERIFY_BATCH.min(upto - next))
            .await
            .map_err(|idx| {
                PoolError::db(format!("index {idx} of `{space}`'s chain will not read"))
            })?;
        let Some(last) = batch.last().map(|e| e.idx) else {
            break;
        };
        for e in batch.iter().take_while(|e| e.idx < upto) {
            if let Some(form) = read_group(&e.row.body).ok().and_then(|g| g.newer_form()) {
                unread.add(e.idx, form);
            }
        }
        next = last + 1;
    }
    Ok(unread)
}

/// Recompute a space's chain from `anchor`, naming the first bad index.
///
/// Hashes are taken over the stored bytes, so an entry in a newer Ordo's
/// form is checked like any other. It is counted in [`Verified::unread`].
/// One before the anchor is not looked at here: see [`unread_before`].
pub async fn verify(
    db: Db<'_>,
    space: &SpaceId,
    anchor: Anchor,
    anchor_hash: ChainHash,
) -> Result<Verified, VerifyFailure> {
    verify_judging(db, space, anchor, anchor_hash, Judged::Every).await
}

/// Which stored checkpoints a walk judges.
#[derive(Clone, Copy)]
enum Judged {
    /// All of them, with every restore marker of the log. For a report.
    Every,
    /// Those above the anchor: see [`judge_since`]. For a signature, whose
    /// cost may not grow with the log. `top` is where the newest is stored.
    SinceAnchor { top: Option<u64> },
}

impl Judged {
    async fn judge(
        self,
        db: Db<'_>,
        space: &SpaceId,
        anchor: &Anchor,
        head: Option<usize>,
        walked: &Markers,
    ) -> Result<Vec<(u64, ChainHash)>, VerifyFailure> {
        match self {
            Judged::Every => judge_orphans(db, space, head).await,
            Judged::SinceAnchor { top } => judge_since(db, space, anchor, head, top, walked).await,
        }
    }
}

async fn verify_judging(
    db: Db<'_>,
    space: &SpaceId,
    anchor: Anchor,
    anchor_hash: ChainHash,
    judged: Judged,
) -> Result<Verified, VerifyFailure> {
    let base = match &anchor {
        Anchor::Genesis => 0usize,
        Anchor::Checkpoint { upto, .. } => *upto,
    };
    let tamper = |index: usize, kind: TamperKind| {
        VerifyFailure::Tamper(TamperAt {
            space: space.clone(),
            index,
            kind,
        })
    };

    // Where the chain actually begins, relative to where the anchor says
    // it should. Settled before the arithmetic starts, because the three
    // answers are three different things to tell an operator and only one
    // of them is "tampered".
    let mut batch = window(db, space, base, VERIFY_BATCH)
        .await
        .map_err(|i| tamper(i, TamperKind::Unreadable))?;
    let mut markers = Markers::default();
    match batch.first() {
        // Nothing at or after the anchor.
        None => {
            return match head_of(db, space).await.map_err(VerifyFailure::Store)? {
                // An empty chain verifies vacuously — but only from
                // genesis. A checkpoint over an empty chain is a marker
                // claiming history that is not there.
                None if base == 0 => Ok(Verified {
                    space: space.clone(),
                    orphaned_checkpoints: judged.judge(db, space, &anchor, None, &markers).await?,
                    anchor,
                    checked: 0,
                    head: None,
                    discontinuities: Vec::new(),
                    unread: Unread::default(),
                    key_changes: Vec::new(),
                }),
                None => Err(tamper(0, TamperKind::Unreadable)),
                // The anchor IS the head: the checkpoint covers everything
                // and there is no suffix to replay.
                Some((last, hash)) if last + 1 == base && hash == anchor_hash => Ok(Verified {
                    space: space.clone(),
                    orphaned_checkpoints: judged
                        .judge(db, space, &anchor, Some(last), &markers)
                        .await?,
                    anchor,
                    checked: 0,
                    head: Some((last, hash)),
                    discontinuities: Vec::new(),
                    unread: Unread::default(),
                    key_changes: Vec::new(),
                }),
                // **Truncation.** The checkpoint's signature says the chain
                // reached `base`; it does not. This is the one rewrite a
                // hash chain cannot notice on its own — every surviving
                // link is perfect — so it is checked here or not at all.
                Some((last, _)) => Err(tamper(last + 1, TamperKind::Unreadable)),
            };
        }
        // Stored, but not where the anchor points.
        Some(e) if e.idx != base => {
            return Err(if base == 0 {
                // A lawful prune and a deleted prefix look identical from
                // genesis, so this says so rather than crying tamper.
                VerifyFailure::PrefixMissing {
                    first_stored: e.idx,
                }
            } else {
                tamper(base, TamperKind::Unreadable)
            });
        }
        Some(_) => {}
    }

    let mut expected = anchor_hash;
    let mut next = base;
    let mut checked = 0usize;
    let mut head: Option<(usize, ChainHash)> = None;
    let mut discontinuities = Vec::new();
    let mut key_changes = Vec::new();
    let mut unread = Unread::default();
    while !batch.is_empty() {
        // Contiguity. A hole is not something the chain arithmetic can see
        // on its own — the entries either side of it are internally fine —
        // so the position of the missing entry is checked here, before the
        // link check reports the survivor after it.
        for (offset, e) in batch.iter().enumerate() {
            if e.idx != next + offset {
                return Err(tamper(next + offset, TamperKind::Unreadable));
            }
        }
        let read = batch.len();
        let last = batch.last().expect("non-empty").idx;
        let rows: Vec<StoredRow> = batch.into_iter().map(|e| e.row).collect();
        // A marker is collected here because it counts only when the walk
        // answers `Ok`: a marker is a statement the chain vouches for, and
        // one in an entry that did not recompute is a statement nobody made.
        let intact = verify_rows(space, &rows, expected, next, |idx, body| {
            let stored = read_canonical(body)?;
            match &stored {
                StoredGroup::Known(group) => {
                    if let Some(marker) = group.restore.clone() {
                        markers.known.push((idx, marker.clone()));
                        discontinuities.push(Discontinuity { idx, marker });
                    }
                    key_changes.extend(checkpoints_named(group).cloned());
                }
                StoredGroup::Opaque(o) if o.actor() == RESTORE_ACTOR => {
                    markers.unread.get_or_insert((idx, o.newer_form()));
                }
                StoredGroup::Opaque(_) => {}
            }
            Ok(stored.newer_form())
        })
        .map_err(VerifyFailure::Tamper)?;
        expected = intact.head;
        head = Some((last, intact.head));
        checked += read;
        intact.tally(&mut unread);
        next = last + 1;
        if read < VERIFY_BATCH {
            break;
        }
        // "Index 37 will not decode", never "somewhere in 0..512". An
        // operator cannot act on the second answer.
        batch = window(db, space, next, VERIFY_BATCH)
            .await
            .map_err(|idx| tamper(idx, TamperKind::Unreadable))?;
    }

    let orphaned_checkpoints = judged
        .judge(db, space, &anchor, head.map(|(idx, _)| idx), &markers)
        .await?;
    Ok(Verified {
        space: space.clone(),
        anchor,
        checked,
        head,
        discontinuities,
        orphaned_checkpoints,
        unread,
        key_changes,
    })
}

/// Classify every stored checkpoint against the chain and demand an
/// explanation for each orphan. Returns the explained orphans, ascending.
///
/// Run from **any** anchor, including genesis, and over `$checkpoints`
/// rather than over the markers the walk passed. That is what makes a
/// forged checkpoint row fail verification naming itself, and what catches
/// a truncation from genesis, where every surviving link recomputes and the
/// only evidence of the missing tail is a checkpoint row that outlasted it.
///
/// Where an unexplained orphan lands depends on whether the chain ever
/// reached it. Above the head it is the truncation finding, at `head + 1`,
/// which is the answer an operator has read there since 8i. At or below the
/// head the chain is long enough and holds another hash at that position,
/// which the truncation check cannot see, so it is
/// [`VerifyFailure::UnexplainedOrphan`].
async fn judge_orphans(
    db: Db<'_>,
    space: &SpaceId,
    head: Option<usize>,
) -> Result<Vec<(u64, ChainHash)>, VerifyFailure> {
    // The markers are read even when nothing is stored to judge. Reading
    // them is what refuses a row whose plaintext `actor` claims a marker its
    // body does not carry, and a chain with no checkpoint yet is exactly
    // where such a row would otherwise sit unexamined.
    let markers = read_markers(db, space)
        .await
        .map_err(VerifyFailure::Store)?;
    let stored = stored_checkpoints(db, space)
        .await
        .map_err(VerifyFailure::Store)?;
    explain_orphans(db, space, head, stored, &markers).await
}

/// [`judge_orphans`] for a walk that ends in a signature: the checkpoints
/// above the anchor, and the restore markers the walk passed (`walked`). With
/// no checkpoint stored above the anchor, where `top` is the highest, it reads
/// nothing.
///
/// An orphan signed before the anchor was is not judged again. Nothing is
/// signed over an orphan no restore explains, so the anchor's signature says
/// it was. One signed after the anchor can be explained only by a marker
/// written after both, which is above the anchor.
///
/// The markers below the anchor are read only for an orphan that neither rule
/// explains: a clock was set back, or the end of the log is gone. That reads
/// the whole log. A healthy log has no checkpoint above its anchor and never
/// comes here, a restored one comes here only until the restore is recorded,
/// and an attestation refused for it is tried again more and more rarely
/// (`set_aside`).
async fn judge_since(
    db: Db<'_>,
    space: &SpaceId,
    anchor: &Anchor,
    head: Option<usize>,
    top: Option<u64>,
    walked: &Markers,
) -> Result<Vec<(u64, ChainHash)>, VerifyFailure> {
    let (base, signed) = match anchor {
        Anchor::Genesis => (0, None),
        Anchor::Checkpoint { upto, at, .. } => (*upto as u64, Some(*at)),
    };
    if top.is_none_or(|top| top <= base) {
        return Ok(Vec::new());
    }
    let tail = format!("AND \"upto\" > {base} ORDER BY \"upto\" DESC, \"head\" DESC");
    let mut above = checkpoints_where(db, space, &tail)
        .await
        .map_err(VerifyFailure::Store)?;
    above.retain(|cp| signed.is_none_or(|at| cp.at >= at));
    let explained = |cp: &Checkpoint| explained_by(&walked.known, cp.upto).is_some();
    if above.iter().all(explained) {
        return explain_orphans(db, space, head, above, walked).await;
    }
    let all = read_markers(db, space)
        .await
        .map_err(VerifyFailure::Store)?;
    explain_orphans(db, space, head, above, &all).await
}

/// The orphans among `stored`, ascending, each explained by one of `markers`.
async fn explain_orphans(
    db: Db<'_>,
    space: &SpaceId,
    head: Option<usize>,
    stored: Vec<Checkpoint>,
    markers: &Markers,
) -> Result<Vec<(u64, ChainHash)>, VerifyFailure> {
    let reached = head.map_or(0, |idx| idx as u64 + 1);
    let mut orphans = Vec::new();
    for cp in stored {
        if agreement(db, space, cp.upto, cp.head)
            .await
            .map_err(VerifyFailure::Store)?
            != Agreement::Orphaned
        {
            continue;
        }
        if explained_by(&markers.known, cp.upto).is_none() {
            if let Some((index, newer)) = markers.unread.clone() {
                return Err(VerifyFailure::UnreadMarker {
                    upto: cp.upto,
                    index,
                    newer,
                });
            }
            return Err(if cp.upto > reached {
                VerifyFailure::Tamper(TamperAt {
                    space: space.clone(),
                    index: reached as usize,
                    kind: TamperKind::Unreadable,
                })
            } else {
                VerifyFailure::UnexplainedOrphan {
                    upto: cp.upto,
                    head: cp.head,
                }
            });
        }
        orphans.push((cp.upto, cp.head));
    }
    // `stored_checkpoints` reads newest first; an operator reads a list of
    // positions upwards.
    orphans.reverse();
    Ok(orphans)
}

// ── checkpoint ───────────────────────────────────────────────────────────

/// The outcome of asking for a checkpoint.
#[derive(Debug)]
pub enum Checkpointed {
    /// A new signed marker at this head.
    Signed(Checkpoint),
    /// The head is already checkpointed at this position; nothing signed.
    /// Reported rather than silently no-oped, because "I signed nothing"
    /// and "I signed the head" are different facts to a cron job.
    AlreadyAt(u64),
}

#[derive(Debug)]
#[non_exhaustive]
pub enum CheckpointFailure {
    /// No history to mark.
    EmptyChain(SpaceId),
    /// The chain the checkpoint would anchor does not verify. Signing it
    /// would publish an operator's signature over a tampered history and
    /// hand every downstream receiver a marker that makes the damage look
    /// vouched for.
    WouldAnchorTamperedHistory(VerifyFailure),
    /// The control database would not take the witness row, so nothing was
    /// signed. An unwitnessed checkpoint is the thing `restore-witness`
    /// removes: a boot check that can only read `$checkpoints` cannot see a
    /// restore that rolled `$checkpoints` back with the chain.
    Unwitnessed(PoolError),
    /// The chain has moved backwards since something recorded its head, and
    /// no restore marker says so. Signing here would witness the rewind as
    /// current history and put the deployment's own signature on it.
    WouldWitnessARewind(Continuity),
    /// An unsigned entry names, as an earlier key's, a checkpoint that is not
    /// stored or does not verify. Signing over it would let whoever can write
    /// to the database choose where the log begins (`key_change`).
    WouldVouchForAnUnknownCheckpoint(String),
    /// The time to sign at is [`Checkpoint::PIN_TIME`]. Nothing dated so
    /// verifies as a checkpoint, and one that was stored would stop its log.
    ClockIsWrong,
    Store(PoolError),
}

impl std::fmt::Display for CheckpointFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CheckpointFailure::EmptyChain(s) => {
                write!(f, "space `{s}` has no history to checkpoint")
            }
            CheckpointFailure::WouldAnchorTamperedHistory(e) => write!(
                f,
                "refusing to sign a checkpoint over history that does not verify: {e}"
            ),
            CheckpointFailure::Unwitnessed(e) => write!(
                f,
                "nothing was signed: the checkpoint could not be recorded in the control \
                 database's `{}`, and a checkpoint no control-plane record vouches for cannot \
                 prove a restore did not happen — {e}",
                crate::witness::WITNESS_TABLE
            ),
            CheckpointFailure::WouldWitnessARewind(c) => write!(
                f,
                "refusing to sign a checkpoint over a chain that has moved backwards: {c} — \
                 record the restore (`ordo restore --record`) or restore the missing history"
            ),
            CheckpointFailure::WouldVouchForAnUnknownCheckpoint(name) => write!(
                f,
                "refusing to sign: {}",
                key_change::unvouched_why(name, ordo_commandlog::sign::EARLIER_PUBKEYS_ENV)
            ),
            CheckpointFailure::ClockIsWrong => write!(
                f,
                "refusing to sign: this machine's clock says 1970-01-01, so it is wrong. Set the \
                 clock and sign again"
            ),
            CheckpointFailure::Store(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for CheckpointFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            CheckpointFailure::Store(e) | CheckpointFailure::Unwitnessed(e) => Some(e),
            _ => None,
        }
    }
}

/// The store's class when the store is what failed; anything else is broken.
impl ordo_fault::Faulty for CheckpointFailure {
    fn fault_class(&self) -> ordo_fault::FaultClass {
        match self {
            CheckpointFailure::Store(e) | CheckpointFailure::Unwitnessed(e) => e.class(),
            _ => ordo_fault::FaultClass::Broken,
        }
    }
}

/// Where [`signable_head`] was asked about a log before.
#[derive(Clone, Copy)]
pub(crate) enum Checked<'a> {
    /// A head signed after the answer. It counts if it verifies.
    Signed(&'a Checkpoint),
    /// A head this process was given as the answer a moment ago.
    Walked(u64, ChainHash),
}

/// The head of `space`'s log, if this deployment may put its key to it.
///
/// **Every signer of a head asks this**: the checkpoint and the attestation
/// are signed over the same bytes with the same key, so either can be stored
/// as the other, and the weaker check would be the one that counts. The
/// newest checkpoint verifies, the log recomputes from there to the head, and
/// no entry on the way names a checkpoint nobody checked (`key_change`).
///
/// The door's head pin is the exception. It is signed on a request, where
/// walking a log is no option, and [`Checkpoint::PIN_TIME`] keeps it from
/// being taken for a checkpoint.
///
/// `checked` is a later position than the newest checkpoint that this same
/// check was made at, to walk from instead. `at` is the time to sign at.
///
/// It reads the log from there on and nothing below (`judge_since`).
pub(crate) async fn signable_head(
    db: Db<'_>,
    space: &SpaceId,
    verifier: &CheckpointVerifier,
    checked: Option<Checked<'_>>,
    at: Timestamp,
) -> Result<(u64, ChainHash), CheckpointFailure> {
    if at == Checkpoint::PIN_TIME {
        return Err(CheckpointFailure::ClockIsWrong);
    }
    let Newest { agreeing, top } = newest_stored(db, space)
        .await
        .map_err(CheckpointFailure::Store)?;
    let (mut anchor, mut anchor_hash) = anchor_at(agreeing, Some(verifier))
        .map_err(CheckpointFailure::WouldAnchorTamperedHistory)?;
    let from = match &anchor {
        Anchor::Genesis => 0,
        Anchor::Checkpoint { upto, .. } => *upto as u64,
    };
    let judged = Judged::SinceAnchor { top };
    let mut verified = None;
    match checked {
        Some(Checked::Signed(a)) if a.upto > from && key_change::Marker::verifies(a, verifier) => {
            let at = Anchor::Checkpoint {
                upto: a.upto as usize,
                at: a.at,
                key_id: a.key_id.clone(),
            };
            // The first entry after it holds its head, or this walk fails. Then
            // it is asked whether a restore discarded that head, in which case
            // the log is walked from the checkpoint.
            let walk = verify_judging(db, space, at, a.head, judged).await;
            let current = match walk {
                Ok(_) => true,
                Err(_) => {
                    let stored = agreement(db, space, a.upto, a.head).await;
                    stored.map_err(CheckpointFailure::Store)? == Agreement::Current
                }
            };
            verified = current.then_some(walk);
        }
        Some(Checked::Walked(upto, head)) if upto > from => {
            let stored = agreement(db, space, upto, head).await;
            if stored.map_err(CheckpointFailure::Store)? != Agreement::Current {
                return Err(changed_meanwhile());
            }
            anchor_hash = head;
            anchor = Anchor::Checkpoint {
                upto: upto as usize,
                at,
                key_id: verifier.key_id().to_string(),
            };
        }
        _ => {}
    }
    let verified = match verified {
        Some(walk) => walk,
        None => verify_judging(db, space, anchor, anchor_hash, judged).await,
    };
    let verified = verified.map_err(CheckpointFailure::WouldAnchorTamperedHistory)?;
    let Some((last, head)) = verified.head else {
        return Err(CheckpointFailure::EmptyChain(space.clone()));
    };
    let chain = Chain { db, space };
    match key_change::unvouched(&chain, &verified.key_changes, verifier)
        .await
        .map_err(CheckpointFailure::Store)?
    {
        Some(name) => Err(CheckpointFailure::WouldVouchForAnUnknownCheckpoint(name)),
        None => Ok((last as u64 + 1, head)),
    }
}

/// The log no longer holds what was read a moment ago: it was restored.
fn changed_meanwhile() -> CheckpointFailure {
    CheckpointFailure::Store(PoolError::db(
        "the log changed while it was read, so it was not signed. The next try reads it again",
    ))
}

/// Sign a checkpoint at the current head.
///
/// The suffix since the last verified checkpoint is verified first, **without
/// a lock**, so nobody who writes waits while it is read. Then three things
/// happen under the space's **append lock**, and the lock is why they mean
/// anything together:
///
/// 1. the few entries added meanwhile are verified,
/// 2. the head is read,
/// 3. the marker is signed over that head and inserted.
///
/// Without the lock an append can land between (2) and (3) and the signed
/// `upto` names a different position than the signed head — a checkpoint
/// that verifies and anchors nothing. It is the *same* lock the append path
/// takes (`pg_advisory_xact_lock`, transaction-scoped), so a writer waits
/// rather than forking, and the commit that ends the checkpoint releases
/// it. The critical section is bounded by what was written while the suffix
/// was read, not by the suffix or the length of history.
///
/// That last clause is the honest limit, and it is worth stating rather
/// than leaving to be discovered. A checkpoint over a space that already
/// has a verified one **inherits its prefix on that earlier signature** and
/// re-verifies only the suffix. It is the same rule that makes pruning
/// legal — a verified checkpoint is exactly the licence to stop replaying —
/// but it means a chain first checkpointed and then tampered with *below*
/// the marker will still take a new checkpoint. Catching that is
/// `verify --from-genesis`'s job, on a space whose prefix is still stored.
///
/// # The witness, and why the parameter is not optional
///
/// Ruled 2026-09-19 (`restore-witness`). Every signed head is also recorded
/// in the control database, **before** the checkpoint row and inside the
/// critical section, so that no stored checkpoint exists without a witness
/// row. An unwitnessed checkpoint is exactly the artifact the ruling
/// removes, so there is no shape of this call that produces one: a witness
/// write that fails rolls the transaction back and signs nothing
/// ([`CheckpointFailure::Unwitnessed`]). In a single-database deployment the
/// witness is a handle on the same pool; it is still written, because the
/// reading is the same and the deployment may grow a control plane later.
///
/// [`continuity`] runs before anything is signed, without the lock. Under it,
/// the chain still has to hold the head that was read and the newest witnessed
/// one. A chain restored under a
/// running process is then refused a checkpoint at the next tick
/// ([`CheckpointFailure::WouldWitnessARewind`]) rather than witnessed as
/// current, which is the one way a rewind could otherwise acquire the
/// deployment's own signature.
///
/// # After the key was changed
///
/// One entry names what the earlier key signed last (`key_change`), so a
/// space nobody writes to stops needing that key too. It is committed in a
/// transaction of its own, and the head it makes is signed in the next one.
/// In one transaction, a failure after the witness write would leave the
/// witness naming an entry that was rolled back, and the space would read as
/// rewound from then on.
pub async fn sign_checkpoint(
    pool: &Pool,
    space: &SpaceId,
    signer: &Ed25519Signer,
    at: Timestamp,
    witness: &crate::witness::Witness,
) -> Result<Checkpointed, CheckpointFailure> {
    let db = Db::Pool(pool);
    match continuity(db, witness, space)
        .await
        .map_err(CheckpointFailure::Store)?
    {
        c @ Continuity::Rewound { .. } => return Err(CheckpointFailure::WouldWitnessARewind(c)),
        Continuity::Intact | Continuity::Explained { .. } => {}
    }
    // The signer verifies through its own public half, so a checkpointer
    // can check the previous marker without any extra configuration,
    // and a marker it cannot check is not used as an anchor. The earlier
    // keys the signer was given are in it, so a changed key goes on from the
    // checkpoint the last one signed.
    let verifier = signer.verifier();
    let mut walked = signable_head(db, space, &verifier, None, at).await?;
    if verifier.has_earlier() {
        let to_name = async {
            let base = base_checkpoint(db, space).await?;
            let newest = newest_agreeing(db, space).await?;
            key_change::to_name(&Chain { db, space }, base, newest, &verifier, walked.0).await
        };
        let earlier = to_name.await.map_err(CheckpointFailure::Store)?;
        if !earlier.is_empty() {
            walked = name_earlier(pool, space, &verifier, &earlier, walked, at).await?;
        }
    }

    let tx = append_locked(pool, space).await?;
    let db = Db::Tx(&tx);
    not_restored_since(db, space, witness).await?;
    let checked = Some(Checked::Walked(walked.0, walked.1));
    let (upto, head) = signable_head(db, space, &verifier, checked, at).await?;
    // **`AlreadyAt` means the head is already signed, not that the position
    // is taken.** After a restore the chain grows again through positions an
    // orphaned checkpoint already holds, and a row there signed over the
    // discarded history is not a signature over this head. Only a row the
    // chain agrees with says the work is done; an orphan is left where it is
    // and the new checkpoint is stored beside it, which is what the
    // `(space, upto, head)` key admits (`checkpoint-key`, 2026-09-20).
    if checkpoints_where(db, space, &format!("AND \"upto\" = {upto}"))
        .await
        .map_err(CheckpointFailure::Store)?
        .iter()
        .any(|cp| cp.head == head)
    {
        return Ok(Checkpointed::AlreadyAt(upto));
    }
    let cp = Checkpoint {
        space: space.clone(),
        upto,
        head,
        at,
        key_id: signer.key_id().to_string(),
        signature: signer.sign(&Checkpoint::signed_bytes(space, upto, head, at)),
    };
    // The witness first, and on the control pool rather than in this
    // transaction: a routed deployment has no transaction across two
    // databases. See `witness`'s module doc for why this is the order the
    // two failure directions were chosen between.
    witness
        .record_checkpoint(&cp)
        .await
        .map_err(CheckpointFailure::Unwitnessed)?;
    tx.put_checkpoint(&cp)
        .await
        .map_err(CheckpointFailure::Store)?;
    tx.commit().await.map_err(CheckpointFailure::Store)?;
    Ok(Checkpointed::Signed(cp))
}

/// A transaction that holds the append lock of `space`.
async fn append_locked(pool: &Pool, space: &SpaceId) -> Result<TxConn, CheckpointFailure> {
    let tx = pool
        .begin_for(OpClass::AddressedWrite)
        .await
        .map_err(CheckpointFailure::Store)?;
    tx.rows(&format!(
        "SELECT pg_advisory_xact_lock({APPEND_LOCK_NS}, {})",
        space_lock_key(space)
    ))
    .await
    .map_err(CheckpointFailure::Store)?;
    Ok(tx)
}

/// Refuse if the chain lost the newest witnessed head since [`continuity`]
/// read it. A restore that is explained has a row of its own, newer than every
/// head it discarded.
async fn not_restored_since(
    db: Db<'_>,
    space: &SpaceId,
    witness: &crate::witness::Witness,
) -> Result<(), CheckpointFailure> {
    let newest = witness
        .newest(space)
        .await
        .map_err(CheckpointFailure::Store)?;
    let Some(w) = newest.filter(|w| w.kind == crate::witness::WitnessKind::Checkpoint) else {
        return Ok(());
    };
    let stored = agreement(db, space, w.upto, w.head).await;
    if stored.map_err(CheckpointFailure::Store)? != Agreement::Orphaned {
        return Ok(());
    }
    // An orphan a marker in the chain explains, as `continuity` has it.
    match continuity(db, witness, space)
        .await
        .map_err(CheckpointFailure::Store)?
    {
        c @ Continuity::Rewound { .. } => Err(CheckpointFailure::WouldWitnessARewind(c)),
        Continuity::Intact | Continuity::Explained { .. } => Ok(()),
    }
}

/// Append the entry that names `earlier`, unless the log was given one since
/// it was `walked`, and answer how far the log is walked. Under the append
/// lock, so every entry written before this one is there to be read.
async fn name_earlier(
    pool: &Pool,
    space: &SpaceId,
    verifier: &CheckpointVerifier,
    earlier: &[Checkpoint],
    walked: (u64, ChainHash),
    at: Timestamp,
) -> Result<(u64, ChainHash), CheckpointFailure> {
    let tx = append_locked(pool, space).await?;
    let db = Db::Tx(&tx);
    let unnamed = async {
        let end = head_of(db, space).await?;
        let end = end.map_or(0, |(idx, _)| idx as u64 + 1);
        let chain = Chain { db, space };
        let mut unnamed = Vec::new();
        for cp in earlier {
            if !key_change::SignedLog::names(&chain, cp, end).await? {
                unnamed.push(cp.clone());
            }
        }
        Ok(unnamed)
    };
    let unnamed: Vec<Checkpoint> = unnamed.await.map_err(CheckpointFailure::Store)?;
    if unnamed.is_empty() {
        return Ok(walked);
    }
    let held = agreement(db, space, walked.0, walked.1).await;
    if held.map_err(CheckpointFailure::Store)? != Agreement::Current {
        return Err(changed_meanwhile());
    }
    let entry = key_change_entry(space, &unnamed, verifier.key_id(), at);
    tx.append_group(&entry)
        .await
        .map_err(|e| CheckpointFailure::Store(PoolError::db(format!("{e}"))))?;
    tx.commit().await.map_err(CheckpointFailure::Store)?;
    Ok(walked)
}

// ── record a restore (`plan-production-ops.md` R2c) ──────────────────────

/// What the operator is asserting about the restore they ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreRecord {
    /// The human, as `--as` names them. Not the actor: the actor is
    /// `system:restore`, because workers attribute as `system:<component>`.
    pub operator: String,
    pub source: RestoreSource,
    /// What the chain said before, when anybody can say. `None` is a legal,
    /// disclosed answer and it explains nothing: see [`explained_by`].
    pub pre_restore_head: Option<(u64, ChainHash)>,
    /// A real second restore to the same point, rather than a re-run.
    pub again: bool,
    /// Where history broke, when the operator knows and it is not the head.
    ///
    /// §2.4 defines `restored_from` as the last entry that survived the
    /// restore, and says it differs from the marker's `prev` when ordinary
    /// writes land before the operator records: a space with no record
    /// above the lost suffix keeps serving, because the boot assertion
    /// fires only when something proves the chain was longer. The chain
    /// cannot tell those writes from any other, so the operator says.
    /// `None` reads the head, which is the common case and the one where
    /// the two coincide.
    pub restored_from: Option<u64>,
}

/// What recording one did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub idx: usize,
    pub hash: ChainHash,
    pub restored_from: (u64, ChainHash),
    /// `idx - (restored_from.idx + 1)`: how many ordinary writes landed
    /// between the restore and the record. Non-zero is legal and printed,
    /// because then `restored_from` says where history broke and `prev`
    /// says where the marker was written, and both are true.
    pub gap: usize,
    /// What the security-event stream did with the joined `custody-action`.
    pub audit: String,
    /// Whether the control database took the `restore` witness row. The
    /// marker stands either way; an operator's re-run completes it.
    pub witnessed: bool,
    /// Which of the three defaults `pre_restore_head` came from, for the
    /// output line. `None` when the operator gave one.
    pub defaulted: Option<PreHeadSource>,
    /// Whether an attestation sink's cursor was moved back to the position
    /// history resumed at. `false` when there is no sink, which is most
    /// deployments.
    pub cursor_reset: bool,
    /// Whether the log's database was marked to be looked at again for an
    /// earlier signing key (`key_looks::look_again`): `false` when no look at
    /// it was kept, `None` when the control database did not answer.
    pub looked_again: Option<bool>,
}

async fn look_again(witness: &crate::witness::Witness, space: &SpaceId) -> Option<bool> {
    let space = ordo_crypto::SpaceId(space.0.clone());
    crate::key_looks::look_again(witness.pool(), &space)
        .await
        .ok()
}

/// Where a defaulted `pre_restore_head` came from. Printed, because "the
/// control database still holds the head this restore discarded" and "the
/// space's own table still holds a checkpoint, whatever its agreement" are
/// different strengths of evidence and the operator should see which.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreHeadSource {
    /// The newest witnessed checkpoint. After a whole-database PITR this is
    /// exactly the head the restore discarded.
    Witness,
    /// The newest stored checkpoint, whatever its agreement.
    Stored,
    /// Nothing to default from: the marker is written unattested.
    Nothing,
}

impl std::fmt::Display for PreHeadSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            PreHeadSource::Witness => "the newest witnessed checkpoint",
            PreHeadSource::Stored => "the newest stored checkpoint",
            PreHeadSource::Nothing => "nothing — unattested",
        })
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum RestoreError {
    /// An empty chain has no `restored_from` to name, so there is nothing
    /// a marker could truthfully say.
    NoHistory(SpaceId),
    /// The newest marker already resumes from this point. Almost always a
    /// re-run; a real second restore to the same point is what `--again`
    /// says.
    AlreadyRecorded {
        idx: usize,
    },
    /// `--restored-from` named a position the chain does not hold, so
    /// there is no hash to record and the marker would be a claim about
    /// nothing.
    NoSuchEntry {
        idx: u64,
    },
    /// The append gate refused the marker group.
    Refused(String),
    Store(PoolError),
}

impl std::fmt::Display for RestoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RestoreError::NoHistory(s) => write!(
                f,
                "space `{s}` has no history, so there is no restored-from point to record"
            ),
            RestoreError::AlreadyRecorded { idx } => write!(
                f,
                "the restore marker at index {idx} already resumes from this point — pass \
                 `--again` if this really is a second restore to the same point"
            ),
            RestoreError::NoSuchEntry { idx } => write!(
                f,
                "the chain holds no entry at index {idx}, so there is nothing for \
                 `--restored-from` to name"
            ),
            RestoreError::Refused(e) => write!(f, "the marker was refused: {e}"),
            RestoreError::Store(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for RestoreError {}

/// Append a restore marker at the head, join it to the security stream, and
/// record it in the control database.
///
/// The three writes are deliberately not one act, because they cannot be:
/// the marker and the custody event share the space's transaction, and the
/// witness is in another database. The order is marker, then witness, and
/// what each failure leaves is stated rather than discovered.
///
/// - *The marker is refused or the commit fails.* Nothing happened. The
///   space is still refused at the door and the operator runs this again.
/// - *The witness write fails.* The marker stands, `witnessed` is false, and
///   the space stays refused, because the boot check reads the witness. A
///   re-run on the same point completes the missing row **without**
///   `--again`: `AlreadyRecorded` is answered only when the restore row
///   exists too, so a re-run is a repair rather than a second marker.
///
/// The operator attributes rather than authenticates. There is no step-up
/// and there cannot be one: the boot assertion refuses to serve the space
/// until this marker exists, so the door is closed exactly when the marker
/// is needed. The join to the security stream is the correlation.
pub async fn record_restore(
    pool: &Pool,
    witness: &crate::witness::Witness,
    space: &SpaceId,
    rec: RestoreRecord,
) -> Result<Recorded, RestoreError> {
    let tx = pool
        .begin_for(OpClass::AddressedWrite)
        .await
        .map_err(RestoreError::Store)?;
    let db = Db::Tx(&tx);
    tx.rows(&format!(
        "SELECT pg_advisory_xact_lock({APPEND_LOCK_NS}, {})",
        space_lock_key(space)
    ))
    .await
    .map_err(RestoreError::Store)?;

    let Some((last, head)) = head_of(db, space).await.map_err(RestoreError::Store)? else {
        return Err(RestoreError::NoHistory(space.clone()));
    };
    let restored_from = match rec.restored_from {
        None => (last as u64, head),
        Some(idx) => {
            let Some(hash) = entry_hash(db, space, idx as usize)
                .await
                .map_err(RestoreError::Store)?
            else {
                return Err(RestoreError::NoSuchEntry { idx });
            };
            (idx, hash)
        }
    };

    // A marker already resuming from this point is a re-run unless the
    // operator says otherwise. The witness row is completed either way, so
    // this refusal fires only when there is nothing left to repair.
    if !rec.again {
        if let Some((idx, m)) = latest_restore_marker(db, space)
            .await
            .map_err(RestoreError::Store)?
        {
            // Two readings of "this is a re-run", and either is enough.
            // The first is the plan's: the newest marker already resumes
            // from this point. The second is the one that catches the
            // ordinary accidental re-run, where the operator gave no
            // `--restored-from` and the first marker has itself moved the
            // head, so the point read from the chain is the marker: the
            // newest marker **is** the head, and nothing has happened
            // since it was written.
            if m.restored_from == restored_from || idx == last {
                let complete = witness
                    .rows(space)
                    .await
                    .map_err(RestoreError::Store)?
                    .iter()
                    .any(|w| {
                        w.kind == crate::witness::WitnessKind::Restore && w.upto == idx as u64 + 1
                    });
                if complete {
                    return Err(RestoreError::AlreadyRecorded { idx });
                }
                // The marker is there and the witness row is not: complete
                // it and report, rather than writing a second marker.
                let hash = entry_hash(db, space, idx)
                    .await
                    .map_err(RestoreError::Store)?
                    .unwrap_or(m.restored_from.1);
                drop(tx);
                let witnessed = witness
                    .record_restore(space, idx as u64, hash, &rec.operator, now_secs())
                    .await
                    .is_ok();
                let looked_again = look_again(witness, space).await;
                return Ok(Recorded {
                    idx,
                    hash,
                    restored_from: m.restored_from,
                    gap: idx.saturating_sub(m.restored_from.0 as usize + 1),
                    audit: "not recorded (the marker was already in the chain)".into(),
                    witnessed,
                    defaulted: None,
                    cursor_reset: false,
                    looked_again,
                });
            }
        }
    }

    // **The default, in the order `restore-witness` gives it.** The witness
    // is preferred because after a whole-database PITR it is the one record
    // that still holds the head the restore discarded; the space's own
    // table is the fallback, whatever its agreement, because an orphan
    // there is still evidence of a length somebody signed.
    let (pre_restore_head, defaulted) = match rec.pre_restore_head {
        Some(h) => (Some(h), None),
        None => match witness
            .latest_checkpoint(space)
            .await
            .map_err(RestoreError::Store)?
        {
            Some(w) => (
                Some((w.upto.saturating_sub(1), w.head)),
                Some(PreHeadSource::Witness),
            ),
            None => match stored_checkpoints(db, space)
                .await
                .map_err(RestoreError::Store)?
                .first()
            {
                Some(cp) => (
                    Some((cp.upto.saturating_sub(1), cp.head)),
                    Some(PreHeadSource::Stored),
                ),
                None => (None, Some(PreHeadSource::Nothing)),
            },
        },
    };

    let correlation = ordo_secevent::correlation::mint();
    let group = CommandGroup {
        correlation: correlation.clone(),
        actor: Actor::System("restore".into()),
        commands: vec![],
        owner_administration: false,
        backfill: None,
        restored_unverified: false,
        restore: Some(RestoreMarker {
            space: space.clone(),
            restored_from,
            pre_restore_head,
            source: rec.source,
            operator: rec.operator.clone(),
        }),
    };
    let chained = tx
        .append_group(&group)
        .await
        .map_err(|e| RestoreError::Refused(format!("{e:?}")))?;
    let idx = last + 1;

    // The custody action, in the same transaction and under the group's own
    // correlation, so the two records join on one id.
    let audit = record_space_restored(&tx, space, &rec.operator, &correlation).await;
    tx.commit().await.map_err(RestoreError::Store)?;

    // The witness last, because the marker is the thing that has to exist
    // and a control database that is down must not stop it being written.
    let witnessed = witness
        .record_restore(space, idx as u64, chained.hash, &rec.operator, now_secs())
        .await
        .is_ok();

    // **The sink cursor** (R2e). `enqueue_due` decides what to send from
    // `(upto, head)` rather than from the cursor, so no delivery depends on
    // this number any more. It is the ops surface's reading of how far the
    // fan-out has reached, and after a restore the honest reading is the
    // position history resumed at: left where it was, an operator would read
    // a number describing history this chain no longer has.
    // The sinks are in the control database, whichever one the chain is in.
    let cursor_reset = crate::webhook::reset_cursor(witness.pool(), space, restored_from.0 + 1)
        .await
        .unwrap_or(false);
    let looked_again = look_again(witness, space).await;

    Ok(Recorded {
        idx,
        hash: chained.hash,
        restored_from,
        gap: idx.saturating_sub(restored_from.0 as usize + 1),
        audit,
        witnessed,
        defaulted,
        cursor_reset,
        looked_again,
    })
}

/// The stored hash of one entry, or `None` when nothing is there.
async fn entry_hash(
    db: Db<'_>,
    space: &SpaceId,
    idx: usize,
) -> Result<Option<ChainHash>, PoolError> {
    Ok(db
        .rows(&format!(
            "SELECT \"hash\" FROM \"$commandlog\" WHERE \"space\" = {} AND \"idx\" = {idx}",
            sql_lit(&space.0)
        ))
        .await?
        .first()
        .and_then(|row| chain_hash_of(row.first().and_then(|c| c.as_ref()))))
}

/// The op a restore's custody record carries. Dotted, because the recorder
/// records any op with a space in it as `<unprintable>` (reported fix 25o).
pub const OP_RESTORE_RECORD: &str = "ordo.restore.record";

/// The `custody-action` half of the record, best effort and **said so**.
///
/// A restore that refused because an audit append failed would leave an
/// operator with a chain the platform will not serve and no lawful way to
/// unblock it. The stream is the record of the decision; the marker is the
/// mechanism, and the marker is in the chain by the time this runs.
async fn record_space_restored(
    tx: &TxConn,
    space: &SpaceId,
    operator: &str,
    correlation: &CorrelationId,
) -> String {
    let at = now_secs();
    let recorder = ordo_secevent::Recorder::default();
    recorder.observe(
        ordo_secevent::Observation {
            space: Some(space.clone()),
            subject: ordo_secevent::Subject::member(operator),
            op: OP_RESTORE_RECORD.into(),
            kind: ordo_secevent::EventKind::CustodyAction {
                action: "space_restored".into(),
            },
            at,
            correlation: ordo_secevent::correlation::adopt(&correlation.0),
        },
        ordo_secevent::Relationship::Member,
    );
    let entries = recorder.drain_all(at);
    if let Err(err) = tx.append_security_entries(&entries).await {
        return format!("NOT RECORDED ({err}) — the marker is in the chain");
    }
    let n = entries.len();
    format!("recorded ({n} entry)")
}

fn now_secs() -> Timestamp {
    Timestamp(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    )
}

// ── revert ───────────────────────────────────────────────────────────────

/// What a revert calls itself where an op name is asked for.
///
/// There is no declared op behind a revert, because no author writes
/// "restore this row to this image", so the security stream is given the
/// name the operator typed rather than a registry entry. It is spelled once
/// here and used by both readers of it: the event this module raises when
/// an object could not be found, and the guard refusals, which name the
/// act a principal was not allowed to perform.
pub const REVERT_OP: &str = "revert";

/// Why a revert did not happen.
#[derive(Debug)]
#[non_exhaustive]
pub enum RevertFailure {
    /// The group could not be found, or its inverse could not be computed.
    Plan(RevertError),
    /// The group has already been reverted — its inverse is in the chain.
    /// The chain itself is what says so: `(space, correlation)` is unique
    /// and the inverse carries a derived correlation, so there is no second
    /// bookkeeping to fall out of step with the log.
    AlreadyReverted(CorrelationId),
    /// The platform refused, in its own vocabulary: `access_guard`,
    /// `cas_miss`, `not_found`, `has_referrers`, `expected_absent`,
    /// `blob_integrity`, one of the two whole-class refusals
    /// (`unrevertable_sealed`, `unrevertable_tree`), or a migration's
    /// backfill record (`unrevertable_backfill`), refused before the group
    /// is read further.
    Refused(String),
    Store(PoolError),
}

impl std::fmt::Display for RevertFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RevertFailure::Plan(e) => write!(f, "{e}"),
            RevertFailure::AlreadyReverted(c) => write!(
                f,
                "already_reverted: `{}` is in this space's chain, so the group it undoes has \
                 been reverted already",
                c.0
            ),
            RevertFailure::Refused(m) => f.write_str(m),
            RevertFailure::Store(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for RevertFailure {}

/// What a revert did: the new group, and where it landed in the chain.
#[derive(Debug, Clone)]
pub struct Reverted {
    pub original: CorrelationId,
    /// The group as **recorded** — its images are what the rows actually
    /// were and became, re-read from the database, not the plan's target
    /// values. A revert bumps `rev` forward like any write, so a recorded
    /// after-image copied from the plan would be wrong about the one field
    /// that says how many times the row has changed.
    pub group: CommandGroup,
    pub index: usize,
    pub hash: ChainHash,
    /// Objects this revert restored a handle to **without comparing
    /// anything**. Empty when every restored blob column verified, and
    /// empty by construction when no pipeline was handed in, because a
    /// caller that cannot verify has nothing to report about not having.
    ///
    /// Two reasons a comparison does not happen, and they are told apart
    /// rather than merged (see [`Unverified`]). The absent one is also a
    /// security event; the no-digest one is also
    /// `CommandGroup::restored_unverified` on [`Reverted::group`], the
    /// durable half, decided by `plan-opslog.md` D7. This field is the
    /// transient half: it exists for the caller that just made this call,
    /// which is why it carries the detail the trailer deliberately does
    /// not (which field, which handle, which reason) rather than only
    /// the one bit that rides the chain.
    pub unverified: Vec<UnverifiedObject>,
}

/// One restored blob column whose object was not compared against the
/// chain's recorded digest, and why.
#[derive(Debug, Clone)]
pub struct UnverifiedObject {
    /// The revert's own correlation, so one of these read on its own says
    /// which act it belongs to.
    pub correlation: CorrelationId,
    pub entity: String,
    pub row_id: String,
    pub field: String,
    /// The handle the restored image names, hex as the column carries it.
    pub handle: String,
    pub reason: Unverified,
}

/// Why nothing was compared. **Absence is not a failed comparison**, which
/// is the whole of `docs/plan-blob-chain.md` §4.3: there was nothing to
/// compare, so nothing was disproved, and neither of these refuses the
/// revert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unverified {
    /// The image carries no `"{field}$digest"` key: it was written before
    /// C5 put one there. No security event: see
    /// `CommandGroup::restored_unverified` (`plan-opslog.md` D7) for where
    /// this is durably recorded instead.
    NoRecordedDigest,
    /// There is no object, no `$blobref` row, or the store did not answer.
    /// Restored anyway, because the undo horizon must never depend on
    /// object-store availability, and reported to the security stream as
    /// `blob_object_absent`. Carries the store's or the platform's own
    /// words, for an operator who has to go and look.
    ObjectAbsent { detail: String },
}

impl std::fmt::Display for Unverified {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unverified::NoRecordedDigest => {
                f.write_str("the image carries no recorded digest (written before C5)")
            }
            Unverified::ObjectAbsent { detail } => write!(f, "nothing was compared: {detail}"),
        }
    }
}

/// The inverse of a logged group, computed and checked but **not applied**
/// — `ordo revert --dry-run`. Under [`RevertPolicy::DEFAULT`].
pub async fn plan_revert(
    pool: &Pool,
    schema: &Schema,
    keys: Option<&dyn KeyProvider>,
    space: &SpaceId,
    correlation: &CorrelationId,
    principal: &str,
    now: Timestamp,
) -> Result<CommandGroup, RevertFailure> {
    plan_revert_with(
        pool,
        schema,
        keys,
        space,
        correlation,
        principal,
        now,
        &RevertPolicy::DEFAULT,
    )
    .await
}

/// [`plan_revert`] under the app developer's [`RevertPolicy`]. The amounts
/// it shows are converted past any money rescale since the group (25ad),
/// so a dry run refuses where the revert would.
#[allow(clippy::too_many_arguments)]
pub async fn plan_revert_with(
    pool: &Pool,
    schema: &Schema,
    keys: Option<&dyn KeyProvider>,
    space: &SpaceId,
    correlation: &CorrelationId,
    principal: &str,
    now: Timestamp,
    policy: &RevertPolicy,
) -> Result<CommandGroup, RevertFailure> {
    let by = Actor::User(principal.to_string());
    let (inverse, idx) = plan_inner(pool, schema, keys, space, correlation, &by, now).await?;
    let rescaled = rescaled_since(Db::Pool(pool), space, idx).await?;
    rescaled.convert(inverse, policy)
}

/// The inverse as the history holds it, unconverted, and the index of the
/// group it undoes.
async fn plan_inner(
    pool: &Pool,
    schema: &Schema,
    keys: Option<&dyn KeyProvider>,
    space: &SpaceId,
    correlation: &CorrelationId,
    actor: &Actor,
    now: Timestamp,
) -> Result<(CommandGroup, i64), RevertFailure> {
    let db = Db::Pool(pool);
    let group = find_group(db, space, correlation).await?;
    refuse_backfill(&group)?;
    let idx = group_index(db, space, correlation).await?;
    let inverse = invert_group(&group, actor, now).map_err(RevertFailure::Plan)?;
    refuse_unreproducible(schema, &inverse, keys.is_some())?;
    // Resolution is part of planning, not of applying: a payload this
    // deployment cannot produce refuses the revert before a single row is
    // locked. `--dry-run` therefore answers the question an operator is
    // actually asking — "will this work" — rather than "would it have
    // worked if the values were there".
    if let Some(keys) = keys {
        let custody = Custody::release(keys, Purpose::Write, space, &inverse.correlation)?;
        for cmd in &inverse.commands {
            for image in [cmd.before.as_ref(), cmd.after.as_ref()]
                .into_iter()
                .flatten()
            {
                resolve_sealed(Reader::Pool(pool), &custody, cmd, image).await?;
            }
        }
    }
    if find(db, space, &inverse.correlation).await?.is_some() {
        return Err(RevertFailure::AlreadyReverted(inverse.correlation.clone()));
    }
    Ok((inverse, idx))
}

/// Every `SealedRef` in one image, opened to its plaintext.
///
/// The two failure modes are the two the design names, and they are told
/// apart rather than merged: a payload that is not there (its group was
/// pruned) and a payload that will not open (its epoch key was destroyed).
/// Both refuse; neither is ever substituted with an empty value.
async fn resolve_sealed(
    db: Reader<'_>,
    custody: &Custody<'_>,
    cmd: &Command,
    image: &Image,
) -> Result<Plaintexts, RevertFailure> {
    let mut out = Plaintexts::new();
    for (field, value) in image {
        let Value::SealedRef(handle) = value else {
            continue;
        };
        let resolved = sealed::resolve(db, custody.keys, &custody.lease, &custody.space, handle)
            .await
            .map_err(RevertFailure::Store)?;
        match resolved {
            Resolved::Payload(plain) => {
                out.insert(field.clone(), plain);
            }
            other => {
                return Err(RevertFailure::Plan(RevertError::UnresolvableImage {
                    command: cmd.id.clone(),
                    field: field.clone(),
                    reason: other.refusal().expect("a non-payload answer has a reason"),
                }))
            }
        }
    }
    Ok(out)
}

/// Every `"{field}$digest"` key in one image, opened to its plaintext —
/// [`resolve_sealed`]'s narrower sibling, for [`verify_objects`].
///
/// `resolve_sealed` opens **every** `SealedRef` an image carries and
/// refuses the whole image if any one of them will not open, because a
/// revert needs the whole row's plaintext to write it back — a sealed
/// column it cannot restore is a row it cannot restore. `ordo verify
/// --objects` writes nothing back. It wants one column's digest, and an
/// image can carry a sealed column that has nothing to do with any blob
/// field (an ordinary `sealed` scalar, or a different row's history
/// walked in the same pass). Opening those too, and refusing the whole
/// walk when one of them will not — a re-seal in progress, or a member
/// whose epoch was destroyed on a row with no blob column at all — would
/// stop an object audit over a payload no blob verification was ever
/// going to touch.
///
/// A digest that will not open is not a refusal here either: the key is
/// simply left out of the returned map. [`verify_restored_objects`]
/// checks the **image** for `"{field}$digest"`, not this map, to tell "no
/// digest was ever recorded" (§4.2) from "one was recorded and it would
/// not open" — the second lands in [`Unverified::ObjectAbsent`], because
/// nothing was compared either way.
async fn resolve_digest_fields(
    db: Reader<'_>,
    custody: &Custody<'_>,
    image: &Image,
) -> Result<Plaintexts, RevertFailure> {
    let mut out = Plaintexts::new();
    for (field, value) in image {
        if !field.ends_with("$digest") {
            continue;
        }
        let Value::SealedRef(handle) = value else {
            continue;
        };
        let resolved = sealed::resolve(db, custody.keys, &custody.lease, &custody.space, handle)
            .await
            .map_err(RevertFailure::Store)?;
        if let Resolved::Payload(plain) = resolved {
            out.insert(field.clone(), plain);
        }
    }
    Ok(out)
}

/// Apply the inverse of a logged group as a **new attributed group**, in
/// one transaction, with the chain append inside it.
///
/// # Who may revert
///
/// Whoever the space's own write guards would let write those rows, and
/// nobody else. A revert of somebody else's write is a write on their rows,
/// and there is no separate "undo" permission in the language to appeal to
/// — so `principal` is put in the guard slot and every row the revert
/// touches is checked against the write guard twice, before and after. A
/// principal who could not have made the change cannot unmake it, and the
/// refusal they get is the refusal an ordinary write would have given them.
///
/// # What this does not check, stated rather than implied
///
/// **`principal` is asserted, not authenticated.** A caller with a pool and
/// no door in front of it says who it acts for, and nothing here proves it.
/// `ordo revert` reaches [`revert_served`] through the door, which verifies
/// the token and asks for the deployment owner first.
///
/// # Re-running is safe
///
/// There is no retry loop: a `40001` surfaces as a storage error and the
/// caller runs it again. That is sound rather than lazy — if the
/// first attempt rolled back, nothing landed and the second attempt does
/// the work; if it committed, the second attempt is refused as
/// [`RevertFailure::AlreadyReverted`] by the chain's own uniqueness. The
/// two outcomes are distinguishable and neither is a double undo.
#[allow(clippy::too_many_arguments)]
pub async fn revert(
    pool: &Pool,
    schema: &Schema,
    keys: Option<&dyn KeyProvider>,
    blobs: Option<&BlobPipeline>,
    events: Option<&ordo_secevent::Recorder>,
    space: &SpaceId,
    correlation: &CorrelationId,
    principal: &str,
    now: Timestamp,
) -> Result<Reverted, RevertFailure> {
    revert_with(
        pool,
        schema,
        keys,
        blobs,
        events,
        space,
        correlation,
        principal,
        now,
        &RevertPolicy::DEFAULT,
    )
    .await
}

/// Who runs a revert, and the member they run it for.
///
/// The write guards are asked about `for_member`, who must be a current
/// member of the space, or about `by` when nobody is named. The deployment
/// owner is seldom a member of the space they revert in.
#[derive(Debug, Clone, Copy)]
pub struct Reverter<'a> {
    pub by: &'a str,
    pub for_member: Option<&'a str>,
}

impl Reverter<'_> {
    /// Who the history names: both, when there are two.
    fn actor(&self) -> Actor {
        match self.for_member {
            Some(user) => Actor::AgentOnBehalfOf {
                agent: self.by.to_string(),
                user: user.to_string(),
            },
            None => Actor::User(self.by.to_string()),
        }
    }

    fn guards_as(&self) -> &str {
        self.for_member.unwrap_or(self.by)
    }
}

/// The security entries of an act, made from what it did, and appended in
/// the transaction that did it.
pub type RecordOf<'a, T> = &'a (dyn Fn(&T) -> Vec<ordo_secevent::StreamEntry> + Send + Sync);

/// What the revert of `correlation` would write now: the revert itself, on
/// the rows as they are, rolled back. So it is refused where
/// [`revert_served`] would be.
pub async fn plan_revert_served(
    exec: &crate::Executor,
    blobs: Option<&BlobPipeline>,
    correlation: &CorrelationId,
    who: Reverter<'_>,
    now: Timestamp,
) -> Result<CommandGroup, RevertFailure> {
    let (tx, group, _) = begin_revert(
        &exec.pool,
        &exec.schema,
        Some(&*exec.keys),
        blobs,
        &exec.chain_space(),
        correlation,
        who,
        now,
        &RevertPolicy::DEFAULT,
        Some(exec),
    )
    .await?;
    tx.rollback().await.map_err(RevertFailure::Store)?;
    Ok(group)
}

/// [`revert`] on a running deployment, beside its other writes: the schema,
/// the keys and the database are the ones it serves the space with.
///
/// It takes the fences an ordinary write takes ([`fence`]), and refuses a
/// group that wrote Ordo's own entities ([`refuse_platform`]). `record` is
/// given the chain index, and its entries commit with the revert.
#[allow(clippy::too_many_arguments)]
pub async fn revert_served(
    exec: &crate::Executor,
    blobs: Option<&BlobPipeline>,
    events: Option<&ordo_secevent::Recorder>,
    correlation: &CorrelationId,
    who: Reverter<'_>,
    now: Timestamp,
    record: RecordOf<'_, usize>,
) -> Result<Reverted, RevertFailure> {
    revert_in(
        &exec.pool,
        &exec.schema,
        Some(&*exec.keys),
        blobs,
        events,
        &exec.chain_space(),
        correlation,
        who,
        now,
        &RevertPolicy::DEFAULT,
        Some(exec),
        Some(record),
    )
    .await
}

/// The fences of a revert on a running deployment, as its transaction's
/// first statements: the share lock on `$renames`, then the pin fence.
///
/// An ordinary write also keeps the other version's columns current while
/// the space's data is being changed. A revert does not, so it is refused
/// until that change is finished (`unrevertable_mid_change`). What a
/// finished change leaves is a blind index kept for a rollback; those are
/// returned, for [`keep_indexes`].
async fn fence(
    tx: &TxConn,
    exec: &crate::Executor,
) -> Result<Vec<crate::overlay::Seal>, RevertFailure> {
    use crate::overlay::{self, SealKind};
    use crate::PoolOverlay;
    let store = RevertFailure::Store;
    // First: its lock is taken before the transaction's snapshot.
    let renames = overlay::renames_in(tx).await.map_err(store)?;
    let (kept, sealing): (Vec<_>, Vec<_>) = overlay::seals_in(tx)
        .await
        .map_err(store)?
        .into_iter()
        .partition(|s| s.kind == SealKind::Kept);
    let changing = !renames.is_empty()
        || !sealing.is_empty()
        || !overlay::fills_in(tx).await.map_err(store)?.is_empty()
        || !overlay::held_in(tx).await.map_err(store)?.is_empty()
        || exec.pool.overlay().is_some();
    if changing {
        return Err(RevertFailure::Refused(
            "unrevertable_mid_change: this space's data is being changed for another version \
             of the app, and a revert would write one version's columns and leave the other's \
             behind. Finish that change (`ordo evolve`), then run the revert again"
                .into(),
        ));
    }
    exec.check_pin_fence(tx).await.map_err(store)?;
    Ok(kept)
}

/// The blind indexes a finished reindex keeps for a rollback, on the rows
/// the revert wrote: what an ordinary write does for them.
async fn keep_indexes(
    tx: &TxConn,
    exec: &crate::Executor,
    kept: &[crate::overlay::Seal],
    group: &CommandGroup,
) -> Result<(), RevertFailure> {
    use crate::overlay::{self, RowCapture, SealOverlayError};
    let seals = overlay::seals_for(&exec.schema, kept);
    if seals.is_empty() {
        return Ok(());
    }
    let written: Vec<(String, String)> = group
        .commands
        .iter()
        .filter(|c| c.kind != CommandKind::Delete)
        .map(|c| (c.entity.clone(), c.row_id.clone()))
        .collect();
    overlay::apply_seals(
        tx,
        &exec.schema,
        &*exec.keys,
        &exec.space.0,
        &seals,
        &written,
        &mut RowCapture::default(),
    )
    .await
    .map_err(|e| match e {
        SealOverlayError::Pool(e) => RevertFailure::Store(e),
        SealOverlayError::Keys(e) => RevertFailure::Refused(format!("key_release_refused: {e}")),
    })
}

/// **A group that wrote Ordo's own entities is not reverted here**: a seat,
/// a role, a group of members. Undoing one has its own ops, with their own
/// checks (the last owner, the door told at once), and a revert runs none.
fn refuse_platform(schema: &Schema, group: &CommandGroup) -> Result<(), RevertFailure> {
    let platform = |name: &str| schema.entity(name).is_some_and(|e| e.platform);
    match group.commands.iter().find(|c| platform(&c.entity)) {
        None => Ok(()),
        Some(c) => Err(RevertFailure::Refused(format!(
            "unrevertable_platform: this group changed `{}`, which Ordo keeps: who is a \
             member, their role and their groups. Undo it with the op for it \
             (std.space.admit, std.space.setRole, std.space.remove, std.space.addToGroup and \
             the like), which checks what a revert does not",
            c.entity
        ))),
    }
}

/// `member` is a person and a current member of `space`, read in the
/// revert's transaction.
async fn require_member(tx: &TxConn, space: &SpaceId, member: &str) -> Result<(), RevertFailure> {
    let rows = tx
        .rows(&format!(
            "SELECT \"status\" FROM \"members\" WHERE \"$space\" = {} AND \"id\" = {} \
             AND \"kind\" = 'principal'",
            sql_lit(&space.0),
            sql_lit(member)
        ))
        .await
        .map_err(RevertFailure::Store)?;
    let status = rows
        .first()
        .and_then(|r| r.first())
        .and_then(|c| c.as_deref());
    match status {
        Some("active") => Ok(()),
        Some(status) => Err(RevertFailure::Refused(format!(
            "not_a_member: `{member}` is {status} in `{}`, so nothing is undone for them. Name \
             an active member",
            space.0
        ))),
        None => Err(RevertFailure::Refused(format!(
            "not_a_member: `{member}` is no member of `{}`. Name one by member id, as \
             std.space.members lists them",
            space.0
        ))),
    }
}

/// [`revert`] under the app developer's [`RevertPolicy`], which decides
/// whether a money amount converted past a rescale may be rounded (25ad).
#[allow(clippy::too_many_arguments)]
pub async fn revert_with(
    pool: &Pool,
    schema: &Schema,
    keys: Option<&dyn KeyProvider>,
    blobs: Option<&BlobPipeline>,
    events: Option<&ordo_secevent::Recorder>,
    space: &SpaceId,
    correlation: &CorrelationId,
    principal: &str,
    now: Timestamp,
    policy: &RevertPolicy,
) -> Result<Reverted, RevertFailure> {
    let who = Reverter {
        by: principal,
        for_member: None,
    };
    revert_in(
        pool,
        schema,
        keys,
        blobs,
        events,
        space,
        correlation,
        who,
        now,
        policy,
        None,
        None,
    )
    .await
}

/// The one body of [`revert_with`] and [`revert_served`]. `served` is the
/// executor of a running deployment, `record` the entries that commit with
/// the revert.
#[allow(clippy::too_many_arguments)]
async fn revert_in(
    pool: &Pool,
    schema: &Schema,
    keys: Option<&dyn KeyProvider>,
    blobs: Option<&BlobPipeline>,
    events: Option<&ordo_secevent::Recorder>,
    space: &SpaceId,
    correlation: &CorrelationId,
    who: Reverter<'_>,
    now: Timestamp,
    policy: &RevertPolicy,
    served: Option<&crate::Executor>,
    record: Option<RecordOf<'_, usize>>,
) -> Result<Reverted, RevertFailure> {
    let (tx, recorded, unverified) = begin_revert(
        pool,
        schema,
        keys,
        blobs,
        space,
        correlation,
        who,
        now,
        policy,
        served,
    )
    .await?;
    let (index, hash) = match log_revert(&tx, space, &recorded, record).await {
        Ok(logged) => logged,
        Err(e) => {
            let _ = tx.rollback().await;
            return Err(e);
        }
    };
    tx.commit().await.map_err(RevertFailure::Store)?;
    // After the commit, not before it. The event says an object
    // that history names could not be found while a revert
    // restored a handle to it, and a revert that rolled back
    // restored nothing. An alert naming an act that did not
    // happen is worse than none, because it is the kind an
    // operator learns to dismiss.
    record_absent_objects(events, space, who.by, &recorded, &unverified, now);
    Ok(Reverted {
        original: correlation.clone(),
        group: recorded,
        index,
        hash,
        unverified,
    })
}

/// The inverse of a group, written in a transaction left open: every check
/// of a revert passed, and nothing is logged or committed yet.
#[allow(clippy::too_many_arguments)]
async fn begin_revert(
    pool: &Pool,
    schema: &Schema,
    keys: Option<&dyn KeyProvider>,
    blobs: Option<&BlobPipeline>,
    space: &SpaceId,
    correlation: &CorrelationId,
    who: Reverter<'_>,
    now: Timestamp,
    policy: &RevertPolicy,
    served: Option<&crate::Executor>,
) -> Result<(TxConn, CommandGroup, Vec<UnverifiedObject>), RevertFailure> {
    // The plan is computed outside the transaction on purpose: the log is
    // append-only, so a committed group's bytes never change, and reading
    // it takes no lock worth holding. Everything that can race — the rows
    // themselves, the guards, the free ids, the append — is inside. The
    // places history is read again there, in `apply`, so the conversion and
    // the revision check see the `$places` the write does.
    let (plan, idx) = plan_inner(pool, schema, keys, space, correlation, &who.actor(), now).await?;
    if served.is_some() {
        refuse_platform(schema, &plan)?;
    }
    let custody = match keys {
        Some(keys) => Some(Custody::release(
            keys,
            Purpose::Write,
            space,
            &plan.correlation,
        )?),
        None => None,
    };

    let tx = pool
        .begin_for(OpClass::MultiStatementGroup)
        .await
        .map_err(RevertFailure::Store)?;
    let written = async {
        let kept = match served {
            Some(exec) => fence(&tx, exec).await?,
            None => Vec::new(),
        };
        if let Some(member) = who.for_member {
            require_member(&tx, space, member).await?;
        }
        let done = apply(
            &tx,
            schema,
            custody.as_ref(),
            blobs,
            space,
            &plan,
            who.guards_as(),
            now,
            (idx, policy),
        )
        .await?;
        if let Some(exec) = served {
            keep_indexes(&tx, exec, &kept, &done.0).await?;
        }
        Ok(done)
    }
    .await;
    match written {
        Ok((recorded, unverified)) => Ok((tx, recorded, unverified)),
        // Every refusal aborts the whole revert. A half-applied undo is
        // worse than none: it is a state no write ever produced.
        Err(e) => {
            let _ = tx.rollback().await;
            Err(e)
        }
    }
}

/// Log the revert `begin_revert` wrote, tell its readers, and append its
/// security entries, all in its transaction. Returns its place in the chain.
async fn log_revert(
    tx: &TxConn,
    space: &SpaceId,
    recorded: &CommandGroup,
    record: Option<RecordOf<'_, usize>>,
) -> Result<(usize, ChainHash), RevertFailure> {
    let entry = tx.append_group(recorded).await.map_err(|e| match e {
        ordo_commandlog::AppendError::DuplicateCorrelation(c) => RevertFailure::AlreadyReverted(c),
        // A lost race keeps its class, so a caller may retry.
        e => RevertFailure::Store(match crate::append_failed(e) {
            crate::ExecFail::Pool(p) => p,
            other => PoolError::db(other.to_string()),
        }),
    })?;
    // Invalidation rides the same transaction as the effect, which
    // is the whole of "fires only on commit": a rollback
    // discards it. The signal names the entity, never the rows.
    let mut touched: Vec<&str> = recorded
        .commands
        .iter()
        .map(|c| c.entity.as_str())
        .collect();
    touched.sort_unstable();
    touched.dedup();
    for entity in touched {
        tx.notify("ordo.invalidate", entity)
            .await
            .map_err(RevertFailure::Store)?;
    }
    let index = index_of(Db::Tx(tx), space, &recorded.correlation).await?;
    if let Some(record) = record {
        tx.append_security_entries(&record(&index))
            .await
            .map_err(|e| {
                RevertFailure::Store(PoolError::db(format!(
                    "the record could not be written, so nothing was undone: {e}"
                )))
            })?;
    }
    Ok((index, entry.hash))
}

/// The action string the security stream carries for an object a revert
/// restored a handle to and could not find.
///
/// Asserted by a test, because an operator's alerting keys off it and a
/// renamed action is a silently disabled alert. That is the argument
/// `bucket_ops.rs` already makes about its own three.
pub const BLOB_OBJECT_ABSENT: &str = "blob_object_absent";

/// The security half of §4.4: one `CustodyAction` per object that was not
/// there, and nothing for the skip.
///
/// **No new `EventKind` variant**, under the standing rule that a new
/// class is an oracle until argued. The action string carries the
/// distinction and the stream's vocabulary stays at fourteen labels. The
/// precedent for `CustodyAction` covering a platform act that writes no
/// entity row is `ordo_host::bucket_ops`, whose comment argues exactly
/// this reinterpretation: what is being recorded is a decision about a
/// space rather than a change to its rows, which is the other half of the
/// spine from the command log.
///
/// The skip case is deliberately absent from this function. An image that
/// carries no digest is a fact about the encoding's age, the security
/// stream is for what means something is wrong, and a stream that carried
/// both would train an operator to read neither.
fn record_absent_objects(
    events: Option<&ordo_secevent::Recorder>,
    space: &SpaceId,
    principal: &str,
    recorded: &CommandGroup,
    unverified: &[UnverifiedObject],
    now: Timestamp,
) {
    let Some(events) = events else {
        return;
    };
    for entry in unverified {
        if !matches!(entry.reason, Unverified::ObjectAbsent { .. }) {
            continue;
        }
        events.observe(
            ordo_secevent::Observation {
                space: Some(space.clone()),
                subject: ordo_secevent::Subject::member(principal),
                op: REVERT_OP.to_string(),
                kind: ordo_secevent::EventKind::CustodyAction {
                    action: BLOB_OBJECT_ABSENT.to_string(),
                },
                at: now,
                correlation: recorded.correlation.clone(),
            },
            ordo_secevent::Relationship::Member,
        );
    }
}

/// The chain position a just-appended correlation landed at.
async fn index_of(
    db: Db<'_>,
    space: &SpaceId,
    correlation: &CorrelationId,
) -> Result<usize, RevertFailure> {
    let rows = db
        .rows(&format!(
            "SELECT \"idx\" FROM \"$commandlog\" WHERE \"space\" = {} AND \"correlation\" = {}",
            sql_lit(&space.0),
            sql_lit(&correlation.0)
        ))
        .await
        .map_err(RevertFailure::Store)?;
    rows.first()
        .and_then(|r| r.first())
        .and_then(|c| c.as_deref())
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| {
            RevertFailure::Store(PoolError::Db("the appended group has no index".into()))
        })
}

/// The class refusals — see the module doc.
///
/// `have_keys` is what used to be assumed false for everybody. A sealed
/// field is no longer an unrevertable *class*: its image resolves through
/// the payload store, and whether a particular handle resolves is decided
/// per handle, in [`resolve_sealed`]. What remains a class refusal is a
/// caller with no key custody at all, because no payload it meets can be
/// opened — refused here, once, rather than one field at a time.
fn refuse_unreproducible(
    schema: &Schema,
    inverse: &CommandGroup,
    have_keys: bool,
) -> Result<(), RevertFailure> {
    for cmd in &inverse.commands {
        let Some(e) = schema.native(&cmd.entity) else {
            return Err(RevertFailure::Refused(format!(
                "unknown_entity: this history names `{}`, which the loaded schema does not \
                 declare — the schema and the log disagree, and the revert is refused rather \
                 than guessed",
                cmd.entity
            )));
        };
        if !have_keys && e.fields.iter().any(|f| f.sealed) {
            return Err(RevertFailure::Refused(format!(
                "unrevertable_sealed: `{}` has sealed fields, and no key custody is wired \
                 into this caller — the payload store holds what the images name, but \
                 nothing here can open it. Restoring the readable fields and leaving the \
                 sealed ones at their post-write content would put the row in a state it \
                 was never in",
                e.name
            )));
        }
        if e.is_tree {
            return Err(RevertFailure::Refused(format!(
                "unrevertable_tree: `{}` is a tree, and its materialised path is physical \
                 rather than a field, so no image records it",
                e.name
            )));
        }
    }
    Ok(())
}

/// **A backfill's audit group is not reverted** (`plan-schema-evolution.md`
/// §7.2, `plan-versions.md` increment 10b). Reverting one writes the
/// values from before a migration into a column whose meaning moved on,
/// for one slice of rows. A summarised group holds no images at all. So a
/// group with the backfill record (trailer `0x04`, actor
/// `system:backfill`) is refused by name, naming the migration's step and
/// field, and what undoes a migration instead.
fn refuse_backfill(group: &CommandGroup) -> Result<(), RevertFailure> {
    let Some(rec) = &group.backfill else {
        return Ok(());
    };
    Err(RevertFailure::Refused(format!(
        "unrevertable_backfill: this group is the {} record of a migration's backfill of \
         `{}.{}` (step `{}`, mapping `{}`, {} row{}), not a write a person made. A \
         migration is undone by a new one (`ordo evolve`), or in its soak by a revert of \
         the move (`ordo evolve --tenant <id> --revert`); a summarised backfill's old \
         values come back only from a backup",
        rec.kind.as_str(),
        rec.entity,
        rec.field,
        rec.step,
        rec.mapping,
        rec.rows,
        if rec.rows == 1 { "" } else { "s" },
    )))
}

/// Find the group this revert undoes, scoped to its space.
async fn find_group(
    db: Db<'_>,
    space: &SpaceId,
    correlation: &CorrelationId,
) -> Result<CommandGroup, RevertFailure> {
    if let Some(stored) = find(db, space, correlation).await? {
        // A group in a newer Ordo's form is found and refused: inverting
        // what is only half understood could write wrong rows.
        return stored
            .understood()
            .cloned()
            .map_err(|newer| RevertFailure::Plan(newer.into()));
    }
    // Logged, but not here: a loud, distinct answer. A cross-space revert
    // attempt is worth alerting on, and answering it identically to a typo
    // hides the one case that is.
    let elsewhere = db
        .rows(&format!(
            "SELECT 1 FROM \"$commandlog\" WHERE \"correlation\" = {} AND \"space\" <> {} LIMIT 1",
            sql_lit(&correlation.0),
            sql_lit(&space.0)
        ))
        .await
        .map_err(RevertFailure::Store)?;
    Err(RevertFailure::Plan(if elsewhere.is_empty() {
        RevertError::UnknownGroup(correlation.clone())
    } else {
        RevertError::CrossSpace {
            correlation: correlation.clone(),
            requested: space.clone(),
        }
    }))
}

async fn find(
    db: Db<'_>,
    space: &SpaceId,
    correlation: &CorrelationId,
) -> Result<Option<StoredGroup>, RevertFailure> {
    let rows = db
        .rows(&format!(
            "SELECT \"body\" FROM \"$commandlog\" \
             WHERE \"space\" = {} AND \"correlation\" = {}",
            sql_lit(&space.0),
            sql_lit(&correlation.0)
        ))
        .await
        .map_err(RevertFailure::Store)?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let bad = || RevertFailure::Store(PoolError::Db("stored group will not decode".into()));
    let body = bytea_of(row.first().and_then(|c| c.as_ref())).ok_or_else(bad)?;
    Ok(Some(read_group(&body).map_err(|_| bad())?))
}

/// Apply the planned inverse, returning the group as it should be
/// **recorded** — with the images the rows actually took.
#[allow(clippy::too_many_arguments)]
async fn apply(
    tx: &TxConn,
    schema: &Schema,
    custody: Option<&Custody<'_>>,
    blobs: Option<&BlobPipeline>,
    space: &SpaceId,
    plan: &CommandGroup,
    principal: &str,
    now: Timestamp,
    (group_idx, policy): (i64, &RevertPolicy),
) -> Result<(CommandGroup, Vec<UnverifiedObject>), RevertFailure> {
    let db = Db::Tx(tx);
    // **A revert past a money rescale converts the amount** (25ad, ruled
    // 2026-10-06). Read inside this transaction, so the factor and the
    // revision shift are the ones the rows were rewritten by.
    let rescaled = rescaled_since(db, space, group_idx).await?;
    let converted = rescaled.convert(plan.clone(), policy)?;
    let plan = &converted;
    let mut recorded = Vec::with_capacity(plan.commands.len());
    let mut unverified = Vec::new();
    let mut restored: Vec<(String, String)> = Vec::new();
    let mut judged = judge_deletes(db, schema, custody, space, plan, principal, &rescaled).await?;
    // A group may write one row more than once (2 elements of a list, a
    // create and a converge under its key). Undoing the later write moves
    // the row's `rev` on, so the earlier one finds it past the revision its
    // image records, by exactly this much. Anybody else's write since still
    // shows: the first undo of the row compares against the group's last
    // image, and the row is locked from there on.
    let mut moved: std::collections::HashMap<(String, String), i64> = Default::default();
    for (idx, cmd) in plan.commands.iter().enumerate() {
        let entity = &cmd.entity;
        let row_id = &cmd.row_id;
        // The plan's ids are `rev-<the id of the command being undone>`, so
        // the recorded history carries its own provenance: the entry that
        // undid something names what it undid.
        let id = |kind, before, after| Command {
            id: cmd.id.clone(),
            space: space.clone(),
            entity: entity.clone(),
            row_id: row_id.clone(),
            kind,
            before,
            after,
            at: now,
        };
        match cmd.kind {
            // Undo of a create: the row must still be there, still be the
            // revision the create left, still be writable by the reverter,
            // and still be unreferenced by any plain reference.
            //
            // Rows the created row has gained through `owned` references
            // since go with it (owner ruling `owned-delete`, 2026-09-29;
            // checklist 25h). The revert of a create is a delete, and a
            // delete takes what the row owns: the access rows derived for
            // an entity with an `acl`, the items of an order. Each goes as
            // its own `Delete` command with its before-image, owned rows
            // before their owner, exactly as the forward cascade records
            // itself, so this revert can itself be reverted.
            //
            // Locks, revision and writability were judged in
            // [`judge_deletes`], before this loop deleted anything. What is
            // left to ask here is what only the moment of deletion can
            // answer: that no plain reference still points in.
            CommandKind::Delete => {
                let (mut current, doomed) = judged.remove(&idx).expect("every delete is judged");
                if moved.contains_key(&(entity.clone(), row_id.clone())) {
                    // Judged as the group left it; a later write to it has
                    // been undone since, and the record says what was deleted.
                    current = require_row(
                        db,
                        schema,
                        custody,
                        space,
                        &plan.correlation,
                        entity,
                        row_id,
                    )
                    .await?;
                }
                refuse_plain_referrers(db, schema, space, &doomed).await?;
                let doomed = delete_order(db, schema, space, doomed).await?;
                let mut nth = 0;
                for (e, i) in &doomed {
                    let is_root = e == entity && i == row_id;
                    let image = if is_root {
                        current.clone()
                    } else {
                        require_row(db, schema, custody, space, &plan.correlation, e, i).await?
                    };
                    db.rows(&format!(
                        "DELETE FROM {} WHERE {} AND {} = {}",
                        q_ident(e),
                        space_pred(space),
                        q_ident("id"),
                        sql_lit(i)
                    ))
                    .await
                    .map_err(RevertFailure::Store)?;
                    if is_root {
                        recorded.push(id(CommandKind::Delete, Some(image), None));
                    } else {
                        // Not in the group being undone, so no `rev-` id of
                        // its own to carry: it names the undo that took it.
                        nth += 1;
                        recorded.push(Command {
                            id: CommandId(format!("{}-owned-{nth}", cmd.id.0)),
                            space: space.clone(),
                            entity: e.clone(),
                            row_id: i.clone(),
                            kind: CommandKind::Delete,
                            before: Some(image),
                            after: None,
                            at: now,
                        });
                    }
                }
            }
            // Undo of a converge: write the before-image back, bumping
            // `rev` forward. The revert is new history, so the row's
            // revision counter moves on like it does for any other write —
            // restoring the old number would make the log claim the row had
            // been written one time fewer than it has.
            CommandKind::Converge => {
                lock_row(db, space, entity, row_id).await?;
                let current = require_row(
                    db,
                    schema,
                    custody,
                    space,
                    &plan.correlation,
                    entity,
                    row_id,
                )
                .await?;
                let shift = moved
                    .get(&(entity.clone(), row_id.clone()))
                    .copied()
                    .unwrap_or_else(|| rescaled.shift(entity));
                same_revision(&current, cmd.before.as_ref(), entity, row_id, shift)?;
                require_writable(db, schema, space, entity, row_id, principal, REVERT_OP).await?;
                let target = cmd.after.as_ref().expect("a converge has an after-image");
                // The sealed half of the target, opened under the revert's
                // own key release. Refused here — before the UPDATE — if a
                // payload is unreachable, so a partly-restorable row is
                // never partly restored.
                let plain = match custody {
                    Some(c) => resolve_sealed(Reader::Tx(tx), c, cmd, target).await?,
                    None => Plaintexts::new(),
                };
                // Beside that resolution, and for the same reason it is
                // here rather than after the UPDATE: an object that does
                // not match what the chain recorded refuses before any
                // write.
                verify_restored_objects(
                    db,
                    schema,
                    blobs,
                    custody,
                    space,
                    &plan.correlation,
                    entity,
                    row_id,
                    target,
                    &plain,
                    &mut unverified,
                )
                .await?;
                let sets = assignments(schema, custody, entity, target, &plain)?;
                db.rows(&format!(
                    "UPDATE {} SET {}, {} = {} + 1 WHERE {} AND {} = {}",
                    q_ident(entity),
                    sets.join(", "),
                    q_ident("rev"),
                    q_ident("rev"),
                    space_pred(space),
                    q_ident("id"),
                    sql_lit(row_id)
                ))
                .await
                .map_err(RevertFailure::Store)?;
                let after = require_row(
                    db,
                    schema,
                    custody,
                    space,
                    &plan.correlation,
                    entity,
                    row_id,
                )
                .await?;
                // The post-image obligation: the row as it NOW is must
                // still be inside the reverter's write view.
                require_writable(
                    db,
                    schema,
                    space,
                    entity,
                    row_id,
                    principal,
                    "the reverted row",
                )
                .await?;
                if let Some(by) = moved_by(target, &after) {
                    moved.insert((entity.clone(), row_id.clone()), by);
                }
                recorded.push(id(CommandKind::Converge, Some(current), Some(after)));
            }
            // Undo of a delete: the id must still be free, and the row the
            // revert creates must land inside the reverter's write view —
            // exactly what a create has to prove.
            CommandKind::Create => {
                if row_exists(db, space, entity, row_id).await? {
                    return Err(RevertFailure::Refused(format!(
                        "expected_absent: `{row_id}` ({entity}) exists again, so the delete this \
                         revert would undo has already been undone or redone"
                    )));
                }
                let target = cmd.after.as_ref().expect("a create has an after-image");
                let plain = match custody {
                    Some(c) => resolve_sealed(Reader::Tx(tx), c, cmd, target).await?,
                    None => Plaintexts::new(),
                };
                verify_restored_objects(
                    db,
                    schema,
                    blobs,
                    custody,
                    space,
                    &plan.correlation,
                    entity,
                    row_id,
                    target,
                    &plain,
                    &mut unverified,
                )
                .await?;
                let (mut cols, mut vals) = insert_columns(schema, custody, entity, target, &plain)?;
                // `$space` is a physical column, not a field, so no image
                // records it — and the row has to land in the space this
                // revert is running in rather than nowhere. The schema's
                // NOT NULL caught this the moment the column existed,
                // which is the argument for the column in miniature.
                cols.insert(0, q_ident("$space"));
                vals.insert(0, sql_lit(&space.0));
                db.rows(&format!(
                    "INSERT INTO {} ({}) VALUES ({})",
                    q_ident(entity),
                    cols.join(", "),
                    vals.join(", ")
                ))
                .await
                .map_err(RevertFailure::Store)?;
                let after = require_row(
                    db,
                    schema,
                    custody,
                    space,
                    &plan.correlation,
                    entity,
                    row_id,
                )
                .await?;
                // Checked once the whole group is back, not row by row:
                // a cascaded delete took an owner together with the rows
                // that give the reverter their access to it (the derived
                // access rows), and the owner comes back first. Judged one
                // row at a time, the owner would be refused for lack of
                // rows that are restored a moment later in this same
                // transaction. Any refusal rolls the whole revert back.
                restored.push((entity.clone(), row_id.clone()));
                if let Some(by) = moved_by(target, &after) {
                    moved.insert((entity.clone(), row_id.clone()), by);
                }
                recorded.push(id(CommandKind::Create, None, Some(after)));
            }
        }
    }
    for (entity, row_id) in &restored {
        require_writable(
            db,
            schema,
            space,
            entity,
            row_id,
            principal,
            "the restored row",
        )
        .await?;
    }
    // `plan-opslog.md` D7: at least one restore in this group had no
    // recorded digest to verify against. Only that reason sets the flag:
    // `Unverified::ObjectAbsent` already has a durable, retained home in
    // the security stream (`record_absent_objects`), and flagging the
    // group for it too would make one fact ride two artifacts that could
    // fall out of step. Group-level rather than per-restore: which
    // column, entity or handle is derivable from the group's own images
    // (see `CommandGroup::restored_unverified`), so the one bit this
    // decides is whether the space owner has anything to go looking for.
    let restored_unverified = unverified
        .iter()
        .any(|u| u.reason == Unverified::NoRecordedDigest);
    Ok((
        CommandGroup {
            correlation: plan.correlation.clone(),
            actor: plan.actor.clone(),
            commands: recorded,
            // Never inherited from the group being reverted, for the
            // reason `ordo_commandlog::invert_group` states: the flag
            // records how THIS call was authorized, not what it undid. A
            // revert of an owner's rule-6 grant is an ordinary attributed
            // command by whoever asked for the revert.
            owner_administration: false,
            restored_unverified,
            restore: None,
            backfill: None,
        },
        unverified,
    ))
}

/// Judge every planned delete **before the loop deletes anything**: lock
/// the row, image it, check its revision and the reverter's right to write
/// it, then find the rows it owns and check those too.
///
/// Up front rather than row by row for the same reason the create branch
/// checks its restored rows at the end: a board's create group carries the
/// creator's derived admin row, and the inverse deletes that row first.
/// Judged at its own turn, the board would then be refused for want of the
/// access row that was deleted a moment earlier in this same transaction,
/// by the same reverter, whose right to undo the whole group was never in
/// question. So the question is asked while every row is still there.
///
/// Returns, by position in the plan, the root's image and the rows the
/// delete takes: the root and the rows it owns, each owned row before its
/// owner. A row the plan already deletes by a command of its own is left
/// to that command rather than cascaded, so it is deleted once and recorded
/// under its own `rev-` id. Locks are taken in plan order, which is the
/// order the forward writes are undone in.
async fn judge_deletes(
    db: Db<'_>,
    schema: &Schema,
    custody: Option<&Custody<'_>>,
    space: &SpaceId,
    plan: &CommandGroup,
    principal: &str,
    rescaled: &Rescaled,
) -> Result<std::collections::HashMap<usize, (Image, Vec<(String, String)>)>, RevertFailure> {
    let planned: std::collections::HashSet<(String, String)> = plan
        .commands
        .iter()
        .filter(|c| c.kind == CommandKind::Delete)
        .map(|c| (c.entity.clone(), c.row_id.clone()))
        .collect();
    let mut judged = std::collections::HashMap::new();
    for (idx, cmd) in plan.commands.iter().enumerate() {
        if cmd.kind != CommandKind::Delete {
            continue;
        }
        let entity = &cmd.entity;
        let row_id = &cmd.row_id;
        lock_row(db, space, entity, row_id).await?;
        let current = require_row(
            db,
            schema,
            custody,
            space,
            &plan.correlation,
            entity,
            row_id,
        )
        .await?;
        // As the group left the row: by its last write to it, which is the
        // first the plan undoes, and may be a converge after this create.
        let last = plan
            .commands
            .iter()
            .find(|c| c.entity == *entity && c.row_id == *row_id)
            .unwrap_or(cmd);
        same_revision(
            &current,
            last.before.as_ref(),
            entity,
            row_id,
            rescaled.shift(entity),
        )?;
        require_writable(db, schema, space, entity, row_id, principal, REVERT_OP).await?;
        let doomed: Vec<(String, String)> = owned_cascade(db, schema, space, entity, row_id)
            .await?
            .into_iter()
            .filter(|v| (v.0 == *entity && v.1 == *row_id) || !planned.contains(v))
            .collect();
        let owned: Vec<(String, String)> = doomed
            .iter()
            .filter(|(e, i)| !(e == entity && i == row_id))
            .cloned()
            .collect();
        for (e, i) in &owned {
            lock_row(db, space, e, i).await?;
        }
        refuse_unwritable_owned(db, schema, space, &owned, principal).await?;
        judged.insert(idx, (current, doomed));
    }
    Ok(judged)
}

/// How far past the revision `target` records the restored row now is.
fn moved_by(target: &Image, after: &Image) -> Option<i64> {
    match (target.get("rev"), after.get("rev")) {
        (Some(Value::Int(was)), Some(Value::Int(is))) => Some(is - was),
        _ => None,
    }
}

/// `rev` as a stated belief about the row (§6 rule 9). The inverse was
/// computed against the image the original write left behind; if the row
/// has moved on since, restoring that image would silently discard whoever
/// wrote it last.
///
/// `shift` is how many money rescales since the group rewrote every row of
/// this entity, each moving `rev` by one and appending no group (25ad). The
/// row is expected at the recorded revision plus that. Any other write is a
/// command in the chain and moves it further, which is still `cas_miss`.
fn same_revision(
    current: &Image,
    recorded: Option<&Image>,
    entity: &str,
    row_id: &str,
    shift: i64,
) -> Result<(), RevertFailure> {
    let expected = recorded.and_then(|i| i.get("rev"));
    let Some(Value::Int(want)) = expected else {
        return Err(RevertFailure::Refused(format!(
            "unrevertable_image: the logged image of `{row_id}` ({entity}) records no revision, \
             so this revert cannot tell whether the row has been written since"
        )));
    };
    let want = &(want + shift);
    match current.get("rev") {
        Some(Value::Int(have)) if have == want => Ok(()),
        Some(Value::Int(have)) => Err(RevertFailure::Refused(format!(
            "cas_miss: `{row_id}` ({entity}) is at revision {have}, and the group being reverted \
             left it at {want} — something has written this row since, and reverting would \
             discard that write"
        ))),
        _ => Err(RevertFailure::Refused(format!(
            "unrevertable_image: `{row_id}` ({entity}) has no readable revision"
        ))),
    }
}

/// Locks this space's row, and only this space's row.
///
/// The module's own contract (see the module doc) is that the row is
/// locked before it is read, so the decision and the mutation share one
/// snapshot. A lock taken on another space's same-id row satisfies
/// Postgres without satisfying that contract: it leaves the row this
/// revert is actually about to write completely unlocked for the whole
/// transaction, open to a concurrent write the lock exists to rule out.
async fn lock_row(
    db: Db<'_>,
    space: &SpaceId,
    entity: &str,
    id: &str,
) -> Result<(), RevertFailure> {
    db.rows(&format!(
        "SELECT {} FROM {} WHERE {} AND {} = {} FOR UPDATE",
        q_ident("id"),
        q_ident(entity),
        space_pred(space),
        q_ident("id"),
        sql_lit(id)
    ))
    .await
    .map(|_| ())
    .map_err(RevertFailure::Store)
}

/// Is `id` inside `principal`'s **write** view?
///
/// The predicate comes from `ordo_sema::guard_filter_query`, which is the
/// write protocol's own source for this question — one definition, two
/// callers. An unguarded entity answers with bare existence, exactly as it
/// does there.
async fn require_writable(
    db: Db<'_>,
    schema: &Schema,
    space: &SpaceId,
    entity: &str,
    id: &str,
    principal: &str,
    what: &str,
) -> Result<(), RevertFailure> {
    if !is_writable(db, schema, space, entity, id, principal).await? {
        return Err(RevertFailure::Refused(format!(
            "access_guard: `{principal}` may not write `{id}` ({entity}) — {what} is outside \
             their write view"
        )));
    }
    Ok(())
}

/// [`require_writable`]'s question without its refusal, for the cascade,
/// whose refusal counts rows rather than naming one.
async fn is_writable(
    db: Db<'_>,
    schema: &Schema,
    space: &SpaceId,
    entity: &str,
    id: &str,
    principal: &str,
) -> Result<bool, RevertFailure> {
    let sql = match guard_filter_query(schema, entity, true, Some(principal))
        .map_err(|e| RevertFailure::Refused(format!("bind: {e}")))?
    {
        Some(q) => format!(
            "SELECT 1 FROM ({}) v WHERE v.{} = {}",
            // The guard view is scoped like every other statement: a
            // revert that read another tenant's rows to decide this one
            // would be the cross-space read the space column exists to
            // make impossible.
            ordo_plan::plan(&q, &ordo_plan::Space::Bound(space.0.clone()))
                .map_err(|e| RevertFailure::Refused(format!("plan: {e}")))?
                .sql
                .trim_end_matches(';'),
            q_ident("id"),
            sql_lit(id)
        ),
        // An unguarded entity has no guard view to plan, but the bare
        // existence check still has to answer about THIS space's row: an
        // unscoped check is satisfiable by a foreign space's same-id row,
        // which would let a revert past a write-view obligation it never
        // actually held in this space.
        None => format!(
            "SELECT 1 FROM {} WHERE {} AND {} = {}",
            q_ident(entity),
            space_pred(space),
            q_ident("id"),
            sql_lit(id)
        ),
    };
    let rows = db.rows(&sql).await.map_err(RevertFailure::Store)?;
    Ok(!rows.is_empty())
}

/// The first column of every row, where it is not null.
fn first_col(rows: Vec<crate::TextRow>) -> Vec<String> {
    rows.into_iter()
        .filter_map(|r| r.into_iter().next().flatten())
        .collect()
}

/// **Owned rows die with their owner** (owner ruling `owned-delete`,
/// 2026-09-29): every row that references the doomed row through an
/// `owned` ref goes with it, transitively, the access rows Ordo derives
/// for an entity with an `acl` included. Returns the doomed rows in an
/// order that puts each owned row before its owner, so the root is last.
///
/// The same walk as the write protocol's (`ordo_write::write`,
/// `owned_cascade`), kept in step by `tests/owned_delete_revert.rs`. A
/// tree's own parent ref is not followed: a plain `del` of a tree node
/// with children refuses, `tree owned` or not, and so does its revert.
async fn owned_cascade(
    db: Db<'_>,
    schema: &Schema,
    space: &SpaceId,
    entity: &str,
    id: &str,
) -> Result<Vec<(String, String)>, RevertFailure> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let mut stack: Vec<(String, String, bool)> = vec![(entity.to_string(), id.to_string(), false)];
    // An explicit stack rather than recursion: an `async fn` that calls
    // itself needs a boxed future, and the order wanted (children before
    // their owner) is a post-order, which the `expanded` flag gives.
    while let Some((e, i, expanded)) = stack.pop() {
        if expanded {
            out.push((e, i));
            continue;
        }
        if !seen.insert((e.clone(), i.clone())) {
            continue;
        }
        stack.push((e.clone(), i.clone(), true));
        for other in &schema.entities {
            for f in &other.fields {
                let FieldTy::Ref {
                    target,
                    owned: true,
                    tree,
                } = &f.ty
                else {
                    continue;
                };
                if *target != e || (*tree && other.name == e) {
                    continue;
                }
                let kids = first_col(
                    db.rows(&format!(
                        "SELECT {} FROM {} WHERE {} AND {} = {} ORDER BY {} DESC",
                        q_ident("id"),
                        q_ident(&other.name),
                        space_pred(space),
                        q_ident(&f.column()),
                        sql_lit(&i),
                        q_ident("id"),
                    ))
                    .await
                    .map_err(RevertFailure::Store)?,
                );
                // Pushed in descending id order so they pop ascending.
                for k in kids {
                    stack.push((other.name.clone(), k, false));
                }
            }
        }
    }
    Ok(out)
}

/// The reverter must be allowed to delete every row the cascade takes,
/// not the created row alone, and the cascade is all or nothing: a partial
/// one would leave a row without its owner. The same rule the write
/// protocol applies (`refuse_unwritable_cascade`), with the same refusal,
/// which counts the rows and never names them.
async fn refuse_unwritable_owned(
    db: Db<'_>,
    schema: &Schema,
    space: &SpaceId,
    owned: &[(String, String)],
    principal: &str,
) -> Result<(), RevertFailure> {
    let mut blocked = 0;
    for (e, i) in owned {
        if !is_writable(db, schema, space, e, i, principal).await? {
            blocked += 1;
        }
    }
    if blocked > 0 {
        return Err(RevertFailure::Refused(format!(
            "access_guard: the rows owned by what you are deleting include {blocked} row{} \
             you may not delete — an owner does not go without what it owns, so none of it \
             is deleted",
            if blocked == 1 { "" } else { "s" }
        )));
    }
    Ok(())
}

/// **Plain refs restrict deletes** (§write rules 6): the platform owes
/// the caller its own vocabulary here, before the statement runs, rather
/// than a foreign-key constraint name after it. A referrer that is itself
/// going in the same cascade does not count; owned referrers always are,
/// so they are not looked for. A tree's own parent ref is looked for even
/// when owned, because the cascade does not follow it.
///
/// This also covers a row the cascade takes through an owned ref that
/// something outside the cascade still references: the whole revert
/// refuses, as the forward delete does.
async fn refuse_plain_referrers(
    db: Db<'_>,
    schema: &Schema,
    space: &SpaceId,
    doomed: &[(String, String)],
) -> Result<(), RevertFailure> {
    for (entity, id) in doomed {
        for other in &schema.entities {
            for f in &other.fields {
                let FieldTy::Ref {
                    target,
                    owned,
                    tree,
                } = &f.ty
                else {
                    continue;
                };
                if target != entity || (*owned && !(*tree && other.name == *entity)) {
                    continue;
                }
                let going: Vec<String> = doomed
                    .iter()
                    .filter(|v| v.0 == other.name)
                    .map(|v| sql_lit(&v.1))
                    .collect();
                let excluded = if going.is_empty() {
                    String::new()
                } else {
                    format!(" AND {} NOT IN ({})", q_ident("id"), going.join(", "))
                };
                // The referring table has its own `$space` column, and it is
                // that table's column that scopes this lookup: a row in
                // another space referencing an id that happens to collide with
                // this one must not block a delete this space's revert is
                // otherwise entitled to make.
                let rows = db
                    .rows(&format!(
                        "SELECT {} FROM {} WHERE {} AND {} = {}{excluded} LIMIT 1",
                        q_ident("id"),
                        q_ident(&other.name),
                        space_pred(space),
                        q_ident(&f.column()),
                        sql_lit(id)
                    ))
                    .await
                    .map_err(RevertFailure::Store)?;
                if let Some(r) = rows.first().and_then(|r| r.first().cloned().flatten()) {
                    return Err(RevertFailure::Refused(format!(
                        "has_referrers: `{id}` is referenced by `{r}` ({}.{}) — remove or repoint \
                         the referrers first",
                        other.name, f.name
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Put the doomed rows in an order a foreign key accepts: a row goes only
/// after every doomed row that references it, by any ref. The foreign keys
/// are not deferrable, so an owner deleted before a row that points at it
/// is a violation. Ties keep the order the rows came in, which is owned
/// rows first and the root last.
async fn delete_order(
    db: Db<'_>,
    schema: &Schema,
    space: &SpaceId,
    doomed: Vec<(String, String)>,
) -> Result<Vec<(String, String)>, RevertFailure> {
    if doomed.len() < 2 {
        return Ok(doomed);
    }
    let index: std::collections::HashMap<(String, String), usize> = doomed
        .iter()
        .enumerate()
        .map(|(i, v)| (v.clone(), i))
        .collect();
    // waits[j] = how many doomed rows must go before row j;
    // after[i] = the rows that wait on row i.
    let mut waits = vec![0usize; doomed.len()];
    let mut after: Vec<Vec<usize>> = vec![Vec::new(); doomed.len()];
    for (j, (entity, id)) in doomed.iter().enumerate() {
        for other in &schema.entities {
            for f in &other.fields {
                let FieldTy::Ref { target, .. } = &f.ty else {
                    continue;
                };
                if target != entity {
                    continue;
                }
                let ids: Vec<String> = doomed
                    .iter()
                    .filter(|v| v.0 == other.name)
                    .map(|v| sql_lit(&v.1))
                    .collect();
                if ids.is_empty() {
                    continue;
                }
                let referrers = first_col(
                    db.rows(&format!(
                        "SELECT {} FROM {} WHERE {} AND {} = {} AND {} IN ({})",
                        q_ident("id"),
                        q_ident(&other.name),
                        space_pred(space),
                        q_ident(&f.column()),
                        sql_lit(id),
                        q_ident("id"),
                        ids.join(", "),
                    ))
                    .await
                    .map_err(RevertFailure::Store)?,
                );
                for r in referrers {
                    if let Some(&i) = index.get(&(other.name.clone(), r)) {
                        if i != j {
                            waits[j] += 1;
                            after[i].push(j);
                        }
                    }
                }
            }
        }
    }
    let mut ready: std::collections::BinaryHeap<std::cmp::Reverse<usize>> = waits
        .iter()
        .enumerate()
        .filter(|(_, w)| **w == 0)
        .map(|(i, _)| std::cmp::Reverse(i))
        .collect();
    let mut out = Vec::with_capacity(doomed.len());
    while let Some(std::cmp::Reverse(i)) = ready.pop() {
        out.push(doomed[i].clone());
        for &j in &after[i] {
            waits[j] -= 1;
            if waits[j] == 0 {
                ready.push(std::cmp::Reverse(j));
            }
        }
    }
    if out.len() != doomed.len() {
        return Err(RevertFailure::Refused(
            "has_referrers: the rows this revert takes reference each other in a cycle — \
             remove or repoint the referrers first"
                .to_string(),
        ));
    }
    Ok(out)
}

/// Bare existence, with no image built.
///
/// Deliberately not `row_image(..).is_some()`: imaging a row with a sealed
/// field now *mints handles and stores payloads*, and the create branch
/// asks this question only in order to refuse. Building an image to throw
/// it away would leave payload rows behind for a revert that never
/// happened.
async fn row_exists(
    db: Db<'_>,
    space: &SpaceId,
    entity: &str,
    id: &str,
) -> Result<bool, RevertFailure> {
    let rows = db
        .rows(&format!(
            "SELECT 1 FROM {} WHERE {} AND {} = {}",
            q_ident(entity),
            space_pred(space),
            q_ident("id"),
            sql_lit(id)
        ))
        .await
        .map_err(RevertFailure::Store)?;
    Ok(!rows.is_empty())
}

#[allow(clippy::too_many_arguments)]
async fn require_row(
    db: Db<'_>,
    schema: &Schema,
    custody: Option<&Custody<'_>>,
    space: &SpaceId,
    correlation: &CorrelationId,
    entity: &str,
    id: &str,
) -> Result<Image, RevertFailure> {
    row_image(db, schema, custody, space, correlation, entity, id)
        .await?
        .ok_or_else(|| {
            RevertFailure::Refused(format!(
                "not_found: `{id}` ({entity}) is gone, so there is nothing here to revert"
            ))
        })
}

/// [`row_image`]'s [`ordo_schema::image::SealSink`].
///
/// `image_of_row` is synchronous: it decodes, it does not do I/O. But
/// minting a handle and writing its payload are exactly I/O, and here that
/// I/O is an `async` insert over a pooled connection. So `seal_ref` only
/// mints (a pure computation against the key provider, `mint_sealed_ref`
/// derives no further I/O of its own) and stages the envelope; `row_image`
/// flushes every staged payload with its own `.await` once the image is
/// built, inside the same transaction the row was read under. This is the
/// same staging shape `ordo-write`'s sink uses for the opposite
/// reason (there it is staged because the group has no correlation yet;
/// here the correlation is already known, but the sink itself still cannot
/// `.await`), and it is why "one payload write per sealed field, in this
/// transaction" survives the consolidation unchanged even though the
/// decoder that discovers which fields need one no longer runs the insert
/// itself.
struct UndoSealSink<'a> {
    custody: Option<&'a Custody<'a>>,
    /// A payload minted but not yet written: the mirror of the write
    /// protocol's own `PendingPayload`, staged for the same reason.
    staged: Vec<(
        ordo_crypto::SealedHandle,
        ordo_crypto::Epoch,
        String,
        String,
        String,
        Vec<u8>,
    )>,
}

impl ordo_schema::image::SealSink for UndoSealSink<'_> {
    fn seal_ref(
        &mut self,
        entity: &str,
        field: &str,
        anchor: &str,
        envelope: &[u8],
    ) -> Result<Value, ordo_schema::image::ImageError> {
        let epoch = ordo_crypto::envelope_epoch(envelope).ok_or_else(|| {
            ordo_schema::image::ImageError::Sink(format!(
                "`{entity}.{field}` holds no sealed envelope"
            ))
        })?;
        // With no custody a sealed field cannot be imaged at all, and the
        // image is refused rather than quietly shortened. This path is
        // unreachable in practice (`refuse_unreproducible` turns a
        // keyless caller away from a sealed entity before any row is
        // read), but a partial image is exactly the failure this module
        // exists to prevent, so it is refused here too rather than left
        // to a caller ordering.
        let Some(c) = self.custody else {
            return Err(ordo_schema::image::ImageError::Sink(format!(
                "unrevertable_sealed: `{entity}.{field}` cannot be imaged without key custody, \
                 and an image missing a field is not an image"
            )));
        };
        let handle = c
            .keys
            .mint_sealed_ref(&c.lease, epoch)
            .map_err(|e| ordo_schema::image::ImageError::Sink(format!("sealed ref: {e}")))?;
        self.staged.push((
            handle,
            epoch,
            entity.to_string(),
            field.to_string(),
            anchor.to_string(),
            envelope.to_vec(),
        ));
        Ok(Value::SealedRef(handle))
    }
}

/// `$blobref.integrity` for every non-null external blob column of `row`,
/// keyed by field name: the one extra read `docs/plan-blob-chain.md`
/// §4.1 asks for per image, run here because `ordo_schema::image` has no
/// I/O and `row_image` is the caller it names. The mirror of
/// `Fixture::blob_digests` in `ordo-write`, over an async `Db`
/// instead of a synchronous `WriteDb`; the rule the two obey is one rule,
/// stated once at `ordo_schema::image::is_external_blob`.
///
/// A non-null external blob column with no matching `$blobref` row
/// refuses rather than imaging silently without a digest, for the same
/// reason the write protocol's own lookup refuses: the only writer of
/// such a column inserts the reference before the column ever names it,
/// so a live column with nothing behind it is corruption. `Store` rather
/// than `Refused`, matching the class a decode failure already gets a few
/// lines below: a fact about the stored bytes, not a class this
/// applier's authorization vocabulary has a word for.
async fn blob_digests(
    db: Db<'_>,
    space: &SpaceId,
    e: &Entity,
    row: &[Option<String>],
) -> Result<BTreeMap<String, Vec<u8>>, RevertFailure> {
    let cspace = CryptoSpace(space.0.clone());
    let mut out = BTreeMap::new();
    for (f, cell) in ordo_schema::image::image_columns(e).iter().zip(row) {
        if !ordo_schema::image::is_external_blob(f) {
            continue;
        }
        let Some(raw) = cell else { continue };
        let handle = ordo_crypto::blobref::parse_handle(raw).ok_or_else(|| {
            RevertFailure::Store(PoolError::db(format!(
                "`{}.{}` does not hold a well-formed blob handle",
                e.name, f.name
            )))
        })?;
        let rows = db
            .rows(&ordo_crypto::blobref::lookup_sql(&cspace, &handle))
            .await
            .map_err(RevertFailure::Store)?;
        let bref = rows
            .first()
            .and_then(|r| ordo_crypto::blobref::blob_ref_of(r))
            .ok_or_else(|| {
                RevertFailure::Store(PoolError::db(format!(
                    "`{}.{}` names a blob handle with no `$blobref` row",
                    e.name, f.name
                )))
            })?;
        out.insert(f.name.clone(), bref.integrity);
    }
    Ok(out)
}

/// **Verification is comparing the chain's recorded digest against the
/// object that exists** (`docs/plan-blob-chain.md` §4.3, the owner's own
/// words). This is that comparison, run over the image a revert is about
/// to write back, before it writes anything.
///
/// The four steps are §4.3's four, and the order is what makes the check
/// worth its cost:
///
/// 1. the image's `"{field}$digest"` has already been opened to its 32
///    plaintext bytes by the `resolve_sealed` pass above, the same pass
///    that opens every other sealed key, which is why nothing new had to
///    learn what that key means;
/// 2. `$blobref` is read for the handle the image's column names, and its
///    sealed `size` opened for the object's plaintext length;
/// 3. that length decides the object's stored length, and a store that
///    reports a different one has already answered: the comparison fails
///    at zero transfer cost, inside [`BlobPipeline::verify_digest`];
/// 4. otherwise the object is fetched and hashed, a chunk at a time.
///
/// # What it does to each of the four outcomes
///
/// **Mismatch** refuses, before any write, class `blob_integrity`: the
/// object is there and it is not the object the chain recorded, which is
/// proof of corruption or tampering, and undo's posture everywhere else is
/// to refuse before writing rather than to write and complain.
///
/// **Absent or unreachable** restores and reports. Nothing was compared,
/// so nothing was disproved, and the undo horizon must never come to
/// depend on whether a bucket is answering today.
///
/// **No recorded digest** restores, reports, and raises no security event.
///
/// **Past the undo horizon** never arrives here at all: the horizon
/// refuses earlier and for its own reason (`prune::Floor`, and the sweep's
/// cutoff in `blobgc.rs`), which is the answer §4.3 asks to leave
/// untouched.
///
/// # Which images are checked
///
/// The ones the revert **writes back**: a converge's target and a
/// re-create's. Undoing a create deletes the row, restores no handle, and
/// makes no claim about any object, so there is nothing there for a
/// comparison to be about.
#[allow(clippy::too_many_arguments)]
async fn verify_restored_objects(
    db: Db<'_>,
    schema: &Schema,
    blobs: Option<&BlobPipeline>,
    custody: Option<&Custody<'_>>,
    space: &SpaceId,
    correlation: &CorrelationId,
    entity: &str,
    row_id: &str,
    image: &Image,
    plain: &Plaintexts,
    out: &mut Vec<UnverifiedObject>,
) -> Result<(), RevertFailure> {
    // Two handles, and verification needs both. No pipeline is the CLI's
    // shape until C7 wires one; no custody is the same caller, because the
    // recorded digest is reached through the payload store and the
    // reference row's length is an envelope. Either absence skips the
    // check whole and records nothing, which is the honest answer: a
    // caller that cannot reach an object has learned nothing by not
    // reaching it, and recording a skip here would say "this image carried
    // no digest" about images that carry one.
    let (Some(blobs), Some(c)) = (blobs, custody) else {
        return Ok(());
    };
    let e = schema.native(entity).ok_or_else(|| {
        RevertFailure::Refused(format!(
            "unknown_entity: the schema does not declare `{entity}`"
        ))
    })?;
    let cspace = CryptoSpace(space.0.clone());

    for f in &e.fields {
        if !ordo_schema::image::is_external_blob(f) {
            continue;
        }
        // A column imaged null or absent restores nothing to verify. The
        // image is the row as it was, so a null here is the row genuinely
        // not naming an object.
        let Some(Value::Text(hex)) = image.get(&f.name) else {
            continue;
        };
        let record = |reason| UnverifiedObject {
            correlation: correlation.clone(),
            entity: entity.to_string(),
            row_id: row_id.to_string(),
            field: f.name.clone(),
            handle: hex.clone(),
            reason,
        };

        // §4.2's fourth case: an image written before C5 carries the
        // handle and no digest at all. That is a fact about the
        // encoding's age and not evidence about an object, so it
        // restores, records the skip, and raises nothing. Checked
        // against the **image**, not against `plain`, so this is told
        // apart from the next case below.
        let digest_key = format!("{}$digest", f.name);
        if !image.contains_key(&digest_key) {
            out.push(record(Unverified::NoRecordedDigest));
            continue;
        }
        // The image does carry a digest, and it is not in `plain`: the
        // caller attempted to resolve it and the payload would not open
        // (a pruned or crypto-erased sealed payload — [`resolve_sealed`]
        // refuses the whole call before this function ever runs, so a
        // revert never reaches this branch; [`resolve_digest_fields`]
        // does not, so `ordo verify --objects` does). Nothing was
        // compared, which is the absent case's rule and not a reason to
        // stop auditing the rest of the chain over one row's key.
        let Some(want) = plain.get(&digest_key) else {
            out.push(record(Unverified::ObjectAbsent {
                detail: "the image's recorded digest will not open".into(),
            }));
            continue;
        };

        let handle = ordo_crypto::blobref::parse_handle(hex).ok_or_else(|| {
            // Not a refusal class: the logged image holds something that
            // is not a handle, which is a fact about stored bytes rather
            // than about this principal's authority. Same class, and the
            // same reason, as `blob_digests` above.
            RevertFailure::Store(PoolError::db(format!(
                "the logged image for `{entity}.{}` does not hold a well-formed blob handle",
                f.name
            )))
        })?;

        let rows = db
            .rows(&ordo_crypto::blobref::lookup_sql(&cspace, &handle))
            .await
            .map_err(RevertFailure::Store)?;
        let Some(bref) = rows
            .first()
            .and_then(|r| ordo_crypto::blobref::blob_ref_of(r))
        else {
            out.push(record(Unverified::ObjectAbsent {
                detail: "no `$blobref` row names this handle".into(),
            }));
            continue;
        };

        // The plaintext length, from the reference row's own sealed
        // `size`. Opened under the row's stored `(entity, field)` rather
        // than the image's, for `sealed::resolve`'s reason: the envelope
        // is AAD-bound to the pair the pipeline sealed it with, and a
        // resolver must not have to be told which column it is opening
        // for.
        let object = ordo_crypto::hex(&handle);
        let Ok(size) = c.keys.open_at(
            &c.lease,
            &bref.entity,
            &bref.field,
            ordo_crypto::Anchor::Object(&object),
            &bref.size,
        ) else {
            // The reference is there and its metadata will not open, so
            // there is no length to check an object against. Nothing was
            // compared, which is the absent case's rule and not the
            // mismatch case's: a key this deployment no longer holds says
            // nothing about whether the bytes are intact.
            out.push(record(Unverified::ObjectAbsent {
                detail: "the reference row's sealed length will not open".into(),
            }));
            continue;
        };
        let Ok(plain_len) = std::str::from_utf8(&size)
            .unwrap_or_default()
            .parse::<u64>()
        else {
            out.push(record(Unverified::ObjectAbsent {
                detail: "the reference row's length does not decode".into(),
            }));
            continue;
        };

        // From the store the reference row names: the object may have been
        // written to a bucket the tenant has since detached or replaced
        // (ruled 2026-10-05, `detach-upload-race` ask 2).
        match blobs
            .in_store(&bref.store)
            .verify_digest(
                &cspace,
                &bref.entity,
                &bref.field,
                &handle,
                plain_len,
                want,
                &correlation.0,
            )
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                return Err(RevertFailure::Refused(format!(
                    "blob_integrity: `{entity}.{}` on `{row_id}` names object {hex}, and the \
                     object that is there does not match the digest this history recorded for \
                     it. The revert is refused before any write, because restoring a handle \
                     to bytes that have changed would record a restore that did not happen",
                    f.name
                )))
            }
            // The store did not answer, or has no such object. Nothing was
            // compared, so nothing was disproved: restore, and say so.
            Err(ordo_blob::PipelineError::Store(e)) => {
                out.push(record(Unverified::ObjectAbsent {
                    detail: e.to_string(),
                }));
            }
            // Everything else is the object failing to open. Custody has
            // already proved, two statements above, that it holds what
            // this reference row was sealed under, so a chunk that will
            // not open is about the bytes and not about the keys. That
            // is the same evidence a digest mismatch is, arriving through
            // the AEAD tag instead of through the hash. A tampered object
            // must not restore quietly just because the tampering was
            // caught one layer lower down.
            Err(e) => {
                return Err(RevertFailure::Refused(format!(
                    "blob_integrity: `{entity}.{}` on `{row_id}` names object {hex}, and the \
                     object that is there did not open: {e}",
                    f.name
                )))
            }
        }
    }
    Ok(())
}

/// What `ordo verify --objects` establishes (`docs/plan-blob-chain.md`
/// §4.5): the offline form of §4.3, run over every image the chain has
/// ever stored rather than the one a revert is about to write back.
#[derive(Debug, Clone)]
pub struct ObjectsVerified {
    /// Every image the walk visited that named at least one external
    /// blob column — whether or not that column carried a digest, and
    /// whether or not the comparison found the object. "How much of the
    /// chain did this actually look at" is the first thing an operator
    /// asks about a check with no size cap (§7.3).
    pub images: usize,
    /// Every handle a digest could not be compared for, in the same
    /// shape and for the same two reasons [`Reverted::unverified`]
    /// carries them.
    pub unverified: Vec<UnverifiedObject>,
    /// Entries holding a form this Ordo does not know. The images of one
    /// that did not decode were not looked at.
    pub unread: Unread,
}

/// The correlation `verify_objects` releases its one key lease under.
///
/// Not a real command group's id, because this walk does not append one —
/// it is a read from end to end. A literal, the way `ordo-exec`'s own
/// read paths already spell a correlation they invented rather than
/// received (`lib.rs`'s `open_sealed` releases under `"read"` for the
/// identical reason).
const OBJECT_VERIFY_CORRELATION: &str = "verify-objects";

/// **The offline form of §4.3.** Walks `space`'s whole stored chain, in
/// chain order, and runs [`verify_restored_objects`] — unchanged, the
/// same four-outcome comparison a revert makes over the one image it is
/// about to write back — over every image any command in it carries.
/// `ordo verify --objects`'s engine, and the machinery it runs on is C6's:
/// this function adds the walk, not a second verifier.
///
/// # Why this does not live inside [`verify`]
///
/// Chain integrity ("the record is intact") and object integrity ("the
/// world still matches it") are independent claims (§4.5): a broken hash
/// link says nothing about whether last year's upload is still in the
/// bucket, and a rotted object says nothing about whether the chain that
/// named it is intact. Folding the two walks into one function would make
/// them report through one code path for no reason connecting them, and
/// would mean a caller who only wants one has to pay for both. `verify`
/// recomputes hashes and never opens a payload; this opens payloads and
/// never recomputes a hash. Both read [`window`] because both are "walk
/// the stored chain in order", and that is all they share.
///
/// # Why every image, not only the ones a revert would restore
///
/// A revert only ever checks the target it is about to write, because
/// that is the only image it is about to act on. There is no "about to
/// act on" here: the question this answers is whether every object the
/// chain has ever named is still the object it named, which is a claim
/// about a `before`-image exactly as much as an `after`-image.
///
/// # One key release for the whole walk
///
/// [`ordo_crypto::Purpose::Read`], never `Write` — this opens digests and
/// mints nothing. Released once, the same economy `export.rs` takes for
/// the same reason: a lease per image would make a custody audit of one
/// run of this command read as a storm rather than as one act.
///
/// # Stopping at the first mismatch
///
/// [`verify_restored_objects`] already refuses (`Err`) the instant a
/// digest disagrees with the object that is there, before comparing
/// anything else in that image. Propagating that `Err` here rather than
/// collecting it is what makes "the first mismatch" a property of the
/// walk's own order rather than something this function has to compute
/// separately: the walk is sequential in chain order, so the first `Err`
/// it produces names the first mismatching handle the chain holds.
/// Everything that was absent, unopenable or pre-digest before that point
/// is still in `unverified` when the error is returned — an operator who
/// gets a `FAILED` line has not lost the census of what else the run had
/// already found.
fn names_a_blob_column(schema: &Schema, entity: &str, image: &Image) -> bool {
    let Some(e) = schema.native(entity) else {
        return false;
    };
    ordo_schema::image::image_columns(e)
        .iter()
        .filter(|f| ordo_schema::image::is_external_blob(f))
        .any(|f| matches!(image.get(&f.name), Some(Value::Text(_))))
}

pub async fn verify_objects(
    db: Db<'_>,
    schema: &Schema,
    blobs: &BlobPipeline,
    keys: &dyn KeyProvider,
    space: &SpaceId,
) -> Result<ObjectsVerified, RevertFailure> {
    let correlation = CorrelationId(OBJECT_VERIFY_CORRELATION.to_string());
    let custody = Custody::release(keys, Purpose::Read, space, &correlation)?;
    let reader = match db {
        Db::Pool(p) => Reader::Pool(p),
        Db::Tx(t) => Reader::Tx(t),
    };
    let mut images = 0usize;
    let mut unverified = Vec::new();
    let mut unread = Unread::default();
    let mut next = 0usize;
    loop {
        let broken = |idx| {
            RevertFailure::Store(PoolError::db(format!(
                "index {idx} of `{space}`'s chain will not decode"
            )))
        };
        let batch = window(db, space, next, VERIFY_BATCH)
            .await
            .map_err(broken)?;
        let Some(last) = batch.last().map(|e| e.idx) else {
            break;
        };
        let read = batch.len();
        for entry in &batch {
            let stored = read_group(&entry.row.body).map_err(|_| broken(entry.idx))?;
            if let Some(newer) = stored.newer_form() {
                unread.add(entry.idx, newer);
            }
            let StoredGroup::Known(group) = &stored else {
                continue;
            };
            for cmd in &group.commands {
                for image in [cmd.before.as_ref(), cmd.after.as_ref()]
                    .into_iter()
                    .flatten()
                {
                    if names_a_blob_column(schema, &cmd.entity, image) {
                        images += 1;
                    }
                    let plain = resolve_digest_fields(reader, &custody, image).await?;
                    verify_restored_objects(
                        db,
                        schema,
                        Some(blobs),
                        Some(&custody),
                        space,
                        &group.correlation,
                        &cmd.entity,
                        &cmd.row_id,
                        image,
                        &plain,
                        &mut unverified,
                    )
                    .await?;
                }
            }
        }
        next = last + 1;
        if read < VERIFY_BATCH {
            break;
        }
    }
    Ok(ObjectsVerified {
        images,
        unverified,
        unread,
    })
}

/// The full field image of one row, as the log records it — the same
/// shape, and now the same **complete** field set, the write protocol
/// images, and (C2) the same decoding rule: [`ordo_schema::image`] owns
/// which column, which scalar type, a sealed field's envelope-or-null
/// branch. What stays here is the I/O: the select runs over this
/// revert's own [`Db`], and a sealed field's envelope is written
/// immediately, inside the transaction the row was read under, rather
/// than staged for a later flush the way the write protocol's own image
/// is (§0.4 difference 2, unchanged by this consolidation).
///
/// Sealed fields used to be dropped from the SELECT, which made a recorded
/// revert a partial record of the row it left behind: reverting the revert
/// would have restored the readable half and silently kept the sealed half.
/// They are read now and imaged as handles, with the envelope stored in
/// this same transaction — one payload per image, a fresh random handle
/// each time, never deduplicated.
#[allow(clippy::too_many_arguments)]
async fn row_image(
    db: Db<'_>,
    schema: &Schema,
    custody: Option<&Custody<'_>>,
    space: &SpaceId,
    correlation: &CorrelationId,
    entity: &str,
    id: &str,
) -> Result<Option<Image>, RevertFailure> {
    let e = schema.native(entity).ok_or_else(|| {
        RevertFailure::Refused(format!(
            "unknown_entity: the schema does not declare `{entity}`"
        ))
    })?;
    let rows = db
        .rows(&ordo_schema::image::image_select(e, id, &space.0))
        .await
        .map_err(RevertFailure::Store)?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(None);
    };
    let blob_digests = blob_digests(db, space, e, &row).await?;
    let mut sink = UndoSealSink {
        custody,
        staged: Vec::new(),
    };
    // A decode failure is a fact about the stored bytes, so it stays a
    // `Store` error, which is the class it had before C2. Only what the
    // sink refused is a refusal: the `Refused` vocabulary is a closed
    // list this module documents (`access_guard`, `cas_miss`, `not_found`,
    // `has_referrers`, `expected_absent`, `unrevertable_sealed`,
    // `unrevertable_tree`), and a new class in it is an oracle until
    // argued.
    let img = ordo_schema::image::image_of_row(e, &row, &blob_digests, &mut sink).map_err(
        |err| match err {
            ordo_schema::image::ImageError::Sink(msg) => RevertFailure::Refused(msg),
            other => RevertFailure::Store(PoolError::db(other.to_string())),
        },
    )?;
    for (handle, epoch, entity, field, anchor, envelope) in sink.staged {
        db.rows(&ordo_crypto::sealed::insert_sql(
            &CryptoSpace(space.0.clone()),
            &handle,
            epoch,
            &entity,
            &field,
            &anchor,
            &correlation.0,
            &envelope,
        ))
        .await
        .map_err(RevertFailure::Store)?;
    }
    Ok(Some(img))
}

/// `SET` list for a converge: every imaged field except the two the
/// platform owns. `id` is the address, not a value; `rev` moves forward on
/// its own.
fn assignments(
    schema: &Schema,
    custody: Option<&Custody<'_>>,
    entity: &str,
    image: &Image,
    plain: &Plaintexts,
) -> Result<Vec<String>, RevertFailure> {
    let mut out = Vec::new();
    for (name, value) in imaged_fields(schema, custody, entity, image, plain)? {
        out.push(format!("{} = {}", q_ident(&name), value));
    }
    if out.is_empty() {
        return Err(RevertFailure::Refused(format!(
            "unrevertable_image: the logged image for `{entity}` carries no field to restore"
        )));
    }
    Ok(out)
}

/// Columns and values for a re-create. `rev` is left to its `DEFAULT 1`:
/// the restored row is a new row as far as concurrency control is
/// concerned, and a caller holding a stale `rev` for the row that used to
/// live at this id must not have their compare-and-set succeed.
fn insert_columns(
    schema: &Schema,
    custody: Option<&Custody<'_>>,
    entity: &str,
    image: &Image,
    plain: &Plaintexts,
) -> Result<(Vec<String>, Vec<String>), RevertFailure> {
    let mut cols = vec![q_ident("id")];
    let mut vals = vec![sql_lit(match image.get("id") {
        Some(Value::Id(v)) | Some(Value::Text(v)) => v.as_str(),
        _ => {
            return Err(RevertFailure::Refused(format!(
                "unrevertable_image: the logged image for `{entity}` has no id to restore it \
                     under"
            )))
        }
    })];
    for (name, value) in imaged_fields(schema, custody, entity, image, plain)? {
        cols.push(q_ident(&name));
        vals.push(value);
    }
    Ok((cols, vals))
}

/// The imaged fields a revert writes: everything in the image that the
/// schema still declares, minus `id`, `rev` and a blob field's
/// `"{field}$digest"` sibling, as `(column, literal)`.
///
/// A field the schema no longer declares is a refusal, not a skip. The
/// schema and the history have diverged, and a "revert" that silently
/// dropped a column would report success for a row it only partly
/// restored. `"{field}$digest"` is the one key skipped rather than
/// refused for exactly the reason `id` and `rev` are: it names no column
/// (`$` cannot appear in a declared identifier), so it is a platform key
/// by construction, not a field the schema forgot. It still resolves to
/// plaintext in `resolve_sealed` above (that pass iterates the whole
/// image and does not know or care which keys are fields), and those
/// bytes are simply unused here: C5 records the digest and skips it; C6
/// is what reads it, before any write, to verify the object being
/// restored still matches what was uploaded.
///
/// # A sealed field contributes up to two columns
///
/// The handle in the image has already been opened to its plaintext
/// (`plain`), and what goes back into the row is a **fresh seal of that
/// plaintext under the current epoch** — not the envelope that was stored.
/// Three reasons, and each is load-bearing:
///
/// - A revert is a write, so its value should be sealed the way a write of
///   that value today would seal it. Writing an old envelope back would
///   quietly re-introduce a retired epoch into a live row and undo part of
///   a rotation that a revocation forced.
/// - The seal draws a fresh nonce, so restoring a value the row already
///   held does not produce the byte pattern it had before. Equal sealed
///   values are never equal bytes, at rest or in the log.
/// - The blind index has to be recomputed anyway. A `sealed indexed` field
///   carries a `$bidx` column that is a function of the plaintext; leaving
///   it at its post-write digest would strand the restored row where
///   equality can never reach it and would leave a `unique` constraint
///   guarding the wrong value. It is emitted here, beside the envelope,
///   from the same plaintext — never copied from history, which is exactly
///   why the payload store keeps payloads and not digests.
fn imaged_fields(
    schema: &Schema,
    custody: Option<&Custody<'_>>,
    entity: &str,
    image: &Image,
    plain: &Plaintexts,
) -> Result<Vec<(String, String)>, RevertFailure> {
    let e = schema.native(entity).ok_or_else(|| {
        RevertFailure::Refused(format!(
            "unknown_entity: the schema does not declare `{entity}`"
        ))
    })?;
    let mut out = Vec::new();
    for (name, value) in image {
        if name == "id" || name == "rev" || name.ends_with("$digest") {
            continue;
        }
        let Some(f) = e.field(name) else {
            return Err(RevertFailure::Refused(format!(
                "unrevertable_image: the logged image names `{entity}.{name}`, which the loaded \
                 schema no longer declares"
            )));
        };
        if !f.sealed {
            out.push((f.column(), literal(value)?));
            continue;
        }
        // A sealed field imaged as null was null in the row: the column
        // clears, and an indexed one moves to the reserved null sentinel
        // rather than to SQL NULL — the same rule the write path applies
        // when an op assigns `null`, and for the same reason (a cleared
        // digest makes `unique` stop constraining and makes the row
        // unreachable by equality forever).
        let Some(bytes) = plain.get(name) else {
            if !matches!(value, Value::Null) {
                return Err(RevertFailure::Refused(format!(
                    "unrevertable_sealed: `{entity}.{name}` was not resolved before it was \
                     written — this is a bug in the revert applier, not a fact about the data"
                )));
            }
            out.push((f.column(), "NULL".to_string()));
            if f.indexed {
                out.push((f.index_column(), blind(custody, entity, f, None)?));
            }
            continue;
        };
        let Some(c) = custody else {
            return Err(RevertFailure::Refused(format!(
                "unrevertable_sealed: `{entity}.{name}` needs key custody to be written back"
            )));
        };
        // Sealed at the row it is written back to, which is the row the
        // image is of.
        let Some(Value::Id(row_id)) = image.get("id") else {
            return Err(RevertFailure::Refused(format!(
                "unrevertable_image: the logged image for `{entity}` names no row id to seal                  `{name}` at"
            )));
        };
        let envelope = c
            .keys
            .seal_at(
                &c.lease,
                entity,
                name,
                ordo_crypto::Anchor::Row(row_id),
                bytes,
            )
            .map_err(sealing_failed)?;
        out.push((
            f.column(),
            format!("'\\x{}'::bytea", ordo_crypto::hex(&envelope)),
        ));
        if f.indexed {
            let text = std::str::from_utf8(bytes).map_err(|_| {
                RevertFailure::Refused(format!(
                    "unrevertable_sealed: `{entity}.{name}` is indexed, and what its payload \
                     holds is not text"
                ))
            })?;
            out.push((f.index_column(), blind(custody, entity, f, Some(text))?));
        }
    }
    Ok(out)
}

/// A restored value that could not be sealed. Keys too old to seal with are
/// read again by themselves, so that is busy and not a refusal.
fn sealing_failed(e: ordo_crypto::KeyError) -> RevertFailure {
    let said = format!("seal: {e}");
    match crate::busy_keys(e) {
        Some(busy) => RevertFailure::Store(busy),
        None => RevertFailure::Refused(said),
    }
}

/// The `$bidx` literal for a restored sealed value.
///
/// `normalize` is a schema fact applied before the digest, exactly as the
/// write path applies it: it decides what "the same value" means for this
/// field, so a revert that skipped it could restore a row that no longer
/// answers its own equality.
fn blind(
    custody: Option<&Custody<'_>>,
    entity: &str,
    f: &ordo_schema::Field,
    text: Option<&str>,
) -> Result<String, RevertFailure> {
    let Some(c) = custody else {
        return Err(RevertFailure::Refused(format!(
            "unrevertable_sealed: `{entity}.{}` is indexed and needs key custody to digest",
            f.name
        )));
    };
    let normalized = text.map(|t| match f.normalize.as_deref() {
        Some("lower") => t.to_lowercase(),
        _ => t.to_string(),
    });
    let value = match &normalized {
        Some(t) => ordo_crypto::BlindValue::Text(t),
        None => ordo_crypto::BlindValue::Null,
    };
    let digest = c
        .keys
        .blind_index(&c.space, entity, &f.name, value)
        .map_err(|e| RevertFailure::Refused(format!("blind index: {e}")))?;
    Ok(format!("'\\x{}'::bytea", ordo_crypto::hex(&digest)))
}

/// A recorded value as a SQL literal.
///
/// `SealedRef` still cannot appear here: sealed fields take the branch
/// above, which writes a *fresh seal of the resolved plaintext* rather than
/// a rendering of the handle. A handle reaching this arm would mean a
/// sealed field was routed through the plain path, which would write the
/// 16-byte handle into the column as if it were a value — so it is a
/// refusal rather than an invented rendering.
fn literal(v: &Value) -> Result<String, RevertFailure> {
    Ok(match v {
        Value::Null => "NULL".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Text(s) | Value::Id(s) => sql_lit(s),
        // The canonical spelling is a plain numeric literal (27ak).
        Value::Decimal(d) => d.to_string(),
        Value::SealedRef(_) => {
            return Err(RevertFailure::Refused(
                "unrevertable_sealed: a sealed handle reached the plain-value path".into(),
            ))
        }
    })
}

// ── a revert past a change of places (25ad) ─────────────────────────────

/// How a revert may treat a money amount whose conversion to the field's
/// current places would lose digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoneyRounding {
    /// Refuse the revert, naming the field (`places_revert_loses_digits`).
    /// The default: an amount a revert cannot reproduce is refused, never
    /// approximated, which is this module's one rule.
    Refuse,
    /// Round half to even ("banker's rounding"): a remainder of exactly
    /// half goes to the even neighbour, anything else to the nearer one.
    ///
    /// Chosen over half-up because a revert may convert many amounts at
    /// once, and half-up pushes every tie the same way, so a total of
    /// rounded amounts drifts upward. Half-even has no such bias. It is
    /// also the rule most ledgers and IEEE 754 use by default, so an app
    /// developer reconciling against one sees the same answer.
    HalfEven,
}

/// What a revert may do that the app developer decides (owner ruling
/// 2026-10-06, `revert-past-rescale`: *"precision etc should be up to the
/// dev to allow/agree to"*).
///
/// **Layered, with a default.** [`RevertPolicy::rounding_for`] answers, in
/// order: the setting for that one field, then the setting for the whole
/// program, then the platform default, which is [`MoneyRounding::Refuse`].
///
/// The program has no spelling for it yet: `policy commandlog` is lexed and
/// not parsed (`definition-language.md`, `settings.md`), the same as
/// [`crate::cadence::LogPolicy`]. Until it is, a caller constructs this.
/// `revertRounding` is the key it would take in that block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevertPolicy {
    /// The program-wide setting. `None` falls to the platform default.
    pub money_rounding: Option<MoneyRounding>,
    /// Per `(entity, field)`, over the program-wide setting.
    pub money_rounding_fields: BTreeMap<(String, String), MoneyRounding>,
}

impl RevertPolicy {
    /// The platform's default: no rounding anywhere.
    pub const DEFAULT: RevertPolicy = RevertPolicy {
        money_rounding: None,
        money_rounding_fields: BTreeMap::new(),
    };

    /// The rounding a revert may use on one field, layer by layer.
    pub fn rounding_for(&self, entity: &str, field: &str) -> MoneyRounding {
        self.money_rounding_fields
            .get(&(entity.to_string(), field.to_string()))
            .copied()
            .or(self.money_rounding)
            .unwrap_or(MoneyRounding::Refuse)
    }
}

impl Default for RevertPolicy {
    fn default() -> RevertPolicy {
        RevertPolicy::DEFAULT
    }
}

/// The class a revert refuses with when converting a money amount to the
/// field's current places would lose digits and rounding is not allowed.
pub const PLACES_REVERT_LOSES_DIGITS: &str = "places_revert_loses_digits";
/// The class when the converted amount does not fit a bigint.
pub const PLACES_REVERT_OVERFLOWS: &str = "places_revert_overflows";
/// The class when a `$places` row cannot be placed against the chain, so
/// the revert cannot tell whether the amount needs converting.
pub const PLACES_REVERT_UNPLACED: &str = "places_revert_unplaced";

/// What the money rescales applied since one group did, for the entities
/// and fields a revert of it touches.
///
/// **Money only** (ruled 2026-10-06): a `decimal` is stored as its value,
/// so a change of its places leaves nothing to convert. **A `keep` converts
/// nothing**: it stated that the stored number was meant as written, so the
/// rows were not rewritten and neither is the image.
#[derive(Debug, Default)]
struct Rescaled {
    /// Per entity: how many rescales rewrote every row, each moving `rev`.
    shifts: BTreeMap<String, i64>,
    /// Per `(entity, field)`: the net power of ten the stored amounts were
    /// multiplied by. A chain of rescales adds up: 2 to 4 then 4 to 3 is
    /// `+1`.
    exponents: BTreeMap<(String, String), i32>,
    /// Fields with a rescale this revert cannot place against the chain.
    unplaced: std::collections::BTreeSet<(String, String)>,
}

impl Rescaled {
    fn shift(&self, entity: &str) -> i64 {
        self.shifts.get(entity).copied().unwrap_or(0)
    }

    /// The plan with every restored image's money amounts converted to the
    /// field's current places. Only the images the revert writes: a
    /// converge's after-image and a create's. The before-images are what
    /// the revision check compares, and only their `rev` is read.
    fn convert(
        &self,
        mut plan: CommandGroup,
        policy: &RevertPolicy,
    ) -> Result<CommandGroup, RevertFailure> {
        if self.exponents.is_empty() && self.unplaced.is_empty() {
            return Ok(plan);
        }
        for cmd in &mut plan.commands {
            if cmd.kind == CommandKind::Delete {
                continue;
            }
            let Some(image) = cmd.after.as_mut() else {
                continue;
            };
            for (entity, field) in &self.unplaced {
                if entity == &cmd.entity && image.contains_key(field.as_str()) {
                    return Err(RevertFailure::Refused(format!(
                        "{PLACES_REVERT_UNPLACED}: `{entity}.{field}` had its places changed by \
                         a row of `$places` that records no chain position, so this revert \
                         cannot tell whether `{}`'s amount predates it",
                        cmd.row_id
                    )));
                }
            }
            for ((entity, field), exp) in &self.exponents {
                if entity != &cmd.entity || *exp == 0 {
                    continue;
                }
                let Some(value) = image.get_mut(field.as_str()) else {
                    continue;
                };
                let units = match &*value {
                    Value::Int(n) => *n,
                    Value::Text(t) => match t.parse::<i64>() {
                        Ok(n) => n,
                        Err(_) => continue,
                    },
                    _ => continue,
                };
                let rounding = policy.rounding_for(entity, field);
                let converted = convert_units(units, *exp, rounding).map_err(|why| {
                    RevertFailure::Refused(match why {
                        Unconvertible::LosesDigits => format!(
                            "{PLACES_REVERT_LOSES_DIGITS}: `{entity}.{field}` on `{}` was \
                             {units} minor units before a rescale by 10^{exp}, which does not \
                             divide exactly, and a revert never rounds. No setting changes \
                             that today. Write the amount you want with an ordinary command \
                             instead, at the field's current places",
                            cmd.row_id
                        ),
                        Unconvertible::Overflows => format!(
                            "{PLACES_REVERT_OVERFLOWS}: `{entity}.{field}` on `{}` was {units} \
                             minor units, and 10^{exp} times that does not fit a bigint",
                            cmd.row_id
                        ),
                    })
                })?;
                *value = match value {
                    Value::Int(_) => Value::Int(converted),
                    _ => Value::Text(converted.to_string()),
                };
            }
        }
        Ok(plan)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Unconvertible {
    LosesDigits,
    Overflows,
}

/// `units` minor units, scaled by `10^exp`. Up is exact or overflows; down
/// is exact, rounded half to even when allowed, or refused.
fn convert_units(units: i64, exp: i32, rounding: MoneyRounding) -> Result<i64, Unconvertible> {
    let factor = 10i128
        .checked_pow(exp.unsigned_abs())
        .ok_or(Unconvertible::Overflows)?;
    let n = i128::from(units);
    let out = if exp >= 0 {
        n.checked_mul(factor).ok_or(Unconvertible::Overflows)?
    } else {
        let (q, r) = (n / factor, n % factor);
        if r == 0 {
            q
        } else {
            match rounding {
                MoneyRounding::Refuse => return Err(Unconvertible::LosesDigits),
                MoneyRounding::HalfEven => {
                    let twice = 2 * r.abs();
                    let away = twice > factor || (twice == factor && q % 2 != 0);
                    if away {
                        q + n.signum()
                    } else {
                        q
                    }
                }
            }
        }
    };
    i64::try_from(out).map_err(|_| Unconvertible::Overflows)
}

/// The chain index of the group being reverted.
async fn group_index(
    db: Db<'_>,
    space: &SpaceId,
    correlation: &CorrelationId,
) -> Result<i64, RevertFailure> {
    let rows = db
        .rows(&format!(
            "SELECT \"idx\" FROM \"$commandlog\" WHERE \"space\" = {} AND \"correlation\" = {}",
            sql_lit(&space.0),
            sql_lit(&correlation.0)
        ))
        .await
        .map_err(RevertFailure::Store)?;
    rows.first()
        .and_then(|r| r.first())
        .and_then(|c| c.as_deref())
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| RevertFailure::Store(PoolError::Db("the group has no index".into())))
}

/// The money rescales applied after the group at `idx`, from `$places`.
///
/// A rescale is after the group when the chain head it recorded for this
/// space is at or past the group: the group was committed before the
/// rescale took its table lock, so its images hold the old minor units. A
/// space with no recorded head had no group yet, so every one of its groups
/// came after.
async fn rescaled_since(db: Db<'_>, space: &SpaceId, idx: i64) -> Result<Rescaled, RevertFailure> {
    let history = crate::migrate::money_places_history(
        |sql: String| async move { db.rows(&sql).await },
        &space.0,
    )
    .await
    .map_err(RevertFailure::Store)?;
    let mut out = Rescaled::default();
    for r in history {
        if r.choice != "rescale" || r.from == r.to {
            continue;
        }
        match r.head {
            Err(()) => {
                out.unplaced.insert((r.entity, r.field));
            }
            Ok(Some(head)) if idx <= head => {
                *out.shifts.entry(r.entity.clone()).or_default() += 1;
                *out.exponents.entry((r.entity, r.field)).or_default() +=
                    i32::from(r.to) - i32::from(r.from);
            }
            Ok(_) => {}
        }
    }
    Ok(out)
}

#[cfg(test)]
mod places_tests {
    use super::*;

    #[test]
    fn up_is_exact() {
        assert_eq!(convert_units(2999, 2, MoneyRounding::Refuse), Ok(299_900));
        assert_eq!(convert_units(-5, 1, MoneyRounding::Refuse), Ok(-50));
    }

    #[test]
    fn down_refuses_lost_digits_unless_allowed() {
        assert_eq!(convert_units(2990, -1, MoneyRounding::Refuse), Ok(299));
        assert_eq!(
            convert_units(2999, -1, MoneyRounding::Refuse),
            Err(Unconvertible::LosesDigits)
        );
    }

    #[test]
    fn half_even_sends_ties_to_the_even_neighbour() {
        let r = |n, e| convert_units(n, e, MoneyRounding::HalfEven).unwrap();
        assert_eq!(r(2999, -1), 300);
        assert_eq!(r(2994, -1), 299);
        assert_eq!(r(2995, -1), 300);
        assert_eq!(r(2985, -1), 298);
        assert_eq!(r(-2985, -1), -298);
        assert_eq!(r(-2995, -1), -300);
        assert_eq!(r(-2996, -1), -300);
        assert_eq!(r(150, -2), 2);
        assert_eq!(r(250, -2), 2);
    }

    #[test]
    fn too_large_overflows() {
        assert_eq!(
            convert_units(i64::MAX / 2, 1, MoneyRounding::Refuse),
            Err(Unconvertible::Overflows)
        );
    }

    #[test]
    fn the_field_layer_wins_over_the_program_layer_over_the_default() {
        let mut p = RevertPolicy::DEFAULT;
        assert_eq!(p.rounding_for("invoices", "total"), MoneyRounding::Refuse);
        p.money_rounding = Some(MoneyRounding::HalfEven);
        assert_eq!(p.rounding_for("invoices", "total"), MoneyRounding::HalfEven);
        p.money_rounding_fields
            .insert(("invoices".into(), "total".into()), MoneyRounding::Refuse);
        assert_eq!(p.rounding_for("invoices", "total"), MoneyRounding::Refuse);
        assert_eq!(p.rounding_for("invoices", "fee"), MoneyRounding::HalfEven);
    }
}
