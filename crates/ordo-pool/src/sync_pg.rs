//! A synchronous bridge to Postgres for the single-connection stores.
//!
//! A store with synchronous trait methods keeps one connection on a thread
//! of its own, with a current-thread runtime, and hands that thread one
//! statement at a time. [`SyncPg`] is that bridge. It was written for the
//! passkey store in `ordo-host` and is used by the ceremony, email-code,
//! federation and mail-outbox stores too. It moved here when the mail
//! channel became its own crate (`docs/plan-host-split.md`): it is a plain
//! utility over [`Pool`], and a crate below `ordo-host` needs it.

use std::sync::mpsc::SyncSender;

use crate::{Pool, PoolConfig, PoolError, TextRow};

/// One statement handed to a store's own thread, and where its answer goes.
struct Job {
    sql: String,
    reply: SyncSender<Result<Vec<TextRow>, PoolError>>,
}

/// Where the store's connection comes from: one it dials, or one the
/// deployment already holds and its stores share.
pub enum Source {
    Dial(PoolConfig),
    Shared(Pool),
}

/// A thread with its own current-thread runtime, and a channel of
/// statements to run on the pool it holds. Synchronous callers hand it one
/// statement and block on the reply.
///
/// **Joining while still holding the sender is a deadlock**, so [`Drop`]
/// closes the channel first. A dropped bridge has released its connection by
/// the time the drop returns, which is what a restart test needs.
pub struct SyncPg {
    jobs: Option<tokio::sync::mpsc::UnboundedSender<Job>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SyncPg {
    pub fn start(source: Source, name: &str) -> Result<SyncPg, String> {
        let (jobs, mut rx) = tokio::sync::mpsc::unbounded_channel::<Job>();
        let (ready, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let label = name.to_string();
        let thread = std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = ready.send(Err(e.to_string()));
                        return;
                    }
                };
                rt.block_on(async move {
                    let pool = match source {
                        Source::Shared(p) => p.labelled(&label),
                        Source::Dial(cfg) => {
                            match Pool::connect(PoolConfig { size: 1, ..cfg }).await {
                                Ok(p) => p,
                                Err(e) => {
                                    let _ = ready.send(Err(e.to_string()));
                                    return;
                                }
                            }
                        }
                    };
                    let _ = ready.send(Ok(()));
                    while let Some(job) = rx.recv().await {
                        let out = pool.rows(&job.sql).await;
                        let _ = job.reply.send(out);
                    }
                });
            })
            .map_err(|e| format!("{name} thread: {e}"))?;
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(format!("{name} thread died")),
        }
        Ok(SyncPg {
            jobs: Some(jobs),
            thread: Some(thread),
        })
    }

    /// Run one statement on this bridge's connection and wait for it.
    pub fn sql(&self, sql: &str) -> Result<Vec<TextRow>, PoolError> {
        let (reply, rx) = std::sync::mpsc::sync_channel(1);
        let closed = || PoolError::Db("the store is closed".into());
        self.jobs
            .as_ref()
            .ok_or_else(closed)?
            .send(Job {
                sql: sql.to_string(),
                reply,
            })
            .map_err(|_| closed())?;
        crate::bridge::wait(&rx).map_err(|_| closed())?
    }
}

impl Drop for SyncPg {
    fn drop(&mut self) {
        self.jobs.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A store error that names the table and nothing else. A `PoolError` can
/// carry the statement that failed, and a statement here carries a credential
/// id, which is the input to the enumeration the whole sign-in path is
/// careful about.
pub fn scrub(table: &str, e: PoolError) -> String {
    // A full pool names no table and no statement, and the door answers it
    // as `server_busy`, so its fixed words are kept whole.
    if e.is_busy() {
        return e.to_string();
    }
    // Missing is told by SQLSTATE; the text only says whether it is this
    // store's table that is missing.
    if e.is_missing_table() && e.to_string().contains(table) {
        return format!(
            "`{table}` does not exist: the deployment has not created its platform tables"
        );
    }
    format!("the `{table}` table could not be read")
}
