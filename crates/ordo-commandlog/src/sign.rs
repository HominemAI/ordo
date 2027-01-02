//! Checkpoint signing — Ed25519, and verification from a public key alone.
//!
//! # Why the checkpoint signer is asymmetric, and why it is not a `KeyProvider`
//!
//! `security-logging-design.md` settles what a checkpoint is *for*: a
//! verified checkpoint lets verification and pruning start mid-chain, and
//! the attestation layers publish signed heads to receivers outside the
//! deployment — a webhook endpoint, a WORM bucket, a git repository,
//! OpenTimestamps, Rekor. The doc's own obligation list names "the
//! signature format and key discovery — how a receiver obtains the
//! verifying key", and layer 1 ("client pinning") has every client checking
//! head continuity on its own. **A receiver that needs the signing key to
//! check a signature is a receiver that can forge one**, which deletes the
//! entire property. So the signature must be asymmetric, and Ed25519 is the
//! obvious choice: 32-byte public key, 64-byte deterministic signature, no
//! nonce to get wrong, verifiers in every language an SDK might ship in.
//!
//! What it replaces is worse than weak. The old `StubSigner` was a 64-bit
//! FNV-style fold with **no key input at all** — `key_id` was a text prefix
//! on the output — so anybody who could read a checkpoint could write one.
//! It is now `#[cfg(test)]`, which is the same rule F0 states for a
//! `KeyProvider` that returns plaintext: a thing that secures nothing must
//! not be *selectable* outside unit tests, because "we would never configure
//! that" is not a control.
//!
//! ## The `KeyProvider` question
//!
//! `engine-plan.md` F0 says "`Signer` implementations ride `KeyProvider`",
//! and `ordo-crypto`'s trait was rewritten to expose **operations, never key
//! material**. Two readings are defensible — add a `sign`/`verify` pair to
//! `KeyProvider`, or let the signer hold its own keypair. This is the
//! second, for three reasons that are about custody rather than convenience:
//!
//! 1. **The lifecycles are opposites.** `KeyProvider` custody is per space,
//!    epoched, rotated on every membership revocation, and *destroyable* —
//!    `destroy_epoch` is the crypto-erasure primitive. A checkpoint key
//!    destroyed is every past checkpoint unverifiable, i.e. exactly the
//!    tamper-evidence the checkpoints exist to provide, deleted by the
//!    routine operation the confidentiality keys are designed around.
//! 2. **The scopes are opposites.** Confidentiality keys are per space and
//!    must never be comparable across tenants (that is why `smk()` grew a
//!    space argument). A checkpoint key is *deployment identity*: one key,
//!    published, stable, so a receiver holding last month's attestation can
//!    still check this month's.
//! 3. **The disclosure rules are opposites.** `KeyProvider`'s contract is
//!    that key material never leaves it. The checkpoint verifying key's
//!    whole job is to leave it — it is published. Threading a "release this
//!    one, it's fine" exception through a trait whose single invariant is
//!    "nothing leaves" would be the kind of exception that later swallows
//!    the rule.
//!
//! What the parenthetical *does* bind, and what is honoured here, is the
//! injection discipline: nothing constructs a signer at a call site.
//! [`Ed25519Signer::from_env`] mirrors `LocalKeyProvider::from_env` —
//! deployment-supplied seed, refused rather than defaulted — and a
//! KMS-backed signer is a second implementation of the same trait, since
//! `sign` is the only operation the platform needs and it is exactly the
//! operation a KMS exposes.

use ed25519_dalek::{Signature, Signer as DalekSigner, SigningKey, Verifier, VerifyingKey};

use crate::store::{Checkpoint, Signer};

/// The command log's earlier public keys: `id:hex`, separated by commas.
///
/// The signing key checks the checkpoint before the one it signs, so after a
/// key change it needs the public half of the key that signed that one.
pub const EARLIER_PUBKEYS_ENV: &str = "ORDO_CHECKPOINT_EARLIER_PUBKEYS";

/// Refusals from key loading. Deliberately shapeless about *why* a seed was
/// rejected beyond its length — the operator gets the length, an attacker
/// gets nothing they did not already supply.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SignerError {
    /// The environment variable naming the key is unset.
    Missing(String),
    /// Not 64 hex characters (a 32-byte seed) / 64 hex characters (a
    /// 32-byte public key).
    BadKey(String),
}

impl std::fmt::Display for SignerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SignerError::Missing(v) => write!(
                f,
                "{v} is not set — refusing to sign checkpoints with a default key"
            ),
            SignerError::BadKey(m) => write!(f, "checkpoint key: {m}"),
        }
    }
}

impl std::error::Error for SignerError {}

/// The signing half. Holds the private seed; never hands it out.
pub struct Ed25519Signer {
    key_id: String,
    signing: SigningKey,
    /// The public keys this deployment signed with before. They verify what
    /// is already stored and sign nothing.
    earlier: Vec<CheckpointVerifier>,
}

impl Ed25519Signer {
    /// Build from a 32-byte seed the deployment supplies. The seed is the
    /// key: Ed25519 derives the scalar and the public key from it, so
    /// custody of these 32 bytes is custody of the signing identity.
    pub fn from_seed(key_id: impl Into<String>, seed: &[u8; 32]) -> Ed25519Signer {
        Ed25519Signer {
            key_id: key_id.into(),
            signing: SigningKey::from_bytes(seed),
            earlier: Vec::new(),
        }
    }

    /// The same signer, whose [`verifier`](Self::verifier) also accepts what
    /// these earlier keys signed.
    pub fn with_earlier(mut self, keys: Vec<CheckpointVerifier>) -> Ed25519Signer {
        self.earlier.extend(keys);
        self
    }

    /// Whether this deployment still accepts a key it signed with before.
    pub fn has_earlier(&self) -> bool {
        !self.earlier.is_empty()
    }

    /// Read the seed from `ORDO_CHECKPOINT_KEY` (64 hex chars) and the key
    /// id from `ORDO_CHECKPOINT_KEY_ID`.
    ///
    /// Unset is a refusal, not a default. A default checkpoint key is the
    /// same defect as a default master key: every deployment sharing it
    /// means every deployment can sign every other's history.
    pub fn from_env() -> Result<Ed25519Signer, SignerError> {
        // Or `ORDO_CHECKPOINT_KEY_FILE`, a file holding the same hex.
        let hex = ordo_env::secret("ORDO_CHECKPOINT_KEY")
            .map_err(|e| SignerError::BadKey(e.to_string()))?
            .ok_or_else(|| SignerError::Missing("ORDO_CHECKPOINT_KEY".into()))?;
        let seed = seed_from_hex(&hex)?;
        let key_id = std::env::var("ORDO_CHECKPOINT_KEY_ID")
            .map_err(|_| SignerError::Missing("ORDO_CHECKPOINT_KEY_ID".into()))?;
        let earlier =
            CheckpointVerifier::earlier_from_env(EARLIER_PUBKEYS_ENV, Some(key_id.as_str()))?;
        Ok(Ed25519Signer::from_seed(key_id, &seed).with_earlier(earlier))
    }

    /// The public half, as a receiver would hold it. This is the only key
    /// material that ever leaves, and it is meant to. It accepts the earlier
    /// keys too, so this deployment's own checks hold across a key change.
    pub fn verifier(&self) -> CheckpointVerifier {
        CheckpointVerifier {
            key_id: self.key_id.clone(),
            verifying: self.signing.verifying_key(),
            earlier: self.earlier.clone(),
        }
    }
}

impl Signer for Ed25519Signer {
    fn key_id(&self) -> &str {
        &self.key_id
    }

    fn sign(&self, bytes: &[u8]) -> Vec<u8> {
        self.signing.sign(bytes).to_bytes().to_vec()
    }

    // The trait's default `verify` is re-sign-and-compare, which is correct
    // only for MAC-shaped signers. Ed25519 signatures ARE deterministic, so
    // the default would in fact answer correctly — and it would answer
    // correctly *by holding the private key*, which is the habit this whole
    // module exists to break. Verification goes through the public key here
    // so that the signer's own verification path and a third party's are the
    // same path.
    fn verify(&self, bytes: &[u8], signature: &[u8]) -> bool {
        self.verifier().verify(bytes, signature)
    }
}

/// A key id as it is compared everywhere: spaces around it not counted, since
/// a list of ids cannot carry them.
pub fn bare_id(key_id: &str) -> &str {
    key_id.trim()
}

/// The verifying half: a key id and 32 public bytes. Everything a receiver
/// needs, and nothing that could sign.
///
/// It may hold **earlier** keys beside the current one, so that what a
/// deployment signed before it changed its key still verifies. Both signed
/// logs are checked through this one type. A signature is checked only under
/// a key held for the id it names ([`verify_named`](Self::verify_named)), and
/// one naming an id that is not held is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointVerifier {
    key_id: String,
    verifying: VerifyingKey,
    earlier: Vec<CheckpointVerifier>,
}

impl CheckpointVerifier {
    /// Build from published material: the key id the checkpoint will name,
    /// and 64 hex characters of public key.
    pub fn from_public_hex(
        key_id: impl Into<String>,
        hex: &str,
    ) -> Result<CheckpointVerifier, SignerError> {
        let bytes = hex32(hex, "public key")?;
        let verifying = VerifyingKey::from_bytes(&bytes)
            .map_err(|_| SignerError::BadKey("not a point on the curve".into()))?;
        Ok(CheckpointVerifier {
            key_id: key_id.into(),
            verifying,
            earlier: Vec::new(),
        })
    }

    /// One verifier over several keys, the first the current one. `None` for
    /// no keys. See [`joined`](Self::joined) for an id given twice.
    pub fn of(keys: Vec<CheckpointVerifier>) -> Result<Option<CheckpointVerifier>, SignerError> {
        let mut keys = keys.into_iter();
        let Some(current) = keys.next() else {
            return Ok(None);
        };
        current.joined(keys.collect()).map(Some)
    }

    /// The same verifier, accepting `keys` and the keys those accept. One id
    /// names one key: a second key under an id already held is refused, since
    /// whichever came first would hide the other. The same key given again
    /// adds nothing.
    pub fn joined(
        mut self,
        keys: Vec<CheckpointVerifier>,
    ) -> Result<CheckpointVerifier, SignerError> {
        for mut key in keys {
            let more = std::mem::take(&mut key.earlier);
            match self.named(&key.key_id) {
                None => self.earlier.push(key),
                Some(held) if held.verifying == key.verifying => {}
                Some(_) => {
                    return Err(SignerError::BadKey(format!(
                        "two different public keys are given for key id `{}`: one id names one \
                         key, so leave out the one that is wrong",
                        bare_id(&key.key_id)
                    )))
                }
            }
            self = self.joined(more)?;
        }
        Ok(self)
    }

    /// The same verifier, accepting these earlier keys too. For keys already
    /// checked against each other ([`earlier_from`](Self::earlier_from)).
    pub fn with_earlier(mut self, keys: Vec<CheckpointVerifier>) -> CheckpointVerifier {
        self.earlier.extend(keys);
        self
    }

    /// The earlier public keys the setting `var` names, for a deployment whose
    /// current key is `current`. Unset is none.
    pub fn earlier_from_env(
        var: &str,
        current: Option<&str>,
    ) -> Result<Vec<CheckpointVerifier>, SignerError> {
        CheckpointVerifier::earlier_from(var, &ordo_env::text(var).unwrap_or_default(), current)
    }

    /// [`earlier_from_env`](Self::earlier_from_env) over a value already
    /// read: `id:hex`, separated by commas, so an id holding a comma cannot
    /// be listed. An entry that does not read is refused, naming the setting:
    /// skipping it would stop the signing later, with the reason lost. So is
    /// an id given twice, or the current key's: one id names one key.
    pub fn earlier_from(
        var: &str,
        text: &str,
        current: Option<&str>,
    ) -> Result<Vec<CheckpointVerifier>, SignerError> {
        let mut keys: Vec<CheckpointVerifier> = Vec::new();
        for entry in text.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let (id, hex) = entry
                .rsplit_once(':')
                .map(|(id, hex)| (bare_id(id), hex))
                .filter(|(id, _)| !id.is_empty())
                .ok_or_else(|| {
                    SignerError::BadKey(format!(
                        "{var} takes `<key id>:<public key hex>`, separated by commas, and \
                         `{entry}` is not that"
                    ))
                })?;
            if current.is_some_and(|c| bare_id(c) == id) {
                return Err(SignerError::BadKey(format!(
                    "{var} lists key `{id}`, which is the current key's id: one id names one \
                     key, so give the new key an id of its own"
                )));
            }
            if keys.iter().any(|k| k.key_id == id) {
                return Err(SignerError::BadKey(format!(
                    "{var} lists key `{id}` twice: one id names one key"
                )));
            }
            keys.push(
                CheckpointVerifier::from_public_hex(id, hex)
                    .map_err(|e| SignerError::BadKey(format!("{var}, key `{id}`: {e}")))?,
            );
        }
        Ok(keys)
    }

    /// The current key's id.
    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    fn keys(&self) -> impl Iterator<Item = &CheckpointVerifier> {
        std::iter::once(self).chain(&self.earlier)
    }

    /// The key held for `key_id`.
    fn named(&self, key_id: &str) -> Option<&CheckpointVerifier> {
        self.keys().find(|k| k.is_current(key_id))
    }

    /// The current key by itself, the earlier ones left out.
    pub fn alone(&self) -> CheckpointVerifier {
        CheckpointVerifier {
            earlier: Vec::new(),
            ..self.clone()
        }
    }

    /// Whether any earlier key is accepted.
    pub fn has_earlier(&self) -> bool {
        !self.earlier.is_empty()
    }

    /// Whether `key_id` is the current key's id.
    pub fn is_current(&self, key_id: &str) -> bool {
        bare_id(&self.key_id) == bare_id(key_id)
    }

    /// Every id held, the current one first.
    pub fn key_ids(&self) -> Vec<&str> {
        self.keys().map(|k| k.key_id.as_str()).collect()
    }

    /// Every key held, the current one first, as `<key id>:<public key hex>`.
    pub fn public_keys(&self) -> Vec<String> {
        let one = |k: &CheckpointVerifier| format!("{}:{}", k.key_id, k.public_hex());
        self.keys().map(one).collect()
    }

    /// Whether a key is held for `key_id`. A signature naming one that is not
    /// cannot be read, which is a different finding from a wrong one.
    pub fn holds(&self, key_id: &str) -> bool {
        self.named(key_id).is_some()
    }

    /// Check a signature that says `key_id` made it, under the key held for
    /// that id and no other.
    pub fn verify_named(&self, key_id: &str, bytes: &[u8], signature: &[u8]) -> bool {
        self.named(key_id)
            .is_some_and(|k| k.verify(bytes, signature))
    }

    /// The published form — what goes in a key-discovery document.
    pub fn public_hex(&self) -> String {
        hex_of(self.verifying.as_bytes())
    }

    /// Raw signature check over arbitrary bytes, under the current key.
    pub fn verify(&self, bytes: &[u8], signature: &[u8]) -> bool {
        let Ok(sig) = <[u8; 64]>::try_from(signature) else {
            return false;
        };
        self.verifying
            .verify(bytes, &Signature::from_bytes(&sig))
            .is_ok()
    }

    /// Check a checkpoint end to end: the key it names must be one we
    /// hold, and the signature must cover the space, position, head and
    /// instant it claims.
    ///
    /// The key-id check is not decoration. Without it a checkpoint signed by
    /// key A verifies under a verifier for key A even though the checkpoint
    /// says "B" — so a receiver that trusts B would accept an A-signed
    /// marker the moment it happened to be handed A's public key. Key
    /// discovery is part of verification, so the binding is checked here.
    ///
    /// A door's head pin ([`Checkpoint::PIN_TIME`]) is no checkpoint, however
    /// good its signature.
    pub fn verify_checkpoint(&self, cp: &Checkpoint) -> bool {
        cp.at != Checkpoint::PIN_TIME
            && self.verify_named(
                &cp.key_id,
                &Checkpoint::signed_bytes(&cp.space, cp.upto, cp.head, cp.at),
                &cp.signature,
            )
    }
}

fn seed_from_hex(hex: &str) -> Result<[u8; 32], SignerError> {
    hex32(hex, "seed")
}

fn hex32(hex: &str, what: &str) -> Result<[u8; 32], SignerError> {
    let hex = hex.trim();
    if hex.len() != 64 {
        return Err(SignerError::BadKey(format!(
            "{what} must be 64 hex characters (32 bytes), got {}",
            hex.len()
        )));
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
            .map_err(|_| SignerError::BadKey(format!("{what} is not hexadecimal")))?;
    }
    Ok(out)
}

fn hex_of(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

#[cfg(test)]
mod vectors {
    use super::*;

    /// RFC 8032 section 7.1, tests 1 and 2. Ed25519 is deterministic, so a
    /// dependency upgrade that moved a public key or a signature would move
    /// every stored key and break the command log chain. This pins both.
    #[test]
    fn signing_matches_the_rfc_8032_vectors() {
        let cases: [(&str, &str, &[u8], &str); 2] = [
            (
                "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
                "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
                b"",
                "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
            ),
            (
                "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
                "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
                &[0x72],
                "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
            ),
        ];
        for (seed, public, msg, sig) in cases {
            let signer = Ed25519Signer::from_seed("k", &seed_from_hex(seed).unwrap());
            assert_eq!(signer.verifier().public_hex(), public);
            let signed = Signer::sign(&signer, msg);
            assert_eq!(hex_of(&signed), sig);
            let verifier = CheckpointVerifier::from_public_hex("k", public).unwrap();
            assert!(verifier.verify(msg, &signed));
        }
    }

    /// One id names one key, whoever gives them and however it is spaced.
    #[test]
    fn two_keys_under_one_id_are_refused_and_one_key_twice_is_one_key() {
        let key = |id: &str, byte: u8| Ed25519Signer::from_seed(id, &[byte; 32]).verifier();
        let of = CheckpointVerifier::of;
        assert_eq!(of(vec![]).unwrap(), None);
        let same = of(vec![key("a", 1), key("b", 2), key(" a ", 1)]).unwrap();
        assert_eq!(same.unwrap().key_ids(), ["a", "b"]);
        for second in ["a", " a"] {
            let e = of(vec![key("a", 1), key(second, 2)]).expect_err("which one?");
            assert!(e.to_string().contains("`a`"), "{e}");
        }
        // Inside what is joined, too.
        let list = key("b", 2).with_earlier(vec![key("a", 3)]);
        assert!(key("a", 1).joined(vec![list]).is_err());
        assert!(key(" a", 1).is_current("a "));
    }
}
