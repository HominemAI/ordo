//! The pins: the pin lock and stream, the own space's pin, a new tenant's pin,
//! the backfill, a move on demand, and reading pins and their history.

use std::collections::BTreeMap;

use ordo_exec::registry;
use ordo_exec::{sql_lit, PoolError};

use super::moves::{dual_move_in, end_move_in, sql_list};
use super::pin_lock::{active_in, pin_lock_sql, repin, repin_sql, PINNED_STATES};
use super::revocations::{ensure_revocations, mark_in};
use super::settings::settings_in;
use super::*;
use crate::tree_places::{self, HeldPlaces, Moving};

/// Who a pin change made at boot, by no person, is recorded as.
pub const SYSTEM_ACTOR: &str = "ordo:versions";

/// **Not in a tenant build** (`plan-versions.md` §3.8, increment 16): an
/// `AND` on `"$space"` that leaves out every tenant a build holds. An
/// activation, a rollout and the revoked-version sweep move none of them;
/// only the build does (`crate::tenant_builds`).
pub const NOT_IN_A_BUILD: &str =
    "AND \"$space\" NOT IN (SELECT \"space\" FROM \"$tenant_build_members\")";

/// The build that holds `space`, and its version, read in `tx`.
pub(crate) async fn build_of_in(
    tx: &ordo_exec::TxConn,
    space: &str,
) -> Result<Option<(String, String)>, PoolError> {
    let rows = tx
        .rows(&format!(
            "SELECT m.\"build\", b.\"version\" FROM \"$tenant_build_members\" m \
             JOIN \"$tenant_builds\" b ON b.\"name\" = m.\"build\" WHERE m.\"space\" = {}",
            sql_lit(space)
        ))
        .await?;
    Ok(rows
        .first()
        .and_then(|r| Some((r.first()?.clone()?, r.get(1)?.clone()?))))
}

/// `pins.reconcile_interval` (§7): how often a node reads every pin again,
/// whatever the stream said. Seconds.
pub const PINS_RECONCILE_SETTING: &str = "pins.reconcile_interval";
/// Its environment variable.
pub const PINS_RECONCILE_ENV: &str = "ORDO_PINS_RECONCILE_SECS";
/// Its default, in seconds.
pub const PINS_RECONCILE_DEFAULT: u64 = 30;
/// [`PINS_RECONCILE_ENV`], declared.
pub const PINS_RECONCILE: ordo_env::Number = ordo_env::Number::new(
    PINS_RECONCILE_ENV,
    ordo_env::Unit::Secs,
    PINS_RECONCILE_DEFAULT,
)
.at_least(1);

/// [`PINS_RECONCILE_ENV`], or the default when unset. A value that is not
/// a whole number of seconds from 1 is refused at boot, naming it.
pub fn pins_reconcile_from_env() -> Result<std::time::Duration, String> {
    PINS_RECONCILE.read_duration().map_err(|e| e.detail)
}

/// The open deployment-wide rollout, `(id, target)`, read inside `tx` after
/// its pin lock (`crate::rollouts`). A deployment that never started one
/// has no `$rollouts`, and answers none: the table is looked up first, so a
/// missing one does not abort `tx`.
pub(crate) async fn open_rollout_in(
    tx: &ordo_exec::TxConn,
) -> Result<Option<(i64, String)>, PoolError> {
    if !tx.table_exists("$rollouts").await? {
        return Ok(None);
    }
    let rows = tx
        .rows(
            "SELECT \"id\", \"target\" FROM \"$rollouts\" \
             WHERE \"state\" IN ('running', 'paused') ORDER BY \"id\" DESC LIMIT 1",
        )
        .await?;
    Ok(rows
        .first()
        .and_then(|r| Some((r.first()?.clone()?.parse().ok()?, r.get(1)?.clone()?))))
}

/// `$own_pin`: the version the deployment's own space is served, when a
/// rollout moved it apart from the active version (`plan-versions.md` §3.7,
/// ruled 2026-11-23, Q4 and Q5). One row at most. The own space has no
/// `$spaces` row, so its pin lives here; every change is a `$pins` row
/// too, so nodes take it from the pin stream like a tenant's.
const OWN_PIN_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$own_pin\" ( \
  \"space\" text PRIMARY KEY, \
  \"version\" text NOT NULL, \
  \"epoch\" bigint NOT NULL \
)";

/// Move the own space's pin to `to` inside `tx`, after its pin lock, when
/// it has one and it names another version: the row, its epoch, a `$pins`
/// row, the nudge. Every activation calls it, so the own space follows
/// every activation. With `space`, a row is made first, at the active
/// version. A deployment no rollout touched has no `$own_pin`.
pub(super) async fn repin_own_in(
    tx: &ordo_exec::TxConn,
    to: &str,
    actor: &str,
    cause: PinCause,
    at: u64,
    rollout: Option<i64>,
    space: Option<&str>,
) -> Result<bool, PoolError> {
    if !tx.table_exists("$own_pin").await? {
        return Ok(false);
    }
    if let Some(space) = space {
        tx.rows(&format!(
            "INSERT INTO \"$own_pin\" (\"space\", \"version\", \"epoch\") \
             SELECT {s}, coalesce((SELECT \"version\" FROM \"$activations\" \
               ORDER BY \"seq\" DESC LIMIT 1), {to}), 0 \
             WHERE NOT EXISTS (SELECT 1 FROM \"$own_pin\")",
            s = sql_lit(space),
            to = sql_lit(to),
        ))
        .await?;
    }
    let rows = tx
        .rows(&format!(
            "WITH old AS (SELECT \"space\", \"version\" FROM \"$own_pin\" \
               WHERE \"version\" <> {to} FOR UPDATE), \
             moved AS (UPDATE \"$own_pin\" o SET \"version\" = {to}, \
               \"epoch\" = o.\"epoch\" + 1 FROM old WHERE o.\"space\" = old.\"space\" \
               RETURNING o.\"space\", old.\"version\" AS \"from\", o.\"epoch\") \
             INSERT INTO \"$pins\" (\"space\", \"from\", \"to\", \"epoch\", \"actor\", \
               \"cause\", \"at\", \"rollout\") \
             SELECT \"space\", \"from\", {to}, \"epoch\", {actor}, {cause}, {at}, {rollout} \
             FROM moved RETURNING \"space\"",
            to = sql_lit(to),
            actor = sql_lit(actor),
            cause = sql_lit(cause.as_str()),
            rollout = rollout
                .map(|r| r.to_string())
                .unwrap_or_else(|| "NULL".into()),
        ))
        .await?;
    if !rows.is_empty() {
        tx.notify(PINS_CHANNEL, "").await?;
    }
    Ok(!rows.is_empty())
}

/// Why a pin moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinCause {
    /// An activation to a version stored after the one it replaced.
    Activate,
    /// An activation to a version stored before the one it replaced.
    Rollback,
    /// The tenant was just created.
    NewTenant,
    /// The tenant predates pins and was given one at boot.
    Backfill,
    /// One tenant moved on its own, by the deployment owner's act
    /// ([`Versions::pin`]): a move on demand.
    Pin,
    /// Off a revoked version, in the tenant's maintenance window
    /// ([`Versions::move_off_revoked`], ruled 2026-11-05).
    Window,
    /// Off a revoked version, on demand: the deployment owner or the app
    /// developer's own system.
    Demand,
    /// Off a revoked version, on demand by the tenant, which the app
    /// developer granted.
    Tenant,
    /// The end of a seamless move (`plan-versions.md` §2.1, increment 7):
    /// the tenant's own database took the active version, was gated
    /// against it, and the pin followed.
    Move,
    /// A rollout's batch moved it (`plan-versions.md` §3.7, increment
    /// 10). Its `$pins` row names the rollout.
    Rollout,
    /// The tenant's own database was restored from a snapshot taken on
    /// another version, and the pin followed the data (§2.9, increment 17).
    Restore,
    /// A tenant build moved it: it joined or left one, or its build was set
    /// to another version (`plan-versions.md` §3.8, increment 16).
    Build,
    /// Its version was removed, and the deployment owner named where its
    /// tenants go (`ordo versions remove --move-to`, §1.6).
    Remove,
}

impl PinCause {
    pub fn as_str(self) -> &'static str {
        match self {
            PinCause::Activate => "activate",
            PinCause::Rollback => "rollback",
            PinCause::NewTenant => "new_tenant",
            PinCause::Backfill => "backfill",
            PinCause::Pin => "pin",
            PinCause::Window => "window",
            PinCause::Demand => "demand",
            PinCause::Tenant => "tenant",
            PinCause::Move => "move",
            PinCause::Rollout => "rollout",
            PinCause::Restore => "restore",
            PinCause::Build => "build",
            PinCause::Remove => "remove",
        }
    }
}

/// One tenant's pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    pub version: Option<String>,
    pub epoch: i64,
}

/// One `$pins` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinChange {
    pub seq: i64,
    pub space: String,
    pub from: Option<String>,
    pub to: String,
    pub epoch: i64,
    pub actor: String,
    pub cause: String,
    pub at: u64,
    /// The open move this pin ended, as it stood: its `$moves` row is gone.
    /// Only the call that made the pin says so; a row read back from `$pins`
    /// has `None`.
    pub dropped: Option<Box<Move>>,
}

/// Where a restore left a tenant's pin ([`Versions::restore_pin`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestorePin {
    /// The tenant was already pinned to the restored data's version.
    Unchanged { version: String },
    /// The pin followed the data, cause `restore`.
    Pinned { change: PinChange },
    /// The data's version may not be served now (revoked, left out of
    /// `versions.served`, or below `versions.minimum`). The restore stands,
    /// the pin stays ahead of the data, and the tenant is held closed until
    /// its database is brought to its pin. `why` names the fix.
    Held {
        data: String,
        pin: Option<String>,
        why: String,
    },
}

fn pin_change_row(r: &[Option<String>]) -> Option<PinChange> {
    Some(PinChange {
        seq: r.first()?.clone()?.parse().ok()?,
        space: r.get(1)?.clone()?,
        from: r.get(2)?.clone(),
        to: r.get(3)?.clone()?,
        epoch: r.get(4)?.clone()?.parse().ok()?,
        actor: r.get(5)?.clone()?,
        cause: r.get(6)?.clone()?,
        at: r.get(7)?.clone()?.parse().ok()?,
        dropped: None,
    })
}

impl<'a> Versions<'a> {
    /// **The deployment's own space moves to `version`, apart from the
    /// active version** (`plan-versions.md` §3.7, §1.14; ruled 2026-11-23,
    /// Q4): the rollout's named step. `space` is the own space's id. Its
    /// pin is `$own_pin`, a `$pins` row records the move, and the nudge
    /// tells every node, which loads `version` and serves the own space on
    /// it. "Active", sign-in and new tenants do not move until the rollout
    /// finishes ([`Versions::activate_alone`]). `true` when it moved.
    pub async fn pin_own(
        &self,
        space: &str,
        version: &str,
        rollout: i64,
        actor: &str,
        at: u64,
    ) -> Result<bool, VersionRefusal> {
        let held = self.hold_places(version, Moving::Own).await?;
        let moved = self
            .pin_own_held(space, version, rollout, actor, at)
            .await?;
        if let Some(held) = held {
            self.release_places(held).await?;
        }
        Ok(moved)
    }

    /// [`Versions::pin_own`] for a caller that holds the writes itself: a
    /// move's own switch (`crate::dual_writes::move_own_space`).
    pub(crate) async fn pin_own_held(
        &self,
        space: &str,
        version: &str,
        rollout: i64,
        actor: &str,
        at: u64,
    ) -> Result<bool, VersionRefusal> {
        ensure_revocations(self.pool).await?;
        if self.pool.rows(OWN_PIN_DDL).await.is_err() {
            self.pool.rows(OWN_PIN_DDL).await?;
        }
        let tx = self.pool.begin().await?;
        tx.rows(&pin_lock_sql()).await?;
        if let Some(mark) = mark_in(&tx, version).await? {
            tx.rollback().await?;
            return Err(self.revoked(mark, None).await);
        }
        let moved = repin_own_in(
            &tx,
            version,
            actor,
            PinCause::Rollout,
            at,
            Some(rollout),
            Some(space),
        )
        .await?;
        tx.commit().await?;
        Ok(moved)
    }

    /// **The own space's pin, made when it has none** (increment 13): at
    /// the active version, epoch 0, with a `$pins` row and the nudge, so
    /// every node serves the own space under an epoch, and its writes check
    /// the pin fence. A seal on the deployment's database fences them at
    /// its end. `(version, epoch)`; `None` when no version is active.
    pub async fn own_pin_made(
        &self,
        space: &str,
        actor: &str,
        at: u64,
    ) -> Result<Option<(String, i64)>, VersionRefusal> {
        ensure_revocations(self.pool).await?;
        if self.pool.rows(OWN_PIN_DDL).await.is_err() {
            self.pool.rows(OWN_PIN_DDL).await?;
        }
        let tx = self.pool.begin().await?;
        tx.rows(&pin_lock_sql()).await?;
        let made = tx
            .rows(&format!(
                "INSERT INTO \"$own_pin\" (\"space\", \"version\", \"epoch\") \
                 SELECT {s}, a.\"version\", 0 FROM (SELECT \"version\" FROM \"$activations\" \
                   ORDER BY \"seq\" DESC LIMIT 1) a \
                 WHERE NOT EXISTS (SELECT 1 FROM \"$own_pin\") RETURNING \"version\"",
                s = sql_lit(space),
            ))
            .await?;
        if let Some(v) = made.first().and_then(|r| r.first().cloned().flatten()) {
            tx.rows(&format!(
                "INSERT INTO \"$pins\" (\"space\", \"from\", \"to\", \"epoch\", \"actor\", \
                 \"cause\", \"at\") VALUES ({}, NULL, {}, 0, {}, {}, {at})",
                sql_lit(space),
                sql_lit(&v),
                sql_lit(actor),
                sql_lit(PinCause::Move.as_str()),
            ))
            .await?;
            tx.notify(PINS_CHANNEL, "").await?;
        }
        let row = tx
            .rows("SELECT \"version\", \"epoch\" FROM \"$own_pin\" LIMIT 1")
            .await?;
        tx.commit().await?;
        Ok(row
            .first()
            .and_then(|r| Some((r.first()?.clone()?, r.get(1)?.clone()?.parse().ok()?))))
    }

    /// **The own space moves to `version` with a seal's end on the
    /// deployment's database** (increment 13): the version before can no
    /// longer write the sealed field there, so the own space follows the
    /// data, first, as a rollout moves it (Q4). "Active", sign-in and new
    /// tenants stay until the activation. Cause `move`. `true` when it
    /// moved.
    pub async fn pin_own_for_step(
        &self,
        space: &str,
        version: &str,
        actor: &str,
        at: u64,
    ) -> Result<bool, VersionRefusal> {
        ensure_revocations(self.pool).await?;
        if self.pool.rows(OWN_PIN_DDL).await.is_err() {
            self.pool.rows(OWN_PIN_DDL).await?;
        }
        let held = self.hold_places(version, Moving::Own).await?;
        let tx = self.pool.begin().await?;
        tx.rows(&pin_lock_sql()).await?;
        if let Some(mark) = mark_in(&tx, version).await? {
            tx.rollback().await?;
            return Err(self.revoked(mark, None).await);
        }
        let moved =
            repin_own_in(&tx, version, actor, PinCause::Move, at, None, Some(space)).await?;
        tx.commit().await?;
        if let Some(held) = held {
            self.release_places(held).await?;
        }
        Ok(moved)
    }

    /// The own space's pin, `(space, version, epoch)`, when a rollout gave
    /// it one.
    pub async fn own_pin(&self) -> Result<Option<(String, String, i64)>, VersionRefusal> {
        match self
            .pool
            .rows("SELECT \"space\", \"version\", \"epoch\" FROM \"$own_pin\" LIMIT 1")
            .await
        {
            Ok(rows) => Ok(rows.first().and_then(|r| {
                Some((
                    r.first()?.clone()?,
                    r.get(1)?.clone()?,
                    r.get(2)?.clone()?.parse().ok()?,
                ))
            })),
            Err(e) if e.is_missing_table() => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// **Move one tenant as part of rollout `rollout`** (§3.7), cause
    /// `rollout`, its `$pins` row naming the rollout. The caller has brought
    /// a tenant's own database to `version` and gated it.
    ///
    /// `version` is the rollout's target, which becomes the active version,
    /// so `versions.served` does not refuse it; a revoked version and one
    /// below `versions.minimum` are refused. `None`: the tenant was on
    /// `version` already. Refused as [`VersionRefusal::NoTenant`] when it
    /// no longer holds a pin (reaped meanwhile).
    pub async fn pin_in_rollout(
        &self,
        space: &str,
        version: &str,
        rollout: i64,
        actor: &str,
        at: u64,
    ) -> Result<Option<PinChange>, VersionRefusal> {
        ensure_revocations(self.pool).await?;
        let held = self.hold_places(version, Moving::Tenant(space)).await?;
        let tx = self.pool.begin().await?;
        tx.rows(&pin_lock_sql()).await?;
        if let Some(mark) = mark_in(&tx, version).await? {
            tx.rollback().await?;
            return Err(self.revoked(mark, None).await);
        }
        if let Err(e) = self.refuse_below_minimum_in(&tx, version).await {
            tx.rollback().await?;
            return Err(e);
        }
        let row = tx
            .rows(&format!(
                "SELECT \"version\" FROM \"$spaces\" \
                 WHERE \"$space\" = {} AND \"state\" IN {PINNED_STATES}",
                sql_lit(space)
            ))
            .await?;
        let Some(row) = row.first() else {
            tx.rollback().await?;
            return Err(VersionRefusal::NoTenant {
                space: space.to_string(),
            });
        };
        let from = row.first().cloned().flatten();
        let filter = format!("AND \"$space\" = {}", sql_lit(space));
        let moved = repin(
            &tx,
            &repin_sql(version, actor, PinCause::Rollout, at, Some(&filter)),
        )
        .await?;
        tx.rows(&format!(
            "UPDATE \"$pins\" SET \"rollout\" = {rollout} \
             WHERE \"seq\" = (SELECT max(\"seq\") FROM \"$pins\" WHERE \"space\" = {})",
            sql_lit(space)
        ))
        .await?;
        let dropped = end_move_in(&tx, space).await?.map(Box::new);
        tx.commit().await?;
        if let Some(held) = held {
            self.release_places(held).await?;
        }
        if moved.is_empty() {
            return Ok(None);
        }
        let epoch = self.pin_of(space).await?.map(|p| p.epoch).unwrap_or(0);
        Ok(Some(PinChange {
            seq: 0,
            space: space.to_string(),
            from,
            to: version.to_string(),
            epoch,
            actor: actor.to_string(),
            cause: PinCause::Rollout.as_str().to_string(),
            at,
            dropped,
        }))
    }

    /// Name rollout `rollout` on the tenant's newest `$pins` row: a move
    /// with dual writes a rollout drove pinned it at its switch (increment
    /// 11b).
    pub async fn tag_rollout(&self, space: &str, rollout: i64) -> Result<(), VersionRefusal> {
        self.pool
            .rows(&format!(
                "UPDATE \"$pins\" SET \"rollout\" = {rollout} \
                 WHERE \"seq\" = (SELECT max(\"seq\") FROM \"$pins\" WHERE \"space\" = {})",
                sql_lit(space)
            ))
            .await?;
        Ok(())
    }

    /// **Pin `spaces` back to `version`, the active version, after an
    /// aborted rollout** (ruled 2026-11-25): cause `rollback`, a new epoch
    /// each, the nudge. The caller chose tenants that rollout pinned with
    /// no soak and whose every write is kept
    /// (`crate::every_tenant::rollout_pins_back`). Under the pin lock a
    /// tenant in a move, in a tenant build, or pinned again meanwhile by a
    /// person is left; so is every tenant while a rollout is open. The
    /// deployment's own space follows when it is among them. The tenants
    /// moved.
    ///
    /// One at a time, each behind its own hold when `version` requires what
    /// the rollout's may leave out (`crate::tree_places`). One the hold
    /// refuses stays, and the next dry run says why.
    pub async fn pin_back_from_rollout(
        &self,
        spaces: &[String],
        version: &str,
        actor: &str,
        at: u64,
    ) -> Result<Vec<String>, VersionRefusal> {
        if spaces.is_empty() {
            return Ok(Vec::new());
        }
        ensure_build_tables(self.pool).await?;
        let own = self.own_pin().await?.map(|(own, _, _)| own);
        let mut back = Vec::new();
        for space in spaces {
            let moving = if own.as_deref() == Some(space) {
                Moving::Own
            } else {
                Moving::Tenant(space)
            };
            let held = match self.hold_places(version, moving).await {
                Ok(held) => held,
                Err(VersionRefusal::Places(e)) => {
                    eprintln!("rollback to {version}: `{space}` stays where it is: {e}");
                    continue;
                }
                Err(e) => return Err(e),
            };
            back.extend(
                self.pin_back_held(std::slice::from_ref(space), version, actor, at)
                    .await?,
            );
            if let Some(held) = held {
                self.release_places(held).await?;
            }
        }
        Ok(back)
    }

    /// The pins of [`Versions::pin_back_from_rollout`], in one transaction.
    async fn pin_back_held(
        &self,
        spaces: &[String],
        version: &str,
        actor: &str,
        at: u64,
    ) -> Result<Vec<String>, VersionRefusal> {
        let tx = self.pool.begin().await?;
        tx.rows(&pin_lock_sql()).await?;
        if open_rollout_in(&tx).await?.is_some()
            || active_in(&tx).await?.as_deref() != Some(version)
        {
            tx.rollback().await?;
            return Ok(Vec::new());
        }
        let list = sql_list(spaces);
        // Still the rollout's own pin: its newest `$pins` row names one.
        let filter = format!(
            "AND \"$space\" IN ({list}) \
             AND \"$space\" NOT IN (SELECT \"space\" FROM \"$moves\") {NOT_IN_A_BUILD} \
             AND (SELECT p.\"rollout\" FROM \"$pins\" p WHERE p.\"space\" = \"$space\" \
               ORDER BY p.\"seq\" DESC LIMIT 1) IS NOT NULL"
        );
        let mut moved: Vec<String> = repin(
            &tx,
            &repin_sql(version, actor, PinCause::Rollback, at, Some(&filter)),
        )
        .await?
        .into_iter()
        .filter_map(|r| r.into_iter().next().flatten())
        .collect();
        if let Some((own, _, _)) = self.own_pin().await? {
            if spaces.contains(&own)
                && repin_own_in(&tx, version, actor, PinCause::Rollback, at, None, None).await?
            {
                moved.push(own);
            }
        }
        tx.commit().await?;
        Ok(moved)
    }

    /// The version a tenant created now starts on: `versions.new_tenant`
    /// when set, the active version otherwise.
    ///
    /// The plan's default is the last version that finished a rollout
    /// (§1.3, D14). Rollouts do not exist yet, so the active version stands
    /// in for it until increment 10.
    pub async fn new_tenant_version(&self) -> Result<Option<String>, VersionRefusal> {
        if let Some(v) = self.new_tenant_setting().await? {
            return Ok(Some(v));
        }
        match registry::active_version(self.pool).await {
            Ok(v) => Ok(v),
            // No registry: nothing has ever been applied here.
            Err(e) if e.is_missing_table() => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// `versions.new_tenant`: the caller's, or the stored one. `None`:
    /// unset, the active version.
    async fn new_tenant_setting(&self) -> Result<Option<String>, VersionRefusal> {
        match self.new_tenant {
            Some(v) => Ok(Some(v.to_string())),
            None => Ok(self.settings().await?.new_tenant),
        }
    }

    /// Refuse a `versions.new_tenant` that names no stored version, a
    /// revoked one, or one the served policy leaves out. A change to the
    /// setting is checked so, and boot logs what it finds, so a deployment
    /// never starts tenants on a version it cannot load.
    pub async fn check_new_tenant(&self) -> Result<(), VersionRefusal> {
        let Some(value) = self.new_tenant_setting().await? else {
            return Ok(());
        };
        let value = value.as_str();
        if registry::get(self.pool, value).await?.is_some() {
            return match self.revocation_of(value).await? {
                Some(mark) => Err(self.revoked(mark, Some(NEW_TENANT_SETTING)).await),
                None => self.check_served(value).await,
            };
        }
        Err(VersionRefusal::Setting {
            setting: NEW_TENANT_SETTING,
            value: value.to_string(),
            stored: registry::stored(self.pool)
                .await?
                .into_iter()
                .map(|(v, _, _)| v)
                .collect(),
            hint: "or `--clear` it to start new tenants on the active version",
        })
    }

    /// Pin a tenant just created, cause `new_tenant`. The version it was
    /// pinned to; `None` when there is none to pin to, which is a
    /// deployment nothing was ever applied to. A tenant already pinned is
    /// left as it is.
    pub async fn pin_new_tenant(
        &self,
        space: &str,
        actor: &str,
        at: u64,
    ) -> Result<Option<String>, VersionRefusal> {
        ensure_revocations(self.pool).await?;
        let tx = self.pool.begin().await?;
        // The turn first, then the version: an activation that started
        // before this has committed by now, and is the one read.
        tx.rows(&pin_lock_sql()).await?;
        // The stored setting is read under the same turn, so a change to it
        // that committed first is the one this pin follows.
        let named = match self.new_tenant {
            Some(v) => Some(v.to_string()),
            None => settings_in(&tx).await?.new_tenant,
        };
        let version = match &named {
            Some(v) => Some(v.clone()),
            None => match active_in(&tx).await {
                Ok(v) => v,
                // No registry: nothing has ever been applied here.
                Err(e) if e.is_missing_table() => None,
                Err(e) => return Err(e.into()),
            },
        };
        let Some(version) = version else {
            return Ok(None);
        };
        if let Some(mark) = mark_in(&tx, &version).await? {
            tx.rollback().await?;
            let setting = named.is_some().then_some(NEW_TENANT_SETTING);
            return Err(self.revoked(mark, setting).await);
        }
        let filter = format!(
            "AND \"$space\" = {} AND \"version\" IS NULL",
            sql_lit(space)
        );
        repin(
            &tx,
            &repin_sql(&version, actor, PinCause::NewTenant, at, Some(&filter)),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(version))
    }

    /// Pin every tenant that has no pin to the active version, cause
    /// `backfill`. The tenants pinned. Idempotent: a second call finds none.
    pub async fn backfill(&self, actor: &str, at: u64) -> Result<usize, VersionRefusal> {
        ensure_revocations(self.pool).await?;
        let tx = self.pool.begin().await?;
        tx.rows(&pin_lock_sql()).await?;
        let Some(active) = active_in(&tx).await? else {
            return Ok(0);
        };
        // The active version is never revoked: a revoke of it moves the
        // deployment first. Checked all the same, as every pin target is.
        if let Some(mark) = mark_in(&tx, &active).await? {
            tx.rollback().await?;
            return Err(self.revoked(mark, None).await);
        }
        let moved = repin(
            &tx,
            &repin_sql(
                &active,
                actor,
                PinCause::Backfill,
                at,
                Some("AND \"version\" IS NULL"),
            ),
        )
        .await?
        .len();
        tx.commit().await?;
        Ok(moved)
    }

    /// **Move one tenant's pin** to the version a person named, now
    /// (`plan-versions.md` §1.3, increment 3), cause `pin`. The move on
    /// demand: the deployment owner's act today, through the door
    /// (`std.deployment.pin`) or the CLI.
    ///
    /// It is the one act every later single-tenant move calls: a move off
    /// a revoked version in the tenant's maintenance window, or on demand
    /// (ruled 2026-11-05), lands here with its own actor and the target
    /// the app developer chose, the active version by default.
    ///
    /// Refused: a version not stored or revoked, a tenant that is not
    /// `provisioning`, `active` or `paused`. A tenant already there moves
    /// nothing and answers its pin. The pin the tenant has after.
    ///
    /// A tenant a tenant build holds is refused ([`VersionRefusal::InBuild`]):
    /// only its build moves it (increment 16).
    pub async fn pin(
        &self,
        space: &str,
        name: &str,
        actor: &str,
        at: u64,
    ) -> Result<PinChange, VersionRefusal> {
        self.pin_as(space, name, actor, at, PinCause::Pin).await
    }

    /// [`Versions::pin`], with the cause written to `$pins`. Only
    /// [`PinCause::Build`] moves a tenant a build holds: the tenant builds'
    /// client (`crate::tenant_builds`) calls it so. A restore keeps an open
    /// move and points it at the restored version; [`PinCause::Move`] keeps
    /// it too, from the version named; every other cause ends it.
    pub async fn pin_as(
        &self,
        space: &str,
        name: &str,
        actor: &str,
        at: u64,
        cause: PinCause,
    ) -> Result<PinChange, VersionRefusal> {
        let version = self.resolve(name).await?;
        self.require_arrival(&version).await?;
        ensure_revocations(self.pool).await?;
        ensure_build_tables(self.pool).await?;
        // A restored database holds the places its backup was taken with,
        // and serves nothing until this pin.
        let held = match cause {
            PinCause::Restore => None,
            _ => self.hold_places(&version, Moving::Tenant(space)).await?,
        };
        let tx = self.pool.begin().await?;
        tx.rows(&pin_lock_sql()).await?;
        if let Some(mark) = mark_in(&tx, &version).await? {
            tx.rollback().await?;
            return Err(self.revoked(mark, None).await);
        }
        // Read under the lock a setting change takes, so a change racing
        // this pin is seen (security audit 2026-11-05, L4).
        let policy = self.policy_in(&tx).await?;
        if let Err(e) = self.with_policy(&policy).check_served(&version).await {
            tx.rollback().await?;
            return Err(e);
        }
        let row = tx
            .rows(&format!(
                "SELECT \"version\", \"pin_epoch\" FROM \"$spaces\" \
                 WHERE \"$space\" = {} AND \"state\" IN {PINNED_STATES}",
                sql_lit(space)
            ))
            .await?;
        let Some(row) = row.first() else {
            tx.rollback().await?;
            return Err(VersionRefusal::NoTenant {
                space: space.to_string(),
            });
        };
        let from = row.first().cloned().flatten();
        if let Some(m) = dual_move_in(&tx, space).await? {
            tx.rollback().await?;
            return Err(VersionRefusal::Moving {
                space: m.space,
                from: m.from,
                to: m.to,
                phase: m.phase.as_str().to_string(),
            });
        }
        if cause != PinCause::Build {
            if let Some((build, on)) = build_of_in(&tx, space).await? {
                tx.rollback().await?;
                return Err(VersionRefusal::InBuild {
                    space: space.to_string(),
                    build,
                    version: on,
                });
            }
        }
        let filter = format!("AND \"$space\" = {}", sql_lit(space));
        repin(&tx, &repin_sql(&version, actor, cause, at, Some(&filter))).await?;
        let mut dropped = None;
        if cause == PinCause::Move {
            // A path that stopped between two of its steps: the move goes on
            // from the version the database is at.
            tx.rows(&format!(
                "UPDATE \"$moves\" SET \"from\" = {} WHERE \"space\" = {}",
                sql_lit(&version),
                sql_lit(space),
            ))
            .await?;
        } else if cause == PinCause::Restore {
            // **The database's own cursor wins** (§2.9): a move that was
            // open goes on from the version the data is at now, and the
            // backfill reads its cursor from the restored `$backfills`. A
            // move to the version restored is no move at all.
            tx.rows(&format!(
                "DELETE FROM \"$moves\" WHERE \"space\" = {s} AND \"to\" = {v}; \
                 UPDATE \"$moves\" SET \"from\" = {v}, \"phase\" = 'expanding', \
                 \"reason\" = 'restored at ' || {v} WHERE \"space\" = {s}",
                s = sql_lit(space),
                v = sql_lit(&version)
            ))
            .await?;
        } else {
            // A person chose this tenant's version, so an open move (§2.1)
            // no longer applies to it.
            // The caller is told which move ended.
            dropped = end_move_in(&tx, space).await?.map(Box::new);
        }
        tx.commit().await?;
        if let Some(held) = held {
            self.release_places(held).await?;
        }
        let epoch = self.pin_of(space).await?.map(|p| p.epoch).unwrap_or(0);
        Ok(PinChange {
            seq: 0,
            space: space.to_string(),
            from,
            to: version,
            epoch,
            actor: actor.to_string(),
            cause: cause.as_str().to_string(),
            at,
            dropped,
        })
    }

    /// The tenants in the deployment's own database, with their versions:
    /// every pinned tenant with no database of its own.
    pub(crate) async fn shared_spaces(&self) -> Result<Vec<(String, String)>, VersionRefusal> {
        let own: std::collections::BTreeSet<String> = match ordo_exec::spacedb::all(self.pool).await
        {
            Ok(a) => a.into_iter().map(|(s, _)| s.0).collect(),
            Err(e) if e.is_missing_table() => Default::default(),
            Err(e) => return Err(e.into()),
        };
        let (pins, _) = self.all_pins().await?;
        Ok(pins
            .into_iter()
            .filter(|(s, _, _)| !own.contains(s))
            .map(|(s, v, _)| (s, v))
            .collect())
    }

    /// The spaces `moving` names that are not on `to` yet, `(space,
    /// version)`. The own space with no pin of its own is on the active
    /// version and has no name here.
    async fn spaces_off(
        &self,
        to: &str,
        moving: Moving<'_>,
    ) -> Result<Vec<(String, String)>, VersionRefusal> {
        let own = match self.own_pin().await? {
            Some((space, version, _)) => Some((space, version)),
            None => self.active_version().await?.map(|a| (String::new(), a)),
        };
        let mut out = match moving {
            Moving::Own => own.into_iter().collect(),
            Moving::Tenant(space) => match self.pin_of(space).await?.and_then(|p| p.version) {
                Some(version) => vec![(space.to_string(), version)],
                None => Vec::new(),
            },
            Moving::Shared => {
                // A tenant in a move with dual writes keeps its pin.
                let in_a_move: std::collections::BTreeSet<String> = match self.dual_moves().await {
                    Ok(m) => m.into_iter().map(|m| m.space).collect(),
                    Err(e) if e.is_missing_table() => std::collections::BTreeSet::new(),
                    Err(e) => return Err(e),
                };
                let mut all = self.shared_spaces().await?;
                all.retain(|(s, _)| !in_a_move.contains(s));
                all.extend(own.filter(|(s, _)| s.is_empty()));
                all
            }
        };
        out.retain(|(_, version)| version != to);
        Ok(out)
    }

    /// **Hold the writes and place the rows** of the spaces `moving` names,
    /// before their pins go to `to` (`crate::tree_places::hold`).
    pub(super) async fn hold_places(
        &self,
        to: &str,
        moving: Moving<'_>,
    ) -> Result<Option<HeldPlaces>, VersionRefusal> {
        let spaces = self.spaces_off(to, moving).await?;
        Ok(tree_places::hold(self.pool, self.pools, to, moving, spaces).await?)
    }

    /// The pins moved: the fences rise and the writes go on.
    pub(super) async fn release_places(&self, held: HeldPlaces) -> Result<(), VersionRefusal> {
        let (pins, _) = self.all_pins().await?;
        Ok(held.release(pins).await?)
    }

    /// **Every pin now**, for a node's whole read (boot, the reconcile
    /// tick): `(space, version, epoch)` of every tenant that holds one, and
    /// the newest `$pins` row. A database with no `$spaces` answers empty.
    pub async fn all_pins(&self) -> Result<(Vec<(String, String, i64)>, i64), VersionRefusal> {
        // The head first: a change committed between the two reads is read
        // again from the stream, and a pin never moves back.
        let head = match self
            .pool
            .rows("SELECT coalesce(max(\"seq\"), 0) FROM \"$pins\"")
            .await
        {
            Ok(r) => r
                .first()
                .and_then(|r| r.first().cloned().flatten())
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            Err(e) if e.is_missing_table() => return Ok((Vec::new(), 0)),
            Err(e) => return Err(e.into()),
        };
        let rows = match self
            .pool
            .rows(&format!(
                "SELECT \"$space\", \"version\", \"pin_epoch\" FROM \"$spaces\" \
                 WHERE \"version\" IS NOT NULL AND \"state\" IN {PINNED_STATES}"
            ))
            .await
        {
            Ok(rows) => rows,
            Err(e) if e.is_missing_table() || e.is_missing_column() => {
                return Ok((Vec::new(), head))
            }
            Err(e) => return Err(e.into()),
        };
        let mut pins: Vec<(String, String, i64)> = rows
            .into_iter()
            .filter_map(|r| {
                Some((
                    r.first()?.clone()?,
                    r.get(1)?.clone()?,
                    r.get(2)?.clone()?.parse().ok()?,
                ))
            })
            .collect();
        // The deployment's own space, when a rollout pinned it (§3.7).
        pins.extend(self.own_pin().await?);
        Ok((pins, head))
    }

    /// **The pin stream** (§1.8, ask 17): every `$pins` row after `seq`,
    /// oldest first, at most `limit`. See [`PINS_CHANNEL`] for why a reader
    /// that keeps the newest `seq` it read misses none.
    pub async fn pins_since(
        &self,
        seq: i64,
        limit: usize,
    ) -> Result<Vec<PinChange>, VersionRefusal> {
        let rows = match self
            .pool
            .rows(&format!(
                "SELECT \"seq\", \"space\", \"from\", \"to\", \"epoch\", \"actor\", \
                 \"cause\", \"at\" FROM \"$pins\" WHERE \"seq\" > {seq} \
                 ORDER BY \"seq\" LIMIT {limit}"
            ))
            .await
        {
            Ok(rows) => rows,
            Err(e) if e.is_missing_table() => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        Ok(rows.iter().filter_map(|r| pin_change_row(r)).collect())
    }

    /// One tenant's pin. `None` when there is no such tenant.
    pub async fn pin_of(&self, space: &str) -> Result<Option<Pin>, VersionRefusal> {
        let rows = self
            .pool
            .rows(&format!(
                "SELECT \"version\", \"pin_epoch\" FROM \"$spaces\" WHERE \"$space\" = {}",
                sql_lit(space)
            ))
            .await?;
        Ok(rows.first().map(|r| Pin {
            version: r.first().cloned().flatten(),
            epoch: r
                .get(1)
                .cloned()
                .flatten()
                .and_then(|e| e.parse().ok())
                .unwrap_or(0),
        }))
    }

    /// **May a tenant be pinned to `version` now?** The questions
    /// [`Versions::pin_as`] asks of the version itself, for a caller that
    /// changes the tenant's database before it pins it.
    pub async fn takes_pins(&self, version: &str) -> Result<(), VersionRefusal> {
        self.require_arrival(version).await?;
        if let Some(mark) = self.revocation_of(version).await? {
            return Err(self.revoked(mark, None).await);
        }
        self.check_served(version).await
    }

    /// The `(version, epoch)` `space` is served under: a tenant's pin, or the
    /// own space's. `None` when it has none.
    pub async fn served_pin(&self, space: &str) -> Result<Option<(String, i64)>, VersionRefusal> {
        // A deployment with no tenants may have no `$spaces`.
        let tenant = match self.pin_of(space).await {
            Err(e) if e.is_missing_table() => None,
            r => r?,
        };
        if let Some(p) = tenant {
            return Ok(p.version.map(|v| (v, p.epoch)));
        }
        Ok(self
            .own_pin()
            .await?
            .filter(|(own, _, _)| own == space)
            .map(|(_, version, epoch)| (version, epoch)))
    }

    /// **`pool` as `space`'s own handle**, writing as `version` under the
    /// epoch of its pin, for a writer that is no request (an import, a
    /// clone). Its writes are fenced as a request's are. Read together with
    /// the version: a pin that names another version by now is
    /// [`PoolError::PinMoved`], never that version's epoch.
    pub async fn handle_of(
        &self,
        pool: &ordo_exec::Pool,
        space: &ordo_crypto::SpaceId,
        version: &str,
    ) -> Result<ordo_exec::Pool, VersionRefusal> {
        let own = pool.for_space(space);
        match self.served_pin(&space.0).await? {
            None => Ok(own),
            Some((v, epoch)) if v == version => Ok(own.with_pin_epoch(epoch)),
            Some((_, fence)) => Err(PoolError::PinMoved {
                space: space.0.clone(),
                held: None,
                fence,
            }
            .into()),
        }
    }

    /// One tenant's pin changes, oldest first.
    pub async fn pin_history(&self, space: &str) -> Result<Vec<PinChange>, VersionRefusal> {
        let rows = self
            .pool
            .rows(&format!(
                "SELECT \"seq\", \"space\", \"from\", \"to\", \"epoch\", \"actor\", \"cause\", \
                 \"at\" FROM \"$pins\" WHERE \"space\" = {} ORDER BY \"seq\"",
                sql_lit(space)
            ))
            .await?;
        Ok(rows.iter().filter_map(|r| pin_change_row(r)).collect())
    }

    /// How many tenants are pinned to each version. A version no tenant is
    /// pinned to is absent. A database with no `$spaces` answers empty.
    pub async fn tenants_per_version(&self) -> Result<BTreeMap<String, u64>, VersionRefusal> {
        let rows = match self
            .pool
            .rows(&format!(
                "SELECT \"version\", count(*) FROM \"$spaces\" \
                 WHERE \"version\" IS NOT NULL AND \"state\" IN {PINNED_STATES} \
                 GROUP BY \"version\""
            ))
            .await
        {
            Ok(rows) => rows,
            Err(e) if e.is_missing_table() || e.is_missing_column() => return Ok(BTreeMap::new()),
            Err(e) => return Err(e.into()),
        };
        Ok(rows
            .into_iter()
            .filter_map(|r| Some((r.first()?.clone()?, r.get(1)?.clone()?.parse().ok()?)))
            .collect())
    }

    /// **Every version a tenant is served now**: the active one, each one a
    /// tenant is pinned to, and the own space's when a rollout moved it
    /// ahead. Sorted, each once. A database from before versions answers
    /// empty.
    pub async fn served(&self) -> Result<Vec<String>, VersionRefusal> {
        let mut out: Vec<String> = self.tenants_per_version().await?.into_keys().collect();
        out.extend(self.active_version().await?);
        out.extend(self.own_pin().await?.map(|(_, v, _)| v));
        out.sort();
        out.dedup();
        Ok(out)
    }

    /// **When `version` last served**, in seconds: `now` while it is
    /// active, the deployment's own space is on it, or a tenant is pinned
    /// to it; else the latest of a tenant leaving it (`$pins`) and the
    /// activation that replaced it (`$activations`). `None`: it never
    /// served, so no backup or bundle can be at it.
    pub async fn last_served(
        &self,
        version: &str,
        now: u64,
    ) -> Result<Option<u64>, VersionRefusal> {
        if self.active_version().await?.as_deref() == Some(version) {
            return Ok(Some(now));
        }
        if self.own_pin().await?.is_some_and(|(_, v, _)| v == version) {
            return Ok(Some(now));
        }
        if self
            .tenants_per_version()
            .await?
            .get(version)
            .is_some_and(|n| *n > 0)
        {
            return Ok(Some(now));
        }
        let v = sql_lit(version);
        let read = |sql: String| async move {
            match self.pool.rows(&sql).await {
                Ok(rows) => Ok(rows
                    .first()
                    .and_then(|r| r.first().cloned().flatten())
                    .and_then(|s| s.parse::<u64>().ok())),
                Err(e) if e.is_missing_table() => Ok(None),
                Err(e) => Err(VersionRefusal::from(e)),
            }
        };
        let left = read(format!(
            "SELECT max(\"at\") FROM \"$pins\" WHERE \"from\" = {v}"
        ))
        .await?;
        let replaced = read(format!(
            "SELECT max(n.\"at\") FROM \"$activations\" a, LATERAL ( \
               SELECT b.\"at\" FROM \"$activations\" b WHERE b.\"seq\" > a.\"seq\" \
               ORDER BY b.\"seq\" LIMIT 1) n \
             WHERE a.\"version\" = {v}"
        ))
        .await?;
        Ok(left.max(replaced))
    }
}
