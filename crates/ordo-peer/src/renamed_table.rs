//! A control table whose name changed, carried over in place.
//!
//! The word "consumer" became "grantee" (owner, 2026-12-12), and with it
//! the tables `"$consumerkey"` and `"$consumergrant"`. The first node on the
//! new release to reach either renames the old table, rows and all, and
//! leaves a view under the old name over it. A node still on the release
//! before, during a rollout, reads and writes the old name through that
//! view (a one-table view is updatable in Postgres, `ON CONFLICT`
//! included), so both releases see the same rows. Its
//! `CREATE TABLE IF NOT EXISTS` finds the view and does nothing.
//!
//! Idempotent: with the new table there, or no old one, it does nothing.
//! 2 nodes racing both finish; one renames, the other finds it done. A
//! later release drops the views once no node can be on a release that
//! reads the old names.

use ordo_exec::{Pool, PoolError};

/// One table that was renamed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Renamed {
    /// The name a node on an older release reads.
    pub old: &'static str,
    /// The name this release reads.
    pub new: &'static str,
}

impl Renamed {
    /// The one statement that carries the old table over.
    pub fn carry_over_sql(&self) -> String {
        let (old, new) = (self.old, self.new);
        format!(
            r#"DO $do$ BEGIN
  IF to_regclass('"{old}"') IS NOT NULL AND to_regclass('"{new}"') IS NULL THEN
    ALTER TABLE "{old}" RENAME TO "{new}";
    CREATE VIEW "{old}" AS SELECT * FROM "{new}";
  END IF;
EXCEPTION WHEN undefined_table OR duplicate_table OR wrong_object_type THEN
  NULL;
END $do$"#
        )
    }

    /// Carry the old table over when it is there and the new one is not.
    pub async fn carry_over(&self, pool: &Pool) -> Result<(), PoolError> {
        pool.rows(&self.carry_over_sql()).await.map(|_| ())
    }

    /// Run `sql`, which reads [`Renamed::new`]. When that table is missing,
    /// carry the old one over and run it once more: the first read after
    /// the upgrade finds the rows under the old name.
    pub async fn read(&self, pool: &Pool, sql: &str) -> Result<Vec<ordo_exec::TextRow>, PoolError> {
        match pool.rows(sql).await {
            Err(e) if e.is_missing_table() => {
                self.carry_over(pool).await?;
                pool.rows(sql).await
            }
            other => other,
        }
    }
}
