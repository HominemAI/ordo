//! The verifying keys of the signed streams, and the time they are signed at.

use super::flags::Flags;
use ordo_commandlog::{CheckpointVerifier, Timestamp};

/// Where one signed log's verifying keys are given.
struct KeyNames {
    id_flag: &'static str,
    key_flag: &'static str,
    id_env: &'static str,
    key_env: &'static str,
    earlier_env: &'static str,
}

const COMMAND_LOG: KeyNames = KeyNames {
    id_flag: "--key-id",
    key_flag: "--public-key",
    id_env: "ORDO_CHECKPOINT_KEY_ID",
    key_env: "ORDO_CHECKPOINT_PUBKEY",
    earlier_env: ordo_commandlog::sign::EARLIER_PUBKEYS_ENV,
};

const SECURITY_LOG: KeyNames = KeyNames {
    id_flag: "--security-key-id",
    key_flag: "--security-public-key",
    id_env: ordo_secevent::SECURITY_KEY_ID_ENV,
    key_env: ordo_secevent::SECURITY_PUBKEY_ENV,
    earlier_env: ordo_secevent::SECURITY_EARLIER_PUBKEYS_ENV,
};

/// The verifying keys of one log, from flags or from the published
/// environment, as one verifier.
///
/// Both halves are required together. A key id without a key cannot check
/// a signature, and a key without an id cannot check that the signature is
/// the one this receiver was told to expect: `verify_named` binds the two.
///
/// **Flags repeat and pair up in order**, so two keys are two
/// `<id flag> <key flag>` pairs, and a mismatched count is a usage error
/// rather than a silent pairing of the wrong id to the wrong key, which would
/// verify nothing and report tampering. One flag alone takes its other half
/// from the environment. With no flag, the environment names the current key
/// and the earlier ones.
fn verifier_from(f: &Flags, n: &KeyNames) -> Result<Option<CheckpointVerifier>, String> {
    let mut ids: Vec<String> = f
        .all_values(n.id_flag)
        .iter()
        .map(|v| v.to_string())
        .collect();
    let mut hexes: Vec<String> = f
        .all_values(n.key_flag)
        .iter()
        .map(|v| v.to_string())
        .collect();
    let no_flags = ids.is_empty() && hexes.is_empty();
    if ids.is_empty() && hexes.len() <= 1 {
        ids.extend(std::env::var(n.id_env).ok());
    }
    if hexes.is_empty() && ids.len() <= 1 {
        hexes.extend(std::env::var(n.key_env).ok());
    }
    match (ids.len(), hexes.len()) {
        (1, 0) => {
            return Err(format!(
                "`{}` was given without `{}`",
                n.id_flag, n.key_flag
            ))
        }
        (0, 1) => {
            return Err(format!(
                "`{}` was given without `{}`",
                n.key_flag, n.id_flag
            ))
        }
        (i, h) if i != h => {
            return Err(format!(
                "`{}` was given {i} time(s) and `{}` {h} — they pair up in order, so each key \
                 needs both",
                n.id_flag, n.key_flag
            ))
        }
        _ => {}
    }
    let mut keys = ids
        .into_iter()
        .zip(&hexes)
        .map(|(id, hex)| CheckpointVerifier::from_public_hex(id, hex))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    if no_flags {
        keys.extend(
            CheckpointVerifier::earlier_from_env(
                n.earlier_env,
                keys.first().map(CheckpointVerifier::key_id),
            )
            .map_err(|e| e.to_string())?,
        );
    }
    CheckpointVerifier::of(keys).map_err(|e| format!("`{}` and `{}`: {e}", n.id_flag, n.key_flag))
}

/// The command log's verifying keys.
pub(super) fn verifier(f: &Flags) -> Result<Option<CheckpointVerifier>, String> {
    verifier_from(f, &COMMAND_LOG)
}

/// The **security** stream's verifying keys, which are different keys from
/// the command chain's on purpose.
///
/// `ordo_secevent::store`'s own doc gives the reason: if one key signed both
/// artifacts, *"compromising the key that signs routine domain attestations
/// is also the ability to forge the record of the compromise"*. So this
/// reads its own flags and its own variables, and `--key-id` is never
/// silently reused for it: a verifier handed the wrong key must say so
/// rather than report a green stream it checked under a key that could not
/// have signed it.
pub(super) fn security_verifier(f: &Flags) -> Result<Option<CheckpointVerifier>, String> {
    // One half alone in the environment is the signing side's own pair, and
    // is no verifying key. It has never been an error for this log.
    let half = f.all_values(SECURITY_LOG.id_flag).is_empty()
        && f.all_values(SECURITY_LOG.key_flag).is_empty()
        && std::env::var(SECURITY_LOG.id_env).is_ok()
            != std::env::var(SECURITY_LOG.key_env).is_ok();
    if half {
        return Ok(None);
    }
    verifier_from(f, &SECURITY_LOG)
}

/// What the clock says, or that it is wrong: a signature and a record both
/// carry the time, and 1970 is no time for either.
pub(super) fn now() -> Result<Timestamp, String> {
    read_clock(std::time::SystemTime::now())
}

fn read_clock(now: std::time::SystemTime) -> Result<Timestamp, String> {
    let secs = now
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    match Timestamp(secs) {
        ordo_commandlog::Checkpoint::PIN_TIME => {
            Err("this machine's clock says 1970-01-01 or earlier, so it is wrong. Set it and run this again\n".into())
        }
        at => Ok(at),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clock_at_or_before_the_epoch_is_refused() {
        let epoch = std::time::UNIX_EPOCH;
        let secs = std::time::Duration::from_secs;
        for wrong in [epoch, epoch - secs(5)] {
            assert!(read_clock(wrong).unwrap_err().contains("clock"));
        }
        assert_eq!(read_clock(epoch + secs(7)), Ok(Timestamp(7)));
    }
}
