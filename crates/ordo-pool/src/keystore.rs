//! `PgKeyStore` — the [`WrappedKeyStore`] a self-host deployment boots on.
//!
//! `ordo_crypto::WrappedKeyStore` exists precisely so *"a deployment's
//! storage choice and its custody choice are independent"*, and the
//! Postgres implementation its own doc names as the self-host default had
//! never been written: `MemoryKeyStore` was the only one, which is why
//! `ordo revert` refused a sealed entity ("the binary has no `KeyProvider`
//! — there is no `WrappedKeyStore` over Postgres for it to boot one
//! against") and why a deployment's custody could not survive a restart.
//!
//! # Only wrapped material is stored
//!
//! `$keycustody` holds SMKs wrapped under the deployment master key and
//! DEKs wrapped under their space's SMK. The master never appears here.
//! That is what makes the table safe to include in the database backup,
//! and it is what makes the binary's startup assertion coherent: **wrapped
//! keys in the backup are the design; the master in the backup is the
//! misconfiguration.** A restore restores ciphertext, and a crypto-erased
//! space stays erased through any restore that does not also restore the
//! provider's key material.
//!
//! # Why this crate and not `ordo-crypto`
//!
//! `ordo-crypto`'s entire dependency list is two crates, and that is an
//! asset the release matrix and the distroless base both rest on. A
//! Postgres store belongs beside the pool that talks to Postgres. The
//! trait is the seam; this is one implementation of it.
//!
//! # The threading model, stated rather than discovered
//!
//! [`WrappedKeyStore`] is a **synchronous** trait — it has to be, because
//! `KeyProvider::seal_at` and `::open_at` are called from inside the Stage-5
//! write protocol and the read path, neither of which is a place a caller
//! can `.await` a key. The pool is async. So this store owns **one thread
//! with a runtime of its own**, dials its own connection there, and the
//! synchronous trait methods hand it a statement and block on the answer.
//!
//! Two consequences, both deliberate:
//!
//! - **Reads are served from a cache, not from a query.** A sealed write
//!   asks the store for the SMK and the DEK list once per sealed field;
//!   one round trip per field per row is the cost that rules out a
//!   KMS-native provider, and it would rule this one out too. The cache is
//!   loaded once at [`PgKeyStore::open`] and written through on every
//!   mutation.
//! - **Writes block the calling thread on a round trip.** Every caller is
//!   a deployment owner's act: provision a space, rotate an epoch, erase.
//!   None is the request path, so blocking there is a millisecond somebody
//!   asked for.
//!
//! # How a running process learns of another's change
//!
//! `ordo keys rotate` and `ordo keys destroy` are always another process,
//! so the cache goes stale in ordinary use. Until 2026-12-30 it stayed so
//! until a restart. It is brought up to date three ways, as the pins are:
//!
//! - **On the notice.** Adding or deleting an epoch notifies
//!   [`crate::jobs::KEYS_CHANNEL`] in the same statement, and so does erasing
//!   a space. A server that hears it calls [`WrappedKeyStore::forget`], so the
//!   next use reads again, and [`WrappedKeyStore::read_again`], so an erased
//!   space's keys leave its memory without a next use.
//! - **On the tick.** A store opened with a refresh interval
//!   ([`PgKeyStore::open_on`], [`crate::settings::KEYS_REFRESH`]) reads the
//!   whole table that often, so a missed notice costs at most one interval.
//! - **On a miss.** A value under an epoch the cache does not hold is looked
//!   up once before it is refused ([`WrappedKeyStore::reread_deks`]). "Not
//!   available" is read as destroyed, so a cache alone may not say it.
//!
//! **A server that cannot read the keys stops sealing.** Past
//! [`crate::settings::KEYS_MAX_AGE`] since the last whole read that worked,
//! [`WrappedKeyStore::sealing`] refuses as busy: the epoch held here may have
//! been destroyed since, and what is sealed under it could never be opened.
//! Reads go on. Each server says when it last read them in `$nodes`
//! ([`crate::nodes`]), and `ordo keys destroy` waits until all of them have.
//!
//! **One thread applies every change.** A statement and what it does to the
//! cache are one [`Job`], and jobs run one after another. A read that began
//! before a change can therefore never overwrite what the change left.
//!
//! A stale cache may therefore choose what to write, and never what to
//! overwrite: every write of a key is insert-if-absent, decided by Postgres
//! ([`WrappedKeyStore::mint`], [`WrappedKeyStore::add_dek`]). The one
//! statement that updates a row is [`rewrap_master`], and the key inside it
//! stays the same.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use ordo_crypto::{Epoch, KeyError, KeysRead, Moment, SpaceId, WrappedKeyStore};
use ordo_fault::FaultClass;

use crate::{sql_lit, DbDetail, Pool, PoolConfig, PoolError, TextRow, TxConn};

/// The wrapped-key table. `epoch` is `0` for an SMK row — SMKs have no
/// epoch, and a sentinel in a `NOT NULL` column keeps the primary key one
/// shape rather than making the row's identity depend on a nullable
/// column.
pub const KEYCUSTODY_DDL: &str = r#"CREATE TABLE IF NOT EXISTS "$keycustody" (
  "space"   text  NOT NULL,
  "kind"    text  NOT NULL,
  "epoch"   int   NOT NULL,
  "wrapped" bytea NOT NULL,
  PRIMARY KEY ("space", "kind", "epoch")
)"#;

/// Create `$keycustody`.
///
/// **Called at boot and by `ordo keys init`.** It used to be the
/// operator's act alone, on the argument that a binary creating this table
/// on the way up would be one step from provisioning custody on the way up.
/// Checklist 17v retired that: the first real deployment met an empty
/// database and crash-looped on `$keycustody` not existing, which is the
/// state every first deployment starts in, and it is the same defect the
/// artifact registry had until its own `ensure_tables` moved into
/// `ordo_host::runtime::assemble` on 2026-09-19.
///
/// **The step this is not.** An empty `$keycustody` grants nothing:
/// `LocalKeyProvider::release` still refuses a space with no SMK in it
/// *"rather than silently creating keys, so a typo cannot mint a tenant"*,
/// and the boot still refuses an `ORDO_SPACE` naming a tenant it has no
/// custody for. What the boot mints without being asked is exactly one
/// space, `ordo_host::provision::SYSTEM_SPACE`, whose name is a constant in
/// the binary rather than anything an operator can type.
///
/// Retry-once for the same reason [`Pool::ensure_platform_tables`] does it:
/// `CREATE TABLE IF NOT EXISTS` is not race-free between two processes.
pub async fn ensure_tables(pool: &Pool) -> Result<(), PoolError> {
    if pool.rows(KEYCUSTODY_DDL).await.is_err() {
        pool.rows(KEYCUSTODY_DDL).await?;
    }
    Ok(())
}

/// One space's wrapped keys, as one read of the table found them.
#[derive(Default, Clone)]
struct SpaceKeys {
    smk: Option<Vec<u8>>,
    deks: BTreeMap<Epoch, Vec<u8>>,
    /// Another process may have changed them ([`WrappedKeyStore::forget`]),
    /// so the next use reads the table before it answers.
    stale: bool,
}

impl SpaceKeys {
    /// These keys, just read, taking the place of `held`.
    ///
    /// **The held wrapping of the SMK is kept while the SMK is the same
    /// one.** `ordo keys rewrap-master` wraps every SMK under a new master,
    /// and a server that is running still holds the old one: the new wrapping
    /// is one it cannot open, and taking it would stop every sealed read
    /// until a restart. A DEK is wrapped under its space's SMK, so a DEK row
    /// that has not changed says the SMK inside has not either. After an
    /// erasure and a new provision every DEK differs, and the new SMK is
    /// taken.
    ///
    /// It is taken too when a re-wrap comes with no DEK row in common: the
    /// rows held here were all destroyed since. This process may not be able
    /// to open it, and then refuses every use of the space's keys. The log
    /// says what that is and what ends it.
    fn replacing(mut self, space: &SpaceId, held: Option<&SpaceKeys>) -> SpaceKeys {
        if let Some(held) = held {
            let same_smk = self.deks.iter().any(|(e, w)| held.deks.get(e) == Some(w));
            if same_smk && self.smk.is_some() && held.smk.is_some() {
                self.smk.clone_from(&held.smk);
            } else if self.smk.is_some() && held.smk.is_some() && self.smk != held.smk {
                eprintln!(
                    "keys: the master key of space {} was replaced: the space was erased and \
                     made again, or `ordo keys rewrap-master` ran. If its sealed values do not \
                     open here, restart this server with the master key it was wrapped under",
                    space.0
                );
            }
        }
        self
    }

    fn deks(&self) -> Vec<(Epoch, Vec<u8>)> {
        self.deks.iter().map(|(e, w)| (*e, w.clone())).collect()
    }
}

/// Every space's wrapped keys.
type Cache = BTreeMap<SpaceId, SpaceKeys>;

/// What a statement's answer does to the cache, and to whoever waits for it.
type Apply = Box<dyn FnOnce(Result<Vec<TextRow>, PoolError>, &RwLock<Cache>) + Send>;

/// One act on the store's own thread.
enum Job {
    Sql {
        sql: String,
        apply: Apply,
    },
    /// Mark a space's keys stale once every read already under way is done.
    Forget(SpaceId),
    /// Read the whole table again: the tick, or [`WrappedKeyStore::read_again`].
    Refresh,
}

/// The last read of the whole table that worked.
#[derive(Clone, Copy)]
struct LastRead {
    /// The database's clock as the read began.
    at_ms: u64,
    /// This process's, before it was sent.
    begun: Moment,
}

/// What a store does in a process that keeps running.
#[derive(Debug, Clone, Copy)]
pub struct Freshness {
    /// How often it reads the whole table again
    /// ([`crate::settings::KEYS_REFRESH`]).
    pub refresh_every: Duration,
    /// How old the last read may be before it refuses to seal
    /// ([`crate::settings::KEYS_MAX_AGE`]).
    pub max_age: Duration,
}

impl Freshness {
    /// As the settings say. A limit that a refresh on time would pass is
    /// refused: this process would turn sealing off and on for ever.
    pub fn from_settings() -> Result<Freshness, String> {
        use crate::settings::{KEYS_MAX_AGE, KEYS_REFRESH};
        let (refresh_every, max_age) = (
            KEYS_REFRESH.checked_duration(),
            KEYS_MAX_AGE.checked_duration(),
        );
        if max_age < refresh_every * 2 {
            return Err(format!(
                "it is {} s, and {} is {} s. Set it to at least twice that, so that one failed \
                 read does not stop sealing",
                max_age.as_secs(),
                KEYS_REFRESH.name,
                refresh_every.as_secs()
            ));
        }
        Ok(Freshness {
            refresh_every,
            max_age,
        })
    }
}

/// `LocalKeyProvider`'s Postgres-backed store.
pub struct PgKeyStore {
    /// `Option` so [`Drop`] can close the channel *before* joining the
    /// thread. Joining while still holding a sender is a deadlock, and it
    /// is the kind that only shows up when somebody drops a store.
    jobs: Option<tokio::sync::mpsc::UnboundedSender<Job>>,
    /// Dropped with `jobs`: it ends a refresh that is waiting on Postgres.
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    cache: Arc<RwLock<Cache>>,
    last: Arc<Mutex<Option<LastRead>>>,
    /// A [`Job::Refresh`] is queued already.
    asked: Arc<AtomicBool>,
    /// `None` for a command, which ends before its keys grow old.
    max_age: Option<Duration>,
    /// [`KeyProvider::seal_until`](ordo_crypto::KeyProvider::seal_until), and
    /// the outer `None` for a process that has no row.
    until: Mutex<Option<Option<Moment>>>,
    /// [`crate::jobs::KEYS_CHANNEL`] as this deployment spells it.
    channel: String,
}

/// Where the store's connection comes from: one it dials, or one shared
/// with the deployment's other single-connection stores.
enum Source {
    Dial(PoolConfig),
    Shared(Pool),
}

impl PgKeyStore {
    /// Dial, load every wrapped key, and stand up the store.
    ///
    /// **Synchronous, and safe to call from inside a runtime**, because the
    /// dial happens on a thread this function creates rather than on the
    /// caller's. That is what lets `main`, `ordo keys init` and a test all
    /// use one constructor.
    ///
    /// Refuses when `$keycustody` does not exist, naming the command that
    /// creates it: a store that silently reported an empty custody table
    /// would turn "you have not provisioned this deployment" into "no
    /// custody for that space", which is the same words for two very
    /// different situations.
    ///
    /// That refusal is still the answer for an operator command pointed at
    /// a database nothing has ever run against. It is no longer what a
    /// server does, because `assemble` calls [`ensure_tables`] before it
    /// opens a store (17v); the refusal a server gives now is about a
    /// space, never about the table.
    pub fn open(cfg: PoolConfig) -> Result<PgKeyStore, KeyError> {
        // One connection: every statement this store issues is serialized
        // through its single job loop anyway, so a larger pool would only
        // hold sockets open.
        PgKeyStore::start(Source::Dial(PoolConfig { size: 1, ..cfg }), None)
    }

    /// [`PgKeyStore::open`] for a command that may run for hours: `ordo apply
    /// --direct`, which derives this deployment's own peer key and seals
    /// nothing. It reads the keys again, as a server does.
    pub fn open_fresh(cfg: PoolConfig, fresh: Freshness) -> Result<PgKeyStore, KeyError> {
        PgKeyStore::start(Source::Dial(PoolConfig { size: 1, ..cfg }), Some(fresh))
    }

    /// The same, **on a connection somebody else owns**: the one the
    /// deployment's single-connection stores share.
    ///
    /// **This store is the reason none of them may share the request
    /// pool.** A request checks out a `TxConn` and, while still holding
    /// it, reaches here to unwrap a data key (`crate::sealed::resolve`).
    /// Drawing from the request pool would make that a task holding one
    /// permit and waiting for a second from the same pool of N; at N
    /// concurrent requests every permit is held by a waiter and nothing
    /// can finish. `acquire_timeout` turns the hang into `Saturated` for
    /// everyone, which is load-triggered and gets worse as the pool grows.
    /// The pool passed here is a separate one (`ORDO_PG_STORE_POOL_SIZE`).
    ///
    /// This is the constructor of a process that keeps running, so it takes
    /// how often to read the whole table again and how old a read may grow.
    pub fn open_on(pool: Pool, fresh: Freshness) -> Result<PgKeyStore, KeyError> {
        PgKeyStore::start(Source::Shared(pool), Some(fresh))
    }

    /// The one thread, runtime and job loop both constructors use.
    fn start(source: Source, fresh: Option<Freshness>) -> Result<PgKeyStore, KeyError> {
        let (jobs, mut rx) = tokio::sync::mpsc::unbounded_channel::<Job>();
        let (ready, ready_rx) = std::sync::mpsc::sync_channel::<Result<String, KeyError>>(1);
        let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
        let cache = Arc::new(RwLock::new(Cache::new()));
        let held = cache.clone();
        let last = Arc::new(Mutex::new(None));
        let read_last = last.clone();
        let asked = Arc::new(AtomicBool::new(false));
        let was_asked = asked.clone();

        let thread = std::thread::Builder::new()
            .name("ordo-keystore".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = ready.send(Err(KeyError::caused_by(
                            FaultClass::Broken,
                            format!("key store runtime: {e}"),
                            e,
                        )));
                        return;
                    }
                };
                rt.block_on(async move {
                    let pool = match source {
                        Source::Shared(p) => p.labelled("keys"),
                        Source::Dial(cfg) => match Pool::connect(cfg).await {
                            Ok(p) => p,
                            Err(e) => {
                                let _ = ready.send(Err(store_error(e)));
                                return;
                            }
                        },
                    };
                    let _ = ready.send(Ok(pool.channel(crate::jobs::KEYS_CHANNEL)));
                    // `recv().await` rather than a blocking receive. When
                    // this store dials its own connection the driver task
                    // lives on this runtime, so a thread parked in a
                    // blocking recv would be a socket nobody polls. On a
                    // shared pool the driver lives on the runtime that
                    // dialled it, and this loop must still await, because
                    // the pool's futures resolve only when that runtime
                    // drives them.
                    let mut tick = fresh.map(|f| f.refresh_every).map(|every| {
                        let first = tokio::time::Instant::now() + every;
                        let mut tick = tokio::time::interval_at(first, every);
                        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                        tick
                    });
                    loop {
                        let job = tokio::select! {
                            job = rx.recv() => job,
                            () = ticked(&mut tick) => Some(Job::Refresh),
                        };
                        match job {
                            Some(Job::Sql { sql, apply }) => apply(pool.rows(&sql).await, &held),
                            Some(Job::Forget(space)) => {
                                mark_stale(&mut held.write().expect("key store"), &space)
                            }
                            Some(Job::Refresh) => {
                                // Before the read: one asked for from here on
                                // may be about a change this one misses.
                                was_asked.store(false, Ordering::SeqCst);
                                let (sql, begun) = (select_sql(None), Moment::now());
                                let read = tokio::select! {
                                    read = pool.rows(&sql) => read,
                                    _ = &mut stopped => break,
                                };
                                match read.map_err(store_error).and_then(|rows| {
                                    take_all(&rows, &mut held.write().expect("key store"))
                                }) {
                                    Ok(at) => note_read(&read_last, at, begun),
                                    Err(e) => {
                                        let last = *read_last.lock().expect("key store");
                                        let on = fresh.is_none_or(|f| {
                                            last.is_some_and(|l| l.begun.elapsed() <= f.max_age)
                                        });
                                        eprintln!(
                                            "keys: not read again ({e}); this process {}, and the \
                                             next refresh tries again",
                                            match on {
                                                true => "goes on with the keys it holds".into(),
                                                false => format!(
                                                    "still opens values and seals none, because \
                                                     the keys it holds are older than {} allows",
                                                    crate::settings::KEYS_MAX_AGE.name
                                                ),
                                            }
                                        );
                                    }
                                }
                            }
                            None => break,
                        }
                    }
                });
            })
            .map_err(|e| {
                KeyError::caused_by(FaultClass::Broken, format!("key store thread: {e}"), e)
            })?;

        let channel = match ready_rx.recv() {
            Ok(Ok(channel)) => channel,
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(KeyError::broken("key store thread died")),
        };

        let store = PgKeyStore {
            jobs: Some(jobs),
            stop: Some(stop),
            thread: Some(thread),
            cache,
            last,
            asked,
            max_age: fresh.map(|f| f.max_age),
            until: Mutex::new(None),
            channel,
        };
        store.refresh()?;
        Ok(store)
    }

    /// Re-read every wrapped key from Postgres. One query, a handful of rows
    /// per space. A store opened with a refresh interval does it by itself.
    pub fn refresh(&self) -> Result<(), KeyError> {
        let (last, begun) = (self.last.clone(), Moment::now());
        self.act(select_sql(None), move |rows, cache| {
            note_read(&last, take_all(&rows, cache)?, begun);
            Ok(())
        })
    }

    /// Does any wrapped value the cache holds equal `needle`, byte for byte?
    ///
    /// `plan-production-ops.md` R1b: `$keycustody` holds SMKs and DEKs
    /// **wrapped** under a key, never a key in the clear, and this is the
    /// check that finds the misconfiguration where one landed there anyway
    /// — the master key itself, or a value `derive_from_secret` produces
    /// from it, stored as if it were a wrapped row. It reads the cache
    /// [`PgKeyStore::open`] already loaded rather than issuing a query,
    /// because the boot assertion runs once, right after `open`, and a scan
    /// of what is already in hand needs no round trip.
    pub fn holds_bytes(&self, needle: &[u8]) -> bool {
        self.cache.read().expect("key store").values().any(|keys| {
            keys.smk
                .iter()
                .chain(keys.deks.values())
                .any(|w| w.as_slice() == needle)
        })
    }

    /// Run one statement on the store's own connection, change the cache by
    /// its answer, and wait for both.
    fn act<T: Send + 'static>(
        &self,
        sql: String,
        apply: impl FnOnce(Vec<TextRow>, &mut Cache) -> Result<T, KeyError> + Send + 'static,
    ) -> Result<T, KeyError> {
        let closed = || KeyError::broken("key store is closed");
        let (reply, rx) = std::sync::mpsc::sync_channel(1);
        let apply: Apply = Box::new(move |rows, cache| {
            let out = rows
                .map_err(store_error)
                .and_then(|rows| apply(rows, &mut cache.write().expect("key store")));
            let _ = reply.send(out);
        });
        self.jobs
            .as_ref()
            .ok_or_else(closed)?
            .send(Job::Sql { sql, apply })
            .map_err(|_| closed())?;
        crate::bridge::wait(&rx).map_err(|_| closed())?
    }

    /// The space's keys: from the cache when it holds any that nothing has
    /// marked stale and `enough` accepts, from the table otherwise.
    fn keys_of(
        &self,
        space: &SpaceId,
        enough: impl FnOnce(&SpaceKeys) -> bool,
    ) -> Result<SpaceKeys, KeyError> {
        if let Some(keys) = self.cache.read().expect("key store").get(space) {
            if !keys.stale && enough(keys) {
                return Ok(keys.clone());
            }
        }
        self.load(space)
    }

    /// Read one space's keys past the cache, and leave the cache holding
    /// them. The answer is what this read found.
    fn load(&self, space: &SpaceId) -> Result<SpaceKeys, KeyError> {
        let wanted = space.clone();
        self.act(select_sql(Some(space)), move |rows, cache| {
            let read = parse(&rows)?.remove(&wanted);
            let held = cache.remove(&wanted);
            let Some(keys) = read else {
                return Ok(SpaceKeys::default());
            };
            let keys = keys.replacing(&wanted, held.as_ref());
            cache.insert(wanted, keys.clone());
            Ok(keys)
        })
    }
}

/// The next tick, or never for a store with no refresh interval.
async fn ticked(tick: &mut Option<tokio::time::Interval>) {
    match tick {
        Some(tick) => {
            tick.tick().await;
        }
        None => std::future::pending().await,
    }
}

/// Every wrapped key, or one space's, each row with the database's clock as
/// the read began. What was committed before that instant is in the read. With
/// no key there is 1 row, of the time alone: a deployment that has no key yet
/// was read too, and may seal under the first one it makes.
fn select_sql(space: Option<&SpaceId>) -> String {
    let only = space
        .map(|s| format!(r#" AND "space" = {}"#, sql_lit(&s.0)))
        .unwrap_or_default();
    format!(
        r#"SELECT "space", "kind", "epoch", encode("wrapped", 'hex'),
             floor(extract(epoch from statement_timestamp()) * 1000)::bigint
           FROM (SELECT 1) AS "always" LEFT JOIN "$keycustody" ON true{only}"#
    )
}

fn parse(rows: &[TextRow]) -> Result<Cache, KeyError> {
    let mut out = Cache::new();
    for r in rows.iter().filter(|r| !matches!(r.first(), Some(None))) {
        let keys = out.entry(SpaceId(col(r, 0)?.to_string())).or_default();
        let epoch: u32 = col(r, 2)?
            .parse()
            .map_err(|_| KeyError::broken("$keycustody: epoch is not a number"))?;
        let wrapped = unhex(col(r, 3)?)?;
        match col(r, 1)? {
            "smk" => keys.smk = Some(wrapped),
            "dek" => {
                let epoch = Epoch::try_from(epoch).map_err(|_| {
                    KeyError::broken(format!("$keycustody: epoch {epoch} is out of range"))
                })?;
                keys.deks.insert(epoch, wrapped);
            }
            other => {
                return Err(KeyError::broken(format!(
                    "$keycustody: unknown key kind `{other}`"
                )))
            }
        }
    }
    Ok(out)
}

/// Take a read of the whole table, and answer the database's clock as it
/// began. A read that does not parse changes nothing.
fn take_all(rows: &[TextRow], cache: &mut Cache) -> Result<u64, KeyError> {
    let read = parse(rows)?;
    let no_time = || KeyError::broken("$keycustody: the read has no time");
    let at = col(rows.first().ok_or_else(no_time)?, 4)?
        .parse()
        .map_err(|_| no_time())?;
    let held = std::mem::take(cache);
    *cache = read
        .into_iter()
        .map(|(space, keys)| {
            let keys = keys.replacing(&space, held.get(&space));
            (space, keys)
        })
        .collect();
    Ok(at)
}

fn note_read(last: &Mutex<Option<LastRead>>, at_ms: u64, begun: Moment) {
    *last.lock().expect("key store") = Some(LastRead { at_ms, begun });
}

fn mark_stale(cache: &mut Cache, space: &SpaceId) {
    if let Some(keys) = cache.get_mut(space) {
        keys.stale = true;
    }
}

/// `$keycustody` missing is a different fact from "no custody for that
/// space", and an operator who conflates them looks for the wrong thing.
fn store_error(e: PoolError) -> KeyError {
    // The class is read once, from the pool's own type, and kept with the
    // cause: a full pool must never read as a missing or destroyed key.
    let class = e.class();
    // The only table this store reads is `$keycustody`, so a missing table
    // is that one, told by its SQLSTATE rather than its words.
    let reason = if e.is_missing_table() {
        "`$keycustody` does not exist — run `ordo keys init --space <space> --as <who>`".to_string()
    } else {
        e.to_string()
    };
    KeyError::caused_by(class, reason, e)
}

fn col(row: &TextRow, i: usize) -> Result<&str, KeyError> {
    row.get(i)
        .and_then(|c| c.as_deref())
        .ok_or_else(|| KeyError::broken("$keycustody: a NOT NULL column came back null"))
}

fn unhex(s: &str) -> Result<Vec<u8>, KeyError> {
    if !s.len().is_multiple_of(2) {
        return Err(KeyError::broken("$keycustody: malformed wrapped key"));
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&s[i..i + 2], 16)
                .map_err(|_| KeyError::broken("$keycustody: malformed wrapped key"))
        })
        .collect()
}

/// A `bytea` literal. `standard_conforming_strings` is pinned on in
/// [`PoolConfig::pg`], which is what makes `'\x…'` mean the hex format
/// rather than a backslash somebody has to escape.
fn bytea(b: &[u8]) -> String {
    format!("'\\x{}'::bytea", ordo_crypto::hex(b))
}

impl Drop for PgKeyStore {
    fn drop(&mut self) {
        // Dropping the sender ends the job loop, which ends `block_on`,
        // which ends the thread. Joining it here means a dropped store has
        // actually released its connection by the time the drop returns —
        // which is what a test that drops a store and immediately opens
        // another against the same database needs.
        self.jobs.take();
        self.stop.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl WrappedKeyStore for PgKeyStore {
    fn smk(&self, space: &SpaceId) -> Result<Option<Vec<u8>>, KeyError> {
        // A miss is either a space with no custody — the refusal path,
        // where one query costs nothing — or an `ordo keys init` that ran
        // in another process after this one started. Looking once turns
        // the second case into an answer instead of a restart.
        Ok(self.keys_of(space, |keys| keys.smk.is_some())?.smk)
    }

    fn mint(&self, space: &SpaceId, smk: &[u8], dek: &[u8]) -> Result<bool, KeyError> {
        // One statement, so the two rows arrive together or not at all. The
        // DEK is written only if this statement wrote the SMK. A second
        // caller waits on the first's SMK row (`ON CONFLICT`) and then
        // writes nothing.
        //
        // Postgres first, cache second. A failed write must never leave a
        // process believing it holds custody the database does not have —
        // it would seal under a key no restart can find.
        let sql = format!(
            r#"WITH "minted" AS (
                 INSERT INTO "$keycustody" ("space", "kind", "epoch", "wrapped")
                 SELECT {space}, 'smk', 0, {smk}
                 WHERE NOT EXISTS (SELECT 1 FROM "$keycustody" WHERE "space" = {space})
                 ON CONFLICT ("space", "kind", "epoch") DO NOTHING
                 RETURNING "space")
               INSERT INTO "$keycustody" ("space", "kind", "epoch", "wrapped")
               SELECT "space", 'dek', 1, {dek} FROM "minted"
               RETURNING "epoch""#,
            space = sql_lit(&space.0),
            smk = bytea(smk),
            dek = bytea(dek),
        );
        let minted = SpaceKeys {
            smk: Some(smk.to_vec()),
            deks: BTreeMap::from([(1, dek.to_vec())]),
            stale: false,
        };
        let space = space.clone();
        self.act(sql, move |rows, cache| {
            // Nothing written: the cache holds nothing of what this caller
            // drew. `smk` and `deks` look again, and find the keys that are
            // there.
            if rows.is_empty() {
                return Ok(false);
            }
            cache.insert(space, minted);
            Ok(true)
        })
    }

    fn deks(&self, space: &SpaceId) -> Result<Vec<(Epoch, Vec<u8>)>, KeyError> {
        // A miss is looked up, as `smk` looks one up. `current_epoch` is
        // the first question `Spaces::resolve` asks, and it reads only the
        // DEKs: answered from the cache alone, a tenant created on another
        // replica after this one booted had "no key custody" here until
        // something else happened to call `smk` for it. A replica that
        // serves no request for the tenant (only its routines) never did,
        // so every routine run it claimed failed.
        Ok(self.keys_of(space, |keys| !keys.deks.is_empty())?.deks())
    }

    fn reread_deks(&self, space: &SpaceId) -> Result<Vec<(Epoch, Vec<u8>)>, KeyError> {
        Ok(self.load(space)?.deks())
    }

    fn add_dek(&self, space: &SpaceId, epoch: Epoch, wrapped: &[u8]) -> Result<bool, KeyError> {
        // The lock on the SMK row makes this wait for an erasure under way,
        // and then find no row to hang a DEK on. The notice is part of the
        // statement, so it is sent when the epoch lands and only then.
        let sql = format!(
            r#"WITH "added" AS (
                 INSERT INTO "$keycustody" ("space", "kind", "epoch", "wrapped")
                 SELECT "space", 'dek', {epoch}, {} FROM "$keycustody"
                 WHERE "space" = {} AND "kind" = 'smk' FOR KEY SHARE
                 ON CONFLICT ("space", "kind", "epoch") DO NOTHING
                 RETURNING "space")
               SELECT pg_notify({}, "space") FROM "added""#,
            bytea(wrapped),
            sql_lit(&space.0),
            sql_lit(&self.channel),
        );
        let (to, wrapped) = (space.clone(), wrapped.to_vec());
        let added = self.act(sql, move |rows, cache| {
            // Only beside the space's other keys: an entry of this epoch
            // alone would hide the ones before it.
            if let (false, Some(keys)) = (rows.is_empty(), cache.get_mut(&to)) {
                keys.deks.insert(epoch, wrapped);
            }
            Ok(!rows.is_empty())
        })?;
        if !added {
            // The epoch is taken, by a rotation this cache has not seen, or
            // the space was erased elsewhere. Either way the cache is what
            // was wrong, so it is read again before the caller asks it.
            self.load(space)?;
        }
        Ok(added)
    }

    fn drop_dek(&self, space: &SpaceId, epoch: Epoch) -> Result<(), KeyError> {
        let sql = drop_dek_sql(space, epoch, &self.channel);
        let space = space.clone();
        self.act(sql, move |_, cache| {
            if let Some(keys) = cache.get_mut(&space) {
                keys.deks.remove(&epoch);
            }
            Ok(())
        })
    }

    fn drop_space(&self, space: &SpaceId) -> Result<(), KeyError> {
        // **One transaction**, which is the whole reason the trait made
        // this a method rather than "drop every DEK, then drop the SMK": a
        // store that fails halfway through that loop leaves a space whose
        // erasure is partial, and partial crypto-erasure is
        // indistinguishable from none for the field it did not reach. The
        // statements travel as one string, which Postgres runs as one
        // implicit transaction.
        //
        // The SMK row is locked first, in a statement of its own. A rotation
        // under way holds that row (`add_dek`), and a lone `DELETE` that
        // waited for it would still delete by what it saw before the wait:
        // the new DEK would outlive its SMK. At READ COMMITTED the `DELETE`
        // looks again after the lock is granted.
        //
        // The notice goes with the commit: every other replica then drops the
        // keys it holds of the space, whether or not anything uses them again.
        let sql = format!(
            r#"SET TRANSACTION ISOLATION LEVEL READ COMMITTED;
               SELECT 1 FROM "$keycustody"
               WHERE "space" = {0} AND "kind" = 'smk' FOR UPDATE;
               DELETE FROM "$keycustody" WHERE "space" = {0};
               SELECT pg_notify({1}, {0})"#,
            sql_lit(&space.0),
            sql_lit(&self.channel),
        );
        // Database first here too, and for the sharper version of the same
        // reason: a cache cleared before a failed delete would report a
        // space erased that a restart brings back.
        let space = space.clone();
        self.act(sql, move |_, cache| {
            cache.remove(&space);
            Ok(())
        })
    }

    fn forget(&self, space: &SpaceId) {
        // Cache only. The next `smk` or `deks` reads `$keycustody`, which
        // answers none for a space another replica erased, and the keys as
        // they are now for one that still has custody. The entry stays until
        // then because that read needs it (`SpaceKeys::replacing`).
        //
        // Marked now for the next use, and again behind the reads under way:
        // one that began before the change would clear the mark.
        mark_stale(&mut self.cache.write().expect("key store"), space);
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send(Job::Forget(space.clone()));
        }
    }

    fn read_now(&self) -> Result<(), KeyError> {
        self.refresh()
    }

    fn read_again(&self) {
        // One queued read answers everyone who asked before it began.
        if !self.asked.swap(true, Ordering::SeqCst) {
            if let Some(jobs) = &self.jobs {
                let _ = jobs.send(Job::Refresh);
            }
        }
    }

    fn last_read(&self) -> Option<KeysRead> {
        let last = (*self.last.lock().expect("key store"))?;
        Some(KeysRead {
            at_ms: last.at_ms,
            max_age_secs: self.max_age?.as_secs(),
        })
    }

    fn seal_until(&self, until: Option<Moment>) {
        *self.until.lock().expect("key store") = Some(until);
    }

    fn sealing(&self) -> Result<(), KeyError> {
        let until = *self.until.lock().expect("key store");
        if until.is_some_and(|until| until.is_none_or(|t| t.has_passed())) {
            return Err(KeyError::of_class(
                FaultClass::Busy,
                "nothing was written, and the same request can be sent again. This server seals \
                 no value until it writes its row in the control database's `$nodes` again: `ordo \
                 keys destroy` waits only for the servers it finds there, so a key this one seals \
                 under may be destroyed. The deployment owner finds in this server's log why the \
                 row is not written: a right on that table that the database role lost, a full \
                 disk, or a database that is not reached. Values are still read",
            ));
        }
        let Some(most) = self.max_age else {
            return Ok(());
        };
        let last = *self.last.lock().expect("key store");
        match last.map(|l| l.begun.elapsed()) {
            Some(age) if age <= most => Ok(()),
            age => Err(KeyError::of_class(
                FaultClass::Busy,
                format!(
                    "nothing is sealed until the keys are read again: the last read that worked \
                     was {}, and {} allows {} s. A key replaced since then may be destroyed, and \
                     what is sealed under it could never be opened. The same request can be \
                     sent again. The deployment owner finds in this server's log why the keys \
                     are not read. Values are still read",
                    age.map_or("never".into(), |a| format!("{} s ago", a.as_secs())),
                    crate::settings::KEYS_MAX_AGE.name,
                    most.as_secs()
                ),
            )),
        }
    }
}

/// Delete one epoch's key and say so, as one statement.
fn drop_dek_sql(space: &SpaceId, epoch: Epoch, channel: &str) -> String {
    format!(
        r#"WITH "gone" AS (
             DELETE FROM "$keycustody"
             WHERE "space" = {} AND "kind" = 'dek' AND "epoch" = {epoch}
             RETURNING "space")
           SELECT pg_notify({}, "space") FROM "gone""#,
        sql_lit(&space.0),
        sql_lit(channel),
    )
}

/// **Destroy an epoch's key if nothing is under it, with no write between the
/// question and the answer.** `ask` counts, and `clear` reads its answer. The
/// key's row is locked before `ask` begins, and a write that attaches what it
/// sealed earlier holds that row until it commits ([`key_stands`]): it is
/// either counted, or finds the key gone and refuses.
pub async fn destroy_epoch_when<T, E: From<KeyError>>(
    pool: &Pool,
    space: &SpaceId,
    epoch: Epoch,
    ask: impl std::future::Future<Output = Result<T, E>>,
    clear: impl FnOnce(&T) -> bool,
) -> Result<T, E> {
    let failed = |e: PoolError| E::from(store_error(e));
    let tx: TxConn = pool.begin().await.map_err(failed)?;
    tx.rows(&format!(
        r#"SELECT 1 FROM "$keycustody"
           WHERE "space" = {} AND "kind" = 'dek' AND "epoch" = {epoch} FOR UPDATE"#,
        sql_lit(&space.0)
    ))
    .await
    .map_err(failed)?;
    let answer = ask.await?;
    if !clear(&answer) {
        tx.rollback().await.map_err(failed)?;
        return Ok(answer);
    }
    let channel = pool.channel(crate::jobs::KEYS_CHANNEL);
    tx.rows(&drop_dek_sql(space, epoch, &channel))
        .await
        .map_err(failed)?;
    tx.commit().await.map_err(failed)?;
    Ok(answer)
}

/// The space's master key and `epoch`'s data key, those that are there, held
/// until the transaction ends. For a write that attaches what was sealed
/// before it began. A master key with no data key beside it is an epoch that
/// was destroyed.
pub fn stands_sql(space: &SpaceId, epoch: Epoch) -> String {
    format!(
        r#"SELECT "kind" FROM "$keycustody" WHERE "space" = {}
           AND ("kind" = 'smk' OR ("kind" = 'dek' AND "epoch" = {epoch}))
           FOR KEY SHARE"#,
        sql_lit(&space.0)
    )
}

/// **The fence in a database that holds a tenant's rows and no keys**: the
/// lowest epoch a value may still be stored under there. The keys are in the
/// control database, so a write here cannot hold one. Beside an epoch's
/// destruction the fence is raised first ([`raise_fence`]).
///
/// Its column is `$space`, so an erasure takes the row with the tenant's: a
/// space made again under the same name begins at epoch 1. `cleared` counts how
/// often the fence was lowered ([`Fence::cleared`]), and `held` the destructions
/// that raised it and have not let go of it ([`release_fence`]).
pub const FENCE_DDL: &str = r#"CREATE TABLE IF NOT EXISTS "$keyfence" (
  "$space"  text   NOT NULL,
  "lowest"  int    NOT NULL,
  "cleared" bigint NOT NULL DEFAULT 0,
  "held"    int    NOT NULL DEFAULT 0,
  PRIMARY KEY ("$space")
)"#;

/// What [`FENCE_DDL`] says of one space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fence {
    /// Every epoch below it is refused.
    pub lowest: u16,
    /// How often it was lowered. A destruction goes on only while this is what
    /// it was when it raised the fence: with a clearing between, a write may
    /// have begun that nothing waited for, and a fence raised again since would
    /// not show it.
    pub cleared: i64,
}

impl Fence {
    pub fn refuses(&self, epoch: Epoch) -> bool {
        u16::from(epoch) < self.lowest
    }

    fn of(rows: &[TextRow]) -> Result<Option<Fence>, PoolError> {
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let cell = |i: usize| row.get(i).and_then(|c| c.as_deref());
        let lowest = cell(0).and_then(|n| n.parse().ok());
        let cleared = cell(1).and_then(|n| n.parse().ok());
        match (lowest, cleared) {
            (Some(lowest), Some(cleared)) => Ok(Some(Fence { lowest, cleared })),
            _ => Err(PoolError::db("$keyfence: a row that does not read")),
        }
    }
}

/// Refuse every epoch up to `epoch` of `space` in `rows`, the tenant's own
/// database. Never lowers it. Each call is one destruction that needs the fence
/// until it calls [`release_fence`].
///
/// A transaction that was open when this commits may have asked before it. The
/// caller waits for those to end and counts after, so what one of them stored
/// is in the count. The writers therefore take no lock on the row, and this
/// waits for none of them.
pub async fn raise_fence(rows: &Pool, space: &SpaceId, epoch: Epoch) -> Result<Fence, PoolError> {
    rows.ensure_ddl(FENCE_DDL).await?;
    let sql = format!(
        r#"INSERT INTO "$keyfence" ("$space", "lowest", "held") VALUES ({}, {}, 1)
           ON CONFLICT ("$space") DO UPDATE
           SET "lowest" = greatest("$keyfence"."lowest", EXCLUDED."lowest"),
               "held" = "$keyfence"."held" + 1
           RETURNING "lowest", "cleared""#,
        sql_lit(&space.0),
        u16::from(epoch) + 1
    );
    let raised = Fence::of(&rows.rows(&sql).await?)?;
    raised.ok_or_else(|| PoolError::db("$keyfence: the row that was written did not come back"))
}

/// The fence of `space` in `rows`, or `None` when none was ever raised there.
pub async fn fence_of(rows: &Pool, space: &SpaceId) -> Result<Option<Fence>, PoolError> {
    if !rows.table_exists("$keyfence").await? {
        return Ok(None);
    }
    let sql = format!(
        r#"SELECT "lowest", "cleared" FROM "$keyfence" WHERE "$space" = {}"#,
        sql_lit(&space.0)
    );
    Fence::of(&rows.rows(&sql).await?)
}

/// How many destructions hold the fence of `space` in `rows`: they raised it and
/// did not let go of it ([`release_fence`]). One that was killed never does, so
/// its hold stays until [`clear_fence`].
pub async fn holds_on_fence(rows: &Pool, space: &SpaceId) -> Result<u32, PoolError> {
    if !rows.table_exists("$keyfence").await? {
        return Ok(0);
    }
    let sql = format!(
        r#"SELECT "held" FROM "$keyfence" WHERE "$space" = {}"#,
        sql_lit(&space.0)
    );
    let held = rows.rows(&sql).await?;
    let held = held
        .first()
        .and_then(|r| r.first()?.as_deref()?.parse().ok());
    Ok(held.unwrap_or(0))
}

/// The lowest epoch that a fence may let through: from it up to the current
/// one, every key is there. Below it one was destroyed, and a write that was
/// sealed under that one may still come. `None`: the space has no key.
pub fn lowest_whole(epochs: &[Epoch]) -> Option<Epoch> {
    let mut lowest = *epochs.iter().max()?;
    while lowest > 1 && epochs.contains(&(lowest - 1)) {
        lowest -= 1;
    }
    Some(lowest)
}

/// Let go of the fence that [`raise_fence`] answered `raised` for. The last
/// destruction that holds it lowers it, as [`clear_fence`] does. So one that is
/// refused does not lower it under another that still waits. `Ok(false)`:
/// another holds it, or it was cleared since, and nothing was lowered.
pub async fn release_fence(
    control: &Pool,
    rows: &Pool,
    space: &SpaceId,
    raised: Fence,
) -> Result<bool, PoolError> {
    Ok(lower_fence(control, rows, space, Some(raised))
        .await?
        .is_some())
}

/// Lower the fence of `space` in `rows` to where the keys in `control` let it
/// be ([`lowest_whole`]), whoever holds it: after a destruction that was killed,
/// or a control database restored to before one that did happen. The fence
/// before and after, or `None` when it was not above that and nobody held it.
///
/// A hold is let go of too. One left by a destruction that was killed would keep
/// the fence of a later one up, after that one is refused.
///
/// The keys' rows are locked until the fence is lowered. A destruction locks
/// the row of its epoch and then asks for the fence it raised
/// ([`Fence::cleared`]), so it comes first and its key counts as gone here, or
/// comes after and finds its fence cleared.
pub async fn clear_fence(
    control: &Pool,
    rows: &Pool,
    space: &SpaceId,
) -> Result<Option<(Fence, Fence)>, PoolError> {
    lower_fence(control, rows, space, None).await
}

async fn lower_fence(
    control: &Pool,
    rows: &Pool,
    space: &SpaceId,
    raised: Option<Fence>,
) -> Result<Option<(Fence, Fence)>, PoolError> {
    let Some(before) = fence_of(rows, space).await? else {
        return Ok(None);
    };
    let keys = control.begin().await?;
    let held = keys
        .rows(&format!(
            r#"SELECT "epoch" FROM "$keycustody" WHERE "space" = {} AND "kind" = 'dek'
               ORDER BY "epoch" FOR NO KEY UPDATE"#,
            sql_lit(&space.0)
        ))
        .await?;
    let epochs: Vec<Epoch> = held
        .iter()
        .filter_map(|r| r.first()?.as_deref()?.parse().ok())
        .collect();
    let Some(lowest) = lowest_whole(&epochs) else {
        keys.rollback().await?;
        return Ok(None);
    };
    let tx = rows.begin().await?;
    let of = sql_lit(&space.0);
    let still_held = match raised {
        Some(raised) => {
            let sql = format!(
                r#"UPDATE "$keyfence" SET "held" = greatest("held" - 1, 0)
                   WHERE "$space" = {of} AND "cleared" = {} RETURNING "held""#,
                raised.cleared
            );
            let held = tx.rows(&sql).await?;
            // No row: it was cleared, and whoever holds it now raised it since.
            held.first().and_then(|r| r.first()?.as_deref()) != Some("0")
        }
        None => false,
    };
    if still_held {
        tx.commit().await?;
        keys.rollback().await?;
        return Ok(None);
    }
    let sql = format!(
        r#"UPDATE "$keyfence"
           SET "lowest" = least("lowest", {lowest}), "cleared" = "cleared" + 1, "held" = 0
           WHERE "$space" = {of} AND ("lowest" > {lowest} OR "held" > 0)
           RETURNING "lowest", "cleared""#
    );
    let after = Fence::of(&tx.rows(&sql).await?)?;
    // The locks went if this connection did.
    keys.rows("SELECT 1").await?;
    tx.commit().await?;
    keys.rollback().await?;
    Ok(after.map(|after| (before, after)))
}

fn fenced_sql(space: &SpaceId, epoch: Epoch) -> String {
    format!(
        r#"SELECT 'fenced' FROM "$keyfence" WHERE "$space" = {} AND "lowest" > {epoch}"#,
        sql_lit(&space.0)
    )
}

/// Which of the 2 this database has, a row for each: the keys, and a tenant's
/// fence. Neither: no epoch was ever destroyed over what is in it.
pub const STANDING_SQL: &str = r#"SELECT 'keys' WHERE to_regclass('"$keycustody"') IS NOT NULL
  UNION ALL SELECT 'fence' WHERE to_regclass('"$keyfence"') IS NOT NULL"#;

/// What to ask next, from the answer to [`STANDING_SQL`]. [`stands`] reads the
/// rows of all of them.
pub fn standing_questions(here: &[TextRow], space: &SpaceId, epoch: Epoch) -> Vec<String> {
    here.iter()
        .filter_map(|row| match row.first()?.as_deref()? {
            "keys" => Some(stands_sql(space, epoch)),
            _ => Some(fenced_sql(space, epoch)),
        })
        .collect()
}

/// What the answers to [`standing_questions`] say: `Ok` while the key stands.
/// The refusal is a lost race, so the same request can be made again.
pub fn stands(held: &[TextRow]) -> Result<(), PoolError> {
    let has = |kind: &str| {
        held.iter()
            .any(|r| matches!(r.first(), Some(Some(k)) if k == kind))
    };
    if has("fenced") {
        return Err(PoolError::Serialization(
            "the key this was sealed under is being destroyed, or was, before it was stored. \
             Nothing was written, and the same request can be made again. If it is refused each \
             time, a destruction left its fence behind: `ordo keys status` with the space shows \
             it, and `ordo keys clear-fence` clears it"
                .to_string()
                .into(),
        ));
    }
    if has("smk") && !has("dek") {
        return Err(PoolError::Serialization(
            "the key this was sealed under was replaced and destroyed before it was stored. \
             Nothing was written, and the same request can be made again"
                .to_string()
                .into(),
        ));
    }
    Ok(())
}

/// Hold the key of `epoch` until `tx` ends, or refuse if it was destroyed.
/// **Every write of a value that was sealed outside its transaction asks this
/// inside it**: `ordo keys destroy` then counts the value, or the write finds
/// the key gone. Without it a write that stalled lands after the count, and
/// nothing opens it again. In a tenant's own database the fence answers.
///
/// **The fence is read without a lock, and that is enough.** A transaction has
/// its virtual id from `BEGIN`, before it has read or written anything. So one
/// that reads the fence as it was before it was raised had begun before that
/// committed, and is in `ordo_exec::reseal::open_transactions`, which the
/// destruction asks for after the commit and waits for before it counts. One
/// that begins later reads the fence as raised. There is no third case.
pub async fn key_stands(tx: &TxConn, space: &SpaceId, epoch: Epoch) -> Result<(), PoolError> {
    let mut held = Vec::new();
    for ask in standing_questions(&tx.rows(STANDING_SQL).await?, space, epoch) {
        held.extend(tx.rows(&ask).await.map_err(unread)?);
    }
    stands(&held)
}

/// SQLSTATE 42501 `insufficient_privilege`.
const NO_PRIVILEGE: &str = "42501";

/// A question of [`standing_questions`] that failed. With no answer nothing is
/// stored, and a role that may not ask is told so: the table was made by
/// whoever ran `ordo keys destroy` first.
pub fn unread(e: PoolError) -> PoolError {
    if e.sqlstate() != Some(NO_PRIVILEGE) {
        return e;
    }
    PoolError::Db(DbDetail::caused_by(
        "nothing sealed is stored here, because this server's database role may not read whether \
         the key still stands. The table `$keyfence` was made by `ordo keys destroy` under \
         another role. Grant this server's role SELECT on it, or run `ordo keys` with the role \
         the server uses",
        e,
    ))
}

/// Run `sql`, the one statement that stores `sealed`, while its key is held
/// ([`key_stands`]). For the values Ordo keeps for itself.
pub async fn write_sealed(
    pool: &Pool,
    space: &SpaceId,
    sealed: &[u8],
    sql: &str,
) -> Result<Vec<TextRow>, PoolError> {
    let tx = pool.begin().await?;
    let rows = write_sealed_in(&tx, space, sealed, sql).await?;
    tx.commit().await?;
    Ok(rows)
}

/// [`write_sealed`] in a transaction of the caller's, for one that stores
/// more with it.
pub async fn write_sealed_in(
    tx: &TxConn,
    space: &SpaceId,
    sealed: &[u8],
    sql: &str,
) -> Result<Vec<TextRow>, PoolError> {
    if let Some(epoch) = ordo_crypto::envelope_epoch(sealed) {
        key_stands(tx, space, epoch).await?;
    }
    tx.rows(sql).await
}

/// Ask every server to read the keys of `space` again, and answer the time to
/// wait for: the database's clock, in milliseconds. A server whose last read
/// began at or after it ([`KeysRead::at_ms`]) holds every change committed
/// before this call.
pub async fn ask_to_read_again(pool: &Pool, space: &SpaceId) -> Result<u64, KeyError> {
    let rows = pool
        .rows(&format!(
            "SELECT ceil(extract(epoch from clock_timestamp()) * 1000)::bigint, \
             pg_notify({}, {})",
            sql_lit(&pool.channel(crate::jobs::KEYS_CHANNEL)),
            sql_lit(&space.0)
        ))
        .await
        .map_err(store_error)?;
    let row = rows
        .first()
        .ok_or_else(|| KeyError::broken("the database gave no time"))?;
    col(row, 0)?
        .parse()
        .map_err(|_| KeyError::broken("the database gave no time"))
}

/// Whether `$keycustody` holds any wrapped space key at all.
///
/// Every boot mints the system space's SMK, and `ordo keys init` mints a
/// tenant's, so a row here means a deployment has already run and holds
/// data under some master. The boot reads it to tell a running deployment
/// from a new one (owner ruling 2026-11-02). It stops at the first row.
pub async fn holds_custody(pool: &Pool) -> Result<bool, KeyError> {
    let rows = pool
        .rows(r#"SELECT 1 FROM "$keycustody" WHERE "kind" = 'smk' LIMIT 1"#)
        .await
        .map_err(store_error)?;
    Ok(!rows.is_empty())
}

/// The epochs a space holds a wrapped DEK for, ascending.
///
/// Read from the table rather than through the provider, because the
/// provider deliberately exposes operations and never its key list, and
/// `ordo keys status` needs the list without a key.
pub async fn epochs(pool: &Pool, space: &SpaceId) -> Result<Vec<Epoch>, KeyError> {
    let rows = pool
        .rows(&format!(
            r#"SELECT "epoch" FROM "$keycustody" WHERE "space" = {} AND "kind" = 'dek' ORDER BY "epoch""#,
            sql_lit(&space.0)
        ))
        .await
        .map_err(store_error)?;
    rows.iter()
        .map(|r| {
            col(r, 0)?
                .parse::<u8>()
                .map_err(|_| KeyError::broken("$keycustody: epoch is not an epoch"))
        })
        .collect()
}

/// Re-wrap every space's SMK from one deployment master key to another, in
/// **one transaction**.
///
/// **This is not SMK rotation and the two must not be confused.** A re-wrap
/// moves the *wrapping* of each space's SMK: one row per space, and no
/// envelope and no blind index moves, because the SMK itself is unchanged
/// and BIKs are SMK-derived. An SMK rotation moves every blind-index key
/// and is a full re-index of every `sealed indexed` column. The two differ
/// by orders of magnitude in cost and this command is the cheap one.
///
/// DEK rows are **not** touched: a DEK is wrapped under its space's SMK,
/// not under the master, so a master re-wrap cannot reach it and does not
/// need to. That is the layering doing its job — and it is why the loop
/// below reads only `kind = 'smk'`.
///
/// One transaction because a store that failed halfway would leave some
/// spaces openable by the old master and some by the new, with nothing
/// recording which — a deployment that can open neither set completely.
/// `dry_run` does every unwrap and re-wrap and rolls back, so an operator
/// can find out that the old passphrase is wrong before anything moves.
///
/// Returns the spaces it moved, in order.
pub async fn rewrap_master(
    pool: &Pool,
    old: &[u8; 32],
    new: &[u8; 32],
    dry_run: bool,
) -> Result<Vec<String>, KeyError> {
    let tx = pool.begin().await.map_err(store_error)?;
    let rows = tx
        .rows(
            r#"SELECT "space", encode("wrapped", 'hex') FROM "$keycustody"
               WHERE "kind" = 'smk' ORDER BY "space""#,
        )
        .await
        .map_err(store_error)?;

    let mut moved = Vec::new();
    for r in &rows {
        let space = SpaceId(col(r, 0)?.to_string());
        let wrapped = unhex(col(r, 1)?)?;
        // Unwrap under the old master with the space's own AAD, then
        // re-wrap under the new one with the same AAD. Any failure is
        // `Seal` and is indistinct — a wrong `--from` passphrase and a
        // corrupted row are the same answer, deliberately.
        let plain = ordo_crypto::open_with(old, "smk", &space.0, &wrapped)?;
        if plain.len() != 32 {
            return Err(KeyError::Seal);
        }
        let mut smk = [0u8; 32];
        smk.copy_from_slice(&plain);
        let rewrapped = ordo_crypto::seal_with(new, 0, "smk", &space.0, &smk);
        tx.rows(&format!(
            r#"UPDATE "$keycustody" SET "wrapped" = {} WHERE "space" = {} AND "kind" = 'smk'"#,
            bytea(&rewrapped),
            sql_lit(&space.0)
        ))
        .await
        .map_err(store_error)?;
        moved.push(space.0);
    }

    if dry_run {
        tx.rollback().await.map_err(store_error)?;
    } else {
        tx.commit().await.map_err(store_error)?;
    }
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_pool_is_a_busy_key_store_never_a_plain_failure() {
        let busy = store_error(PoolError::Saturated);
        assert!(busy.is_busy() && busy.is_store_fault(), "{busy:?}");
        let broken = store_error(PoolError::Db("connection reset".into()));
        assert!(!broken.is_busy() && broken.is_store_fault(), "{broken:?}");
    }
}
