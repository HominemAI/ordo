//! What is left of a deleted tenant, and the end of it (owner, 2026-11-30).
//!
//! `std.space.delete` erases a tenant's rows and destroys its keys, and
//! marks its registry row `deleted` with the name cleared
//! ([`crate::tenants::mark_deleted`]). Nothing in the tenant's own database
//! can be read after that, so the owner ruled the database is dropped once
//! the erasure is done. This module is that last step, and the routine that
//! retries it.
//!
//! # What it drops, and what it leaves
//!
//! | The deleted tenant's database | Done |
//! |---|---|
//! | its own, made by the platform, no other tenant in it | dropped, and its attachment released |
//! | shared with a tenant that is not deleted | left; dropped when the last one is deleted |
//! | the deployment's own database | never dropped |
//! | the tenant's own perimeter | left standing (`bootstrap.md` §4.3: the platform never drops a database it did not make) |
//! | none (the tenant was on the default) | nothing to do |
//!
//! Its attestation destination, in the control database, is removed by the
//! delete, and by [`Finisher::sweep`] when that failed.
//!
//! # A failed drop does not undo the delete
//!
//! The erasure is already done when this runs. A drop that fails (the
//! cluster is down, a credential is missing) leaves the attachment in
//! place, and `DeletedFinisher` (in the host) finds it on its next tick and tries
//! again, every `DeletedFinisher::DEFAULT_SECS` seconds unless
//! `ORDO_ERASED_FINISH_SECS` says otherwise. The server log names the
//! tenant and the cause.
//!
//! The drop waits `ORDO_ERASED_DROP_AFTER_SECS` (default 60) after the
//! delete, so every replica has stopped serving the tenant first.
//!
//! The attachment is released only after the drop, so a failed drop keeps
//! the pointer the retry needs. Between the drop and the release nothing
//! serves the tenant: its keys are gone and every replica was told.

use std::collections::HashSet;
use std::sync::Arc;

use ordo_crypto::SpaceId;
use ordo_exec::spacedb::{self, DbAttachment, DbCustody};
use ordo_exec::{Pool, PoolConfig};
use ordo_fault::StoreFault;

use crate::tenants;

/// How one deleted tenant's database ended up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finished {
    /// The tenant had no database of its own: it was on the default one.
    NoOwnDatabase,
    /// The database was dropped (or was already gone) and every deleted
    /// tenant's attachment to it released.
    Dropped { database: String },
    /// Not yet: the replicas may still be hearing of the delete.
    Waiting { until: u64 },
    /// Left where it is, and why.
    Left { database: String, why: &'static str },
}

/// What one [`Finisher::sweep`] did.
#[derive(Debug, Default)]
pub struct Swept {
    /// The tenants whose database was dropped.
    pub dropped: Vec<String>,
    /// The tenants whose database could not be, with why. Each is tried again
    /// at the next sweep.
    pub failed: Vec<(String, StoreFault)>,
    /// The tenants whose attestation destination, with what waited for it,
    /// was still here and is gone now.
    pub destinations: Vec<String>,
    /// The tenants whose destination could not be removed, with why. Each is
    /// tried again at the next sweep.
    pub destinations_left: Vec<(String, StoreFault)>,
}

pub struct Finisher {
    pub pool: Pool,
    pub credentials: Arc<dyn ordo_exec::route::DbCredentials>,
    pub template: PoolConfig,
    /// Seconds after the delete before the database is dropped, so every
    /// replica has stopped serving the tenant first: one still serving it
    /// would answer a request from the dropped database with `server_busy`
    /// where a deleted tenant is answered as one that never existed.
    /// `ORDO_ERASED_DROP_AFTER_SECS`, default 60 (twice the access
    /// refresh's 30, the longest a replica takes to hear without the
    /// announcement).
    pub grace_secs: u64,
    /// Whether a space was erased, as the door reads it. It finds the ones
    /// the registry does not list: an id the deployment named itself, or one
    /// whose row could not be marked. Unset, only the registry is asked.
    erased: Option<Arc<Erased>>,
}

/// Was this space erased?
pub type Erased = dyn Fn(&str) -> bool + Send + Sync;

/// `ORDO_ERASED_DROP_AFTER_SECS`, declared.
pub const DROP_AFTER: ordo_env::Number =
    ordo_env::Number::new("ORDO_ERASED_DROP_AFTER_SECS", ordo_env::Unit::Secs, 60).at_most(86_400);

impl Finisher {
    pub const DEFAULT_GRACE_SECS: u64 = DROP_AFTER.default();

    pub fn new(
        pool: Pool,
        credentials: Arc<dyn ordo_exec::route::DbCredentials>,
        template: PoolConfig,
        grace_secs: u64,
    ) -> Finisher {
        Finisher {
            pool,
            credentials,
            template,
            grace_secs,
            erased: None,
        }
    }

    /// Ask `erased` too ([`Finisher::erased`]).
    pub fn asking(mut self, erased: Arc<Erased>) -> Finisher {
        self.erased = Some(erased);
        self
    }

    /// `ORDO_ERASED_DROP_AFTER_SECS`, checked at boot.
    pub fn grace_from_env() -> u64 {
        DROP_AFTER.checked()
    }

    /// Finish one deleted tenant. `Err` is a drop that did not happen and
    /// may be tried again; the delete itself stands either way. It is the
    /// store's fault, its class kept (AGENTS.md rule 9).
    pub async fn finish(&self, id: &str, now: u64) -> Result<Finished, StoreFault> {
        let sid = SpaceId(id.to_string());
        let until = match tenants::lookup(&self.pool, id)
            .await
            .map_err(ordo_exec::store_fault)?
        {
            Some(t) => t.state_at.saturating_add(self.grace_secs),
            None => 0,
        };
        let Some(a) = spacedb::lookup(&self.pool, &sid)
            .await
            .map_err(ordo_exec::store_fault)?
        else {
            return Ok(Finished::NoOwnDatabase);
        };
        if a.custody == DbCustody::OwnPerimeter {
            return Ok(Finished::Left {
                database: a.db,
                why:
                    "the tenant's own perimeter; the platform did not make it and does not drop it",
            });
        }
        if now < until {
            return Ok(Finished::Waiting { until });
        }
        let home = self.pool.config();
        if a.host == home.host && a.port == home.port && a.db == home.db {
            return Ok(Finished::Left {
                database: a.db,
                why: "the deployment's own database",
            });
        }
        let deleted = tenants::deleted_ids(&self.pool)
            .await
            .map_err(ordo_exec::store_fault)?;
        let occupants = spacedb::occupants(&self.pool, &a.host, a.port, &a.db)
            .await
            .map_err(ordo_exec::store_fault)?;
        if occupants.iter().any(|(s, _)| !deleted.contains(&s.0)) {
            return Ok(Finished::Left {
                database: a.db,
                why: "another tenant that is not deleted is in it",
            });
        }
        self.drop_and_release(&a, &occupants).await
    }

    /// Every deleted tenant that still holds a database the platform made.
    /// A failure is answered by tenant and does not stop the rest.
    pub async fn sweep(&self, now: u64) -> Result<Swept, StoreFault> {
        let mut swept = Swept::default();
        let deleted = tenants::deleted_ids(&self.pool)
            .await
            .map_err(ordo_exec::store_fault)?;
        self.forget_destinations(&deleted, &mut swept).await?;
        if deleted.is_empty() {
            return Ok(swept);
        }
        let attached = match spacedb::all(&self.pool).await {
            Ok(a) => a,
            Err(e) if e.is_missing_table() => return Ok(swept),
            Err(e) => return Err(ordo_exec::store_fault(e)),
        };
        let mut seen: HashSet<String> = HashSet::new();
        for (space, a) in attached {
            if !deleted.contains(&space.0)
                || a.custody != DbCustody::PlatformManaged
                || !seen.insert(space.0.clone())
            {
                continue;
            }
            match self.finish(&space.0, now).await {
                Ok(Finished::Dropped { .. }) => swept.dropped.push(space.0),
                Ok(_) => {}
                Err(e) => swept.failed.push((space.0, e)),
            }
        }
        Ok(swept)
    }

    /// A deleted tenant's attestation destination, waiting deliveries and
    /// dead letters are in the control database. The delete removes them, and
    /// what a failure left, or a request that was under way wrote after it,
    /// goes here. A space only gets a destination through the door, which
    /// asks for its keys first, so one that is known here and has none was
    /// erased.
    async fn forget_destinations(
        &self,
        deleted: &HashSet<String>,
        swept: &mut Swept,
    ) -> Result<(), StoreFault> {
        let known = ordo_exec::webhook::known_spaces(&self.pool)
            .await
            .map_err(ordo_exec::store_fault)?;
        let erased = |s: &str| self.erased.as_ref().is_some_and(|e| e(s));
        for space in known
            .into_iter()
            .filter(|s| deleted.contains(&s.0) || erased(&s.0))
        {
            match ordo_exec::webhook::forget(&self.pool, &space).await {
                Ok(()) => swept.destinations.push(space.0),
                Err(e) => swept
                    .destinations_left
                    .push((space.0, ordo_exec::store_fault(e))),
            }
        }
        Ok(())
    }

    async fn drop_and_release(
        &self,
        a: &DbAttachment,
        occupants: &[(SpaceId, DbAttachment)],
    ) -> Result<Finished, StoreFault> {
        let cfg = ordo_exec::route::target_config(a, self.credentials.as_ref(), &self.template)
            .map_err(ordo_exec::store_fault)?;
        ordo_exec::drop_database(&cfg, &a.db)
            .await
            .map_err(ordo_exec::store_fault)?;
        for (space, _) in occupants {
            let target = match tenants::lookup(&self.pool, &space.0).await {
                Ok(Some(t)) => t.target,
                _ => String::new(),
            };
            spacedb::detach(&self.pool, space)
                .await
                .map_err(ordo_exec::store_fault)?;
            if !target.is_empty() {
                let _ = ordo_exec::fleet::forget(&self.pool, &target).await;
            }
        }
        Ok(Finished::Dropped {
            database: a.db.clone(),
        })
    }
}
