//! A space's attestation destination as stored, the owner's consent over
//! it, and the two reads a restore needs (`read_sink`, `reset_cursor`).
//!
//! Moved out of `crate::webhook` (2026-12-05) so `crate::undo` can move a
//! sink's cursor without naming the delivery worker, which names `undo`'s
//! neighbours back. `crate::webhook` re-exports every item here, so
//! callers keep their paths.

use ordo_commandlog::{CheckpointVerifier, SpaceId};

use crate::commandlog::bytea_of;
use crate::{sql_lit, Pool, PoolError, TxConn};

pub(crate) const SINKS: &str = "$attestsinks";

/// The domain tag inside the owner's consent signature. Distinct from every
/// other signed material in the platform, so an owner signature minted for
/// one purpose cannot be presented as another.
pub const CONSENT_DOMAIN: &str = "ordo.attest-destination/1";

/// The bytes an owner signs to nominate a destination.
///
/// ```text
/// consent := str("ordo.attest-destination/1") ‖ str(space) ‖ str(canonical-url)
/// str     := u64-BE byte-length ‖ bytes
/// ```
///
/// **The space is inside the signature**, and that is not decoration: an
/// owner who owns two spaces would otherwise be able to have one signature
/// replayed into the other, silently pointing space B's attestations at space
/// A's receiver. Length-prefixing for the reason every canonical encoding in
/// this repo gives — `("ab", "c")` and `("a", "bc")` must not collide — and
/// u64 big-endian because that is what `ordo-commandlog`'s chain encoding
/// uses and one convention is better than two.
///
/// The **secret is deliberately outside** it. The platform mints the per-sink
/// HMAC secret, so an owner cannot sign it at the moment they sign the URL,
/// and pretending otherwise would mean either a two-round ceremony or a
/// secret the owner chose — which is a worse secret.
pub fn consent_bytes(space: &SpaceId, canonical_url: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(canonical_url.len() + space.0.len() + 64);
    for part in [
        CONSENT_DOMAIN.as_bytes(),
        space.0.as_bytes(),
        canonical_url.as_bytes(),
    ] {
        out.extend_from_slice(&(part.len() as u64).to_be_bytes());
        out.extend_from_slice(part);
    }
    out
}

/// A space's attestation destination, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttestSink {
    pub space: SpaceId,
    /// The canonical `https://…` form. What the owner signed, and what the
    /// transport MAC binds.
    pub destination: String,
    /// The owner's key fingerprint, published in every payload so a receiver
    /// notices a swap.
    pub owner_key_id: String,
    /// The owner's Ed25519 public half, 64 lowercase hex.
    pub owner_key: String,
    /// The owner's signature over [`consent_bytes`].
    pub destination_sig: Vec<u8>,
    /// The per-sink HMAC secret, hex. Shown once at grant; stored because a
    /// MAC needs it at every delivery.
    pub secret: String,
    pub created_at: u64,
    /// The attestation position this sink has delivered up to. Advances only
    /// after the outbox row has committed.
    pub cursor: u64,
    /// False while `cursor` is not known: the space's own database did not
    /// answer when the destination was set. The first signing reads it
    /// (`webhook::settle_start`), and nothing is sent before.
    pub start_known: bool,
}

/// Why a destination was refused.
///
/// All of these fold into one wire class, `egress_refused`; see
/// `ordo_egress::refusal` on why a class per reason would be a
/// reconnaissance oracle. `NotSigned` is the exception worth noticing — it is
/// not an egress fact at all, it is the owner-signature check, and it reaches
/// the wire as `not_confirmed`, which `api-engine-design.md` already defines
/// as *"a refusal after the value bound correctly, made by the op because
/// what the value says is not what the op requires it to say"*. A destination
/// whose signature does not verify is exactly that.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SinkRefusal {
    /// The URL failed one of the destination pins.
    Egress(String),
    /// The owner's public key is not 64 hex characters of Ed25519.
    BadOwnerKey(String),
    /// The signature does not verify over `consent_bytes(space, canonical)`.
    NotSigned,
    /// No sink is configured for this space.
    NoSink,
}

impl std::fmt::Display for SinkRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SinkRefusal::Egress(d) => write!(f, "{d}"),
            SinkRefusal::BadOwnerKey(d) => write!(f, "the owner key is unusable: {d}"),
            SinkRefusal::NotSigned => f.write_str(
                "the destination signature does not verify under the owner key supplied; \
                 the platform stores a destination it cannot itself authorise",
            ),
            SinkRefusal::NoSink => f.write_str("this space has no attestation destination"),
        }
    }
}

impl AttestSink {
    /// Re-check the owner's signature over the stored destination.
    ///
    /// Called at setup **and immediately before every delivery**. The second
    /// call is the one that matters: it is what makes a direct edit of the
    /// `destination` column a refused delivery rather than a redirected one,
    /// and it costs one Ed25519 verification per attestation — which arrive
    /// at most once per `attest_every` commands.
    pub fn verify_destination(&self) -> Result<(), SinkRefusal> {
        let v = CheckpointVerifier::from_public_hex(&self.owner_key_id, &self.owner_key)
            .map_err(|e| SinkRefusal::BadOwnerKey(format!("{e:?}")))?;
        if v.verify(
            &consent_bytes(&self.space, &self.destination),
            &self.destination_sig,
        ) {
            Ok(())
        } else {
            Err(SinkRefusal::NotSigned)
        }
    }
}

/// Move a sink's cursor back to `to`, after a restore recorded that history
/// resumed there (R2e). Answers whether a sink was there to move.
///
/// Safe because nothing routes on it any more: since R2e `enqueue_due`
/// decides what to send from `(upto, head)` and the outbox, so the cursor is
/// the ops surface's number rather than the fan-out's. Moving it back is a
/// disclosure, not an instruction.
pub async fn reset_cursor(pool: &Pool, space: &SpaceId, to: u64) -> Result<bool, PoolError> {
    if read_sink(pool, space).await?.is_none() {
        return Ok(false);
    }
    pool.rows(&format!(
        "UPDATE \"$attestsinks\" SET \"cursor\" = {to}, \"start_known\" = true \
         WHERE \"space\" = {}",
        sql_lit(&space.0)
    ))
    .await?;
    Ok(true)
}

/// The sink for a space, if there is one.
pub async fn read_sink(pool: &Pool, space: &SpaceId) -> Result<Option<AttestSink>, PoolError> {
    let rows = pool
        .rows(&format!(
            "SELECT \"destination\", \"owner_key_id\", \"owner_key\", \"destination_sig\", \
             \"secret\", \"created_at\", \"cursor\", \"start_known\" FROM \"$attestsinks\" WHERE \"space\" = {}",
            sql_lit(&space.0)
        ))
        .await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let text = |i: usize| -> Result<String, PoolError> {
        row.get(i)
            .and_then(|c| c.clone())
            .ok_or_else(|| PoolError::Db("malformed sink row".into()))
    };
    let num = |i: usize| -> Result<u64, PoolError> {
        row.get(i)
            .and_then(|c| c.as_deref())
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| PoolError::Db("malformed sink row".into()))
    };
    Ok(Some(AttestSink {
        space: space.clone(),
        destination: text(0)?,
        owner_key_id: text(1)?,
        owner_key: text(2)?,
        destination_sig: bytea_of(row.get(3).and_then(|c| c.as_ref()))
            .ok_or_else(|| PoolError::Db("sink has no destination signature".into()))?,
        secret: text(4)?,
        created_at: num(5)?,
        cursor: num(6)?,
        start_known: text(7)? == "t",
    }))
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
