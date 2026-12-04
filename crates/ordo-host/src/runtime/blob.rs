//! The blob store binding: `ORDO_BLOB_STORE`, whether a program needs one,
//! and the shared signer.

use std::sync::Arc;

use super::config::{BlobBinding, BootRefusal};

// ── the blob store ───────────────────────────────────────────────────────

/// Where a deployment's blob bytes go: `ORDO_BLOB_STORE`.
///
/// Two forms, and the selector is explicit for the same reason
/// `ORDO_KEY_PROVIDER` is — a deployment that meant S3 and mistyped must
/// get a refusal, never a silent demotion to a directory on the pod's
/// ephemeral disk:
///
/// ```text
/// ORDO_BLOB_STORE=s3            # binding from ORDO_BLOB_S3_* (S3Config::from_env)
/// ORDO_BLOB_STORE=fs:/var/lib/ordo/blobs
/// ```
///
/// **`fs:` needs `ORDO_DEV_UNSAFE_BLOB_STORE=1`.** `FsStore`'s own module
/// doc asks for exactly this and says why: a filesystem has no durability
/// story anybody has written down, so it is a test double and *"a
/// deployment configuration naming it outside dev mode refuses to boot with
/// the reason, exactly as `LocalKeyProvider::from_env` refuses a default
/// master key."* The authority is [`ordo_blob::BlobStore::production_ready`]
/// rather than the scheme string, so a future binding that answers `false`
/// inherits the rule without anybody remembering to add it.
///
/// **A second dev flag rather than reusing `ORDO_DEV_UNSAFE_TEST_KEYS`.**
/// They unsafe different things and a deployment can legitimately want one
/// without the other: a self-host laptop running a real local master key is
/// not a deployment that agreed to put customer files on a filesystem. One
/// flag unlocking both would hand an operator who asked for the first the
/// second in silence, which is the failure the explicit selector exists to
/// prevent.
///
/// **Unset is not a refusal here.** Whether a store is *needed* is a
/// question about the program — see [`blob_needed`] — and the program lives
/// in the database. This function decides syntax and credentials, both pure
/// environment reads, so a typo still refuses in milliseconds.
pub fn blob_from_env() -> Result<Option<BlobBinding>, BootRefusal> {
    let Ok(spec) = std::env::var("ORDO_BLOB_STORE") else {
        return Ok(None);
    };
    let spec = spec.trim();
    if spec.is_empty() {
        return Ok(None);
    }
    let bad = |detail: String| BootRefusal::Invalid {
        var: "ORDO_BLOB_STORE",
        detail,
    };
    let (store, label, own): (
        Arc<dyn ordo_blob::BlobStore>,
        String,
        Option<crate::bucket_ops::OwnStore>,
    ) = match spec {
        "s3" => {
            let cfg = ordo_blob::S3Config::from_env().map_err(|e| bad(e.to_string()))?;
            let label = format!("s3 {}/{}", cfg.endpoint.host, cfg.bucket);
            let own = crate::bucket_ops::OwnStore::at_host(&cfg.endpoint.host, &cfg.bucket);
            (ordo_blob::S3Store::shared(cfg), label, Some(own))
        }
        other => match other.strip_prefix("fs:") {
            Some(path) if !path.is_empty() => {
                let store = ordo_blob::FsStore::shared(path).map_err(|e| bad(e.to_string()))?;
                (store, format!("fs {path}"), None)
            }
            _ => return Err(bad(format!("`{other}` is not a store (s3 | fs:<path>)"))),
        },
    };
    if !store.production_ready() && !ordo_env::switch_on("ORDO_DEV_UNSAFE_BLOB_STORE", false) {
        return Err(bad(format!(
            "`{spec}` is a test double with no durability story — customer files would live \
             on it; set ORDO_DEV_UNSAFE_BLOB_STORE=1 if that is genuinely what you want"
        )));
    }
    let label = if store.production_ready() {
        label
    } else {
        format!("{label}  (UNSAFE — test double)")
    };
    Ok(Some(BlobBinding { store, label, own }))
}

/// Does this program need a blob store?
///
/// **Ruled (2026-09-07): a deployment must configure a blob store exactly
/// when its loaded program declares a `blob` field that is not `inline`.**
/// Three cases, and the rule falls out of what each one can actually do:
///
/// - **No blob field at all.** Every blob route addresses `entity.field`
///   and `PlatformBlobs` refuses a field that is not a blob, so no upload
///   is reachable. A required store would be a dependency nothing can
///   touch, and it would make every deployment of every program that
///   existed before blobs need a bucket.
/// - **`blob inline` only.** Those bytes ride the row's sealed payload and
///   never reach the object store — that is what makes the tier GC-free by
///   inheritance. Requiring a bucket for bytes that never leave Postgres
///   would be requiring the wrong thing.
/// - **A non-inline `blob` field.** The declaration is a promise the schema
///   already made: the column exists, `std.E.create`/`.update` accept the
///   field, the interface descriptor publishes it, and a generated client
///   renders a file input. With no store the first upload is a 500 in
///   production on the path the program was written for. This is not
///   "refuse the feature and say so" — the platform is not coherent without
///   it, because the program has already said the field is there.
pub(crate) fn blob_needed(schema: &ordo_schema::Schema) -> Option<String> {
    for e in &schema.entities {
        for f in &e.fields {
            if matches!(
                f.ty,
                ordo_schema::FieldTy::Scalar(ordo_syntax::ScalarTy::Blob)
            ) && !f.inline
            {
                return Some(format!("{}.{}", e.name, f.name));
            }
        }
    }
    None
}

/// One `Ed25519Signer` behind two consumers.
///
/// `PgAttestation` takes a `Box<dyn Signer>` and the checkpoint and
/// attestation workers need the same key — a receiver holding the published
/// verifying key must be able to check both, and two signers read from the
/// same environment would be two chances to read it differently. The signer
/// itself is deliberately not `Clone` (it holds the seed), so sharing is an
/// `Arc` and a forwarding impl rather than a copy.
pub(super) struct SharedSigner(pub(super) Arc<ordo_commandlog::Ed25519Signer>);

impl ordo_commandlog::Signer for SharedSigner {
    fn key_id(&self) -> &str {
        self.0.key_id()
    }
    fn sign(&self, bytes: &[u8]) -> Vec<u8> {
        self.0.sign(bytes)
    }
    fn verify(&self, bytes: &[u8], signature: &[u8]) -> bool {
        self.0.verify(bytes, signature)
    }
}
