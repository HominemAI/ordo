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

/// The database's clock in whole seconds since the epoch, as SQL. Rounded
/// down: a plain cast rounds to the nearest second and can answer a moment
/// that has not come. What replicas compare with one another is stamped with
/// this and never with [`now_secs`], so no replica's own clock matters.
pub const DB_NOW: &str = "floor(extract(epoch from clock_timestamp()))::bigint";

impl crate::Pool {
    /// The database's clock now ([`DB_NOW`]).
    pub async fn now_secs(&self) -> Result<u64, crate::PoolError> {
        self.its_time(DB_NOW).await
    }

    /// [`Pool::now_secs`](crate::Pool::now_secs) in milliseconds, for a caller
    /// that waits for one of its whole seconds.
    pub async fn now_millis(&self) -> Result<u64, crate::PoolError> {
        self.its_time("floor(extract(epoch from clock_timestamp()) * 1000)::bigint")
            .await
    }

    async fn its_time(&self, sql: &str) -> Result<u64, crate::PoolError> {
        let rows = self.rows(&format!("SELECT {sql}")).await?;
        let now = rows.into_iter().next().and_then(|r| r.into_iter().next());
        now.flatten()
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| crate::PoolError::db("the database did not answer with its time"))
    }
}

/// Parse a duration like `30d` into seconds. Units: ms s m h d w mo y.
pub fn duration_secs(s: &str) -> Option<u64> {
    let digits = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || digits > 12 {
        return None;
    }
    let n: u64 = s[..digits].parse().ok()?;
    let secs = match &s[digits..] {
        "ms" => n / 1000,
        "s" => n,
        "m" => n.checked_mul(60)?,
        "h" => n.checked_mul(3600)?,
        "d" => n.checked_mul(86_400)?,
        "w" => n.checked_mul(7 * 86_400)?,
        "mo" => n.checked_mul(30 * 86_400)?,
        "y" => n.checked_mul(365 * 86_400)?,
        _ => return None,
    };
    Some(secs)
}

#[cfg(test)]
mod tests {
    #[test]
    fn now_secs_is_after_2026() {
        // 2026-01-01T00:00:00Z.
        assert!(super::now_secs() > 1_767_225_600);
    }
}
