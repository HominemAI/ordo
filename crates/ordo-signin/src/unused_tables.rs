//! Tables no code reads any more. They are still made at boot, so every
//! control database has the same schema, and no stored row is dropped.

use ordo_exec::Pool;
use ordo_identity::StoreFault;

// The console keys, their sessions and their spent challenges. Unused since
// 2026-12-28: people sign in at the identity service.
const KEY_DDL: &str = r#"CREATE TABLE IF NOT EXISTS "$consolekey" (
  "id"           text   PRIMARY KEY,
  "principal"    text   NOT NULL,
  "name"         text   NOT NULL,
  "public_key"   text   NOT NULL UNIQUE,
  "created_at"   bigint NOT NULL,
  "last_used_at" bigint,
  "revoked_at"   bigint,
  "revoked_by"   text
)"#;

const SESSION_DDL: &str = r#"CREATE TABLE IF NOT EXISTS "$consolekeysession" (
  "key_id"     text   NOT NULL,
  "session"    text   NOT NULL,
  "expires_at" bigint NOT NULL,
  PRIMARY KEY ("key_id", "session")
)"#;

const SPENT_DDL: &str = r#"CREATE TABLE IF NOT EXISTS "$consolekeyspent" (
  "handle"     text   PRIMARY KEY,
  "expires_at" bigint NOT NULL
)"#;

/// Make the tables if they are missing.
pub async fn ensure(pool: &Pool) -> Result<(), StoreFault> {
    for ddl in [KEY_DDL, SESSION_DDL, SPENT_DDL] {
        pool.rows(ddl).await.map_err(|e| {
            crate::store_failure::pool_fault(e, "the sign-in tables could not be made")
        })?;
    }
    Ok(())
}
