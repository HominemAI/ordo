//! The wall clock, read once in one place.

/// Wall clock in seconds since the epoch: the one the door, the auth
/// routes, the Postgres-backed stores and evolution all read. A clock set
/// before 1970 reads as 0.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn now_secs_is_after_2026() {
        // 2026-01-01T00:00:00Z.
        assert!(super::now_secs() > 1_767_225_600);
    }
}
