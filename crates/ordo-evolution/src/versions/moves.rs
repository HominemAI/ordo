//! The moves: a tenant still on an older version while its database is
//! brought to the active one, moves with dual writes, and moving off a revoked
//! version.

use std::collections::BTreeMap;

use ordo_exec::registry;
use ordo_exec::{sql_lit, PoolError};

use super::pin_lock::{active_in, pin_lock_sql, repin, repin_sql, PINNED_STATES};
use super::revocations::{ensure_revocations, mark_in, mark_sql};
use super::*;
use crate::tree_places::{Moving, PlacesRefusal};

/// Where an open move stands (`$moves.phase`, §2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MovePhase {
    /// Recorded by the activation; the catch-up has not tried it yet.
    Expanding,
    /// The tenant's database could not be reached or did not answer. It
    /// is tried again; ruled 2026-11-23 (Q10) as waiting, never failed.
    Waiting,
    /// The change was refused by name. The tenant stays on its version
    /// until a new version is activated.
    Refused,
    /// A move with dual writes (increment 11a): the expand landed, the
    /// backfill worker fills the new shape, and every write the tenant
    /// makes on `from` writes both shapes.
    Backfilling,
    /// Verified: both shapes are full and current. The tenant still
    /// serves `from` and writes both. A revert in the soak returns here.
    Gated,
    /// The pin switched to `to`. Every write the tenant makes writes the
    /// old shape too, so a revert is a pin switch, until `soak_until`.
    Soaking,
}

impl MovePhase {
    pub fn as_str(self) -> &'static str {
        match self {
            MovePhase::Expanding => "expanding",
            MovePhase::Waiting => "waiting",
            MovePhase::Refused => "refused",
            MovePhase::Backfilling => "backfilling",
            MovePhase::Gated => "gated",
            MovePhase::Soaking => "soaking",
        }
    }

    pub fn parse(text: &str) -> MovePhase {
        match text {
            "waiting" => MovePhase::Waiting,
            "refused" => MovePhase::Refused,
            "backfilling" => MovePhase::Backfilling,
            "gated" => MovePhase::Gated,
            "soaking" => MovePhase::Soaking,
            _ => MovePhase::Expanding,
        }
    }
}

/// One open move: a tenant still on `from` while the active version is
/// `to`, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Move {
    pub space: String,
    pub from: String,
    pub to: String,
    pub phase: MovePhase,
    /// Empty until a try fails. Never shown to the tenant's people.
    pub reason: String,
    pub started_at: u64,
    /// The stored plan's digest, for a move with dual writes (increment
    /// 11a). Empty for an activation's move (increment 7).
    pub step: String,
    /// When the soak ends, in seconds. 0 outside `soaking`.
    pub soak_until: u64,
    /// The move overlays, as `crate::dual_writes` renders them. Empty for
    /// an activation's move.
    pub overlay: String,
}

impl Move {
    /// One line for the deployment owner.
    pub fn line(&self) -> String {
        match self.phase {
            MovePhase::Expanding => format!(
                "{} stays on {} while its database is brought to {}",
                self.space, self.from, self.to
            ),
            MovePhase::Waiting => format!(
                "{} stays on {} and waits for its database ({}); moving to {} is tried again",
                self.space, self.from, self.reason, self.to
            ),
            MovePhase::Refused => format!(
                "{} stays on {} and keeps serving it: moving to {} was refused: {}",
                self.space, self.from, self.to, self.reason
            ),
            MovePhase::Backfilling => format!(
                "{} serves {} while its database is filled for {}; every write keeps both shapes{}",
                self.space,
                self.from,
                self.to,
                if self.reason.is_empty() {
                    String::new()
                } else {
                    format!(" (last try: {})", self.reason)
                }
            ),
            MovePhase::Gated => format!(
                "{} serves {}; its database holds {} too, and every write keeps both shapes",
                self.space, self.from, self.to
            ),
            MovePhase::Soaking => format!(
                "{} serves {} in its soak until {}; every write keeps {}'s shape too, so a revert \
                 loses nothing",
                self.space,
                self.to,
                utc_minute(self.soak_until),
                self.from
            ),
        }
    }

    /// A move with dual writes (increment 11a), rather than an activation's.
    pub fn is_dual(&self) -> bool {
        !self.step.is_empty()
    }
}

/// What an activation knows about the tenants with a database of their
/// own ([`Versions::activate_with`]): which databases already took the
/// version, and why the others did not.
#[derive(Debug, Clone, Default)]
pub struct MovePlan {
    /// Tenants whose database records the version: pinned at once.
    pub ready: std::collections::BTreeSet<String>,
    /// Tenants whose database did not take it, with the phase and reason
    /// their move starts in.
    pub held: BTreeMap<String, (MovePhase, String)>,
}

const MOVE_COLUMNS: &str = "\"space\", \"from\", \"to\", \"phase\", \"reason\", \"started_at\", \
                            \"step\", \"soak_until\", \"overlay\"";

fn move_row(r: &[Option<String>]) -> Option<Move> {
    Some(Move {
        space: r.first()?.clone()?,
        from: r.get(1)?.clone()?,
        to: r.get(2)?.clone()?,
        phase: MovePhase::parse(r.get(3)?.as_deref()?),
        reason: r.get(4).cloned().flatten().unwrap_or_default(),
        started_at: r.get(5)?.clone()?.parse().ok()?,
        step: r.get(6).cloned().flatten().unwrap_or_default(),
        soak_until: r
            .get(7)
            .cloned()
            .flatten()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0),
        overlay: r.get(8).cloned().flatten().unwrap_or_default(),
    })
}

/// Raise one tenant's pin epoch without moving its version, cause `move`,
/// and nudge the pin stream: a move with dual writes changed what its
/// writes carry. The epoch after.
async fn bump_in(
    tx: &ordo_exec::TxConn,
    space: &str,
    actor: &str,
    at: u64,
) -> Result<i64, PoolError> {
    let rows = tx
        .rows(&format!(
            "WITH bumped AS ( \
               UPDATE \"$spaces\" SET \"pin_epoch\" = \"pin_epoch\" + 1 \
               WHERE \"$space\" = {space} AND \"version\" IS NOT NULL \
               RETURNING \"$space\" AS \"space\", \"version\", \"pin_epoch\") \
             INSERT INTO \"$pins\" (\"space\", \"from\", \"to\", \"epoch\", \"actor\", \"cause\", \"at\") \
             SELECT \"space\", \"version\", \"version\", \"pin_epoch\", {}, {}, {at} FROM bumped \
             RETURNING \"epoch\"",
            sql_lit(actor),
            sql_lit(PinCause::Move.as_str()),
            space = sql_lit(space),
        ))
        .await?;
    tx.notify(PINS_CHANNEL, "").await?;
    Ok(rows
        .first()
        .and_then(|r| r.first().cloned().flatten())
        .and_then(|e| e.parse().ok())
        .unwrap_or(0))
}

/// The tenant's open move with dual writes, read inside `tx`.
pub(super) async fn dual_move_in(
    tx: &ordo_exec::TxConn,
    space: &str,
) -> Result<Option<Move>, PoolError> {
    let rows = tx
        .rows(&format!(
            "SELECT {MOVE_COLUMNS} FROM \"$moves\" WHERE \"space\" = {} AND \"step\" <> ''",
            sql_lit(space)
        ))
        .await?;
    Ok(rows.first().and_then(|r| move_row(r)))
}

/// End the tenant's open move inside `tx`, and answer the move that ended.
/// `None`: it had none.
pub(super) async fn end_move_in(
    tx: &ordo_exec::TxConn,
    space: &str,
) -> Result<Option<Move>, PoolError> {
    let rows = tx
        .rows(&format!(
            "DELETE FROM \"$moves\" WHERE \"space\" = {} RETURNING {MOVE_COLUMNS}",
            sql_lit(space)
        ))
        .await?;
    Ok(rows.first().and_then(|r| move_row(r)))
}

pub(super) fn sql_list(items: &[String]) -> String {
    items
        .iter()
        .map(|s| sql_lit(s))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whose choice a move's target was ([`Versions::move_target`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetSource {
    /// The tenant's own, `$move_targets`.
    Tenant,
    /// The revoke's `--move-to`.
    Revoke,
    /// None was named: the active version, the default.
    Active,
}

impl TargetSource {
    pub fn as_str(self) -> &'static str {
        match self {
            TargetSource::Tenant => "tenant",
            TargetSource::Revoke => "revoke",
            TargetSource::Active => "active",
        }
    }
}

/// Where a tenant goes off a revoked version, and whose choice it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveTarget {
    pub version: String,
    pub source: TargetSource,
}

/// What [`Versions::move_off_revoked`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovedOff {
    pub change: PinChange,
    pub source: TargetSource,
}

impl<'a> Versions<'a> {
    /// Reopen one tenant's refused move (§2.1, increment 7), so the
    /// catch-up tries it again: phase `expanding`, reason cleared. The
    /// move it reopened; `None` when the tenant has no refused move.
    pub async fn retry_move(&self, space: &str) -> Result<Option<Move>, VersionRefusal> {
        let sql = format!(
            "UPDATE \"$moves\" SET \"phase\" = 'expanding', \"reason\" = '' \
             WHERE \"space\" = {} AND \"phase\" = 'refused' RETURNING {MOVE_COLUMNS}",
            sql_lit(space)
        );
        let rows = match self.pool.rows(&sql).await {
            Ok(r) => r,
            Err(e) if e.is_missing_table() => return Ok(None),
            Err(e) if e.is_missing_column() => {
                ensure_revocations(self.pool).await?;
                self.pool.rows(&sql).await?
            }
            Err(e) => return Err(e.into()),
        };
        Ok(rows.first().and_then(|r| move_row(r)))
    }

    /// **Every open move** (§2.1), oldest first. A database with no
    /// `$moves` answers empty.
    pub async fn moves(&self) -> Result<Vec<Move>, VersionRefusal> {
        let sql =
            format!("SELECT {MOVE_COLUMNS} FROM \"$moves\" ORDER BY \"started_at\", \"space\"");
        let rows = match self.pool.rows(&sql).await {
            Ok(r) => r,
            Err(e) if e.is_missing_table() => return Ok(vec![]),
            Err(e) if e.is_missing_column() => {
                ensure_revocations(self.pool).await?;
                self.pool.rows(&sql).await?
            }
            Err(e) => return Err(e.into()),
        };
        Ok(rows.iter().filter_map(|r| move_row(r)).collect())
    }

    /// Say where one open move to `to` stands, after a try. A move that is
    /// gone (finished, or superseded by another activation) is left gone.
    pub async fn note_move(
        &self,
        space: &str,
        to: &str,
        phase: MovePhase,
        reason: &str,
    ) -> Result<(), VersionRefusal> {
        ensure_revocations(self.pool).await?;
        self.pool
            .rows(&format!(
                "UPDATE \"$moves\" SET \"phase\" = {}, \"reason\" = {} \
                 WHERE \"space\" = {} AND \"to\" = {}",
                sql_lit(phase.as_str()),
                sql_lit(reason),
                sql_lit(space),
                sql_lit(to)
            ))
            .await?;
        Ok(())
    }

    /// **Switch the pins of moves that are done** (§2.1 step 5): each of
    /// `spaces` with an open move to `to` is pinned to `to`, cause `move`,
    /// and its move closed, in one transaction with its `$pins` row. The
    /// caller has brought each tenant's database to `to` and gated it. A
    /// space whose move is gone, or names another version, is left alone.
    /// The spaces that moved.
    pub async fn finish_moves(
        &self,
        spaces: &[String],
        to: &str,
        actor: &str,
        at: u64,
    ) -> Result<Vec<String>, VersionRefusal> {
        if spaces.is_empty() {
            return Ok(vec![]);
        }
        // A tenant whose database makes a tree of rows its version writes
        // flat: its writes are held while its pin moves, one database at a
        // time. One that cannot be held says why on its move and stays.
        let mut moved = Vec::new();
        let mut rest = Vec::new();
        for space in spaces {
            match self.hold_places(to, Moving::Tenant(space)).await {
                Ok(None) => rest.push(space.clone()),
                Ok(Some(held)) => {
                    moved.extend(
                        self.finish_moves_in(std::slice::from_ref(space), to, actor, at)
                            .await?,
                    );
                    self.release_places(held).await?;
                }
                Err(VersionRefusal::Places(e)) => {
                    let phase = if e.transient() {
                        MovePhase::Waiting
                    } else {
                        MovePhase::Refused
                    };
                    self.note_move(space, to, phase, &e.to_string()).await?;
                }
                Err(e) => return Err(e),
            }
        }
        if !rest.is_empty() {
            moved.extend(self.finish_moves_in(&rest, to, actor, at).await?);
        }
        Ok(moved)
    }

    /// The pins of [`Versions::finish_moves`], in one transaction.
    async fn finish_moves_in(
        &self,
        spaces: &[String],
        to: &str,
        actor: &str,
        at: u64,
    ) -> Result<Vec<String>, VersionRefusal> {
        ensure_revocations(self.pool).await?;
        let tx = self.pool.begin().await?;
        tx.rows(&pin_lock_sql()).await?;
        if let Some(mark) = mark_in(&tx, to).await? {
            tx.rollback().await?;
            return Err(self.revoked(mark, None).await);
        }
        let open = format!(
            "SELECT \"space\" FROM \"$moves\" WHERE \"to\" = {} AND \"space\" IN ({})",
            sql_lit(to),
            sql_list(spaces)
        );
        let filter = format!("AND \"$space\" IN ({open})");
        let moved: Vec<String> = repin(
            &tx,
            &repin_sql(to, actor, PinCause::Move, at, Some(&filter)),
        )
        .await?
        .into_iter()
        .filter_map(|r| r.into_iter().next().flatten())
        .collect();
        // A tenant already on `to` (pinned by hand meanwhile) closes too.
        tx.rows(&format!(
            "DELETE FROM \"$moves\" WHERE \"to\" = {} AND \"space\" IN ({})",
            sql_lit(to),
            sql_list(spaces)
        ))
        .await?;
        tx.commit().await?;
        Ok(moved)
    }

    // ── moves with dual writes (increment 11a) ─────────────────────────

    /// The tenant's open move with dual writes, if any.
    pub async fn dual_move(&self, space: &str) -> Result<Option<Move>, VersionRefusal> {
        Ok(self
            .moves()
            .await?
            .into_iter()
            .find(|m| m.space == space && m.is_dual()))
    }

    /// Every open move with dual writes.
    pub async fn dual_moves(&self) -> Result<Vec<Move>, VersionRefusal> {
        Ok(self
            .moves()
            .await?
            .into_iter()
            .filter(Move::is_dual)
            .collect())
    }

    /// **Open a move with dual writes** for one tenant pinned to `from`
    /// (`plan-backfill-dual-writes.md` §1): the move, its step and its
    /// overlays, in phase `expanding`, and the tenant's pin epoch raised in
    /// the same transaction, so every node takes the overlays before it
    /// writes again (the pin fence refuses one that has not). An
    /// activation's move for the tenant is replaced. The epoch after.
    // The move's two ends, its step and overlays, and who and when: each
    // is one column of the row it writes.
    #[allow(clippy::too_many_arguments)]
    pub async fn open_dual_move(
        &self,
        space: &str,
        from: &str,
        to: &str,
        step: &str,
        overlay: &str,
        actor: &str,
        at: u64,
    ) -> Result<i64, VersionRefusal> {
        ensure_revocations(self.pool).await?;
        let tx = self.pool.begin().await?;
        tx.rows(&pin_lock_sql()).await?;
        if let Some(m) = dual_move_in(&tx, space).await? {
            tx.rollback().await?;
            return Err(VersionRefusal::Moving {
                space: m.space,
                from: m.from,
                to: m.to,
                phase: m.phase.as_str().to_string(),
            });
        }
        let held = tx
            .rows(&format!(
                "SELECT \"version\" FROM \"$spaces\" WHERE \"$space\" = {} \
                 AND \"state\" IN {PINNED_STATES} FOR UPDATE",
                sql_lit(space)
            ))
            .await?;
        let Some(version) = held.first().and_then(|r| r.first().cloned().flatten()) else {
            tx.rollback().await?;
            return Err(VersionRefusal::NoTenant {
                space: space.to_string(),
            });
        };
        if version != from {
            tx.rollback().await?;
            return Err(VersionRefusal::MoveTo(format!(
                "tenant `{space}` is on {version}, and the step starts from {from}: replay it \
                 to {from} first (`ordo evolve --tenant {space} --to {from}`)"
            )));
        }
        tx.rows(&format!(
            "DELETE FROM \"$moves\" WHERE \"space\" = {}",
            sql_lit(space)
        ))
        .await?;
        tx.rows(&format!(
            "INSERT INTO \"$moves\" (\"space\", \"from\", \"to\", \"phase\", \"reason\", \
               \"soak_until\", \"started_at\", \"step\", \"overlay\") \
             VALUES ({}, {}, {}, 'expanding', '', 0, {at}, {}, {})",
            sql_lit(space),
            sql_lit(from),
            sql_lit(to),
            sql_lit(step),
            sql_lit(overlay),
        ))
        .await?;
        let epoch = bump_in(&tx, space, actor, at).await?;
        tx.commit().await?;
        Ok(epoch)
    }

    /// Say where a move with dual writes stands. The overlays do not
    /// change, so no pin epoch moves.
    pub async fn note_dual_move(
        &self,
        space: &str,
        phase: MovePhase,
        reason: &str,
    ) -> Result<(), VersionRefusal> {
        self.pool
            .rows(&format!(
                "UPDATE \"$moves\" SET \"phase\" = {}, \"reason\" = {} \
                 WHERE \"space\" = {} AND \"step\" <> ''",
                sql_lit(phase.as_str()),
                sql_lit(reason),
                sql_lit(space)
            ))
            .await?;
        Ok(())
    }

    /// **The switch** (§2.1 step 5): the tenant's pin moves from the move's
    /// `from` to its `to`, cause `move`, and the move enters its soak until
    /// `soak_until`, in one transaction. Only from `gated`.
    pub async fn switch_dual_move(
        &self,
        space: &str,
        actor: &str,
        at: u64,
        soak_until: u64,
    ) -> Result<PinChange, VersionRefusal> {
        self.flip_dual_move(
            space,
            MovePhase::Gated,
            MovePhase::Soaking,
            actor,
            at,
            soak_until,
        )
        .await
    }

    /// **A revert in the soak** (`plan-backfill-dual-writes.md` §1): the
    /// pin moves back to the move's `from`, cause `rollback`, and the move
    /// returns to `gated`, both shapes still current. Only from `soaking`.
    pub async fn revert_dual_move(
        &self,
        space: &str,
        actor: &str,
        at: u64,
    ) -> Result<PinChange, VersionRefusal> {
        self.flip_dual_move(space, MovePhase::Soaking, MovePhase::Gated, actor, at, 0)
            .await
    }

    async fn flip_dual_move(
        &self,
        space: &str,
        expect: MovePhase,
        next: MovePhase,
        actor: &str,
        at: u64,
        soak_until: u64,
    ) -> Result<PinChange, VersionRefusal> {
        let tx = self.pool.begin().await?;
        tx.rows(&pin_lock_sql()).await?;
        let Some(m) = dual_move_in(&tx, space).await? else {
            tx.rollback().await?;
            return Err(VersionRefusal::NoMove {
                space: space.to_string(),
            });
        };
        if m.phase != expect {
            tx.rollback().await?;
            return Err(VersionRefusal::Moving {
                space: m.space,
                from: m.from,
                to: m.to,
                phase: m.phase.as_str().to_string(),
            });
        }
        let (to, cause) = if next == MovePhase::Soaking {
            (&m.to, PinCause::Move)
        } else {
            (&m.from, PinCause::Rollback)
        };
        if let Some(mark) = mark_in(&tx, to).await? {
            tx.rollback().await?;
            return Err(self.revoked(mark, None).await);
        }
        let filter = format!("AND \"$space\" = {}", sql_lit(space));
        repin(&tx, &repin_sql(to, actor, cause, at, Some(&filter))).await?;
        tx.rows(&format!(
            "UPDATE \"$moves\" SET \"phase\" = {}, \"soak_until\" = {soak_until}, \
             \"reason\" = '' WHERE \"space\" = {} AND \"step\" <> ''",
            sql_lit(next.as_str()),
            sql_lit(space)
        ))
        .await?;
        let epoch = tx
            .rows(&format!(
                "SELECT \"pin_epoch\" FROM \"$spaces\" WHERE \"$space\" = {}",
                sql_lit(space)
            ))
            .await?
            .first()
            .and_then(|r| r.first().cloned().flatten())
            .and_then(|e| e.parse().ok())
            .unwrap_or(0);
        tx.commit().await?;
        Ok(PinChange {
            seq: 0,
            space: space.to_string(),
            from: Some(if next == MovePhase::Soaking {
                m.from.clone()
            } else {
                m.to.clone()
            }),
            to: to.clone(),
            epoch,
            actor: actor.to_string(),
            cause: cause.as_str().to_string(),
            at,
            dropped: None,
        })
    }

    /// **The soak's close**: the move leaves `$moves` and the tenant's pin
    /// epoch rises, so every node drops its overlays. Only from `soaking`.
    /// The caller has made the database the move's `to` alone first. The
    /// epoch after.
    pub async fn close_dual_move(
        &self,
        space: &str,
        actor: &str,
        at: u64,
    ) -> Result<i64, VersionRefusal> {
        let tx = self.pool.begin().await?;
        tx.rows(&pin_lock_sql()).await?;
        match dual_move_in(&tx, space).await? {
            None => {
                tx.rollback().await?;
                return Err(VersionRefusal::NoMove {
                    space: space.to_string(),
                });
            }
            Some(m) if m.phase != MovePhase::Soaking => {
                tx.rollback().await?;
                return Err(VersionRefusal::Moving {
                    space: m.space,
                    from: m.from,
                    to: m.to,
                    phase: m.phase.as_str().to_string(),
                });
            }
            Some(_) => {}
        }
        tx.rows(&format!(
            "DELETE FROM \"$moves\" WHERE \"space\" = {}",
            sql_lit(space)
        ))
        .await?;
        let epoch = bump_in(&tx, space, actor, at).await?;
        tx.commit().await?;
        Ok(epoch)
    }

    // ── moving off a revoked version (ruled 2026-11-05) ───────────────────

    /// **Set where one tenant goes off a revoked version**, or clear it
    /// (`None`), so the revoke's target or the active version applies. The
    /// deployment owner's act. A version not stored, or revoked, is
    /// refused, and so is a tenant that is not `provisioning`, `active` or
    /// `paused`. Answers the version set.
    pub async fn set_move_target(
        &self,
        space: &str,
        name: Option<&str>,
        actor: &str,
        at: u64,
    ) -> Result<Option<String>, VersionRefusal> {
        let version = match name {
            Some(n) => Some(self.resolve(n).await?),
            None => None,
        };
        ensure_revocations(self.pool).await?;
        let tx = self.pool.begin().await?;
        tx.rows(&pin_lock_sql()).await?;
        // Under the lock, as a pin reads it (audit L4).
        let policy = self.policy_in(&tx).await?;
        if let Some(v) = &version {
            if let Err(e) = self.with_policy(&policy).check_served(v).await {
                tx.rollback().await?;
                return Err(e);
            }
        }
        let held = tx
            .rows(&format!(
                "SELECT 1 FROM \"$spaces\" WHERE \"$space\" = {} AND \"state\" IN {PINNED_STATES}",
                sql_lit(space)
            ))
            .await?;
        if held.is_empty() {
            tx.rollback().await?;
            return Err(VersionRefusal::NoTenant {
                space: space.to_string(),
            });
        }
        match &version {
            Some(v) => {
                if let Some(mark) = mark_in(&tx, v).await? {
                    tx.rollback().await?;
                    return Err(self.revoked(mark, None).await);
                }
                tx.rows(&format!(
                    "INSERT INTO \"$move_targets\" (\"space\", \"version\", \"set_by\", \"set_at\") \
                     VALUES ({s}, {v}, {a}, {at}) ON CONFLICT (\"space\") DO UPDATE SET \
                     \"version\" = EXCLUDED.\"version\", \"set_by\" = EXCLUDED.\"set_by\", \
                     \"set_at\" = EXCLUDED.\"set_at\"",
                    s = sql_lit(space),
                    v = sql_lit(v),
                    a = sql_lit(actor),
                ))
                .await?;
            }
            None => {
                tx.rows(&format!(
                    "DELETE FROM \"$move_targets\" WHERE \"space\" = {}",
                    sql_lit(space)
                ))
                .await?;
            }
        }
        tx.commit().await?;
        Ok(version)
    }

    /// The tenant's own move target, when one is set.
    pub async fn move_target_of(&self, space: &str) -> Result<Option<String>, VersionRefusal> {
        match self
            .pool
            .rows(&format!(
                "SELECT \"version\" FROM \"$move_targets\" WHERE \"space\" = {}",
                sql_lit(space)
            ))
            .await
        {
            Ok(rows) => Ok(rows.first().and_then(|r| r.first().cloned().flatten())),
            Err(e) if e.is_missing_table() => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// **Where a tenant on a revoked version goes**, and whose choice that
    /// was: its own target, the revoke's, or the active version. `mark` is
    /// the revoke of the version it is on.
    async fn move_target_in(
        tx: &ordo_exec::TxConn,
        space: &str,
        mark: Option<&Revocation>,
    ) -> Result<Option<MoveTarget>, PoolError> {
        let own = tx
            .rows(&format!(
                "SELECT \"version\" FROM \"$move_targets\" WHERE \"space\" = {}",
                sql_lit(space)
            ))
            .await?;
        if let Some(v) = own.first().and_then(|r| r.first().cloned().flatten()) {
            return Ok(Some(MoveTarget {
                version: v,
                source: TargetSource::Tenant,
            }));
        }
        if let Some(v) = mark.and_then(|m| m.move_to.as_ref()) {
            return Ok(Some(MoveTarget {
                version: v.clone(),
                source: TargetSource::Revoke,
            }));
        }
        Ok(active_in(tx).await?.map(|v| MoveTarget {
            version: v,
            source: TargetSource::Active,
        }))
    }

    /// **Move one tenant off the revoked version it is on**, to the target
    /// the app developer chose (the module doc's order), now. The one move
    /// every path calls: the window sweep (`window`), the deployment owner
    /// or a system on demand (`demand`), the tenant when granted
    /// (`tenant`).
    ///
    /// Refused: a tenant that is not `provisioning`, `active` or `paused`,
    /// one whose version is not revoked, and a target that is revoked or
    /// no longer stored. One transaction under the pin lock, so two nodes
    /// sweeping the same window move the tenant once and the second is
    /// told it is not on a revoked version.
    pub async fn move_off_revoked(
        &self,
        space: &str,
        actor: &str,
        cause: PinCause,
        at: u64,
    ) -> Result<MovedOff, VersionRefusal> {
        ensure_revocations(self.pool).await?;
        ensure_build_tables(self.pool).await?;
        // Where it goes, read before the pin lock: a hold is taken first.
        let peek = self.pool.begin().await?;
        let on = self.pin_of(space).await?.and_then(|p| p.version);
        let mark = match &on {
            Some(v) => mark_in(&peek, v).await?,
            None => None,
        };
        let aimed = Self::move_target_in(&peek, space, mark.as_ref())
            .await?
            .map(|t| t.version);
        peek.rollback().await?;
        let places = match &aimed {
            Some(to) => self.hold_places(to, Moving::Tenant(space)).await?,
            None => None,
        };
        let tx = self.pool.begin().await?;
        tx.rows(&pin_lock_sql()).await?;
        // A tenant build moves its own tenants (increment 16).
        if let Some((build, on)) = build_of_in(&tx, space).await? {
            tx.rollback().await?;
            return Err(VersionRefusal::InBuild {
                space: space.to_string(),
                build,
                version: on,
            });
        }
        // Under the lock, as a pin reads it (audit L4).
        let policy = self.policy_in(&tx).await?;
        let below = match self.with_policy(&policy).below_minimum().await {
            Ok(b) => b,
            Err(e) => {
                tx.rollback().await?;
                return Err(e);
            }
        };
        let held = tx
            .rows(&format!(
                "SELECT \"version\" FROM \"$spaces\" \
                 WHERE \"$space\" = {} AND \"state\" IN {PINNED_STATES}",
                sql_lit(space)
            ))
            .await?;
        let Some(row) = held.first() else {
            tx.rollback().await?;
            return Err(VersionRefusal::NoTenant {
                space: space.to_string(),
            });
        };
        let from = row.first().cloned().flatten();
        let mark = match &from {
            Some(v) => mark_in(&tx, v).await?,
            None => None,
        };
        // Off a revoked version, or one below `versions.minimum`.
        let below = from.as_ref().is_some_and(|v| below.contains(v));
        let (Some(from), true) = (from.clone(), mark.is_some() || below) else {
            tx.rollback().await?;
            return Err(VersionRefusal::NotOnRevoked {
                space: space.to_string(),
                version: match &from {
                    Some(v) => Some(self.named(v).await?),
                    None => None,
                },
            });
        };
        let Some(target) = Self::move_target_in(&tx, space, mark.as_ref()).await? else {
            tx.rollback().await?;
            return Err(VersionRefusal::NotStored {
                asked: "the active version".into(),
                stored: vec![],
            });
        };
        if aimed.as_ref() != Some(&target.version) {
            // Its target changed since it was read above. Asked again, the
            // move reads the new one.
            tx.rollback().await?;
            return Err(VersionRefusal::Places(Box::new(
                PlacesRefusal::TargetChanged,
            )));
        }
        if let Some(bad) = mark_in(&tx, &target.version).await? {
            tx.rollback().await?;
            return Err(VersionRefusal::TargetRevoked {
                space: space.to_string(),
                named: self.named(&target.version).await?,
                source: target.source,
                mark: Box::new(bad),
            });
        }
        if registry::get(self.pool, &target.version).await?.is_none() {
            tx.rollback().await?;
            return Err(VersionRefusal::NotStored {
                asked: target.version,
                stored: self.unrevoked().await?,
            });
        }
        if let Err(e) = self.check_served(&target.version).await {
            tx.rollback().await?;
            return Err(e);
        }
        let filter = format!(
            "AND \"$space\" = {} AND \"version\" = {}",
            sql_lit(space),
            sql_lit(&from)
        );
        repin(
            &tx,
            &repin_sql(&target.version, actor, cause, at, Some(&filter)),
        )
        .await?;
        tx.commit().await?;
        if let Some(places) = places {
            self.release_places(places).await?;
        }
        let epoch = self.pin_of(space).await?.map(|p| p.epoch).unwrap_or(0);
        Ok(MovedOff {
            change: PinChange {
                seq: 0,
                space: space.to_string(),
                from: Some(from),
                to: target.version,
                epoch,
                actor: actor.to_string(),
                cause: cause.as_str().to_string(),
                at,
                dropped: None,
            },
            source: target.source,
        })
    }

    /// Every tenant on a revoked version, or on one below
    /// `versions.minimum`, `(space, version)`, at most `limit`, by tenant
    /// id. A database with no pins answers empty.
    ///
    /// `after` reads the next page: only tenants whose id sorts after it.
    /// `only` narrows the tenants in SQL (`AND ...` on `"$space"`), so a
    /// page holds only the tenants a caller can act on, and those it
    /// cannot never crowd out the rest.
    pub async fn on_revoked(
        &self,
        limit: usize,
        after: Option<&str>,
        only: Option<&str>,
    ) -> Result<Vec<(String, String)>, VersionRefusal> {
        let below = self.below_minimum().await?;
        if below.is_empty() && self.revocations().await?.is_empty() {
            return Ok(vec![]);
        }
        let below = if below.is_empty() {
            String::new()
        } else {
            format!(
                "OR \"version\" IN ({})",
                below
                    .iter()
                    .map(|v| sql_lit(v))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let rows = match self
            .pool
            .rows(&format!(
                "SELECT \"$space\", \"version\" FROM \"$spaces\" \
                 WHERE \"state\" IN {PINNED_STATES} AND (\"version\" IN \
                   (SELECT \"version\" FROM ({}) m) {below}) {after} {only} \
                 ORDER BY \"$space\" LIMIT {limit}",
                mark_sql(None),
                after = after
                    .map(|a| format!("AND \"$space\" > {}", sql_lit(a)))
                    .unwrap_or_default(),
                only = only.unwrap_or_default(),
            ))
            .await
        {
            Ok(rows) => rows,
            Err(e) if e.is_missing_table() || e.is_missing_column() => return Ok(vec![]),
            Err(e) => return Err(e.into()),
        };
        Ok(rows
            .into_iter()
            .filter_map(|r| Some((r.first()?.clone()?, r.get(1)?.clone()?)))
            .collect())
    }
}
