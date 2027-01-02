//! Which checkpoint keys a deployment's signed logs still need.
//!
//! Signing goes on from a log's newest checkpoint, and a pruned log is pruned
//! further from the one it begins at. After the signing key is changed, the
//! next pass over each log writes one entry that names both and signs it
//! under the new key. When no log is left in this report, the server needs the
//! earlier key for nothing and it can leave the setting.
//!
//! **It says nothing about old history.** Nothing is signed again, so checking
//! a checkpoint the earlier key signed still takes its public key.
//!
//! The two checkpoint workers and `std.deployment.checkpointKeys` read it.

use std::time::Duration;

use ordo_commandlog::{CheckpointVerifier, SpaceId};
use ordo_exec::route::PoolResolver;
use ordo_exec::secevent::{self, PgSecurityStore};
use ordo_exec::undo::{self, Db};
use ordo_exec::{Pool, PoolError};
use ordo_secevent::Scope;

/// Which of the two signed logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Log {
    Command,
    Security,
}

impl Log {
    pub fn word(self) -> &'static str {
        match self {
            Log::Command => "command",
            Log::Security => "security",
        }
    }

    /// What the name of its [`KeyChange`] row begins with.
    fn schedule(self) -> &'static str {
        match self {
            Log::Command => "commandlog.key-change:",
            Log::Security => "secevent.key-change:",
        }
    }

    /// The setting its earlier keys are listed in.
    pub fn setting(self) -> &'static str {
        match self {
            Log::Command => ordo_commandlog::sign::EARLIER_PUBKEYS_ENV,
            Log::Security => ordo_secevent::SECURITY_EARLIER_PUBKEYS_ENV,
        }
    }
}

/// One checkpoint a log needs, by a key that is not the current one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Need {
    pub log: Log,
    /// The space, or `$deployment` for the deployment's own security stream.
    pub space: String,
    pub key_id: String,
    /// The position the checkpoint is at.
    pub position: u64,
}

/// What the logs still need, and the databases that could not be asked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyNeeds {
    pub needs: Vec<Need>,
    /// Each a database, or a log in one, with why it was not read.
    pub unread: Vec<String>,
    /// Logs that are not signed for a key-change entry nobody vouches for,
    /// whatever key they need: each space, and why.
    pub refusing: Vec<(String, String)>,
}

/// One database's part of [`KeyNeeds`].
type Found = (Vec<Need>, Vec<(String, String)>);

/// A security stream's space, or `$deployment`.
fn space_of(scope: &Scope) -> String {
    match scope {
        Scope::Deployment => ordo_secevent::DEPLOYMENT_KEY.to_string(),
        Scope::Space(s) => s.0.clone(),
    }
}

/// How a walk over every database goes.
#[derive(Debug, Clone, Copy, Default)]
pub struct Walk {
    /// Waited between two databases.
    pub pause: Duration,
    /// When to stop, for a caller that someone waits for. What was not read
    /// by then is in [`KeyNeeds::unread`].
    pub until: Option<tokio::time::Instant>,
}

impl Walk {
    /// `work`'s answer, or `None` if the walk has to stop first.
    async fn within<T>(&self, work: impl std::future::Future<Output = T>) -> Option<T> {
        match self.until {
            Some(at) => tokio::time::timeout_at(at, work).await.ok(),
            None => Some(work.await),
        }
    }
}

/// The pass that lets an earlier key go: each log that needs one is signed by
/// the current key, the quiet ones included.
///
/// **One server takes it, and a new leader does not start over.** It is a row
/// of `$schedules` like every other pass, named after the keys accepted. So a
/// changed key or list is due right away, whichever server is first.
#[derive(Debug, Clone, Copy)]
pub struct KeyChange {
    /// `ORDO_CHECKPOINT_KEY_CHANGE_PAUSE_MS`: between two databases while
    /// they are looked at, and between two spaces while they are signed.
    pub pause: Duration,
    /// `ORDO_CHECKPOINT_KEY_CHANGE_SECS`: how often to look again while an
    /// earlier key is accepted. A space could not be reached, or was put back
    /// from a backup.
    pub every: Duration,
}

/// A [`KeyChange`] pass this server took.
pub struct Taken {
    name: String,
    next: i64,
}

impl KeyChange {
    pub fn new(pause: Duration, every: Duration) -> KeyChange {
        KeyChange { pause, every }
    }

    /// Take the pass over `log` if it is due. With no earlier key accepted
    /// there is nothing to sign, so it never is, and nothing is read.
    pub async fn take(
        &self,
        control: &Pool,
        log: Log,
        keys: &CheckpointVerifier,
        now: u64,
    ) -> Result<Option<Taken>, PoolError> {
        if !keys.has_earlier() {
            return Ok(None);
        }
        let (now, every) = (now as i64, self.every.as_secs() as i64);
        let name = format!("{}{}", log.schedule(), keys.key_ids().join(","));
        let tx = control
            .begin_for(ordo_exec::OpClass::AddressedWrite)
            .await?;
        tx.schedule(&name, now).await?;
        let taken = tx.claim_schedule(&name, now, every).await?;
        tx.commit().await?;
        let next = now + every;
        Ok(taken.then_some(Taken { name, next }))
    }

    /// Hand back a pass that was stopped part way, for the next leader.
    pub async fn give_back(control: &Pool, taken: Taken, now: u64) -> Result<(), PoolError> {
        control
            .give_back_schedule(&taken.name, taken.next, now as i64)
            .await
    }
}

/// What the command logs in `pool` need besides `current`.
async fn command_logs(
    pool: &Pool,
    current: Option<&CheckpointVerifier>,
) -> Result<Found, PoolError> {
    let db = Db::Pool(pool);
    let mut needs = Vec::new();
    for SpaceId(space) in undo::checkpointed_spaces(db).await? {
        let id = SpaceId(space.clone());
        for cp in undo::checkpoints_needing_another_key(db, &id, current).await? {
            needs.push(Need {
                log: Log::Command,
                space: space.clone(),
                key_id: cp.key_id,
                position: cp.upto,
            });
        }
    }
    let refusing = match current {
        Some(keys) => undo::logs_refusing(db, keys).await?,
        None => Vec::new(),
    };
    let refusing = refusing.into_iter().map(|(space, why)| (space.0, why));
    Ok((needs, refusing.collect()))
}

/// What the security streams in `pool` need besides `current`.
async fn security_streams(
    pool: &Pool,
    current: Option<&CheckpointVerifier>,
) -> Result<Found, PoolError> {
    let store = PgSecurityStore::new(pool.clone(), tokio::runtime::Handle::current());
    let (mut needs, mut refusing) = (Vec::new(), Vec::new());
    for scope in store.try_scopes().await? {
        for cp in secevent::markers_needing_another_key(&store, &scope, current).await? {
            needs.push(Need {
                log: Log::Security,
                space: space_of(&scope),
                key_id: cp.key_id,
                position: cp.upto,
            });
        }
        if let Some(keys) = current {
            let why = secevent::stream_refusing(&store, &scope, keys).await?;
            refusing.extend(why.map(|why| (space_of(&scope), why)));
        }
    }
    Ok((needs, refusing))
}

/// `log`'s needs in every database of the deployment. `current` is the
/// key that signs it now, with the earlier ones accepted; with none, every
/// checkpoint's key is needed.
///
/// One database at a time: a few small reads for each log in it, and one
/// search of the stored entries for those a changed key wrote.
pub async fn everywhere(
    control: &Pool,
    pools: &dyn PoolResolver,
    log: Log,
    current: Option<&CheckpointVerifier>,
    walk: Walk,
) -> KeyNeeds {
    let mut out = KeyNeeds::default();
    let mut unread = Vec::new();
    let listed = walk.within(crate::secdrain::databases(control, pools, &mut unread));
    let Some(databases) = listed.await else {
        out.unread
            .push("no database was read: they could not all be opened in time".into());
        return out;
    };
    out.unread = unread;
    let all = databases.len();
    for (read, (label, pool)) in databases.into_iter().enumerate() {
        if read > 0 && !walk.pause.is_zero() {
            tokio::time::sleep(walk.pause).await;
        }
        let found = walk
            .within(async {
                match log {
                    Log::Command => command_logs(&pool, current).await,
                    Log::Security => security_streams(&pool, current).await,
                }
            })
            .await;
        match found {
            Some(Ok((needs, refusing))) => {
                out.needs.extend(needs);
                out.refusing.extend(refusing);
            }
            Some(Err(e)) => out.unread.push(format!("{label}: {e}")),
            None => {
                out.unread.push(format!(
                    "{} of {all} databases, from {label} on, were not read in time",
                    all - read
                ));
                break;
            }
        }
    }
    out
}

/// A line for the log about the needs no accepted key meets, naming each
/// space; `None` when there are none. `holds` is whether a key is accepted.
pub fn unmet(log: Log, found: &KeyNeeds, holds: impl Fn(&str) -> bool) -> Option<String> {
    let named: Vec<String> = found
        .needs
        .iter()
        .filter(|n| !holds(&n.key_id))
        .map(|n| format!("{} (key `{}`)", n.space, n.key_id))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    (!named.is_empty()).then(|| {
        format!(
            "{} {} log(s) need a key this deployment does not accept, so they cannot be \
             checked or signed on from: {}. Add `<key id>:<public key>` to {} until `ordo \
             checkpoint --keys` lists none",
            named.len(),
            log.word(),
            named.join(", "),
            log.setting(),
        )
    })
}
