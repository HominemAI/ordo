//! This node's row in `$nodes` ([`ordo_exec::nodes`]): what it serves and
//! whether the tenant catch-up for that version has finished.
//!
//! Written at boot, after every swap once the access engine is rebuilt,
//! after every catch-up sweep, and every `ORDO_NODE_BEAT_SECS` (default 5)
//! so a node that stops without saying so drops out. Removed at shutdown.
//! `ordo apply` reads the rows to wait until a new version is served, and
//! `GET /health/deploy` shows them.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use ordo_exec::nodes::{self, Node};

/// The setting for how often a node writes its row.
pub const BEAT_SETTING: &str = "ORDO_NODE_BEAT_SECS";
pub const DEFAULT_BEAT_SECS: u64 = 5;

pub struct NodeStatus {
    pool: ordo_exec::Pool,
    row: Mutex<Node>,
    /// One write at a time, so a slow heartbeat cannot land after a newer
    /// write and put an older state back.
    writing: tokio::sync::Mutex<()>,
    /// The process is on its way out ([`NodeStatus::stopping`]).
    stopping: AtomicBool,
    /// Until when an empty `stale_lists` may be written. A heartbeat goes on
    /// whatever the looks at the lists do, and must not repeat an old claim.
    fresh_until: Mutex<Option<Instant>>,
    /// Since when the stored row says that a list is stale.
    stale_since: Mutex<Option<Instant>>,
    /// The row was written at least once.
    said: AtomicBool,
    /// Asked on every write when it last read the wrapped keys.
    keys: OnceLock<Arc<dyn ordo_crypto::KeyProvider>>,
}

impl NodeStatus {
    pub fn new(pool: ordo_exec::Pool, node: String, beat: Duration) -> Arc<NodeStatus> {
        Arc::new(NodeStatus {
            pool,
            row: Mutex::new(Node {
                node,
                beat_secs: beat.as_secs().max(1),
                ..Node::default()
            }),
            writing: tokio::sync::Mutex::new(()),
            stopping: AtomicBool::new(false),
            fresh_until: Mutex::new(None),
            stale_since: Mutex::new(None),
            said: AtomicBool::new(false),
            keys: OnceLock::new(),
        })
    }

    /// The custody this node seals with, whose last read of the keys goes
    /// into every row ([`Node::keys_read`]).
    pub fn seals_with(&self, keys: Arc<dyn ordo_crypto::KeyProvider>) {
        let _ = self.keys.set(keys);
    }

    pub fn node(&self) -> String {
        self.row.lock().expect("node row lock").node.clone()
    }

    pub fn beat(&self) -> Duration {
        Duration::from_secs(self.row.lock().expect("node row lock").beat_secs)
    }

    /// What this node last said, for `/health/deploy`.
    pub fn snapshot(&self) -> Node {
        let mut row = self.row.lock().expect("node row lock").clone();
        let until = *self.fresh_until.lock().expect("node row lock");
        let old = until.is_none_or(|t| Instant::now() > t);
        let claims = row.stale_lists.as_ref().is_some_and(Vec::is_empty);
        if self.stopping.load(Ordering::SeqCst) || (claims && old) {
            row.stale_lists = None;
        }
        row.keys_read = self.keys.get().and_then(|k| k.last_read());
        row
    }

    /// The door now serves `version`: the swap is installed and the access
    /// engine rebuilt for it.
    pub async fn serving(&self, version: &str) {
        let v = if version == "(none)" { "" } else { version };
        self.row.lock().expect("node row lock").serving = v.to_string();
        self.write().await;
    }

    /// The versions served beside the active one, written with the next
    /// beat.
    pub fn also_serving(&self, versions: Vec<String>) {
        self.row.lock().expect("node row lock").also_serving = versions;
    }

    /// The versions this node is loading now (per-node health, increment
    /// 3): shown apart from the ones it serves until each lands.
    pub fn loading(&self, versions: Vec<String>) {
        self.row.lock().expect("node row lock").loading = versions;
    }

    /// One version finished loading, landed or refused.
    pub fn loaded_one(&self, version: &str) {
        self.row
            .lock()
            .expect("node row lock")
            .loading
            .retain(|v| v != version);
    }

    /// The versions a pin names that this node could not load, with why
    /// (per-node health, increment 3 session 2). True when that changed,
    /// so the caller writes the row now rather than at the next beat.
    pub fn not_loaded(&self, refused: Vec<(String, String)>) -> bool {
        let mut row = self.row.lock().expect("node row lock");
        if row.not_loaded == refused {
            return false;
        }
        row.not_loaded = refused;
        true
    }

    /// The lists this node's door answers from that are past their limit, or
    /// `None` when it cannot say that it serves ([`Node::stale_lists`]).
    /// An empty list is written until `fresh_until` and not after. True when
    /// the names changed, so the caller writes the row now.
    pub fn stale_lists(&self, names: Option<Vec<String>>, fresh_until: Instant) -> bool {
        *self.fresh_until.lock().expect("node row lock") = Some(fresh_until);
        let mut row = self.row.lock().expect("node row lock");
        let changed = row.stale_lists != names;
        row.stale_lists = names;
        changed
    }

    /// What this node's background jobs do ([`Node::jobs`]). True when it
    /// changed, so the caller writes the row now.
    pub fn jobs(&self, jobs: serde_json::Value) -> bool {
        let mut row = self.row.lock().expect("node row lock");
        let jobs = Some(jobs);
        let changed = row.jobs != jobs;
        row.jobs = jobs;
        changed
    }

    /// For how long the stored row has said that a list here is stale, so that
    /// the other nodes could read it. `None` when it is not known to say so.
    pub fn said_stale_for(&self) -> Option<Duration> {
        let since = *self.stale_since.lock().expect("node row lock");
        since.map(|t| t.elapsed())
    }

    /// The process began to stop. From here on no other node leaves its
    /// traffic to this one.
    pub async fn stopping(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.write().await;
    }

    /// `versions.new_tenant` as this node last read it from the control
    /// database, written with every beat. Informational: every node reads
    /// the one stored value (2026-11-05).
    pub fn new_tenant(&self, value: Option<&str>) {
        self.row.lock().expect("node row lock").new_tenant = value.unwrap_or("").to_string();
    }

    /// A catch-up sweep for `version` finished.
    pub async fn swept(&self, version: &str, held: Vec<(String, String)>, retrying: bool, ms: u64) {
        {
            let mut row = self.row.lock().expect("node row lock");
            row.caught_up = version.to_string();
            row.held = held;
            row.retrying = retrying;
            row.sweep_ms = ms;
        }
        self.write().await;
    }

    /// Write the row. A failure is a log line: the row is a report, and a
    /// node must not stop serving over it.
    pub async fn write(&self) {
        let _one = self.writing.lock().await;
        let row = self.snapshot();
        let stale = row.stale_lists.as_ref().is_some_and(|l| !l.is_empty());
        let since = || self.stale_since.lock().expect("node row lock");
        // Before the write: one that fails may have been made.
        if !stale {
            *since() = None;
        }
        // By then the row is too old to count ([`Node::heard_now`]). A write on
        // a connection that is cut off would hold up every later one.
        let bound = Duration::from_secs(row.beat_secs.max(1) + 2);
        // Before the row is sent, so not later than the row's own time.
        let begun = Instant::now();
        let write = async {
            let out = nodes::beat(&self.pool, &row).await;
            if out.is_err() && nodes::ensure_table(&self.pool).await.is_ok() {
                return nodes::beat(&self.pool, &row).await;
            }
            out
        };
        let Ok(out) = tokio::time::timeout(bound, write).await else {
            self.row_is_missing();
            eprintln!(
                "node {}: its row in `$nodes` was not written in {} s",
                row.node,
                bound.as_secs()
            );
            return;
        };
        if out.is_ok() && stale {
            since().get_or_insert_with(Instant::now);
        }
        if let (Ok(()), Some(keys)) = (&out, self.keys.get()) {
            // One that has not read the keys yet may not seal at all.
            let most = Duration::from_secs(row.may_seal_for(0));
            keys.seal_until(Some(begun + most));
            self.said.store(true, Ordering::SeqCst);
        }
        if let Err(e) = out {
            self.row_is_missing();
            eprintln!(
                "node {}: its row in `$nodes` was not written ({e})",
                row.node
            );
        }
    }

    /// A write that failed. With no row before it, nothing says that this node
    /// is there, and it may not seal ([`ordo_crypto::KeyProvider::seal_until`]).
    fn row_is_missing(&self) {
        if let (false, Some(keys)) = (self.said.load(Ordering::SeqCst), self.keys.get()) {
            keys.seal_until(None);
        }
    }

    /// Write the row every beat until the task is aborted.
    pub fn spawn_heartbeat(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let me = self.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(me.beat());
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                every.tick().await;
                me.write().await;
            }
        })
    }

    /// Remove the row, at shutdown. Work that is not over seals nothing from
    /// here on: nothing says any more that this node is there.
    pub async fn leave(&self) {
        let _one = self.writing.lock().await;
        if let Some(keys) = self.keys.get() {
            keys.seal_until(None);
        }
        let _ = nodes::leave(&self.pool, &self.node()).await;
    }
}
