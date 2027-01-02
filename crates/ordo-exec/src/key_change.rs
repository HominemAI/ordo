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
//! So signing goes on without the earlier key, and where a log begins is
//! vouched for. A checkpoint no such entry names still needs the key that
//! signed it: otherwise write access to the database would be enough to
//! choose where a log begins.
//!
//! How an entry names a checkpoint, and where a log keeps its entries, is
//! each log's own ([`SignedLog`]). The rules are here.

use ordo_commandlog::{ChainHash, CheckpointVerifier};

use crate::PoolError;

/// A signed checkpoint of either log.
pub(crate) trait Marker {
    fn upto(&self) -> u64;
    fn head(&self) -> ChainHash;
    fn key_id(&self) -> &str;
    fn verifies(&self, verifier: &CheckpointVerifier) -> bool;
}

/// The part of a log these rules read.
pub(crate) trait SignedLog {
    type Marker: Marker;
    /// Whether the entry `cp` was signed over is stored with its head.
    async fn holds_head(&self, cp: &Self::Marker) -> Result<bool, PoolError>;
    /// Whether a key-change entry before index `before` names `cp`.
    async fn names(&self, cp: &Self::Marker, before: u64) -> Result<bool, PoolError>;
}

/// How an entry spells a checkpoint: its position and head.
pub(crate) fn spelling(cp: &impl Marker) -> String {
    format!("{}:{}", cp.upto(), cp.head())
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
    Ok(log.holds_head(last).await? && log.names(cp, last.upto()).await?)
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
    // The base's own entry is gone, so its head is the first link's to
    // confirm, and the caller has.
    for (cp, is_base) in base
        .into_iter()
        .map(|cp| (cp, true))
        .chain(latest.into_iter().map(|cp| (cp, false)))
    {
        if cp.key_id() != verifier.key_id()
            && cp.verifies(verifier)
            && out.last().is_none_or(|seen| seen.upto() != cp.upto())
            && (is_base || log.holds_head(&cp).await?)
            && !log.names(&cp, end).await?
        {
            out.push(cp);
        }
    }
    Ok(out)
}

/// The checkpoints that keep a key other than `current` needed for signing
/// and pruning: the newest, and the one a pruned log begins at unless an
/// entry the current key signed names it.
pub(crate) async fn needing<L: SignedLog>(
    log: &L,
    base: Option<L::Marker>,
    latest: Option<L::Marker>,
    current: &str,
) -> Result<Vec<L::Marker>, PoolError> {
    let Some(latest) = latest else {
        return Ok(Vec::new());
    };
    let signed = latest.key_id() == current;
    let mut out = Vec::new();
    if let Some(cp) = base.filter(|b| b.upto() != latest.upto() && b.key_id() != current) {
        if !signed || !log.names(&cp, latest.upto()).await? {
            out.push(cp);
        }
    }
    if !signed {
        out.push(latest);
    }
    Ok(out)
}
