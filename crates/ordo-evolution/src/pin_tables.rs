//! The pin tables (`$pins`, `$moves`) and the tenant builds' tables, and
//! the two functions that create them.
//!
//! Moved out of `crate::versions` (2026-12-05) so `crate::tenants` can
//! create them beside `$spaces` without naming `versions`, which names
//! `tenants` back. `crate::versions` re-exports both functions, so callers
//! keep their paths.

use ordo_exec::{Pool, PoolError};

/// `$pins` and `$moves`, in the control database beside `$spaces`.
///
/// `$pins` is append-only: one row per pin change, written in the pin
/// change's own transaction. The plan's rollout id joins it when rollouts
/// exist (increment 10).
///
/// `$moves` holds one open move per tenant: from, to, phase and soak
/// deadline (§2.1). Written since increment 7 ([`crate::versions::Versions::activate_with`]):
/// a tenant whose own database has not yet taken the new version stays on
/// its version, and its move says why (`reason`, added by
/// `crate::versions::ensure_revocations` to a table made before it).
const PIN_TABLES_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$pins\" ( \
  \"seq\" bigserial PRIMARY KEY, \
  \"space\" text NOT NULL, \
  \"from\" text NULL, \
  \"to\" text NOT NULL, \
  \"epoch\" bigint NOT NULL, \
  \"actor\" text NOT NULL, \
  \"cause\" text NOT NULL, \
  \"at\" bigint NOT NULL \
); \
CREATE INDEX IF NOT EXISTS \"$pins_space\" ON \"$pins\" (\"space\", \"seq\"); \
CREATE TABLE IF NOT EXISTS \"$moves\" ( \
  \"space\" text PRIMARY KEY, \
  \"from\" text NOT NULL, \
  \"to\" text NOT NULL, \
  \"phase\" text NOT NULL, \
  \"soak_until\" bigint NOT NULL DEFAULT 0, \
  \"started_at\" bigint NOT NULL, \
  \"reason\" text NOT NULL DEFAULT '', \
  \"step\" text NOT NULL DEFAULT '', \
  \"overlay\" text NOT NULL DEFAULT '' \
)";

/// `$tenant_builds` and `$tenant_build_members` (`plan-versions.md` §3.8,
/// increment 16): each named build and its version, and which tenants
/// each holds, one build per tenant. A member's row names a tenant and
/// holds none of its data.
const TENANT_BUILDS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$tenant_builds\" ( \
  \"name\" text PRIMARY KEY, \
  \"version\" text NOT NULL, \
  \"reason\" text NOT NULL, \
  \"actor\" text NOT NULL, \
  \"at\" bigint NOT NULL \
); \
CREATE TABLE IF NOT EXISTS \"$tenant_build_members\" ( \
  \"space\" text PRIMARY KEY, \
  \"build\" text NOT NULL, \
  \"actor\" text NOT NULL, \
  \"at\" bigint NOT NULL \
)";

/// Create `$pins` and `$moves`. Called from `crate::tenants::ensure_table`,
/// so the pins' history exists wherever `$spaces` does. Retried once for
/// that function's reason: `IF NOT EXISTS` is not race-free between two
/// booting replicas.
pub async fn ensure_pin_tables(pool: &Pool) -> Result<(), PoolError> {
    if pool.rows(PIN_TABLES_DDL).await.is_err() {
        pool.rows(PIN_TABLES_DDL).await?;
    }
    ensure_build_tables(pool).await
}

/// Create the tenant builds' tables. Every act that moves many pins reads
/// them (an activation, a rollout, the revoked-version sweep), so each
/// makes sure of them first. Retried once, for [`ensure_pin_tables`]'
/// reason.
pub async fn ensure_build_tables(pool: &Pool) -> Result<(), PoolError> {
    if pool.rows(TENANT_BUILDS_DDL).await.is_err() {
        pool.rows(TENANT_BUILDS_DDL).await?;
    }
    Ok(())
}
