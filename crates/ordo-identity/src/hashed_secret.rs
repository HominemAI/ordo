//! A secret shown once and stored as its hash: 256 random bits, and the
//! SHA-256 kept in their place. Share links and the keys under a grant
//! (`ordo_peer::grant_keys`) both use it.

use sha2::{Digest, Sha256};

use crate::directory::random_principal_suffix;

/// 256 random bits, as 64 hex digits.
pub fn mint() -> String {
    format!("{}{}", random_principal_suffix(), random_principal_suffix())
}

/// What is stored for `secret`: the SHA-256 of `domain`, a NUL and the
/// secret, in hex. The domain keeps one kind of secret's hash from standing
/// for another's.
pub fn hash_of(domain: &str, secret: &str) -> String {
    let mut h = Sha256::new();
    h.update(domain.as_bytes());
    h.update(b"\0");
    h.update(secret.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_is_256_random_bits_and_its_hash_is_bound_to_its_domain() {
        let (a, b) = (mint(), mint());
        assert_ne!(a, b);
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(hash_of("x", &a), hash_of("x", &a));
        assert_ne!(hash_of("x", &a), hash_of("y", &a));
        // The bytes share links have always hashed: a stored link still opens.
        let mut h = Sha256::new();
        h.update(b"ordo.sharelink.v1\0");
        h.update(b"lnk_1");
        let before: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hash_of("ordo.sharelink.v1", "lnk_1"), before);
    }
}
