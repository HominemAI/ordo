//! A client's `Idempotency-Key` as the database has it: a hash, and the version
//! of the hash (owner, 2027-01-01).
//!
//! `$idempotency` and `$replay` both store it, in `"key"` and `"key_version"`.
//! Every key takes the same 64 characters of their indexes, whatever its
//! length, and the database's replay tables do not keep its text. (A function
//! is still given the text of its call's key, as `ctx.runId`.) The hash has no salt and no secret, so no
//! key rotation strands a row. The version is there so that the hash can be
//! changed later and a request sent before the change still finds its row.

use sha2::{Digest, Sha256};

use crate::sql_lit;

/// A key as a row has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredKey {
    /// 1 is the SHA-256 of the key's UTF-8 bytes, in lowercase hex. 0 is the
    /// text itself, which an earlier Ordo wrote: the DDL of each table converts
    /// those rows, so nothing looks for one.
    pub version: i16,
    pub text: String,
}

/// What the row of `key` may be stored under: the current version first, then
/// older ones. The only place in Rust where a key becomes what is stored.
///
/// Whoever adds a version puts it first here and keeps the older ones. Every
/// read and update follows ([`matches_sql`]). A claim of `$idempotency` is an
/// `INSERT` that meets only a row of the first one, so it then has to move a
/// row of an older version to the first before it inserts.
pub fn stored_keys(key: &str) -> [StoredKey; 1] {
    [StoredKey {
        version: 1,
        text: ordo_crypto::hex(&Sha256::digest(key.as_bytes())),
    }]
}

/// What a new row of `key` is stored under.
pub fn stored_key(key: &str) -> StoredKey {
    let [current, ..] = stored_keys(key);
    current
}

/// Whether a row is the one of `key`, under any version.
pub fn matches_sql(key: &str) -> String {
    let stored = stored_keys(key).map(|k| format!("({}, {})", k.version, sql_lit(&k.text)));
    format!("(\"key_version\", \"key\") IN ({})", stored.join(", "))
}
