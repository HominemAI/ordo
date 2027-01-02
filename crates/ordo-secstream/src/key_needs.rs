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
//! # How the work scales
//!
//! It is done one database at a time, [`KeyChange::at_once`] of them together,
//! and each has a row in the control database that says when it is next looked
//! at. So nothing is ever started over: another leader, or this server after a
//! restart, goes on with the rows that are due. What was found is kept beside
//! them, and `std.deployment.checkpointKeys` reads that and opens no tenant's
//! database.
//!
//! **Nothing but the removal of the earlier key waits for it.** While that
//! key is listed, every log is signed, pruned and attested to as before.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ordo_commandlog::{CheckpointVerifier, Ed25519Signer, SpaceId, Timestamp};
use ordo_exec::route::PoolResolver;
use ordo_exec::secevent::{self, PgSecurityStore, StreamCheckpointed};
use ordo_exec::undo::{self, Db};
use ordo_exec::witness::Witness;
use ordo_exec::{sql_lit, OpClass, Pool, PoolError, TextRow};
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

/// What stands in the way of removing an earlier key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    /// The log is signed on from the checkpoint at `position`, by `key_id`,
    /// which is not the current key. `failed` is why the current key did not
    /// sign the log in this look, if it tried.
    Needs {
        key_id: String,
        position: u64,
        failed: Option<String>,
    },
    /// The log is not signed for a key-change entry nobody vouches for,
    /// whatever key it needs.
    Refused(String),
    /// The database could not be read.
    Unread(String),
}

/// One [`Why`], and the log it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub log: Log,
    /// The space, `$deployment` for the deployment's own security stream, or
    /// the database, for one that was not read.
    pub space: String,
    pub why: Why,
}

/// A security stream's space, or `$deployment`.
fn space_of(scope: &Scope) -> String {
    match scope {
        Scope::Deployment => ordo_secevent::DEPLOYMENT_KEY.to_string(),
        Scope::Space(s) => s.0.clone(),
    }
}

/// What `log` needs in one database. `current` is the key that signs it now,
/// with the earlier ones accepted; with none, every checkpoint's key is
/// needed. What it reads depends on the entries since each log's last
/// signature, not on the length of the logs.
pub async fn look(
    pool: &Pool,
    log: Log,
    current: Option<&CheckpointVerifier>,
) -> Result<Vec<Finding>, PoolError> {
    let mut out = Vec::new();
    let mut add = |space: &str, why: Why| {
        let space = space.to_string();
        out.push(Finding { log, space, why });
    };
    let needs = |key_id: String, position: u64| Why::Needs {
        key_id,
        position,
        failed: None,
    };
    match log {
        Log::Command => {
            // One connection for the look: a walk's every checkout is a dial.
            let tx = pool.begin_for(OpClass::Read).await?;
            let db = Db::Tx(&tx);
            for id in undo::signed_spaces(db).await? {
                for cp in undo::checkpoints_needing_another_key(db, &id, current).await? {
                    add(&id.0, needs(cp.key_id, cp.upto));
                }
                if let Some(keys) = current {
                    if let Some(why) = undo::refusal(db, &id, keys).await? {
                        add(&id.0, Why::Refused(why));
                    }
                }
            }
            tx.commit().await?;
        }
        Log::Security => {
            let store = PgSecurityStore::new(pool.clone(), tokio::runtime::Handle::current());
            for scope in store.try_scopes().await? {
                let space = space_of(&scope);
                for cp in secevent::markers_needing_another_key(&store, &scope, current).await? {
                    add(&space, needs(cp.key_id, cp.upto));
                }
                if let Some(keys) = current {
                    if let Some(why) = secevent::stream_refusing(&store, &scope, keys).await? {
                        add(&space, Why::Refused(why));
                    }
                }
            }
        }
    }
    Ok(out)
}

/// The key a [`KeyChange`] round works with.
#[derive(Clone, Copy)]
pub enum Signing<'a> {
    Command {
        signer: &'a Ed25519Signer,
        witness: &'a Witness,
    },
    Security {
        signer: &'a Ed25519Signer,
    },
    /// A server that holds no signing key looks, and signs nothing.
    Nothing {
        log: Log,
        keys: &'a CheckpointVerifier,
    },
}

impl Signing<'_> {
    fn log(&self) -> Log {
        match self {
            Signing::Command { .. } => Log::Command,
            Signing::Security { .. } => Log::Security,
            Signing::Nothing { log, .. } => *log,
        }
    }

    fn keys(&self) -> CheckpointVerifier {
        match self {
            Signing::Command { signer, .. } | Signing::Security { signer } => signer.verifier(),
            Signing::Nothing { keys, .. } => (*keys).clone(),
        }
    }

    /// Sign the log of `space` in `pool`, or say why not.
    async fn sign(&self, pool: &Pool, space: &str, at: Timestamp) -> Result<(), String> {
        match self {
            Signing::Command { signer, witness } => {
                let space = SpaceId(space.to_string());
                let done = undo::sign_checkpoint(pool, &space, signer, at, witness).await;
                done.map(|_| ()).map_err(|e| e.to_string())
            }
            Signing::Security { signer } => {
                let store = PgSecurityStore::new(pool.clone(), tokio::runtime::Handle::current());
                let scope = match space {
                    ordo_secevent::DEPLOYMENT_KEY => Scope::Deployment,
                    space => Scope::Space(SpaceId(space.to_string())),
                };
                match secevent::checkpoint_scope(&store, &scope, signer, at).await {
                    Ok(StreamCheckpointed::Refused(why)) => Err(why.to_string()),
                    Ok(_) => Ok(()),
                    Err(e) => Err(e.to_string()),
                }
            }
            Signing::Nothing { .. } => Err("this server holds no key to sign it with".into()),
        }
    }
}

/// The work that lets an earlier key go: each log that needs one is signed by
/// the current key, the quiet ones included.
#[derive(Debug, Clone, Copy)]
pub struct KeyChange {
    /// `ORDO_CHECKPOINT_KEY_CHANGE_PAUSE_MS`: after each database, before the
    /// next one is taken in its place.
    pub pause: Duration,
    /// `ORDO_CHECKPOINT_KEY_CHANGE_SECS`: how often a log that still needs an
    /// earlier key is tried again, and tenants added since are looked for.
    pub every: Duration,
    /// `ORDO_CHECKPOINT_KEY_CHANGE_AT_ONCE`: databases under way together.
    pub at_once: usize,
}

/// How long one round goes on before it gives its worker back.
const ROUND: Duration = Duration::from_secs(30);

/// A database that is taken and not answered for, by a server that was killed,
/// is free again after this.
const TAKEN_SECS: i64 = 900;

/// When a database with nothing left to sign is looked at again: it may have
/// been put back from a backup.
const AGAIN_SECS: i64 = 86_400;

/// The most logs one line names.
const NAMED: usize = 10;

const KEY_CHANGE_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$keychange\" ( \
  \"log\" text NOT NULL PRIMARY KEY, \
  \"keys\" text NOT NULL, \
  \"listed\" bigint NOT NULL); \
CREATE TABLE IF NOT EXISTS \"$keylooks\" ( \
  \"log\" text NOT NULL, \
  \"place\" text NOT NULL, \
  \"tenant\" text, \
  \"next\" bigint NOT NULL, \
  \"looked\" bigint, \
  PRIMARY KEY (\"log\", \"place\")); \
CREATE INDEX IF NOT EXISTS \"$keylooks_next\" ON \"$keylooks\" (\"log\", \"next\"); \
CREATE INDEX IF NOT EXISTS \"$keylooks_looked\" ON \"$keylooks\" (\"log\", \"looked\"); \
CREATE TABLE IF NOT EXISTS \"$keyfindings\" ( \
  \"seq\" bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, \
  \"log\" text NOT NULL, \
  \"place\" text NOT NULL, \
  \"scope\" text NOT NULL, \
  \"kind\" text NOT NULL, \
  \"key_id\" text, \
  \"position\" bigint, \
  \"why\" text); \
CREATE INDEX IF NOT EXISTS \"$keyfindings_place\" ON \"$keyfindings\" (\"log\", \"place\"); \
CREATE INDEX IF NOT EXISTS \"$keyfindings_scope\" ON \"$keyfindings\" (\"scope\")";

/// The control database, and the one that holds the spaces with none of their
/// own where that is another.
const CONTROL: &str = "control";
const DEFAULT: &str = "default";

/// A tenant's own database, as `$keylooks` names it.
const PLACE: &str = "\"host\" || ':' || \"port\" || '/' || \"db\"";

/// The keys accepted for a log, as `$keychange` keeps them: the current one
/// first, each with its public key, so that another key under an old id is
/// another list.
fn spelled(keys: &CheckpointVerifier) -> String {
    keys.public_keys().join("\n")
}

fn cell(row: &TextRow, n: usize) -> Option<&str> {
    row.get(n)?.as_deref()
}

/// What a [`KeyChange::round`] did.
#[derive(Debug, Default)]
pub struct Round {
    /// Databases looked at.
    pub looked: u64,
    /// Logs signed.
    pub signed: u64,
    /// It stopped for its time, with databases still due.
    pub more: bool,
    /// The caller stopped it.
    pub stopped: bool,
    /// What the deployment owner has to read.
    pub said: Vec<String>,
}

/// What the databases of one round have in common.
struct Work<'a> {
    change: &'a KeyChange,
    control: &'a Pool,
    pools: &'a dyn PoolResolver,
    signing: Signing<'a>,
    keys: CheckpointVerifier,
    spelled: String,
    now: u64,
    began: Instant,
    /// Taken and not answered for.
    open: Mutex<BTreeSet<String>>,
    /// The logs that need a key nobody listed.
    unmet: Mutex<BTreeSet<String>>,
    done: Mutex<Round>,
}

impl KeyChange {
    pub fn new(pause: Duration, every: Duration, at_once: usize) -> KeyChange {
        KeyChange {
            pause,
            every,
            at_once,
        }
    }

    /// Look at the databases that are due, and sign what needs it. With no
    /// earlier key accepted there is nothing to sign, and nothing is read.
    ///
    /// `stopped` ends it part way: what was under way is due again at once,
    /// for the next leader. Each log is signed in its own transaction, so none
    /// is left half done.
    pub async fn round(
        &self,
        control: &Pool,
        pools: &dyn PoolResolver,
        signing: Signing<'_>,
        now: u64,
        stopped: impl Future<Output = ()>,
    ) -> Result<Round, PoolError> {
        let keys = signing.keys();
        if !keys.has_earlier() {
            return Ok(Round::default());
        }
        let work = Work {
            change: self,
            control,
            pools,
            signing,
            spelled: spelled(&keys),
            keys,
            now,
            began: Instant::now(),
            open: Mutex::default(),
            unmet: Mutex::default(),
            done: Mutex::default(),
        };
        work.list().await?;
        let lanes = futures::future::try_join_all((0..self.at_once.max(1)).map(|_| work.lane()));
        let ended = tokio::select! {
            biased;
            _ = stopped => None,
            ended = lanes => Some(ended),
        };
        if let Some(Ok(_)) = ended {
            return Ok(work.ended());
        }
        work.let_go().await?;
        if let Some(Err(e)) = ended {
            return Err(e);
        }
        work.done.lock().expect("a round").stopped = true;
        Ok(work.ended())
    }
}

impl Work<'_> {
    fn log(&self) -> String {
        sql_lit(self.signing.log().word())
    }

    /// The time now, by the clock the round was started with.
    fn at(&self) -> u64 {
        self.now + self.began.elapsed().as_secs()
    }

    /// Give every database a row, when the keys are new or the last listing is
    /// old. One transaction, so a report never sees part of a list.
    async fn list(&self) -> Result<(), PoolError> {
        let (log, now) = (self.log(), self.now as i64);
        let sql = format!("SELECT \"keys\", \"listed\" FROM \"$keychange\" WHERE \"log\" = {log}");
        let fresh = now - self.change.every.as_secs() as i64;
        let same = |row: &TextRow| cell(row, 0) == Some(&self.spelled);
        let listed = |rows: &[TextRow]| {
            let at = |row: &TextRow| cell(row, 1).and_then(|s| s.parse::<i64>().ok());
            rows.first()
                .is_some_and(|row| same(row) && at(row) > Some(fresh))
        };
        match self.control.rows(&sql).await {
            Ok(rows) if listed(&rows) => return Ok(()),
            Ok(_) => {}
            Err(e) if e.is_missing_table() => {
                // Once more: two servers can collide on a table's creation.
                if self.control.rows(KEY_CHANGE_DDL).await.is_err() {
                    self.control.rows(KEY_CHANGE_DDL).await?;
                }
            }
            Err(e) => return Err(e),
        }
        ordo_exec::spacedb::ensure_table(self.control).await?;
        let apart = !self.pools.default_pool().await?.same_handle(self.control);
        let tx = self.control.begin_for(OpClass::AddressedWrite).await?;
        // A row to lock, so that of two servers one lists and one waits.
        tx.rows(&format!(
            "INSERT INTO \"$keychange\" (\"log\", \"keys\", \"listed\") VALUES ({log}, '', 0) \
             ON CONFLICT (\"log\") DO NOTHING"
        ))
        .await?;
        let rows = tx.rows(&format!("{sql} FOR UPDATE")).await?;
        if listed(&rows) {
            return tx.commit().await;
        }
        if !rows.first().is_some_and(same) {
            tx.rows(&format!(
                "DELETE FROM \"$keylooks\" WHERE \"log\" = {log}; \
                 DELETE FROM \"$keyfindings\" WHERE \"log\" = {log}"
            ))
            .await?;
        }
        let keys = sql_lit(&self.spelled);
        tx.rows(&format!(
            "UPDATE \"$keychange\" SET \"keys\" = {keys}, \"listed\" = {now} WHERE \"log\" = {log}"
        ))
        .await?;
        let own = if apart {
            format!("('{CONTROL}'), ('{DEFAULT}')")
        } else {
            format!("('{CONTROL}')")
        };
        let places = format!(
            "SELECT {PLACE} AS \"place\", min(\"$space\") AS \"tenant\" FROM \"$spacedb\" GROUP BY 1 \
             UNION ALL SELECT p, NULL FROM (VALUES {own}) AS own (p)"
        );
        tx.rows(&format!(
            "DELETE FROM \"$keylooks\" WHERE \"log\" = {log} \
               AND \"place\" NOT IN (SELECT \"place\" FROM ({places}) p); \
             DELETE FROM \"$keyfindings\" WHERE \"log\" = {log} \
               AND \"place\" NOT IN (SELECT \"place\" FROM ({places}) p); \
             INSERT INTO \"$keylooks\" AS l (\"log\", \"place\", \"tenant\", \"next\") \
               SELECT {log}, \"place\", \"tenant\", {now} FROM ({places}) p \
             ON CONFLICT (\"log\", \"place\") DO UPDATE SET \"tenant\" = EXCLUDED.\"tenant\" \
               WHERE l.\"tenant\" IS DISTINCT FROM EXCLUDED.\"tenant\""
        ))
        .await?;
        tx.commit().await
    }

    /// Databases one after the other, until none is due or the time is up.
    async fn lane(&self) -> Result<(), PoolError> {
        loop {
            if self.began.elapsed() >= ROUND {
                self.done.lock().expect("a round").more = true;
                return Ok(());
            }
            let Some((place, tenant)) = self.take().await? else {
                return Ok(());
            };
            let found = self.look(&place, tenant).await;
            self.settle(&place, &found).await?;
            self.open.lock().expect("a round").remove(&place);
            self.done.lock().expect("a round").looked += 1;
            if !self.change.pause.is_zero() {
                tokio::time::sleep(self.change.pause).await;
            }
        }
    }

    /// The database that is due the longest, for this server alone.
    async fn take(&self) -> Result<Option<(String, Option<String>)>, PoolError> {
        let (log, now) = (self.log(), self.at() as i64);
        let rows = self
            .control
            .rows(&format!(
                "UPDATE \"$keylooks\" SET \"next\" = {} WHERE \"log\" = {log} AND \"place\" = \
                   (SELECT \"place\" FROM \"$keylooks\" WHERE \"log\" = {log} AND \"next\" <= {now} \
                    ORDER BY \"next\" LIMIT 1 FOR UPDATE SKIP LOCKED) \
                 RETURNING \"place\", \"tenant\"",
                now + TAKEN_SECS
            ))
            .await?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let place = cell(row, 0).unwrap_or_default().to_string();
        self.open.lock().expect("a round").insert(place.clone());
        Ok(Some((place, cell(row, 1).map(String::from))))
    }

    /// What is left in one database once its logs are signed.
    async fn look(&self, place: &str, tenant: Option<String>) -> Vec<Finding> {
        let log = self.signing.log();
        let worked = async {
            let pool = match tenant {
                Some(space) => {
                    let id = ordo_crypto::SpaceId(space);
                    self.pools.resolve_to_sweep(&id).await?
                }
                None if place == DEFAULT => self.pools.default_pool().await?,
                None => self.control.clone(),
            };
            let found = look(&pool, log, Some(&self.keys)).await?;
            // One signing answers every need of a log.
            let needing: BTreeSet<&str> = found
                .iter()
                .filter(|f| matches!(&f.why, Why::Needs { key_id, .. } if self.keys.holds(key_id)))
                .map(|f| f.space.as_str())
                .collect();
            if needing.is_empty() {
                return Ok::<_, PoolError>(found);
            }
            let mut failures = BTreeMap::new();
            for space in &needing {
                match self.signing.sign(&pool, space, Timestamp(self.at())).await {
                    Ok(()) => self.done.lock().expect("a round").signed += 1,
                    Err(why) => {
                        failures.insert(space.to_string(), why);
                    }
                }
            }
            if failures.len() == needing.len() {
                return Ok(with_failures(found, &failures));
            }
            let left = look(&pool, log, Some(&self.keys)).await?;
            Ok(with_failures(left, &failures))
        };
        worked.await.unwrap_or_else(|e| {
            vec![Finding {
                log,
                space: place.to_string(),
                why: Why::Unread(e.to_string()),
            }]
        })
    }

    /// Keep what was found in `place`, unless the keys were changed meanwhile.
    async fn settle(&self, place: &str, found: &[Finding]) -> Result<(), PoolError> {
        self.say(found);
        let (log, at, place) = (self.log(), self.at() as i64, sql_lit(place));
        // Spaces without a database of their own are checkpointed on schedule,
        // by whichever key the server that leads has.
        let own = place == sql_lit(CONTROL) || place == sql_lit(DEFAULT);
        let wait = match found.is_empty() && !own {
            true => AGAIN_SECS,
            false => self.change.every.as_secs() as i64,
        };
        let mut sql = format!(
            "DELETE FROM \"$keyfindings\" WHERE \"log\" = {log} AND \"place\" = {place}; \
             UPDATE \"$keylooks\" SET \"looked\" = {at}, \"next\" = {} \
             WHERE \"log\" = {log} AND \"place\" = {place}",
            at + wait
        );
        for f in found {
            let text = |t: Option<&String>| t.map_or("NULL".to_string(), |t| sql_lit(t));
            let rest = match &f.why {
                Why::Needs {
                    key_id,
                    position,
                    failed,
                } => format!(
                    "'needs', {}, {position}, {}",
                    sql_lit(key_id),
                    text(failed.as_ref())
                ),
                Why::Refused(why) => format!("'refused', NULL, NULL, {}", sql_lit(why)),
                Why::Unread(why) => format!("'unread', NULL, NULL, {}", sql_lit(why)),
            };
            sql.push_str(&format!(
                "; INSERT INTO \"$keyfindings\" \
                   (\"log\", \"place\", \"scope\", \"kind\", \"key_id\", \"position\", \"why\") \
                 VALUES ({log}, {place}, {}, {rest})",
                sql_lit(&f.space)
            ));
        }
        let tx = self.control.begin_for(OpClass::AddressedWrite).await?;
        let current = tx
            .rows(&format!(
                "SELECT 1 FROM \"$keychange\" WHERE \"log\" = {log} AND \"keys\" = {} FOR SHARE",
                sql_lit(&self.spelled)
            ))
            .await?;
        if !current.is_empty() {
            tx.rows(&sql).await?;
        }
        tx.commit().await
    }

    fn say(&self, found: &[Finding]) {
        for f in found {
            match &f.why {
                Why::Needs { key_id, failed, .. } if self.keys.holds(key_id) => {
                    let why = failed.as_deref().unwrap_or("it was not signed");
                    self.line(format!("{} still needs key `{key_id}`: {why}", f.space));
                }
                Why::Needs { key_id, .. } => {
                    let named = format!("{} (key `{key_id}`)", f.space);
                    self.unmet.lock().expect("a round").insert(named);
                }
                Why::Refused(why) | Why::Unread(why) => self.line(format!("{}: {why}", f.space)),
            }
        }
    }

    fn line(&self, line: String) {
        self.done.lock().expect("a round").said.push(line);
    }

    /// Databases under way when the round was stopped are due now.
    async fn let_go(&self) -> Result<(), PoolError> {
        let open: Vec<String> = {
            let open = self.open.lock().expect("a round");
            open.iter().map(|p| sql_lit(p)).collect()
        };
        if open.is_empty() {
            return Ok(());
        }
        let sql = format!(
            "UPDATE \"$keylooks\" SET \"next\" = {} WHERE \"log\" = {} AND \"place\" IN ({})",
            self.now,
            self.log(),
            open.join(", ")
        );
        self.control.rows(&sql).await.map(|_| ())
    }

    fn ended(self) -> Round {
        let mut done = self.done.into_inner().expect("a round");
        let all = done.said.len();
        done.said.truncate(NAMED);
        if all > NAMED {
            done.said.push(format!(
                "and {} more, which `ordo checkpoint --keys` lists",
                all - NAMED
            ));
        }
        let unmet = self.unmet.into_inner().expect("a round");
        if !unmet.is_empty() {
            let named: Vec<String> = unmet.iter().take(NAMED).cloned().collect();
            let log = self.signing.log();
            done.said.push(format!(
                "{} {} log(s) need a key this deployment does not accept, so they cannot be \
                 checked or signed on from: {}{}. Add `<key id>:<public key>` to {} until `ordo \
                 checkpoint --keys` lists none",
                unmet.len(),
                log.word(),
                named.join(", "),
                if unmet.len() > NAMED {
                    " and others"
                } else {
                    ""
                },
                log.setting(),
            ));
        }
        done
    }
}

/// `found`, each need with why its log was not signed.
fn with_failures(mut found: Vec<Finding>, failures: &BTreeMap<String, String>) -> Vec<Finding> {
    for f in &mut found {
        if let Why::Needs { failed, .. } = &mut f.why {
            *failed = failures.get(&f.space).cloned();
        }
    }
    found
}

/// How far the looks for one log's keys are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// No server looked with these keys.
    Never,
    /// Databases are left that were not looked at since the keys changed.
    Underway,
    /// Every database was looked at, the longest ago at this time.
    Complete { since: u64 },
}

/// Which of the findings [`kept`] answers with.
#[derive(Debug, Clone, Copy, Default)]
pub struct Page<'a> {
    /// The findings after this one.
    pub after: i64,
    pub limit: u32,
    /// One space's, and how far the look at its database is.
    pub space: Option<&'a str>,
}

/// What the looks found and kept: how far they are, and a page of findings,
/// each with its place in the order. It opens no tenant's database.
pub async fn kept(
    control: &Pool,
    log: Log,
    keys: Option<&CheckpointVerifier>,
    page: Page<'_>,
) -> Result<(Reach, Vec<(i64, Finding)>), PoolError> {
    let none = Ok((Reach::Never, Vec::new()));
    let Some(keys) = keys else {
        return none;
    };
    let (word, now) = (sql_lit(log.word()), spelled(keys));
    let rows = control
        .rows(&format!(
            "SELECT \"keys\" FROM \"$keychange\" WHERE \"log\" = {word}"
        ))
        .await;
    let rows = match rows {
        Err(e) if e.is_missing_table() => return none,
        rows => rows?,
    };
    let Some(looked_with) = rows.first().and_then(|row| cell(row, 0)) else {
        return none;
    };
    // After the earlier keys left the setting, the last looks with the same
    // current key stand.
    let stands = match keys.has_earlier() {
        true => looked_with == now,
        false => looked_with.split('\n').next() == Some(&now),
    };
    if !stands {
        return none;
    }
    let (mut places, mut scopes) = (String::new(), String::new());
    if let Some(space) = page.space {
        let space = sql_lit(space);
        let own = format!("SELECT {PLACE} FROM \"$spacedb\" WHERE \"$space\" = {space}");
        places = format!(
            "AND (\"place\" IN ({own}) OR (NOT EXISTS ({own}) \
             AND \"place\" IN ('{CONTROL}', '{DEFAULT}')))"
        );
        scopes = format!("AND (\"scope\" = {space} OR (\"kind\" = 'unread' {places}))");
    }
    let rows = control
        .rows(&format!(
            "SELECT EXISTS (SELECT 1 FROM \"$keylooks\" WHERE \"log\" = {word} {places} \
                            AND \"looked\" IS NULL), \
                    (SELECT min(\"looked\") FROM \"$keylooks\" WHERE \"log\" = {word} {places})"
        ))
        .await?;
    let first = rows.first();
    let since = first.and_then(|row| cell(row, 1)?.parse().ok());
    let standing = match (first.and_then(|row| cell(row, 0)), since) {
        (Some("f"), Some(since)) => Reach::Complete { since },
        _ => Reach::Underway,
    };
    let rows = control
        .rows(&format!(
            "SELECT \"seq\", \"scope\", \"kind\", \"key_id\", \"position\", \"why\" \
             FROM \"$keyfindings\" WHERE \"log\" = {word} AND \"seq\" > {} {scopes} \
             ORDER BY \"seq\" LIMIT {}",
            page.after, page.limit
        ))
        .await?;
    let found = rows.iter().map(|row| {
        let text = |n: usize| cell(row, n).unwrap_or_default().to_string();
        let why = match cell(row, 2) {
            Some("needs") => Why::Needs {
                key_id: text(3),
                position: text(4).parse().unwrap_or_default(),
                failed: cell(row, 5).map(String::from),
            },
            Some("refused") => Why::Refused(text(5)),
            _ => Why::Unread(text(5)),
        };
        let space = text(1);
        (
            text(0).parse().unwrap_or_default(),
            Finding { log, space, why },
        )
    });
    Ok((standing, found.collect()))
}
