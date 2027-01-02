//! **The grantee follows each granter's grant** (`plan-federation-grants.md`
//! 4, step G10; owner, 2026-11-30, `federation-build-5-choices-from-steps`
//! asks 29 and 31).
//!
//! The granter keeps nothing about its grantees. It sends its changes: a
//! grantee reads `std.peer.grant` live (`?live=1`), and a change of the
//! granter's grants pushes a fresh answer. The grantee does the logic of
//! knowing what broke.
//!
//! # What runs, on each node
//!
//! - One supervisor task ([`PeerWatch::start`]). It reads which versions a
//!   tenant is served (`Versions::served`) and the peer ops each calls
//!   ([`served_calls`]), and keeps one subscription per peer those versions
//!   name, through the one client ([`PeerClient::watch_grant`]). A peer no
//!   served version names any more is dropped, and its row forgotten.
//! - Each answer is compared with every served version's ops for that
//!   peer ([`GranterSeen::from_answer`]) and kept in `$peergranters`
//!   ([`keep_granter`]): the granter's version and release, what it grants,
//!   and each op it no longer grants with the versions that call it. A
//!   granter that refuses this deployment its grant grants nothing: every op
//!   called breaks, and its words are kept.
//! - The host nudges the supervisor ([`PeerWatch::nudge`]) when this
//!   deployment's served versions may have moved: an activation, a pin
//!   read. The breaks are then worked out again from the last answers. A
//!   read of the served versions that failed is tried again on a timer.
//!
//! # More than one node
//!
//! Every node follows every peer. What is kept is worked out from the
//! granter's answer and the served versions read from the control database
//! alone, sorted, so 2 nodes that heard the same answer write the same row.
//! A row holds the time its answer was heard, and an answer heard earlier
//! never replaces it ([`keep_granter`]).
//!
//! # A dropped stream
//!
//! [`PeerClient::watch_grant`] opens it again and the first frame is a
//! fresh read. A stream closes itself before its token expires and opens
//! again at once. After a failure it waits `ORDO_PEER_RECONNECT_SECS` (5 s
//! by default), doubling up to `ORDO_PEER_RECONNECT_MAX_SECS` (300 s),
//! logged naming the setting. A failure no retry fixes (a missing setting,
//! a granter whose release cannot send its grant live) is kept on the row
//! as `trouble`, where the breaks are shown. Nothing a grantee's tenants
//! call waits on this: their calls go to the granter's door as before, and
//! a removed op is refused there by name.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use ordo_exec::Pool;
use ordo_schema::PeerUses;

use crate::peer_client::{
    reconnect_wait, GranterGrant, PeerClient, PeerClientError, DEFAULT_RECONNECT_MAX_SECS,
    DEFAULT_RECONNECT_SECS, RECONNECT_MAX_SECS_ENV, RECONNECT_SECS_ENV,
};
use crate::peer_uses::{calls_of, forget_granters_but, keep_granter, keep_trouble, GranterSeen};

/// Each served version and the peer ops it calls.
pub type Served = Vec<(String, Vec<PeerUses>)>;

/// Each version's peer ops, by its name and source: compiled once per
/// process, for the apply and the subscription alike. A stored version's
/// source does not change, and the source in the key keeps 2 deployments
/// in one process (tests) apart.
type CallsByVersion = HashMap<(String, String), Vec<PeerUses>>;
static CALLS: Mutex<Option<CallsByVersion>> = Mutex::new(None);
/// At most this many versions are held in [`CALLS`]; past it, it starts
/// again.
const CALLS_HELD: usize = 256;

/// The peer ops of each version this deployment serves now, read from the
/// control database. Each version is compiled once ([`CALLS`]). A version
/// that does not compile here is logged once and compared with nothing:
/// this node cannot serve it either, and the release check names it. A
/// registry that could not be read is its store's fault, class kept.
pub async fn served_calls(pool: &Pool) -> Result<Served, ordo_fault::StoreFault> {
    let versions = ordo_evolution::versions::Versions::on(pool);
    let served = versions.served().await?;
    let mut out = Vec::new();
    for v in served {
        let Some(stored) = versions.get(&v).await? else {
            continue;
        };
        let key = (v.clone(), stored.source.clone());
        let held = CALLS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|c| c.get(&key).cloned());
        let calls = match held {
            Some(calls) => calls,
            None => {
                let calls = match ordo_evolution::schema_apply::Program::compile(&stored.source) {
                    Ok(p) => calls_of(&p.schema),
                    Err(e) => {
                        // Said once: the same source fails the same way.
                        eprintln!(
                            "peers: version {v} does not compile here ({e}); the granters' \
                             grants are not compared with it"
                        );
                        Vec::new()
                    }
                };
                let mut cache = CALLS.lock().unwrap_or_else(|p| p.into_inner());
                let cache = cache.get_or_insert_with(HashMap::new);
                if cache.len() >= CALLS_HELD {
                    cache.clear();
                }
                cache.insert(key, calls.clone());
                calls
            }
        };
        out.push((v, calls));
    }
    Ok(out)
}

/// Every peer a served version names, sorted.
pub fn peers_of(served: &[(String, Vec<PeerUses>)]) -> BTreeSet<String> {
    served
        .iter()
        .flat_map(|(_, uses)| uses.iter().map(|u| u.name.clone()))
        .collect()
}

/// What a follower tells the supervisor.
enum Event {
    /// A granter answered, at this time.
    Answer(String, GranterGrant, u64),
    /// A follow failed in a way no retry fixes (`Some`), with the wait
    /// before the next try, or failed for a while (`None`, logged only).
    Lost(String, Option<String>),
}

/// What one node holds while it follows its granters.
#[derive(Default)]
struct Held {
    /// The task following each peer.
    following: HashMap<String, tokio::task::AbortHandle>,
    /// The last answer each peer gave this node, with its handle and when
    /// it was heard.
    last: HashMap<String, (String, GranterGrant, u64)>,
    /// What this node last kept for each peer, so a nudge that changes
    /// nothing writes nothing.
    kept: HashMap<String, GranterSeen>,
    /// What this node last kept as each peer's trouble.
    trouble: HashMap<String, String>,
}

/// **The grantee's subscriptions to its granters**, one per node.
pub struct PeerWatch {
    client: Arc<PeerClient>,
    pool: Pool,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
    held: Mutex<Held>,
    nudged: tokio::sync::Notify,
    started: std::sync::Once,
    /// How many live reads ended in an error, on this node.
    lost: std::sync::atomic::AtomicU64,
}

impl PeerWatch {
    pub fn new(
        client: Arc<PeerClient>,
        pool: Pool,
        now: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Arc<PeerWatch> {
        Arc::new(PeerWatch {
            client,
            pool,
            now,
            held: Mutex::new(Held::default()),
            nudged: tokio::sync::Notify::new(),
            started: std::sync::Once::new(),
            lost: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// The served versions may have moved: work out again which peers to
    /// follow and what their last answers break.
    pub fn nudge(&self) {
        self.nudged.notify_one();
    }

    /// Start the supervisor, once. Later calls do nothing.
    pub fn start(self: &Arc<Self>) {
        let me = self.clone();
        self.started.call_once(move || {
            tokio::spawn(async move { me.run().await });
        });
    }

    /// The peers this node follows now, sorted. For tests and health.
    pub fn following(&self) -> Vec<String> {
        let held = self.held.lock().unwrap_or_else(|p| p.into_inner());
        let mut out: Vec<String> = held.following.keys().cloned().collect();
        out.sort();
        out
    }

    /// How many live reads of a granter's grant ended in an error on this
    /// node since it started: a stream that closes for its token's renewal,
    /// or that the granter closed in order, is not one. For tests and
    /// health.
    pub fn lost_count(&self) -> u64 {
        self.lost.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The waits of [`RECONNECT_SECS_ENV`] and [`RECONNECT_MAX_SECS_ENV`].
    fn waits(&self) -> (u64, u64) {
        self.client
            .limits()
            .map(|l| (l.reconnect_secs, l.reconnect_max_secs))
            .unwrap_or((DEFAULT_RECONNECT_SECS, DEFAULT_RECONNECT_MAX_SECS))
    }

    async fn run(self: Arc<Self>) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
        // A failed read of the served versions is tried again on a timer,
        // each failure in a row waiting longer, as a dropped stream does.
        let mut failures: u32 = 0;
        let next_try = |ok: bool, failures: &mut u32| {
            if ok {
                *failures = 0;
                None
            } else {
                *failures = failures.saturating_add(1);
                let (first, cap) = self.waits();
                Some(tokio::time::Instant::now() + reconnect_wait(first, cap, *failures))
            }
        };
        let ok = self.reconcile(&tx).await;
        let mut retry = next_try(ok, &mut failures);
        loop {
            let at = retry;
            tokio::select! {
                _ = self.nudged.notified() => {
                    let ok = self.reconcile(&tx).await;
                    retry = next_try(ok, &mut failures);
                }
                _ = tokio::time::sleep_until(at.unwrap_or_else(tokio::time::Instant::now)), if at.is_some() => {
                    let ok = self.reconcile(&tx).await;
                    retry = next_try(ok, &mut failures);
                }
                event = rx.recv() => match event {
                    Some(Event::Answer(peer, answer, at)) => self.heard(&peer, answer, at).await,
                    Some(Event::Lost(peer, trouble)) => self.on_lost(&peer, trouble).await,
                    None => return,
                },
            }
        }
    }

    /// Read the served versions, follow each peer they name and drop the
    /// rest, and keep again what the last answers break. `false` when the
    /// served versions could not be read.
    async fn reconcile(&self, tx: &tokio::sync::mpsc::UnboundedSender<Event>) -> bool {
        let served = match served_calls(&self.pool).await {
            Ok(s) => s,
            Err(e) => {
                eprintln!("peers: the served versions could not be read ({e}); read again soon");
                return false;
            }
        };
        let wanted = peers_of(&served);
        let last: Vec<(String, String, GranterGrant, u64)> = {
            let mut held = self.held();
            held.following.retain(|peer, task| {
                let keep = wanted.contains(peer);
                if !keep {
                    task.abort();
                    println!("peer {peer}: no served version calls it now; no longer followed");
                }
                keep
            });
            held.last.retain(|peer, _| wanted.contains(peer));
            held.kept.retain(|peer, _| wanted.contains(peer));
            held.trouble.retain(|peer, _| wanted.contains(peer));
            for peer in &wanted {
                if held.following.contains_key(peer) {
                    continue;
                }
                let task = tokio::spawn(follow(
                    self.client.clone(),
                    self.now.clone(),
                    peer.clone(),
                    tx.clone(),
                ));
                held.following.insert(peer.clone(), task.abort_handle());
            }
            held.last
                .iter()
                .map(|(p, (h, g, at))| (p.clone(), h.clone(), g.clone(), *at))
                .collect()
        };
        // A peer no served version names is not linked any more.
        if let Err(e) = forget_granters_but(&self.pool, &wanted).await {
            eprintln!("peers: the granters no version calls were not forgotten ({e})");
        }
        for (peer, handle, answer, at) in last {
            self.keep(&peer, &handle, &answer, at, &served).await;
        }
        true
    }

    fn handle_of(&self, peer: &str) -> String {
        self.client
            .granter(peer)
            .map(|h| h.handle)
            .unwrap_or_else(|_| peer.to_string())
    }

    /// A granter answered: compare it with the served versions and keep it.
    async fn heard(&self, peer: &str, mut answer: GranterGrant, at: u64) {
        let handle = self.handle_of(peer);
        let cleared = {
            let mut held = self.held();
            if !held.following.contains_key(peer) {
                // Dropped while the answer was on its way.
                return;
            }
            // A refusal names no version: the one last heard stays.
            if answer.version.is_none() {
                if let Some((_, was, _)) = held.last.get(peer) {
                    answer.version = was.version.clone();
                    answer.release = was.release.clone();
                }
            }
            held.last
                .insert(peer.to_string(), (handle.clone(), answer.clone(), at));
            held.trouble.remove(peer).is_some()
        };
        if cleared {
            if let Err(e) = keep_trouble(&self.pool, peer, &handle, None, at).await {
                eprintln!("peer {peer}: its cleared trouble was not kept ({e})");
            }
        }
        match served_calls(&self.pool).await {
            Ok(served) => self.keep(peer, &handle, &answer, at, &served).await,
            Err(e) => eprintln!(
                "peer {peer}: its answer was heard and the served versions could not be read \
                 ({e}); compared at the next change"
            ),
        }
    }

    /// A follow failed. What no retry fixes is kept on the peer's row.
    async fn on_lost(&self, peer: &str, trouble: Option<String>) {
        self.lost.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let Some(line) = trouble else { return };
        let same = {
            let mut held = self.held();
            if !held.following.contains_key(peer) {
                return;
            }
            held.trouble.insert(peer.to_string(), line.clone()) == Some(line.clone())
        };
        if same {
            return;
        }
        eprintln!("warning: peer {peer}: not followed: {line}");
        let handle = self.handle_of(peer);
        if let Err(e) = keep_trouble(&self.pool, peer, &handle, Some(&line), (self.now)()).await {
            eprintln!("peer {peer}: its trouble was not kept ({e})");
        }
    }

    /// Keep what `answer`, heard at `at`, breaks in `served`.
    async fn keep(
        &self,
        peer: &str,
        handle: &str,
        answer: &GranterGrant,
        at: u64,
        served: &Served,
    ) {
        let seen = GranterSeen::from_answer(peer, handle, answer, served, at);
        let (same, changed) = {
            let held = self.held();
            match held.kept.get(peer) {
                Some(k) => (
                    same_content(k, &seen) && k.checked_at == seen.checked_at,
                    !same_content(k, &seen),
                ),
                None => (false, true),
            }
        };
        if same {
            return;
        }
        if let Err(e) = keep_granter(&self.pool, &seen).await {
            eprintln!("peer {peer}: what it serves was not kept ({e}); kept at its next answer");
            return;
        }
        if changed {
            for line in seen.notes() {
                println!("{}", line.trim_end());
            }
        }
        self.held().kept.insert(peer.to_string(), seen);
    }
}

/// The same answer and the same breaks, whenever each was heard.
fn same_content(a: &GranterSeen, b: &GranterSeen) -> bool {
    (
        &a.handle, &a.version, &a.release, &a.granted, &a.breaks, &a.refused,
    ) == (
        &b.handle, &b.version, &b.release, &b.granted, &b.breaks, &b.refused,
    )
}

/// What a failure no retry fixes reads as on the peer's row.
fn trouble_of(e: &PeerClientError, wait: std::time::Duration) -> Option<String> {
    e.waits_for_a_person().then(|| match e {
        PeerClientError::GranterRefused { .. } => format!(
            "its Ordo release cannot send its grant live ({e}), so a change there shows here \
             only at this deployment's next apply. Fix: its owner upgrades it. Tried again \
             every {} s ({RECONNECT_MAX_SECS_ENV})",
            wait.as_secs()
        ),
        _ => format!(
            "{e}. Tried again every {} s ({RECONNECT_MAX_SECS_ENV})",
            wait.as_secs()
        ),
    })
}

/// Follow one peer until the task is aborted.
async fn follow(
    client: Arc<PeerClient>,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
    peer: String,
    tx: tokio::sync::mpsc::UnboundedSender<Event>,
) {
    let name = peer.clone();
    let lost_tx = tx.clone();
    client
        .watch_grant(
            &peer,
            &mut |answer| {
                let _ = tx.send(Event::Answer(name.clone(), answer, now()));
            },
            &mut |e, wait| {
                eprintln!(
                    "peer {name}: the live read of its grant ended ({e}); it opens again in {} s \
                     ({RECONNECT_SECS_ENV}, doubling up to {RECONNECT_MAX_SECS_ENV})",
                    wait.as_secs()
                );
                let _ = lost_tx.send(Event::Lost(name.clone(), trouble_of(e, wait)));
            },
        )
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_peers_followed_are_those_a_served_version_names() {
        let uses = |peer: &str| PeerUses {
            name: peer.into(),
            ops: vec!["myNotes".into()],
        };
        let served: Served = vec![
            ("0.1.0".into(), vec![uses("notes"), uses("billing")]),
            ("0.2.0".into(), vec![uses("notes")]),
            ("0.3.0".into(), vec![]),
        ];
        assert_eq!(
            peers_of(&served).into_iter().collect::<Vec<_>>(),
            vec!["billing".to_string(), "notes".to_string()]
        );
        assert!(peers_of(&served[2..]).is_empty());
    }

    #[test]
    fn only_a_failure_no_retry_fixes_is_kept_as_trouble() {
        let wait = std::time::Duration::from_secs(300);
        let down = PeerClientError::Unreachable {
            retry_after: None,
            what: "peer `notes`".into(),
            cause: crate::peer_client::Cause::Said("refused".into()),
        };
        assert_eq!(trouble_of(&down, wait), None);
        let unset = PeerClientError::Setting {
            setting: "ORDO_PEER_NOTES_URL".into(),
            why: "is unset".into(),
        };
        let line = trouble_of(&unset, wait).expect("kept");
        assert!(line.starts_with("ORDO_PEER_NOTES_URL is unset"), "{line}");
        assert!(line.contains("every 300 s"), "{line}");
        let old = PeerClientError::GranterRefused {
            retry_after: None,
            peer: "notes".into(),
            op: "std.peer.grant".into(),
            status: 400,
            code: "not_live".into(),
            message: "op `std.peer.grant` is not live-capable".into(),
        };
        let line = trouble_of(&old, wait).expect("kept");
        assert!(line.contains("cannot send its grant live"), "{line}");
        assert!(line.contains("its owner upgrades it"), "{line}");
    }
}
