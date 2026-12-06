//! **The consumer follows each holder's grant** (`plan-federation-grants.md`
//! 4, step G10; owner, 2026-11-30, `federation-build-5-choices-from-steps`
//! asks 29 and 31).
//!
//! The holder keeps nothing about its consumers. It sends its changes: a
//! consumer reads `std.peer.grant` live (`?live=1`), and the holder's
//! activation of a version pushes a fresh answer. The consumer does the
//! logic of knowing what broke.
//!
//! # What runs, on each node
//!
//! - One supervisor task ([`PeerWatch::start`]). It reads which versions a
//!   tenant is served (`Versions::served`) and the peer ops each calls
//!   ([`calls_of`], compiled once per version), and keeps one subscription
//!   per peer those versions name, through the one client
//!   ([`PeerClient::watch_grant`]). A peer no served version names any more
//!   is dropped.
//! - Each answer is compared with every served version's ops for that
//!   peer ([`crate::peer_uses::breaks`]) and kept in `$peerholders`
//!   ([`keep_holder`]): the holder's version and release, what it grants,
//!   and each op it no longer grants with the versions that call it.
//! - The host nudges the supervisor ([`PeerWatch::nudge`]) when this
//!   deployment's served versions may have moved: an activation, a pin
//!   read. The breaks are then worked out again from the last answers.
//!
//! # More than one node
//!
//! Every node follows every peer. What is kept is worked out from the
//! holder's answer and the served versions read from the control database
//! alone, sorted, so 2 nodes that heard the same answer write the same row
//! ([`keep_holder`] moves its time only when the content changes).
//!
//! # A dropped stream
//!
//! [`PeerClient::watch_grant`] opens it again and the first frame is a
//! fresh read; after a failure it waits `ORDO_PEER_RECONNECT_SECS` (5 s by
//! default), logged naming the setting. Nothing a consumer's tenants call
//! waits on this: their calls go to the holder's door as before, and a
//! removed op is refused there by name.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use ordo_exec::Pool;
use ordo_schema::PeerUses;

use crate::peer_client::{HolderGrant, PeerClient, RECONNECT_SECS_ENV};
use crate::peer_uses::{calls_of, keep_holder, HolderSeen};

/// Each served version and the peer ops it calls.
pub type Served = Vec<(String, Vec<PeerUses>)>;

/// The peer ops of each version this deployment serves now, read from the
/// control database. `cache` holds each version's ops once compiled: a
/// stored version's source does not change. A version that does not
/// compile here is logged once and compared with nothing: this node cannot
/// serve it either, and the release check names it.
pub async fn served_calls(
    pool: &Pool,
    cache: &mut HashMap<String, Vec<PeerUses>>,
) -> Result<Served, String> {
    let versions = ordo_evolution::versions::Versions::on(pool);
    let served = versions.served().await.map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for v in served {
        if !cache.contains_key(&v) {
            let Some(stored) = versions.get(&v).await.map_err(|e| e.to_string())? else {
                continue;
            };
            match ordo_evolution::schema_apply::Program::compile(&stored.source) {
                Ok(p) => {
                    cache.insert(v.clone(), calls_of(&p.schema));
                }
                Err(e) => {
                    // Said once: the same source fails the same way.
                    eprintln!(
                        "peers: version {v} does not compile here ({e}); the holders' grants \
                         are not compared with it"
                    );
                    cache.insert(v.clone(), Vec::new());
                }
            }
        }
        out.push((v.clone(), cache[&v].clone()));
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

/// What one node holds while it follows its holders.
#[derive(Default)]
struct Held {
    /// The task following each peer.
    following: HashMap<String, tokio::task::AbortHandle>,
    /// The last answer each peer gave this node.
    last: HashMap<String, (String, HolderGrant)>,
    /// What this node last kept for each peer, its times left out, so a
    /// nudge that changes nothing writes nothing.
    kept: HashMap<String, HolderSeen>,
    /// Each version's peer ops, compiled once.
    calls: HashMap<String, Vec<PeerUses>>,
}

/// **The consumer's subscriptions to its holders**, one per node.
pub struct PeerWatch {
    client: Arc<PeerClient>,
    pool: Pool,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
    held: Mutex<Held>,
    nudged: tokio::sync::Notify,
    started: std::sync::Once,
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

    async fn run(self: Arc<Self>) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, HolderGrant)>();
        self.reconcile(&tx).await;
        loop {
            tokio::select! {
                _ = self.nudged.notified() => self.reconcile(&tx).await,
                heard = rx.recv() => match heard {
                    Some((peer, answer)) => self.heard(&peer, answer).await,
                    None => return,
                },
            }
        }
    }

    /// Read the served versions, follow each peer they name and drop the
    /// rest, and keep again what the last answers break.
    async fn reconcile(&self, tx: &tokio::sync::mpsc::UnboundedSender<(String, HolderGrant)>) {
        let mut cache =
            std::mem::take(&mut self.held.lock().unwrap_or_else(|p| p.into_inner()).calls);
        let served = served_calls(&self.pool, &mut cache).await;
        self.held.lock().unwrap_or_else(|p| p.into_inner()).calls = cache;
        let served = match served {
            Ok(s) => s,
            Err(e) => {
                eprintln!("peers: the served versions could not be read ({e}); asked again at the next change");
                return;
            }
        };
        let wanted = peers_of(&served);
        let last: Vec<(String, String, HolderGrant)> = {
            let mut held = self.held.lock().unwrap_or_else(|p| p.into_inner());
            held.following.retain(|peer, task| {
                let keep = wanted.contains(peer);
                if !keep {
                    task.abort();
                    println!("peer {peer}: no served version calls it now; no longer followed");
                }
                keep
            });
            held.last.retain(|peer, _| wanted.contains(peer));
            for peer in &wanted {
                if held.following.contains_key(peer) {
                    continue;
                }
                let task = tokio::spawn(follow(self.client.clone(), peer.clone(), tx.clone()));
                held.following.insert(peer.clone(), task.abort_handle());
            }
            held.last
                .iter()
                .map(|(p, (h, g))| (p.clone(), h.clone(), g.clone()))
                .collect()
        };
        for (peer, handle, answer) in last {
            self.keep(&peer, &handle, &answer, &served, false).await;
        }
    }

    /// A holder answered: compare it with the served versions and keep it.
    async fn heard(&self, peer: &str, answer: HolderGrant) {
        let handle = self
            .client
            .holder(peer)
            .map(|h| h.handle)
            .unwrap_or_else(|_| peer.to_string());
        self.held
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .last
            .insert(peer.to_string(), (handle.clone(), answer.clone()));
        let mut cache =
            std::mem::take(&mut self.held.lock().unwrap_or_else(|p| p.into_inner()).calls);
        let served = served_calls(&self.pool, &mut cache).await;
        self.held.lock().unwrap_or_else(|p| p.into_inner()).calls = cache;
        match served {
            Ok(served) => self.keep(peer, &handle, &answer, &served, true).await,
            Err(e) => eprintln!(
                "peer {peer}: its answer was heard and the served versions could not be read \
                 ({e}); compared at the next change"
            ),
        }
    }

    /// Keep what `answer` breaks in `served`. `heard` is a fresh answer:
    /// its time is kept even when nothing changed.
    async fn keep(
        &self,
        peer: &str,
        handle: &str,
        answer: &HolderGrant,
        served: &Served,
        heard: bool,
    ) {
        let seen = HolderSeen::from_answer(peer, handle, answer, served, (self.now)());
        let same = {
            let held = self.held.lock().unwrap_or_else(|p| p.into_inner());
            held.kept.get(peer).is_some_and(|k| same_content(k, &seen))
        };
        if same && !heard {
            return;
        }
        if let Err(e) = keep_holder(&self.pool, &seen).await {
            eprintln!("peer {peer}: what it serves was not kept ({e}); kept at its next answer");
            return;
        }
        if !same {
            println!("peer {}", seen.serves_line());
            for line in seen.break_lines() {
                eprintln!("warning: {line}");
            }
        }
        self.held
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .kept
            .insert(peer.to_string(), seen);
    }
}

/// The same answer and the same breaks, whenever each was heard.
fn same_content(a: &HolderSeen, b: &HolderSeen) -> bool {
    (&a.handle, &a.version, &a.release, &a.granted, &a.breaks)
        == (&b.handle, &b.version, &b.release, &b.granted, &b.breaks)
}

/// Follow one peer until the task is aborted.
async fn follow(
    client: Arc<PeerClient>,
    peer: String,
    tx: tokio::sync::mpsc::UnboundedSender<(String, HolderGrant)>,
) {
    let name = peer.clone();
    client
        .watch_grant(
            &peer,
            &mut |answer| {
                let _ = tx.send((name.clone(), answer));
            },
            &mut |e, wait| {
                eprintln!(
                    "peer {name}: the live read of its grant ended ({e}); it opens again in {} s \
                     ({RECONNECT_SECS_ENV})",
                    wait.as_secs()
                )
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
}
