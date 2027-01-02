//! A changed checkpoint key, for the two signed logs alike.
//!
//! **Nothing an earlier key signed is signed again** (owner, 2026-09-26
//! `secevent-key-rotation`, and 2027-01-01 for the command log): a new key
//! that could restate the past would have authority over the old record.
//! Instead the log gets one entry that says the key changed and names the
//! checkpoints the earlier key signed last: the newest, and the one a pruned
//! log begins at. The current key signs the head that entry makes. The entry
//! is written only while the earlier key is accepted and the checkpoints
//! verify under it.
//!
//! **Nobody else may write one.** Whoever can write to the database can append
//! an entry that looks like ours, and the next signature would cover it. So
//! before a log is signed, every checkpoint an unsigned key-change entry names
//! has to be stored and to verify under an accepted key ([`unvouched`]);
//! otherwise nothing is signed, and the refusal says which.
//!
//! The entry is committed before its head is signed. A signature that then
//! fails leaves the entry, and the next pass finds it and signs.
//!
//! So signing goes on without the earlier key, and where a log begins is
//! vouched for. A checkpoint no such entry names still needs the key that
//! signed it: otherwise write access to the database would be enough to
//! choose where a log begins.
//!
//! How an entry names a checkpoint, and where a log keeps its entries, is
//! each log's own ([`SignedLog`]). The rules are here.

use ordo_commandlog::{ChainHash, CheckpointVerifier, Timestamp};

use crate::PoolError;

/// A signed checkpoint of either log.
pub(crate) trait Marker {
    fn upto(&self) -> u64;
    fn head(&self) -> ChainHash;
    fn at(&self) -> Timestamp;
    fn key_id(&self) -> &str;
    fn verifies(&self, verifier: &CheckpointVerifier) -> bool;
}

/// The part of a log these rules read.
pub(crate) trait SignedLog {
    type Marker: Marker;
    /// Whether the entry `cp` was signed over is stored with its head.
    async fn holds_head(&self, cp: &Self::Marker) -> Result<bool, PoolError>;
    /// Whether a key-change entry before index `before` names `cp`.
    ///
    /// **Not the whole log is searched**, which may hold millions of entries.
    /// The head an entry makes is signed right after it, so one that is signed
    /// is among the last [`NEAR`] below some checkpoint after `cp`, and one
    /// that is not signed yet is at `unsigned` or after. An entry that others
    /// pushed further down counts as missing: the log is given another.
    async fn names(&self, cp: &Self::Marker, unsigned: u64, before: u64)
        -> Result<bool, PoolError>;
    /// The checkpoints stored at position `upto`.
    async fn stored_at(&self, upto: u64) -> Result<Vec<Self::Marker>, PoolError>;
}

/// How many entries below a checkpoint [`SignedLog::names`] reads: room for
/// what others append between a key-change entry and its signature.
pub(crate) const NEAR: u64 = 16;

/// How many entries one statement searches, so that no search of a long log
/// reaches the statement timeout.
pub(crate) const SEARCHED_AT_ONCE: u64 = 50_000;

/// How an entry spells a checkpoint: all that its signature covers, which is
/// its position, head and time.
pub(crate) fn spelling(cp: &impl Marker) -> String {
    format!("{}:{}:{}", cp.upto(), cp.head(), cp.at().0)
}

/// The first of `named`, the checkpoints unsigned key-change entries name,
/// that is not stored or does not verify under an accepted key. Signing over
/// it would vouch for a checkpoint nobody checked.
pub(crate) async fn unvouched<L: SignedLog>(
    log: &L,
    named: &[String],
    verifier: &CheckpointVerifier,
) -> Result<Option<String>, PoolError> {
    for name in named {
        let upto = name.split(':').next().and_then(|n| n.parse().ok());
        let stored = match upto {
            Some(upto) => log.stored_at(upto).await?,
            None => Vec::new(),
        };
        if !stored
            .iter()
            .any(|cp| spelling(cp) == *name && cp.verifies(verifier))
        {
            return Ok(Some(name.clone()));
        }
    }
    Ok(None)
}

/// Why a log with such an entry is not signed. `setting` lists earlier keys.
pub(crate) fn unvouched_why(name: &str, setting: &str) -> String {
    format!(
        "an entry no checkpoint covers yet says the signing key was changed and names the \
         checkpoint `{name}` (position, head, time), which is not stored or does not verify \
         under an accepted key. If this deployment wrote the entry, add the key that signed \
         that checkpoint to {setting}. If it did not, someone with write access to the \
         database did: restore the database to before the entry, then record the restore with \
         `ordo restore --record`"
    )
}

/// Whether `cp` may be relied on: it verifies, or its key is not accepted any
/// more and a key-change entry, under a checkpoint that does verify, names
/// it. The caller recomputes the log from `cp` to `latest`.
pub(crate) async fn vouched<L: SignedLog>(
    log: &L,
    cp: &L::Marker,
    latest: Option<&L::Marker>,
    verifier: &CheckpointVerifier,
) -> Result<bool, PoolError> {
    if verifier.holds(cp.key_id()) {
        return Ok(cp.verifies(verifier));
    }
    let Some(last) = latest.filter(|last| last.upto() > cp.upto() && last.verifies(verifier))
    else {
        return Ok(false);
    };
    Ok(log.holds_head(last).await? && log.names(cp, last.upto(), last.upto()).await?)
}

/// The checkpoints among `base` and `latest` that a key-change entry has to
/// name before the key they verify under is gone. `end` is the log's length.
pub(crate) async fn to_name<L: SignedLog>(
    log: &L,
    base: Option<L::Marker>,
    latest: Option<L::Marker>,
    verifier: &CheckpointVerifier,
    end: u64,
) -> Result<Vec<L::Marker>, PoolError> {
    let mut out: Vec<L::Marker> = Vec::new();
    let unsigned = latest.as_ref().map_or(0, Marker::upto);
    // The base's own entry is gone, so its head is the first link's to
    // confirm, and the caller has.
    for (cp, is_base) in base
        .into_iter()
        .map(|cp| (cp, true))
        .chain(latest.into_iter().map(|cp| (cp, false)))
    {
        if !verifier.is_current(cp.key_id())
            && cp.verifies(verifier)
            && out.last().is_none_or(|seen| seen.upto() != cp.upto())
            && (is_base || log.holds_head(&cp).await?)
            && !log.names(&cp, unsigned, end).await?
        {
            out.push(cp);
        }
    }
    Ok(out)
}

/// The checkpoints that keep a key other than `current` needed for signing
/// and pruning: the newest, and the one a pruned log begins at unless an
/// entry the current key signed names it. By the signature and not the id:
/// another key under the current one's id is not the current key. With no
/// current key, every checkpoint counts.
pub(crate) async fn needing<L: SignedLog>(
    log: &L,
    base: Option<L::Marker>,
    latest: Option<L::Marker>,
    current: Option<&CheckpointVerifier>,
) -> Result<Vec<L::Marker>, PoolError> {
    let Some(latest) = latest else {
        return Ok(Vec::new());
    };
    let current = current.map(CheckpointVerifier::alone);
    let is_current = |cp: &L::Marker| current.as_ref().is_some_and(|key| cp.verifies(key));
    let signed = is_current(&latest);
    let mut out = Vec::new();
    if let Some(cp) = base.filter(|b| b.upto() != latest.upto() && !is_current(b)) {
        if !signed || !log.names(&cp, latest.upto(), latest.upto()).await? {
            out.push(cp);
        }
    }
    if !signed {
        out.push(latest);
    }
    Ok(out)
}
