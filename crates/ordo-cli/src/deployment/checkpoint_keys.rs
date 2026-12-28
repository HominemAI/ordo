//! The verifying keys of the signed streams, and the time they are signed at.

use super::flags::Flags;
use ordo_commandlog::{CheckpointVerifier, Timestamp};

/// The verifying key, from flags or from the published environment.
///
/// Both halves are required together. A key id without a key cannot check
/// a signature, and a key without an id cannot check that the signature is
/// the one this receiver was told to expect — `verify_checkpoint` binds the
/// two, because a checkpoint that says "signed by B" must not pass under
/// A's public key just because A's key was the one to hand.
pub(super) fn verifier(f: &Flags) -> Result<Option<CheckpointVerifier>, String> {
    let id = f
        .named
        .get("--key-id")
        .cloned()
        .or_else(|| std::env::var("ORDO_CHECKPOINT_KEY_ID").ok());
    let hex = f
        .named
        .get("--public-key")
        .cloned()
        .or_else(|| std::env::var("ORDO_CHECKPOINT_PUBKEY").ok());
    match (id, hex) {
        (None, None) => Ok(None),
        (Some(id), Some(hex)) => CheckpointVerifier::from_public_hex(id, &hex)
            .map(Some)
            .map_err(|e| e.to_string()),
        (Some(_), None) => Err("`--key-id` was given without `--public-key`".into()),
        (None, Some(_)) => Err("`--public-key` was given without `--key-id`".into()),
    }
}

/// The **security** stream's verifying key, which is a different key from
/// the command chain's on purpose.
///
/// `ordo_secevent::store`'s own doc gives the reason: if one key signed both
/// artifacts, *"compromising the key that signs routine domain attestations
/// is also the ability to forge the record of the compromise"*. So this
/// reads its own flags and its own variables, and `--key-id` is never
/// silently reused for it — a verifier handed the wrong key must say so
/// rather than report a green stream it checked under a key that could not
/// have signed it.
pub(super) fn security_verifiers(f: &Flags) -> Result<Vec<CheckpointVerifier>, String> {
    let ids = f.all_values("--security-key-id");
    let hexes = f.all_values("--security-public-key");
    if ids.is_empty() && hexes.is_empty() {
        // The environment form, which carries one key and is the ordinary
        // single-key deployment.
        return match (
            std::env::var(ordo_secevent::SECURITY_KEY_ID_ENV).ok(),
            std::env::var(ordo_secevent::SECURITY_PUBKEY_ENV).ok(),
        ) {
            (Some(id), Some(hex)) => CheckpointVerifier::from_public_hex(id, &hex)
                .map(|v| vec![v])
                .map_err(|e| e.to_string()),
            _ => Ok(Vec::new()),
        };
    }
    // **Paired by position**, so two keys are two `--security-key-id
    // <id> --security-public-key <hex>` pairs and a mismatched count is a
    // usage error rather than a silent pairing of the wrong id to the wrong
    // key — which would verify nothing and report tampering.
    if ids.len() != hexes.len() {
        return Err(format!(
            "`--security-key-id` was given {} time(s) and `--security-public-key` {} — they \
             pair up in order, so each key needs both",
            ids.len(),
            hexes.len()
        ));
    }
    let mut out = Vec::with_capacity(ids.len());
    for (id, hex) in ids.into_iter().zip(hexes) {
        out.push(
            CheckpointVerifier::from_public_hex(id.to_string(), hex).map_err(|e| e.to_string())?,
        );
    }
    Ok(out)
}

pub(super) fn now() -> Timestamp {
    Timestamp(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    )
}
