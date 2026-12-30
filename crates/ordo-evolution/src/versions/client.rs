//! The client, [`Versions`]: made over the control database's pool, the tables it
//! ensures, the stored versions, and activation.

use std::collections::BTreeMap;

use ordo_commandlog::Timestamp;
use ordo_exec::registry::{self, Activated, Activation, Applied, Artifact, Revision};
use ordo_exec::{sql_lit, Pool};

use super::moves::{sql_list, MovePlan};
use super::pin_lock::{pin_lock_sql, repin, repin_sql, PINNED_STATES};
use super::pins::{open_rollout_in, repin_own_in, PinCause, NOT_IN_A_BUILD};
use super::refusal::VersionRefusal;
use super::revocations::{ensure_revocations, mark_in};
use super::settings::ServedPolicy;
use crate::pin_tables::ensure_build_tables;
use crate::tree_places::{self, Moving};

/// The client. Borrowed over the control database's pool: cheap to make
/// where it is needed, and it holds nothing a second one would not.
#[derive(Clone, Copy)]
pub struct Versions<'a> {
    pub(super) pool: &'a Pool,
    /// `versions.new_tenant` named by the caller. `None`: the stored one,
    /// read where it is needed.
    pub(super) new_tenant: Option<&'a str>,
    /// `versions.served` and `versions.minimum` named by the caller.
    /// `None`: the stored ones ([`Versions::settings`]), read each time.
    pub(super) policy: Option<&'a ServedPolicy>,
    /// How a tenant's own database is reached ([`Versions::reaching`]).
    pub(crate) pools: Option<&'a dyn ordo_exec::route::PoolResolver>,
}

impl<'a> Versions<'a> {
    pub fn on(pool: &'a Pool) -> Versions<'a> {
        Versions {
            pool,
            new_tenant: None,
            policy: None,
            pools: None,
        }
    }

    /// The same client, reaching tenants' own databases through `pools`: a
    /// pin that takes a tenant onto a tree holds its writes there
    /// (`crate::tree_places`). Without it such a pin is refused by name.
    pub fn reaching(self, pools: &'a dyn ordo_exec::route::PoolResolver) -> Versions<'a> {
        Versions {
            pools: Some(pools),
            ..self
        }
    }

    pub(crate) fn pool(&self) -> &'a Pool {
        self.pool
    }

    /// The same client, under another served policy than the stored one.
    pub fn with_policy(self, policy: &'a ServedPolicy) -> Versions<'a> {
        Versions {
            policy: Some(policy),
            ..self
        }
    }

    /// The same client, with `versions.new_tenant` set.
    pub fn with_new_tenant(self, version: Option<&'a str>) -> Versions<'a> {
        Versions {
            new_tenant: version,
            ..self
        }
    }

    /// Create every table this client reads, and fill in what a row stored
    /// before a column existed lacks. Idempotent.
    ///
    /// `$spaces`' columns are added only when the pin's are missing. Its
    /// setup alters the table 18 times, each under `ACCESS EXCLUSIVE` even
    /// when the column is there, and this runs on every apply and
    /// activation: one slow reader of `$spaces` then queued the apply, and
    /// every tenant lookup queued behind it (review, 2026-11-04).
    pub async fn ensure(&self) -> Result<(), VersionRefusal> {
        registry::ensure_tables(self.pool).await?;
        ensure_revocations(self.pool).await?;
        let shaped = self
            .pool
            .rows(
                "SELECT to_regclass('\"$pins\"') IS NOT NULL AND EXISTS ( \
                 SELECT 1 FROM information_schema.columns \
                 WHERE table_schema = current_schema() AND table_name = '$spaces' \
                 AND column_name = 'pin_epoch')",
            )
            .await?;
        if shaped
            .first()
            .and_then(|r| r.first().cloned().flatten())
            .as_deref()
            != Some("t")
        {
            crate::tenants::ensure_table(self.pool).await?;
        }
        Ok(())
    }

    // ── stored versions ────────────────────────────────────────────────

    /// Store a version. See [`registry::store`].
    pub async fn store(&self, a: &Artifact) -> Result<Applied, VersionRefusal> {
        Ok(registry::store(self.pool, a).await?)
    }

    /// Store this release's build of a stored version. See
    /// [`registry::rebuild`].
    pub async fn rebuild(&self, a: &Artifact) -> Result<Applied, VersionRefusal> {
        Ok(registry::rebuild(self.pool, a).await?)
    }

    pub async fn get(&self, version: &str) -> Result<Option<Artifact>, VersionRefusal> {
        Ok(registry::get(self.pool, version).await?)
    }

    pub async fn active_version(&self) -> Result<Option<String>, VersionRefusal> {
        Ok(registry::active_version(self.pool).await?)
    }

    pub async fn active(&self) -> Result<Option<Artifact>, VersionRefusal> {
        Ok(registry::active(self.pool).await?)
    }

    pub async fn ordinal_of(&self, version: &str) -> Result<Option<u64>, VersionRefusal> {
        Ok(registry::ordinal_of(self.pool, version).await?)
    }

    pub async fn ordinals(&self) -> Result<BTreeMap<String, u64>, VersionRefusal> {
        Ok(registry::ordinals(self.pool).await?)
    }

    /// `(version, applied at, by whom)`, newest first.
    pub async fn stored(&self) -> Result<Vec<(String, Timestamp, String)>, VersionRefusal> {
        Ok(registry::stored(self.pool).await?)
    }

    pub async fn activations(&self, limit: usize) -> Result<Vec<Activation>, VersionRefusal> {
        Ok(registry::activations(self.pool, limit).await?)
    }

    /// Every activation of one version, newest first.
    pub async fn activations_of(&self, version: &str) -> Result<Vec<Activation>, VersionRefusal> {
        Ok(registry::activations_of(self.pool, version).await?)
    }

    pub async fn activated_at(&self, version: &str) -> Result<Option<u64>, VersionRefusal> {
        Ok(registry::activated_at(self.pool, version).await?)
    }

    pub async fn revisions(&self, declared: Option<&str>) -> Result<Vec<Revision>, VersionRefusal> {
        Ok(registry::revisions(self.pool, declared).await?)
    }

    pub async fn declared_versions(&self) -> Result<Vec<String>, VersionRefusal> {
        Ok(registry::declared_versions(self.pool).await?)
    }

    /// One version's builds: `(build id, Ordo release, recorded at)`,
    /// oldest first.
    pub async fn builds(
        &self,
        version: &str,
    ) -> Result<Vec<(String, String, u64)>, VersionRefusal> {
        let rows = self
            .pool
            .rows(&format!(
                "SELECT \"build_id\", \"ordo_release\", \"recorded_at\" FROM \"$builds\" \
                 WHERE \"version\" = {} ORDER BY \"recorded_at\", \"build_id\"",
                sql_lit(version)
            ))
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                Some((
                    r.first()?.clone()?,
                    r.get(1)?.clone()?,
                    r.get(2)?.clone()?.parse().ok()?,
                ))
            })
            .collect())
    }

    /// One version's declared `@` version and source fingerprint, as
    /// stored. `None` when nothing is stored under it.
    pub async fn identity(
        &self,
        version: &str,
    ) -> Result<Option<(String, String)>, VersionRefusal> {
        let rows = self
            .pool
            .rows(&format!(
                "SELECT coalesce(\"declared\", ''), coalesce(\"source_id\", '') \
                 FROM \"$artifacts\" WHERE \"version\" = {}",
                sql_lit(version)
            ))
            .await?;
        Ok(rows.first().map(|r| {
            (
                r.first().cloned().flatten().unwrap_or_default(),
                r.get(1).cloned().flatten().unwrap_or_default(),
            )
        }))
    }

    // ── activation and the pins ────────────────────────────────────────

    /// **Point the deployment at a stored version, and pin every tenant to
    /// it**, in one transaction with the activation row and its nudge.
    ///
    /// The checks are [`registry::activate`]'s. A version already active
    /// appends nothing and moves no pin. The pins' cause is `rollback` when
    /// the version was stored before the one it replaces, by order number,
    /// and `activate` otherwise.
    ///
    /// Every tenant moves, a tenant `versions.new_tenant` started elsewhere
    /// included, because rollouts do not exist yet (increment 10).
    /// **A production deployment pins only what arrived through the
    /// promotion gate** ([`crate::promotion::require_arrival`]).
    pub async fn require_arrival(&self, version: &str) -> Result<(), VersionRefusal> {
        crate::promotion::require_arrival(self.pool, version)
            .await
            .map_err(|e| match e {
                crate::promotion::PromotionRefusal::Store(p) => VersionRefusal::Store(p),
                other => VersionRefusal::NotPromoted(other.to_string()),
            })
    }

    pub async fn activate(
        &self,
        version: &str,
        actor: &str,
        at: Timestamp,
    ) -> Result<Activated, VersionRefusal> {
        self.activate_with(version, actor, at, &MovePlan::default())
            .await
    }

    /// [`Versions::activate`], with what the caller already knows about
    /// the tenants that have a database of their own.
    ///
    /// **The seamless move** (`plan-versions.md` §2.1, increment 7). A
    /// tenant on the deployment's own database is pinned to `version` in
    /// this transaction: that database was gated before the activation. A
    /// tenant with a database of its own (`$spacedb`) is pinned now only
    /// when `plan.ready` names it. Every other one keeps its pin and gets
    /// an open move in `$moves`, in the phase `plan.held` gives or
    /// `expanding`. It keeps serving its version. The catch-up
    /// (`crate::tenant_forward`) expands its database, gates it, and
    /// switches the pin with [`Versions::finish_moves`]. Before 2026-11-23
    /// every pin moved here and a tenant whose database was behind was
    /// held closed (25i).
    ///
    /// An activation supersedes every open move: each names the version it
    /// replaces.
    ///
    /// A space moving onto a tree the version before wrote flat has its
    /// rows placed first, the writes held (`crate::tree_places`). A tenant
    /// in `plan.ready` whose own database needs that keeps its pin, and the
    /// catch-up holds that database when it switches it.
    pub async fn activate_with(
        &self,
        version: &str,
        actor: &str,
        at: Timestamp,
        plan: &MovePlan,
    ) -> Result<Activated, VersionRefusal> {
        if registry::get(self.pool, version).await?.is_none() {
            return Err(VersionRefusal::UnknownVersion(version.to_string()));
        }
        let from = registry::active_version(self.pool).await?;
        if from.as_deref() == Some(version) {
            return Ok(Activated::AlreadyActive(version.to_string()));
        }
        self.require_arrival(version).await?;
        let cause = match &from {
            Some(f) => {
                let ordinals = registry::ordinals(self.pool).await?;
                match (ordinals.get(f), ordinals.get(version)) {
                    (Some(was), Some(to)) if to < was => PinCause::Rollback,
                    _ => PinCause::Activate,
                }
            }
            None => PinCause::Activate,
        };
        ensure_revocations(self.pool).await?;
        ensure_build_tables(self.pool).await?;
        let mut ready: Vec<String> = Vec::new();
        for space in &plan.ready {
            let on = self.pin_of(space).await?.and_then(|p| p.version);
            let waits = match on {
                Some(on) => tree_places::starts_a_tree(self, &on, version).await?,
                None => false,
            };
            if !waits {
                ready.push(space.clone());
            }
        }
        let held = tree_places::hold(self, version, Moving::Shared).await?;
        let tx = self.pool.begin().await?;
        tx.rows(&pin_lock_sql()).await?;
        if let Some(mark) = mark_in(&tx, version).await? {
            tx.rollback().await?;
            return Err(self.revoked(mark, None).await);
        }
        // One deployment-wide rollout at a time (ruled 2026-11-23, Q3).
        // Read under the pin lock a rollout's start takes too.
        if let Some((id, target)) = open_rollout_in(&tx).await? {
            tx.rollback().await?;
            return Err(VersionRefusal::RolloutOpen { id, target });
        }
        // Every tenant would land below `versions.minimum`. Read under the
        // lock a setting change takes (audit L4).
        if let Err(e) = self.refuse_below_minimum_in(&tx, version).await {
            tx.rollback().await?;
            return Err(e);
        }
        registry::record_activation(&tx, version, actor, at).await?;
        // Whether any tenant has a database of its own. A deployment that
        // never attached one has no `$spacedb`, and every tenant moves now.
        let attached = tx.table_exists("$spacedb").await?;
        // A tenant in a move with dual writes (increment 11a) keeps its
        // move and its pin: only the move's own commands switch it.
        tx.rows("DELETE FROM \"$moves\" WHERE \"step\" = ''")
            .await?;
        let moving = "AND \"$space\" NOT IN (SELECT \"space\" FROM \"$moves\")";
        if !attached {
            // A tenant in a tenant build keeps the build's version.
            let keep = format!("{moving} {NOT_IN_A_BUILD}");
            repin(&tx, &repin_sql(version, actor, cause, at.0, Some(&keep))).await?;
        } else {
            let ready_sql = if ready.is_empty() {
                String::new()
            } else {
                format!(" OR \"$space\" IN ({})", sql_list(&ready))
            };
            // On the deployment's own database, never pinned before, or
            // already brought forward: pinned now.
            let now = format!(
                "AND (\"version\" IS NULL \
                  OR \"$space\" NOT IN (SELECT \"$space\" FROM \"$spacedb\"){ready_sql}) \
                 {moving} {NOT_IN_A_BUILD}"
            );
            repin(&tx, &repin_sql(version, actor, cause, at.0, Some(&now))).await?;
            // Every other tenant stays where it is, with a move open.
            tx.rows(&format!(
                "INSERT INTO \"$moves\" (\"space\", \"from\", \"to\", \"phase\", \"reason\", \
                   \"soak_until\", \"started_at\") \
                 SELECT \"$space\", \"version\", {to}, 'expanding', '', 0, {at} \
                 FROM \"$spaces\" \
                 WHERE \"state\" IN {PINNED_STATES} AND \"version\" IS NOT NULL \
                   AND \"version\" <> {to} \
                   AND \"$space\" IN (SELECT \"$space\" FROM \"$spacedb\") \
                   AND \"$space\" NOT IN (SELECT \"space\" FROM \"$moves\") \
                   {NOT_IN_A_BUILD}",
                to = sql_lit(version),
                at = at.0,
            ))
            .await?;
            for (space, (phase, reason)) in &plan.held {
                tx.rows(&format!(
                    "UPDATE \"$moves\" SET \"phase\" = {}, \"reason\" = {} \
                     WHERE \"space\" = {} AND \"step\" = ''",
                    sql_lit(phase.as_str()),
                    sql_lit(reason),
                    sql_lit(space)
                ))
                .await?;
            }
        }
        // The own space follows the activation, when a rollout pinned it.
        repin_own_in(&tx, version, actor, cause, at.0, None, None).await?;
        tx.commit().await?;
        if let Some(held) = held {
            held.release(self).await?;
        }
        Ok(Activated::Switched {
            from,
            to: version.to_string(),
        })
    }

    /// **"Active" flips to `version`, and no tenant moves**
    /// (`plan-versions.md` §3.7; ruled 2026-11-23, Q5): the end of a
    /// rollout. One activation row and its nudge, under the pin lock, so
    /// every node loads `version` and swaps: sign-in (`AuthApp`) and new
    /// tenants follow it from here. A tenant keeps its pin; only one that
    /// has none yet is pinned. Open moves to another version are closed.
    /// The own space's pin follows, as on every activation.
    ///
    /// Called by the rollout that is open, so it is not refused for it.
    /// Refused: a version not stored, revoked, or below
    /// `versions.minimum`.
    pub async fn activate_alone(
        &self,
        version: &str,
        actor: &str,
        at: Timestamp,
    ) -> Result<Activated, VersionRefusal> {
        if registry::get(self.pool, version).await?.is_none() {
            return Err(VersionRefusal::UnknownVersion(version.to_string()));
        }
        let from = registry::active_version(self.pool).await?;
        if from.as_deref() == Some(version) {
            return Ok(Activated::AlreadyActive(version.to_string()));
        }
        self.require_arrival(version).await?;
        ensure_revocations(self.pool).await?;
        let held = tree_places::hold(self, version, Moving::Own).await?;
        let tx = self.pool.begin().await?;
        tx.rows(&pin_lock_sql()).await?;
        if let Some(mark) = mark_in(&tx, version).await? {
            tx.rollback().await?;
            return Err(self.revoked(mark, None).await);
        }
        // `versions.minimum` may have been raised since the rollout
        // started. Read under the lock a setting change takes, as the
        // other 2 routes to "active" do.
        if let Err(e) = self.refuse_below_minimum_in(&tx, version).await {
            tx.rollback().await?;
            return Err(e);
        }
        registry::record_activation(&tx, version, actor, at).await?;
        tx.rows(&format!(
            "DELETE FROM \"$moves\" WHERE \"to\" <> {}",
            sql_lit(version)
        ))
        .await?;
        repin(
            &tx,
            &repin_sql(
                version,
                actor,
                PinCause::Rollout,
                at.0,
                Some("AND \"version\" IS NULL"),
            ),
        )
        .await?;
        repin_own_in(&tx, version, actor, PinCause::Rollout, at.0, None, None).await?;
        tx.commit().await?;
        if let Some(held) = held {
            held.release(self).await?;
        }
        Ok(Activated::Switched {
            from,
            to: version.to_string(),
        })
    }
}
