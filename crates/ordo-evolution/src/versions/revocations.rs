//! Revoking a version, unrevoking it, and removing a stored version: their
//! tables and rows.

use std::collections::BTreeMap;

use ordo_commandlog::Timestamp;
use ordo_exec::registry;
use ordo_exec::{sql_lit, Pool, PoolError};

use super::pin_lock::{active_in, pin_lock_sql, repin, repin_sql, PINNED_STATES};
use super::pins::repin_own_in;
use super::*;
use crate::tree_places;

/// The most tenants [`Versions::pinned_to_revoked`] names for one version.
/// The count is always whole.
pub const MAX_REVOKED_TENANTS: usize = 1_000;

/// `$revocations`, beside `$artifacts`: each revoke and unrevoke of a
/// version, append-only. A version is revoked when its newest row says
/// `revoke`.
const REVOCATIONS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$revocations\" ( \
  \"seq\" bigserial PRIMARY KEY, \
  \"version\" text NOT NULL, \
  \"act\" text NOT NULL, \
  \"actor\" text NOT NULL, \
  \"reason\" text NOT NULL, \
  \"at\" bigint NOT NULL, \
  \"move_to\" text NULL \
); \
CREATE INDEX IF NOT EXISTS \"$revocations_version\" ON \"$revocations\" (\"version\", \"seq\")";

/// `$version_removals`, beside `$artifacts`: each removal of a stored
/// version (§1.6), append-only: who, why, where its tenants went and how
/// many. The version's own row stays as its tombstone.
const REMOVALS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$version_removals\" ( \
  \"seq\" bigserial PRIMARY KEY, \
  \"version\" text NOT NULL, \
  \"actor\" text NOT NULL, \
  \"reason\" text NOT NULL, \
  \"moved_to\" text NULL, \
  \"moved\" bigint NOT NULL, \
  \"at\" bigint NOT NULL \
)";

/// One removal of a stored version, as `$version_removals` holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removal {
    pub version: String,
    pub actor: String,
    pub reason: String,
    pub moved_to: Option<String>,
    pub moved: u64,
    pub at: u64,
}

/// `$move_targets`, beside `$spaces`: where one tenant goes when it moves
/// off a revoked version, set by the deployment owner (ruled 2026-11-05).
/// It names a tenant and holds none of its data, so erasure deletes its row
/// (`ordo_exec::erase::ATTACHMENTS`).
const MOVE_TARGETS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$move_targets\" ( \
  \"space\" text PRIMARY KEY, \
  \"version\" text NOT NULL, \
  \"set_by\" text NOT NULL, \
  \"set_at\" bigint NOT NULL \
)";

/// Create `$revocations`. Every transaction that pins reads it, and a
/// statement that fails inside a transaction aborts it, so each makes sure
/// of the table first. Retried once, for [`ensure_pin_tables`]' reason.
pub(super) async fn ensure_revocations(pool: &Pool) -> Result<(), PoolError> {
    if pool.rows(REVOCATIONS_DDL).await.is_err() {
        pool.rows(REVOCATIONS_DDL).await?;
    }
    // `move_to` came with increment 3 (2026-11-05). Added only when it is
    // missing: `ADD COLUMN` locks the table exclusively even when the
    // column is there, and every pin change runs this.
    match pool
        .rows("SELECT \"move_to\" FROM \"$revocations\" LIMIT 0")
        .await
    {
        Err(e) if e.is_missing_column() => {
            pool.rows(
                "ALTER TABLE \"$revocations\" ADD COLUMN IF NOT EXISTS \"move_to\" text NULL",
            )
            .await?;
        }
        Err(e) => return Err(e),
        Ok(_) => {}
    }
    if pool.rows(MOVE_TARGETS_DDL).await.is_err() {
        pool.rows(MOVE_TARGETS_DDL).await?;
    }
    // `$moves.reason` came with increment 7 (2026-11-23), on the same terms
    // as `move_to` above.
    match pool.rows("SELECT \"reason\" FROM \"$moves\" LIMIT 0").await {
        Err(e) if e.is_missing_column() => {
            pool.rows(
                "ALTER TABLE \"$moves\" ADD COLUMN IF NOT EXISTS \"reason\" text NOT NULL \
                 DEFAULT ''",
            )
            .await?;
        }
        Err(e) if e.is_missing_table() => ensure_pin_tables(pool).await?,
        Err(e) => return Err(e),
        Ok(_) => {}
    }
    // `$moves.step` and `overlay` came with increment 11a (dual writes).
    match pool
        .rows("SELECT \"step\", \"overlay\" FROM \"$moves\" LIMIT 0")
        .await
    {
        Err(e) if e.is_missing_column() => {
            pool.rows(
                "ALTER TABLE \"$moves\" ADD COLUMN IF NOT EXISTS \"step\" text NOT NULL \
                 DEFAULT ''; ALTER TABLE \"$moves\" ADD COLUMN IF NOT EXISTS \"overlay\" text \
                 NOT NULL DEFAULT ''",
            )
            .await?;
        }
        Err(e) => return Err(e),
        Ok(_) => {}
    }
    if pool.rows(SETTINGS_DDL).await.is_err() {
        pool.rows(SETTINGS_DDL).await?;
    }
    // `$pins.rollout` came with increment 10 (2026-11-23): the rollout a
    // pin change was part of, NULL for every other cause.
    match pool.rows("SELECT \"rollout\" FROM \"$pins\" LIMIT 0").await {
        Err(e) if e.is_missing_column() => {
            pool.rows("ALTER TABLE \"$pins\" ADD COLUMN IF NOT EXISTS \"rollout\" bigint NULL")
                .await?;
        }
        Err(e) if e.is_missing_table() => ensure_pin_tables(pool).await?,
        Err(e) => return Err(e),
        Ok(_) => {}
    }
    Ok(())
}

/// Read `$revocations` with `sql`. A table from before `move_to` gains the
/// column first; a database with none answers empty.
async fn revocation_rows(pool: &Pool, sql: &str) -> Result<Vec<Vec<Option<String>>>, PoolError> {
    match pool.rows(sql).await {
        Ok(rows) => Ok(rows),
        Err(e) if e.is_missing_table() => Ok(vec![]),
        Err(e) if e.is_missing_column() => {
            ensure_revocations(pool).await?;
            pool.rows(sql).await
        }
        Err(e) => Err(e),
    }
}

/// The current mark on `version`, read inside `tx`, after its pin lock.
pub(super) async fn mark_in(
    tx: &ordo_exec::TxConn,
    version: &str,
) -> Result<Option<Revocation>, PoolError> {
    let rows = tx.rows(&mark_sql(Some(version))).await?;
    Ok(rows.first().and_then(|r| revocation_row(r)))
}

/// The newest `$revocations` row of each version whose newest is a revoke.
pub(super) fn mark_sql(version: Option<&str>) -> String {
    format!(
        "SELECT \"seq\", \"version\", \"act\", \"actor\", \"reason\", \"at\", \"move_to\" \
         FROM ( \
           SELECT DISTINCT ON (\"version\") * FROM \"$revocations\" {} \
           ORDER BY \"version\", \"seq\" DESC) m WHERE \"act\" = 'revoke'",
        version
            .map(|v| format!("WHERE \"version\" = {}", sql_lit(v)))
            .unwrap_or_default()
    )
}

fn revocation_row(r: &[Option<String>]) -> Option<Revocation> {
    Some(Revocation {
        seq: r.first()?.clone()?.parse().ok()?,
        version: r.get(1)?.clone()?,
        act: match r.get(2)?.as_deref()? {
            "revoke" => RevokeAct::Revoke,
            _ => RevokeAct::Unrevoke,
        },
        actor: r.get(3)?.clone()?,
        reason: r.get(4)?.clone()?,
        at: r.get(5)?.clone()?.parse().ok()?,
        move_to: r.get(6).cloned().flatten(),
    })
}

/// A revoke or an unrevoke.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokeAct {
    Revoke,
    Unrevoke,
}

impl RevokeAct {
    pub fn as_str(self) -> &'static str {
        match self {
            RevokeAct::Revoke => "revoke",
            RevokeAct::Unrevoke => "unrevoke",
        }
    }
}

/// One `$revocations` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revocation {
    pub seq: i64,
    pub version: String,
    pub act: RevokeAct,
    pub actor: String,
    pub reason: String,
    pub at: u64,
    /// Where this revoke's tenants move, when the deployment owner named
    /// it. `None`: the active version.
    pub move_to: Option<String>,
}

/// What [`Versions::revoke`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revoked {
    /// The version now revoked.
    pub version: String,
    /// The activation made first, when the version was the active one:
    /// `(from, to)`.
    pub moved: Option<(String, String)>,
    /// Where its tenants move off it, when named.
    pub move_to: Option<String>,
}

/// A tenant pinned to a revoked version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokedPin {
    pub space: String,
    pub name: String,
    pub state: String,
    /// The tenant's own move target, when one is set.
    pub target: Option<String>,
    /// When its next maintenance window starts, in seconds since 1970 UTC.
    /// `None`: no window covers it, or it was not read
    /// (`crate::revoked_moves::note_next_windows` fills it).
    pub next_window: Option<i64>,
}

/// One revoked version and the tenants pinned to it
/// ([`Versions::pinned_to_revoked`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokedVersion {
    pub mark: Revocation,
    pub ordinal: Option<u64>,
    /// Every tenant pinned to it, up to [`MAX_REVOKED_TENANTS`].
    pub tenants: Vec<RevokedPin>,
    /// How many there are in all.
    pub tenant_count: u64,
}

fn revocation_sql(
    version: &str,
    act: RevokeAct,
    actor: &str,
    reason: &str,
    at: u64,
    move_to: Option<&str>,
) -> String {
    format!(
        "INSERT INTO \"$revocations\" (\"version\", \"act\", \"actor\", \"reason\", \"at\", \
           \"move_to\") \
         VALUES ({}, {}, {}, {}, {at}, {})",
        sql_lit(version),
        sql_lit(act.as_str()),
        sql_lit(actor),
        sql_lit(reason),
        move_to.map(sql_lit).unwrap_or_else(|| "NULL".to_string()),
    )
}

impl<'a> Versions<'a> {
    /// The refusal for a revoked version, named as a person reads it.
    pub(super) async fn revoked(
        &self,
        mark: Revocation,
        setting: Option<&'static str>,
    ) -> VersionRefusal {
        let named = self
            .named(&mark.version)
            .await
            .unwrap_or_else(|_| mark.version.clone());
        VersionRefusal::Revoked {
            named,
            mark: Box::new(mark),
            setting,
        }
    }

    /// **Mark the version a person named revoked** (D8), with a reason.
    ///
    /// When it is the active version, `move_to` must name a stored version
    /// that is not revoked (ask 18). The activation to it, the pins it
    /// moves and the revoke are then one transaction. A version that is not
    /// active is only marked, and `move_to`, when given, is where its
    /// tenants go when they move off it (ruled 2026-11-05): in their
    /// window or on demand, never at once.
    ///
    /// The checks an activation makes of the database (the load gate) are
    /// the caller's, before this: `crate::apply_op::revoke`.
    pub async fn revoke(
        &self,
        name: &str,
        reason: &str,
        move_to: Option<&str>,
        actor: &str,
        at: u64,
    ) -> Result<Revoked, VersionRefusal> {
        let reason = check_reason(reason)?;
        let version = self.resolve(name).await?;
        let move_to = match move_to {
            Some(m) => Some(self.resolve(m).await?),
            None => None,
        };
        ensure_revocations(self.pool).await?;
        // A revoke moves every tenant in one transaction and holds no
        // write, so it takes none to a version that needs a hold
        // (`crate::tree_places`).
        if let (Some(to), true) = (
            &move_to,
            self.active_version().await?.as_deref() == Some(version.as_str()),
        ) {
            let mut on: std::collections::BTreeSet<String> =
                self.all_pins().await?.0.into_iter().map(|p| p.1).collect();
            on.insert(version.clone());
            on.remove(to);
            if let Some(flat) = tree_places::first_to_hold(self.pool, to, &on).await? {
                return Err(VersionRefusal::MoveTo(format!(
                    "{} makes a tree of rows {} still writes flat, gives `acl` to rows it writes \
                     without, or requires a value it may leave out, and a revoke does not hold \
                     their writes to see to those rows. Activate {to} first (`ordo rollback \
                     --version {to}`), then revoke {version}",
                    self.named(to).await?,
                    self.named(&flat).await?
                )));
            }
        }
        let tx = self.pool.begin().await?;
        tx.rows(&pin_lock_sql()).await?;
        if let Some(mark) = mark_in(&tx, &version).await? {
            tx.rollback().await?;
            return Err(VersionRefusal::AlreadyRevoked {
                named: self.named(&version).await?,
                mark: Box::new(mark),
            });
        }
        let active = active_in(&tx).await?;
        let moved = match (active.as_deref() == Some(version.as_str()), move_to.clone()) {
            (true, None) => {
                tx.rollback().await?;
                return Err(VersionRefusal::RevokeActive {
                    named: self.named(&version).await?,
                    candidates: self.unrevoked().await?,
                });
            }
            (true, Some(to)) if to == version => {
                tx.rollback().await?;
                return Err(VersionRefusal::MoveTo(format!(
                    "it names {}, the version being revoked; name another",
                    self.named(&version).await?
                )));
            }
            (true, Some(to)) => {
                if let Some(mark) = mark_in(&tx, &to).await? {
                    tx.rollback().await?;
                    return Err(self.revoked(mark, None).await);
                }
                if let Err(e) = self.check_served(&to).await {
                    tx.rollback().await?;
                    return Err(e);
                }
                let ordinals = registry::ordinals(self.pool).await?;
                let cause = match (ordinals.get(&version), ordinals.get(&to)) {
                    (Some(was), Some(now)) if now < was => PinCause::Rollback,
                    _ => PinCause::Activate,
                };
                registry::record_activation(&tx, &to, actor, Timestamp(at)).await?;
                repin(&tx, &repin_sql(&to, actor, cause, at, None)).await?;
                repin_own_in(&tx, &to, actor, cause, at, None, None).await?;
                Some((version.clone(), to))
            }
            (false, Some(to)) if to == version => {
                tx.rollback().await?;
                return Err(VersionRefusal::MoveTo(format!(
                    "it names {}, the version being revoked; name another, or leave it out \
                     to move its tenants to the active version",
                    self.named(&version).await?
                )));
            }
            (false, Some(to)) => {
                if let Some(mark) = mark_in(&tx, &to).await? {
                    tx.rollback().await?;
                    return Err(self.revoked(mark, None).await);
                }
                if let Err(e) = self.check_served(&to).await {
                    tx.rollback().await?;
                    return Err(e);
                }
                None
            }
            (false, None) => None,
        };
        tx.rows(&revocation_sql(
            &version,
            RevokeAct::Revoke,
            actor,
            &reason,
            at,
            move_to.as_deref(),
        ))
        .await?;
        tx.commit().await?;
        Ok(Revoked {
            version,
            moved,
            move_to,
        })
    }

    /// **Lift the revoke mark** from the version a person named (ask 20),
    /// with a reason. It can be activated and pinned again. Both acts stay
    /// in `$revocations`. Answers the version it was.
    pub async fn unrevoke(
        &self,
        name: &str,
        reason: &str,
        actor: &str,
        at: u64,
    ) -> Result<String, VersionRefusal> {
        let reason = check_reason(reason)?;
        let version = self.resolve(name).await?;
        ensure_revocations(self.pool).await?;
        let tx = self.pool.begin().await?;
        tx.rows(&pin_lock_sql()).await?;
        if mark_in(&tx, &version).await?.is_none() {
            tx.rollback().await?;
            return Err(VersionRefusal::NotRevoked {
                named: self.named(&version).await?,
            });
        }
        tx.rows(&revocation_sql(
            &version,
            RevokeAct::Unrevoke,
            actor,
            &reason,
            at,
            None,
        ))
        .await?;
        tx.commit().await?;
        Ok(version)
    }

    /// **The last step of removing a stored version** (§1.6): under the pin
    /// lock, check again that it is not active and no tenant is pinned to
    /// it, then leave its tombstone ([`registry::mark_removed`]) and a
    /// `$version_removals` row with who, why, where its tenants went and
    /// how many. Every other check is the caller's, before this
    /// (`crate::version_removal`). Answers the tenants still pinned to it
    /// when there are any, and removes nothing then.
    pub async fn remove_stored(
        &self,
        version: &str,
        reason: &str,
        moved_to: Option<&str>,
        moved: usize,
        actor: &str,
        at: u64,
    ) -> Result<Vec<String>, VersionRefusal> {
        self.ensure().await?;
        self.pool.rows(REMOVALS_DDL).await?;
        let tx = self.pool.begin().await?;
        tx.rows(&pin_lock_sql()).await?;
        if active_in(&tx).await?.as_deref() == Some(version) {
            tx.rollback().await?;
            return Err(VersionRefusal::MoveTo(format!(
                "{} became the active version meanwhile, and the active version is not removed",
                self.named(version).await?
            )));
        }
        let left: Vec<String> = tx
            .rows(&format!(
                "SELECT \"$space\" FROM \"$spaces\" WHERE \"version\" = {} \
                 AND \"state\" IN {PINNED_STATES} ORDER BY \"$space\"",
                sql_lit(version)
            ))
            .await?
            .into_iter()
            .filter_map(|r| r.into_iter().next().flatten())
            .collect();
        if !left.is_empty() {
            tx.rollback().await?;
            return Ok(left);
        }
        registry::mark_removed(&tx, version, at).await?;
        tx.rows(&format!(
            "INSERT INTO \"$version_removals\" \
               (\"version\", \"actor\", \"reason\", \"moved_to\", \"moved\", \"at\") \
             VALUES ({}, {}, {}, {}, {moved}, {at})",
            sql_lit(version),
            sql_lit(actor),
            sql_lit(reason),
            moved_to.map(sql_lit).unwrap_or_else(|| "NULL".into()),
        ))
        .await?;
        tx.commit().await?;
        Ok(Vec::new())
    }

    /// Every removal, newest first: `(version, actor, reason, moved_to,
    /// moved, at)`. Empty before the first.
    pub async fn removals(&self) -> Result<Vec<Removal>, VersionRefusal> {
        match self
            .pool
            .rows(
                "SELECT \"version\", \"actor\", \"reason\", \"moved_to\", \"moved\", \"at\" \
                 FROM \"$version_removals\" ORDER BY \"seq\" DESC",
            )
            .await
        {
            Ok(rows) => Ok(rows
                .into_iter()
                .filter_map(|r| {
                    Some(Removal {
                        version: r.first()?.clone()?,
                        actor: r.get(1)?.clone()?,
                        reason: r.get(2)?.clone()?,
                        moved_to: r.get(3).cloned().flatten(),
                        moved: r.get(4)?.clone()?.parse().ok()?,
                        at: r.get(5)?.clone()?.parse().ok()?,
                    })
                })
                .collect()),
            Err(e) if e.is_missing_table() => Ok(Vec::new()),
            Err(e) => Err(e.into()),
        }
    }

    /// Every revoked version's mark. A database with no `$revocations`
    /// answers empty.
    pub async fn revocations(&self) -> Result<BTreeMap<String, Revocation>, VersionRefusal> {
        Ok(revocation_rows(self.pool, &mark_sql(None))
            .await?
            .iter()
            .filter_map(|r| revocation_row(r))
            .map(|r| (r.version.clone(), r))
            .collect())
    }

    /// One version's mark, `None` when it is not revoked.
    pub async fn revocation_of(&self, version: &str) -> Result<Option<Revocation>, VersionRefusal> {
        Ok(revocation_rows(self.pool, &mark_sql(Some(version)))
            .await?
            .first()
            .and_then(|r| revocation_row(r)))
    }

    /// Every revoke and unrevoke of one version, oldest first.
    pub async fn revocation_history(
        &self,
        version: &str,
    ) -> Result<Vec<Revocation>, VersionRefusal> {
        let rows = revocation_rows(
            self.pool,
            &format!(
                "SELECT \"seq\", \"version\", \"act\", \"actor\", \"reason\", \"at\", \
                   \"move_to\" \
                 FROM \"$revocations\" WHERE \"version\" = {} ORDER BY \"seq\"",
                sql_lit(version)
            ),
        )
        .await?;
        Ok(rows.iter().filter_map(|r| revocation_row(r)).collect())
    }

    /// Every stored version that is not revoked, `#n · name`, oldest first.
    pub(super) async fn unrevoked(&self) -> Result<Vec<String>, VersionRefusal> {
        let marks = self.revocations().await?;
        let ordinals = registry::ordinals(self.pool).await?;
        let mut out: Vec<(Option<u64>, String)> = registry::stored(self.pool)
            .await?
            .into_iter()
            .map(|(v, _, _)| v)
            .filter(|v| !marks.contains_key(v))
            .map(|v| (ordinals.get(&v).copied(), v))
            .collect();
        out.sort();
        Ok(out
            .into_iter()
            .map(|(n, v)| match n {
                Some(n) => format!("#{n} · {v}"),
                None => v,
            })
            .collect())
    }

    /// **The report D8 asks for**: each revoked version, and the tenants
    /// pinned to it in a pinned state, oldest version first.
    pub async fn pinned_to_revoked(&self) -> Result<Vec<RevokedVersion>, VersionRefusal> {
        let marks = self.revocations().await?;
        // Nothing revoked, nothing to report. A deployment with nothing
        // applied has no `$artifacts` to read order numbers from either.
        if marks.is_empty() {
            return Ok(Vec::new());
        }
        let ordinals = registry::ordinals(self.pool).await?;
        // The tenants' own targets live beside `$spaces`, made by the first
        // pin change since increment 3.
        ensure_revocations(self.pool).await?;
        let mut out = Vec::with_capacity(marks.len());
        for (version, mark) in marks {
            let rows = match self
                .pool
                .rows(&format!(
                    "SELECT s.\"$space\", coalesce(s.\"name\", ''), s.\"state\", \
                       count(*) OVER (), t.\"version\" FROM \"$spaces\" s \
                     LEFT JOIN \"$move_targets\" t ON t.\"space\" = s.\"$space\" \
                     WHERE s.\"version\" = {} AND s.\"state\" IN {PINNED_STATES} \
                     ORDER BY s.\"$space\" LIMIT {MAX_REVOKED_TENANTS}",
                    sql_lit(&version)
                ))
                .await
            {
                Ok(rows) => rows,
                Err(e) if e.is_missing_table() || e.is_missing_column() => vec![],
                Err(e) => return Err(e.into()),
            };
            let tenant_count = rows
                .first()
                .and_then(|r| r.get(3).cloned().flatten())
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            out.push(RevokedVersion {
                ordinal: ordinals.get(&version).copied(),
                tenants: rows
                    .iter()
                    .filter_map(|r| {
                        Some(RevokedPin {
                            space: r.first()?.clone()?,
                            name: r.get(1)?.clone()?,
                            state: r.get(2)?.clone()?,
                            target: r.get(4).cloned().flatten(),
                            next_window: None,
                        })
                    })
                    .collect(),
                tenant_count,
                mark,
            });
        }
        out.sort_by_key(|r| r.ordinal);
        Ok(out)
    }
}
