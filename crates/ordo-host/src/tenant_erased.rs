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
//! # A failed drop does not undo the delete
//!
//! The erasure is already done when this runs. A drop that fails (the
//! cluster is down, a credential is missing) leaves the attachment in
//! place, and [`DeletedFinisher`] finds it on its next tick and tries
//! again, every [`DeletedFinisher::DEFAULT_SECS`] seconds unless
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
use std::time::Duration;

use ordo_crypto::SpaceId;
use ordo_exec::spacedb::{self, DbAttachment, DbCustody};
use ordo_exec::{Pool, PoolConfig};

use crate::supervisor::{BoxFut, Cadence, Progress, Worker, WorkerCtx, WorkerError};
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
}

impl Finisher {
    pub const DEFAULT_GRACE_SECS: u64 = 60;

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
        }
    }

    pub fn grace_from_env() -> u64 {
        std::env::var("ORDO_ERASED_DROP_AFTER_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|s| *s <= 86_400)
            .unwrap_or(Self::DEFAULT_GRACE_SECS)
    }

    /// Finish one deleted tenant. `Err` is a drop that did not happen and
    /// may be tried again; the delete itself stands either way.
    pub async fn finish(&self, id: &str, now: u64) -> Result<Finished, String> {
        let sid = SpaceId(id.to_string());
        let until = match tenants::lookup(&self.pool, id)
            .await
            .map_err(|e| e.to_string())?
        {
            Some(t) => t.state_at.saturating_add(self.grace_secs),
            None => 0,
        };
        let Some(a) = spacedb::lookup(&self.pool, &sid)
            .await
            .map_err(|e| e.to_string())?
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
            .map_err(|e| e.to_string())?;
        let occupants = spacedb::occupants(&self.pool, &a.host, a.port, &a.db)
            .await
            .map_err(|e| e.to_string())?;
        if occupants.iter().any(|(s, _)| !deleted.contains(&s.0)) {
            return Ok(Finished::Left {
                database: a.db,
                why: "another tenant that is not deleted is in it",
            });
        }
        self.drop_and_release(&a, &occupants).await
    }

    /// Every deleted tenant that still holds a database the platform made.
    /// Answers how many were finished. A failure is reported by tenant and
    /// does not stop the rest.
    pub async fn sweep(&self, now: u64) -> Result<u64, String> {
        let deleted = tenants::deleted_ids(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        if deleted.is_empty() {
            return Ok(0);
        }
        let attached = match spacedb::all(&self.pool).await {
            Ok(a) => a,
            Err(e) if e.is_missing_table() => return Ok(0),
            Err(e) => return Err(e.to_string()),
        };
        let mut done = 0;
        let mut seen: HashSet<String> = HashSet::new();
        for (space, a) in attached {
            if !deleted.contains(&space.0)
                || a.custody != DbCustody::PlatformManaged
                || !seen.insert(space.0.clone())
            {
                continue;
            }
            match self.finish(&space.0, now).await {
                Ok(Finished::Dropped { .. }) => done += 1,
                Ok(_) => {}
                Err(e) => eprintln!(
                    "deleted tenant {}: its database could not be dropped yet ({e}); \
                     it is tried again at the next sweep",
                    space.0
                ),
            }
        }
        Ok(done)
    }

    async fn drop_and_release(
        &self,
        a: &DbAttachment,
        occupants: &[(SpaceId, DbAttachment)],
    ) -> Result<Finished, String> {
        let cfg = ordo_exec::route::target_config(a, self.credentials.as_ref(), &self.template)
            .map_err(|e| e.to_string())?;
        ordo_exec::drop_database(&cfg, &a.db)
            .await
            .map_err(|e| e.to_string())?;
        for (space, _) in occupants {
            let target = match tenants::lookup(&self.pool, &space.0).await {
                Ok(Some(t)) => t.target,
                _ => String::new(),
            };
            spacedb::detach(&self.pool, space)
                .await
                .map_err(|e| e.to_string())?;
            if !target.is_empty() {
                let _ = ordo_exec::fleet::forget(&self.pool, &target).await;
            }
        }
        Ok(Finished::Dropped {
            database: a.db.clone(),
        })
    }
}

/// Retries what `std.space.delete` could not finish. One replica runs it.
pub struct DeletedFinisher {
    pub finisher: Arc<Finisher>,
    /// `ORDO_ERASED_FINISH_SECS`, default 60.
    pub every: Duration,
}

impl DeletedFinisher {
    pub const DEFAULT_SECS: u64 = 60;

    pub fn period_from_env() -> Duration {
        let secs = std::env::var("ORDO_ERASED_FINISH_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|s| (1..=86_400).contains(s))
            .unwrap_or(Self::DEFAULT_SECS);
        Duration::from_secs(secs)
    }
}

impl Worker for DeletedFinisher {
    fn name(&self) -> &'static str {
        "tenant.erased"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.every)
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let done = self.finisher.sweep(ctx.now()).await.map_err(WorkerError)?;
            Ok(if done == 0 {
                Progress::idle()
            } else {
                Progress::did(done)
            })
        })
    }
}
