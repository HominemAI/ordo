//! The shape a `uri` value has, wherever one is given: a caller's parameter
//! at the door, a field's default in the definition file.

/// A syntactic address: `scheme:body`.
///
/// Deliberately not a full RFC 3986 parser. What the door owes a `uri`
/// parameter is the check that distinguishes an address from a string
/// somebody pasted into the wrong field, plus the refusal of the shapes
/// that are never addresses and often are attacks — control characters
/// (which end up in a log line or a header), whitespace (which splits a
/// header), and unbounded length.
pub fn is_uri(s: &str) -> bool {
    if s.is_empty() || s.len() > 2048 {
        return false;
    }
    if s.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Some((scheme, body)) = s.split_once(':') else {
        return false;
    };
    !body.is_empty()
        && !scheme.is_empty()
        && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}
