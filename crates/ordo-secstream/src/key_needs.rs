//! Which checkpoint keys a deployment's signed logs still need.
//!
//! A log needs the key that signed its newest checkpoint, the one a
//! verification starts from and the next signing goes on from. A pruned log
//! also needs the one that signed the checkpoint it begins at. After the
//! signing key is changed, the next pass over each log signs under the new
//! key what both stood for (`undo::sign_checkpoint`,
//! `secevent::checkpoint_scope`), and the earlier key can be removed when no
//! log is left in this report.
//!
//! The two checkpoint workers and `std.deployment.checkpointKeys` read it.

use ordo_commandlog::SpaceId;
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
}

/// What the command logs in `pool` need besides `current`.
pub async fn command_logs(pool: &Pool, current: &str) -> Result<Vec<Need>, PoolError> {
    let db = Db::Pool(pool);
    let mut needs = Vec::new();
    for SpaceId(space) in undo::checkpointed_spaces(db).await? {
        let id = SpaceId(space.clone());
        let newest = undo::newest_agreeing(db, &id).await?;
        let at = newest.as_ref().map(|cp| cp.upto);
        let base = undo::base_checkpoint(db, &id)
            .await?
            .filter(|cp| Some(cp.upto) != at);
        for cp in base
            .into_iter()
            .chain(newest)
            .filter(|cp| cp.key_id != current)
        {
            needs.push(Need {
                log: Log::Command,
                space: space.clone(),
                key_id: cp.key_id,
                position: cp.upto,
            });
        }
    }
    Ok(needs)
}

/// What the security streams in `pool` need besides `current`.
pub async fn security_streams(pool: &Pool, current: &str) -> Result<Vec<Need>, PoolError> {
    let store = PgSecurityStore::new(pool.clone(), tokio::runtime::Handle::current());
    let mut needs = Vec::new();
    for scope in store.try_scopes().await? {
        for cp in secevent::markers_needing_another_key(&store, &scope, current).await? {
            needs.push(Need {
                log: Log::Security,
                space: match &scope {
                    Scope::Deployment => ordo_secevent::DEPLOYMENT_KEY.to_string(),
                    Scope::Space(s) => s.0.clone(),
                },
                key_id: cp.key_id,
                position: cp.upto,
            });
        }
    }
    Ok(needs)
}

/// `log`'s needs in every database of the deployment. `current` is the id of
/// the key that signs it now; with none, every checkpoint's key is needed.
pub async fn everywhere(
    control: &Pool,
    pools: &dyn PoolResolver,
    log: Log,
    current: Option<&str>,
) -> KeyNeeds {
    let mut out = KeyNeeds::default();
    let current = current.unwrap_or_default();
    for (label, pool) in crate::secdrain::databases(control, pools, &mut out.unread).await {
        let found = match log {
            Log::Command => command_logs(&pool, current).await,
            Log::Security => security_streams(&pool, current).await,
        };
        match found {
            Ok(needs) => out.needs.extend(needs),
            Err(e) => out.unread.push(format!("{label}: {e}")),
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
