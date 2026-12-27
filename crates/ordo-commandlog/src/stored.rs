//! Reading a log that a newer Ordo may have written to
//! (`docs/plan-command-log-compat.md`, option B).
//!
//! Two questions, kept apart:
//!
//! - **Integrity**: are these the bytes that were appended? Answered by
//!   `SHA-256(prev ‖ stored bytes)` and nothing else. The bytes are never
//!   decoded and encoded again to be hashed: a form this Ordo does not
//!   know has no encoding here, so that would break the chain at an entry
//!   nobody touched.
//! - **Understanding**: what do the bytes mean? Needs a decoder that knows
//!   every form in them. An entry it cannot read is kept whole and counted,
//!   and an act that needs its meaning is refused with [`NewerForm`].
//!
//! [`verify_rows`] is the one walk. The security stream calls it with its
//! own reader.

use crate::chain::{
    decode, encode_group, hash_bytes, read_header, ChainHash, DecodeError, TamperAt, TamperKind,
};
use crate::command::{Actor, CommandGroup, CorrelationId, SpaceId, UnknownActor};

/// The part of an entry this Ordo does not know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnknownForm {
    /// The entry decoded, and its actor is a form this Ordo does not know.
    Actor(UnknownActor),
    /// The entry did not decode, for this reason.
    Encoding(DecodeError),
}

/// An entry holds a form this Ordo does not know, so an act that needs the
/// entry's meaning is refused.
///
/// The one error for that, in the command log and the security stream
/// alike. It is not a finding of tampering: that is [`TamperAt`], and only
/// verification decides it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewerForm {
    /// The entry, in words: ``command group `grp_1` ``.
    pub entry: String,
    pub form: UnknownForm,
}

impl std::fmt::Display for NewerForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} holds a form this version of Ordo does not know (",
            self.entry
        )?;
        match &self.form {
            UnknownForm::Actor(a) => write!(f, "the actor `{a}`")?,
            UnknownForm::Encoding(e) => write!(f, "{e}")?,
        }
        f.write_str(
            "). Nothing was changed. If a newer Ordo wrote it, run that version or a later \
             one and try again; if none has run here, run `ordo verify`",
        )
    }
}

impl std::error::Error for NewerForm {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.form {
            UnknownForm::Actor(_) => None,
            UnknownForm::Encoding(e) => Some(e),
        }
    }
}

/// A group that did not decode, kept as the bytes that were stored.
///
/// Its correlation id and actor are read from those bytes, which are
/// hashed, and not from the table's plain columns, which are not. The actor
/// is a string and never an [`Actor`]: a group this Ordo cannot read must
/// not pass for a known one, such as a `system:restore` marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpaqueGroup {
    correlation: CorrelationId,
    actor: String,
    bytes: Vec<u8>,
    cause: DecodeError,
}

impl OpaqueGroup {
    pub fn correlation(&self) -> &CorrelationId {
        &self.correlation
    }

    /// The attribution as written, for display only.
    pub fn actor(&self) -> &str {
        &self.actor
    }

    /// Exactly the stored bytes.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn cause(&self) -> &DecodeError {
        &self.cause
    }

    pub fn newer_form(&self) -> NewerForm {
        NewerForm {
            entry: group_name(&self.correlation),
            form: UnknownForm::Encoding(self.cause.clone()),
        }
    }
}

/// A stored group: understood, or kept whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredGroup {
    Known(Box<CommandGroup>),
    Opaque(OpaqueGroup),
}

impl StoredGroup {
    /// The stored bytes again: the encoding of a group that decoded, the
    /// bytes themselves for one that did not.
    pub fn encode(&self) -> Vec<u8> {
        match self {
            StoredGroup::Known(g) => encode_group(g),
            StoredGroup::Opaque(o) => o.bytes.clone(),
        }
    }

    /// What this Ordo does not know in the group, if anything.
    pub fn newer_form(&self) -> Option<NewerForm> {
        match self {
            StoredGroup::Known(g) => g.newer_form(),
            StoredGroup::Opaque(o) => Some(o.newer_form()),
        }
    }

    /// The group, for an act that needs all of its meaning.
    pub fn understood(&self) -> Result<&CommandGroup, NewerForm> {
        match self {
            StoredGroup::Known(g) => g.newer_form().map_or(Ok(&**g), Err),
            StoredGroup::Opaque(o) => Err(o.newer_form()),
        }
    }
}

impl CommandGroup {
    /// What this Ordo does not know in a group that decoded: today, only
    /// its actor can be such a form.
    pub fn newer_form(&self) -> Option<NewerForm> {
        match &self.actor {
            Actor::Unknown(a) => Some(NewerForm {
                entry: group_name(&self.correlation),
                form: UnknownForm::Actor(a.clone()),
            }),
            _ => None,
        }
    }
}

fn group_name(correlation: &CorrelationId) -> String {
    format!("command group `{}`", correlation.0)
}

/// Read a stored group, keeping one this Ordo cannot decode.
///
/// Kept, as a form a newer Ordo wrote: a group that read well up to a tag no
/// version up to this one has, in a place where tags are added (a value, a
/// command kind, a restore source, a backfill kind, a trailer). Everything
/// else that fails stays an error, because a known tag never changes its
/// shape. An actor form with a tag of its own does not fail at all.
///
/// Reading does not check integrity. Bytes that fail to decode are "newer"
/// only once [`verify_stored_from`] has hashed them.
pub fn read_group(bytes: &[u8]) -> Result<StoredGroup, DecodeError> {
    let cause = match decode(bytes) {
        Ok(g) => return Ok(StoredGroup::Known(Box::new(g))),
        Err(refused) if refused.newer => refused.error,
        Err(refused) => return Err(refused.error),
    };
    let (correlation, actor) = read_header(bytes)?;
    Ok(StoredGroup::Opaque(OpaqueGroup {
        correlation,
        actor,
        bytes: bytes.to_vec(),
        cause,
    }))
}

/// One row of a chain as the database holds it. `body` is the hashed bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRow {
    pub prev: ChainHash,
    pub hash: ChainHash,
    pub body: Vec<u8>,
}

/// A slice whose every link and hash holds.
///
/// `newer` is not a failure and must not be read as "all clear" either: a
/// caller says how many entries it could check and not understand.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct Intact {
    pub checked: usize,
    /// The last entry's hash, or the anchor of an empty slice: the next
    /// slice's anchor.
    pub head: ChainHash,
    /// Each entry holding a form this Ordo does not know, by its index in
    /// the full chain.
    pub newer: Vec<(usize, NewerForm)>,
}

impl Intact {
    /// Add this slice's findings to a walk's running count.
    pub fn tally(self, unread: &mut Unread) {
        for (index, form) in self.newer {
            unread.add(index, form);
        }
    }
}

/// The entries of a walk that hold a form this Ordo does not know: how
/// many, and the first. Bounded, whatever the length of the chain.
///
/// Their bytes are the ones the chain hashed. Nothing here says what they
/// mean, so nothing here vouches for them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Unread {
    pub count: usize,
    pub first: Option<(usize, NewerForm)>,
}

impl Unread {
    pub fn add(&mut self, index: usize, form: NewerForm) {
        self.count += 1;
        self.first.get_or_insert((index, form));
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
}

/// Verify a slice over its stored bytes, against an explicit anchor. Same
/// anchor and index rules as [`crate::chain::verify_chain_from`]. The order
/// is link, hash, then reading; the first failure is returned.
pub fn verify_stored_from(
    space: &SpaceId,
    rows: &[StoredRow],
    anchor: ChainHash,
    base_index: usize,
) -> Result<Intact, TamperAt> {
    verify_rows(space, rows, anchor, base_index, |_, body| {
        Ok(read_canonical(body)?.newer_form())
    })
}

/// [`read_group`] for a body whose hash held, with the finding a verifier
/// reports when the bytes are no group, or a second spelling of one.
pub fn read_canonical(body: &[u8]) -> Result<StoredGroup, TamperKind> {
    let stored = read_group(body).map_err(|_| TamperKind::Unreadable)?;
    if stored.encode() != body {
        return Err(TamperKind::NotCanonical);
    }
    Ok(stored)
}

/// The walk behind [`verify_stored_from`] and the security stream's own.
///
/// `read` is given a body and its index. It answers with the form it did
/// not know, if any, or with why the bytes are no entry at all. What it says
/// counts only when the walk returns `Ok`, since it is also asked about a
/// body whose hash did not hold, to name the finding.
pub fn verify_rows(
    space: &SpaceId,
    rows: &[StoredRow],
    anchor: ChainHash,
    base_index: usize,
    mut read: impl FnMut(usize, &[u8]) -> Result<Option<NewerForm>, TamperKind>,
) -> Result<Intact, TamperAt> {
    let mut head = anchor;
    let mut newer = Vec::new();
    for (offset, row) in rows.iter().enumerate() {
        let index = base_index + offset;
        let bad = |kind| TamperAt {
            space: space.clone(),
            index,
            kind,
        };
        if row.prev != head {
            return Err(bad(TamperKind::BrokenLink));
        }
        if hash_bytes(row.prev, &row.body) != row.hash {
            // Bytes that are no entry at all are named as that, the more
            // telling of the two findings.
            return Err(bad(match read(index, &row.body) {
                Err(TamperKind::Unreadable) => TamperKind::Unreadable,
                _ => TamperKind::HashMismatch,
            }));
        }
        if let Some(form) = read(index, &row.body).map_err(bad)? {
            newer.push((index, form));
        }
        head = row.hash;
    }
    Ok(Intact {
        checked: rows.len(),
        head,
        newer,
    })
}
