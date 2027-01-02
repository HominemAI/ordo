//! F5's first real piece: the connection pool and the transaction seam.
//!
//! `tokio-postgres` deliberately ships no pool, so this one is explicit
//! rather than automanaged, and every sizing decision is written down:
//!
//! - **Fixed size, chosen once** ([`PoolConfig::size`], default
//!   `min(available_parallelism, 8)`, floor 2). A Postgres backend is a
//!   process; more connections than cores buys queueing inside the server
//!   instead of in front of it, where we can see it. The pool IS the
//!   platform's DB-side concurrency bound — the API layer above inherits
//!   it naturally, because a request cannot execute without a checkout.
//! - **Bounded acquire** ([`PoolConfig::acquire_timeout`], default 2s):
//!   waiters queue FIFO on a semaphore and time out into a typed error.
//!   Backpressure surfaces as a fast failure the door can convert to a
//!   retryable response — never an unbounded internal queue.
//! - **Connections on demand** ([`PoolLimits::idle_timeout`], default 30s):
//!   [`Pool::connect`] dials one connection, so a misconfigured database
//!   fails at boot, and the rest dial when a checkout finds none idle. A
//!   connection nobody has used for the idle period is closed, so a pool
//!   that is not being used holds nothing. `size` is the ceiling, never a
//!   minimum. This is what lets a deployment with a database per tenant
//!   hold connections in proportion to the tenants in use, not the tenants
//!   it has.
//! - **Health at checkout**: a connection found closed is replaced then,
//!   transparently; the async socket driver for each connection runs on
//!   its own spawned task (tokio's runtime threads are the pool's threads
//!   — no extra thread pool exists to tune).
//! - **Transactions own their connection**: [`Pool::begin`] checks one
//!   out for the duration. Committing returns it; **dropping an
//!   uncommitted [`TxConn`] discards the connection entirely**, which
//!   aborts the transaction server-side — the one rollback path that
//!   cannot be forgotten, misordered, or half-run. The pool re-dials on a
//!   later checkout.
//!
//! Everything speaks the **simple (text) protocol**: the compiler binds
//! literals, plans carry no free parameters, and text rows decode by the
//! plan's declared output types — the same discipline the psql harness
//! proved, now over a real driver.

pub mod bridge;
pub mod clock;
pub mod dburl;
pub mod dial_gate;
pub mod fleet;
pub mod holders;
pub mod incident;
pub mod jobs;
pub mod keystore;
pub mod lease;
pub mod metrics;
pub mod nfc;
pub mod nodes;
mod password;
pub mod platform_ddl;
mod pool_error;
mod replay;
pub mod settings;
pub mod shape;
pub mod stored_key;
pub mod sync_pg;
pub mod tls;
pub mod usage;

pub use password::Password;
pub use pool_error::{
    invalid_input_text, Cause, DbDetail, FaultClass, PoolError, SATURATED_MESSAGE,
};

pub use replay::{LeaseState, REPLAY_DDL};

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tokio_postgres::{Client, SimpleQueryMessage};

/// One row of a text-protocol result: column values in output order,
/// `None` for SQL NULL.
pub type TextRow = Vec<Option<String>>;

#[derive(Clone)]
pub struct PoolConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub db: String,
    /// The password, when the server asks for one.
    ///
    /// **`tokio-postgres` reads no environment at all** — there is no
    /// `env::var` anywhere in its `Config` — so `PGPASSWORD` reaches
    /// `psql`-shaped clients and reaches this pool never. Until this field
    /// existed, any Postgres that asked for a password was a Postgres this
    /// platform could not dial, and it did not show locally because the
    /// conformance cluster runs on a Unix socket with `trust`.
    ///
    /// `None` is legitimate — peer auth, a socket, an IAM sidecar — so it
    /// cannot be a refusal. See `ORDO_PG_PASSWORD` in
    /// `ordo_host::runtime` for the posture and for why a connect failure
    /// that names authentication prints the variable's name.
    ///
    /// One kept in a file is read again when the server refuses it, so a
    /// rotated password needs no restart ([`Password`]).
    pub password: Option<Password>,
    /// The DB-side concurrency bound. See the module doc for why this is
    /// a deliberate number and not "as many as ask".
    pub size: usize,
    /// How long a checkout may queue before failing typed.
    pub acquire_timeout: Duration,
    /// The Postgres schema the deployment's tables live in
    /// ([`SCHEMA_ENV`], [`DEFAULT_SCHEMA`] when unset).
    ///
    /// **The one place the schema is decided.** Every connection the pool
    /// dials carries it as its `search_path` (unless it is `public`, which
    /// dials exactly as before the setting existed), so unqualified SQL
    /// reaches the deployment's own tables and nothing else. A reader of the
    /// catalog asks [`Pool::schema`]; no call site reads the setting.
    /// Checked by [`check_schema_name`] when the pool opens.
    pub schema: String,
    /// What these connections say about TLS for themselves. The default says
    /// nothing, and takes the deployment's ([`tls::SSLMODE_ENV`]).
    pub tls: tls::PgTls,
}

/// The schema a deployment's tables live in when the deployment owner names
/// none. Every deployment made before the setting existed is here.
pub const DEFAULT_SCHEMA: &str = "public";

/// The deployment setting that names the schema (owner ruling 2026-11-16,
/// `example-apps-notes-v2-plus-note_viewer` ask 1): two deployments can
/// share one database under two schemas.
pub const SCHEMA_ENV: &str = "ORDO_PG_SCHEMA";

/// The longest schema name accepted. The export shadow is named
/// `ordo_shadow_export_of_<schema>` ([`shape::export_shadow_for`]) and
/// Postgres truncates a name past 63 bytes, so a longer schema could share a
/// shadow with another.
pub const SCHEMA_MAX_LEN: usize = 41;

/// [`SCHEMA_ENV`] as this process was given it, [`DEFAULT_SCHEMA`] when
/// unset or blank. The one reader of the variable; it does not check the
/// name, which [`check_schema_name`] does where a refusal can be answered.
pub fn schema_from_env() -> String {
    schema_setting(SCHEMA_ENV).unwrap_or_else(|| DEFAULT_SCHEMA.to_string())
}

/// A setting that names a Postgres schema, as this process was given it:
/// trimmed, and `None` when unset or blank. The one reader of every schema
/// setting: the deployment's own ([`SCHEMA_ENV`]) and each peer's
/// ([`peer::schema_env`]). A later kind of schema setting reads here too.
pub fn schema_setting(var: &str) -> Option<String> {
    match std::env::var(var) {
        Ok(v) if !v.trim().is_empty() => Some(v.trim().to_string()),
        _ => None,
    }
}

/// Whether `name` may name a deployment's schema, and when not, a refusal
/// that names the setting and what to set instead.
///
/// The alphabet is [`valid_database_name`]'s: lowercase letters, digits and
/// underscores, starting with a letter or an underscore. Narrow because the
/// name is interpolated into DDL and into the connection's options, and a
/// narrow alphabet is what makes quoting it trivially safe. Refused besides:
/// names Postgres keeps (`pg_*`, `information_schema`) and names Ordo keeps
/// for its shadow schemas (`ordo_shadow*`).
pub fn check_schema_name(name: &str) -> Result<(), String> {
    check_schema_setting(
        SCHEMA_ENV,
        name,
        &format!(
            "Set {SCHEMA_ENV} to another name, such as `notes`, or unset it to use \
             `{DEFAULT_SCHEMA}`."
        ),
    )
}

/// [`check_schema_name`] for any schema setting: `var` is the setting the
/// refusal names, and `fix` the sentence that says what to set.
pub fn check_schema_setting(var: &str, name: &str, fix: &str) -> Result<(), String> {
    if name.len() > SCHEMA_MAX_LEN {
        return Err(format!(
            "{var} is `{name}`, which is {} bytes; a schema name is at most \
             {SCHEMA_MAX_LEN}, so Ordo's shadow of it fits Postgres' 63. {fix}",
            name.len()
        ));
    }
    if name.is_empty() || !valid_database_name(name) {
        return Err(format!(
            "{var} is `{name}`; a schema name is lowercase letters, digits and \
             underscores, starting with a letter or an underscore. {fix}"
        ));
    }
    if name.starts_with("pg_") || name == "information_schema" {
        return Err(format!(
            "{var} is `{name}`, a name Postgres keeps for itself. {fix}"
        ));
    }
    if name.starts_with(shape::SHADOW) {
        return Err(format!(
            "{var} is `{name}`; names starting `{}` are Ordo's shadow schemas, \
             which it drops and rebuilds. {fix}",
            shape::SHADOW
        ));
    }
    Ok(())
}

impl std::fmt::Debug for PoolConfig {
    /// Written out rather than derived so the password cannot reach a log
    /// line, a panic message or an error that formats its config.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("db", &self.db)
            .field("password", &self.password)
            .field("size", &self.size)
            .field("acquire_timeout", &self.acquire_timeout)
            .field("schema", &self.schema)
            .field("tls", &self.tls)
            .finish()
    }
}

impl PoolConfig {
    /// Environment-driven config, same variables as the conformance
    /// harness (`ORDO_PG_HOST`/`PORT`/`USER`/`DB`).
    pub fn from_env() -> PoolConfig {
        let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
        PoolConfig {
            host: env("ORDO_PG_HOST", "/tmp/ordo-pg"),
            port: settings::PORT.checked_given().map_or(55432, |p| p as u16),
            user: env("ORDO_PG_USER", "ordo"),
            db: env("ORDO_PG_DB", "ordo_conformance"),
            // `ORDO_PG_PASSWORD_FILE` or `ORDO_PG_PASSWORD`. The file is
            // the form an orchestrator's secret store mounts and the form
            // the image docs recommend: an environment variable is
            // readable from `/proc/<pid>/environ` and printed by every
            // `docker inspect`. Read through `ordo_env::secret`, the one reader of a secret
            // setting. A server refuses an unreadable file or both forms
            // at boot (`ordo_host::runtime`); here either reads as none.
            password: ordo_env::secret("ORDO_PG_PASSWORD")
                .ok()
                .flatten()
                .map(|p| {
                    Password::from_setting(
                        "ORDO_PG_PASSWORD",
                        &p,
                        ordo_env::secret_again("ORDO_PG_PASSWORD"),
                    )
                }),
            // `ORDO_PG_POOL_SIZE` when it is set, and `min(cores, 8)`
            // otherwise.
            //
            // **It was not read here until 2026-09-25**, which made this
            // function's name a half-truth: it read six environment
            // variables and computed the seventh. `ordo_host::runtime`
            // read the variable separately (`parsed("ORDO_PG_POOL_SIZE",
            // PoolConfig::from_env().size)`), so a deployment honoured it
            // and every other caller silently did not — which is why a
            // test suite setting it on a spawned server saw its pools
            // shrink while suites building pools directly kept dialling
            // eight apiece.
            //
            size: settings::POOL_SIZE.checked_given().map_or_else(
                || {
                    std::thread::available_parallelism()
                        .map(|n| n.get())
                        .unwrap_or(4)
                        .clamp(2, 8)
                },
                |n| n as usize,
            ),
            acquire_timeout: Duration::from_secs(2),
            schema: schema_from_env(),
            tls: tls::PgTls::default(),
        }
    }

    /// The options of a connection the pool does not own, for
    /// [`PoolConfig::open`]: [`crate::jobs::listen`]'s LISTEN socket, and the
    /// supervisor's leadership lock. Both hold **session** state, and a
    /// session-scoped thing on a pooled connection is a leak:
    /// `TxConn::commit` returns its client to the idle list the moment a
    /// query finishes. No password is in them: `open` adds it.
    fn pg(&self) -> tokio_postgres::Config {
        self.pg_bounded(None)
    }

    /// [`PoolConfig::pg`] with a `statement_timeout` pinned in the session
    /// options (20a).
    ///
    /// In the options rather than in a `SET` at checkout for two reasons:
    /// a connection carries it from the moment it is dialled, including the
    /// re-dial that replaces a dead one mid-request, and it costs no round
    /// trip on a path whose whole job is to be cheap. It is a session GUC,
    /// so a transaction that wants a different bound can still `SET LOCAL`
    /// over it.
    fn pg_bounded(&self, statement_timeout: Option<Duration>) -> tokio_postgres::Config {
        self.pg_named(statement_timeout, None)
    }

    /// `name` as this deployment spells a `NOTIFY` channel or a leadership
    /// realm. Unchanged for [`DEFAULT_SCHEMA`]; otherwise prefixed with the
    /// schema, because channels and advisory locks are per database and two
    /// deployments sharing one would hear each other's signals and contend
    /// for one leader. [`crate::jobs::listen`] hands notifications on under
    /// the plain name.
    pub fn channel(&self, name: &str) -> String {
        if self.schema == DEFAULT_SCHEMA {
            name.to_string()
        } else {
            format!("{}/{name}", self.schema)
        }
    }

    /// The dial option that aims the connection at [`PoolConfig::schema`].
    ///
    /// Empty for [`DEFAULT_SCHEMA`], so a deployment that sets nothing dials
    /// with the server's own `search_path`, as every deployment did before
    /// the setting existed. Otherwise the schema alone: no `public` after
    /// it, so a table this deployment lacks is an error and never another
    /// deployment's table of the same name. The name is quoted; it holds no
    /// space or backslash ([`check_schema_name`]), the two characters the
    /// options string treats specially.
    fn search_path_option(&self) -> String {
        if self.schema == DEFAULT_SCHEMA {
            String::new()
        } else {
            format!(" -c search_path={}", ordo_schema::ddl::q(&self.schema))
        }
    }

    /// [`PoolConfig::pg_bounded`] with an `application_name`, so the
    /// connection can be told apart in `pg_stat_activity`.
    fn pg_named(
        &self,
        statement_timeout: Option<Duration>,
        application_name: Option<&str>,
    ) -> tokio_postgres::Config {
        let mut c = tokio_postgres::Config::new();
        if let Some(name) = application_name {
            c.application_name(name);
        }
        c.host(&self.host)
            .port(self.port)
            .user(&self.user)
            .dbname(&self.db)
            // Pinned session rendering, matching the harness: date text
            // is a property of the platform, not of server defaults.
            .options(
                format!(
                    // `standard_conforming_strings` is pinned, not assumed: with
                    // it off, a backslash escapes the quote that ends a literal
                    // and our doubling of `'` stops being sufficient. Correctness
                    // of escaping must not depend on a server setting.
                    //
                    // `ordo.regex_max_len` is what the `matches` guard reads
                    // ([`REGEX_MAX_LEN_ENV`]); a session without it gets the
                    // default in the guard itself.
                    "-c datestyle=ISO,YMD -c timezone=UTC -c standard_conforming_strings=on \
                 -c {}={}{}",
                    ordo_plan::REGEX_MAX_LEN_GUC,
                    regex_max_len(),
                    match statement_timeout {
                        // Milliseconds is `statement_timeout`'s own unit when it
                        // is given a bare number, so there is no unit suffix to
                        // get wrong.
                        Some(d) => format!(" -c statement_timeout={}", d.as_millis()),
                        None => String::new(),
                    }
                ) + &self.search_path_option(),
            )
            // A target that drops packets has to fail a dial in bounded time,
            // not after the operating system's TCP timeout. The bound is the
            // checkout's own: a dial happens at checkout for a dead
            // connection, so a slower dial would outlast the wait the caller
            // was promised anyway.
            .connect_timeout(self.acquire_timeout);
        c
    }
}

/// How the pool's bound is **divided**, as against [`PoolConfig`], which
/// says how large it is (20a).
///
/// # Why this is not a field of `PoolConfig`
///
/// `PoolConfig` is built with a struct literal at some thirty call sites
/// across the workspace, most of them tests. A required field there is
/// thirty edits that teach nothing, and an `Option` field there would still
/// have to be spelled at every one of them. This is its own value with a
/// [`Default`], read from the environment by [`Pool::connect`], so a
/// deployment that sets nothing inherits the policy and a caller that wants
/// a different one passes it to [`Pool::connect_with`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolLimits {
    /// Connections held out of **any single space's** reach, so that one
    /// space queueing slow work cannot leave another space with nothing.
    /// `None` computes it from the pool's size; see [`PoolLimits::space_max`].
    pub space_reserve: Option<usize>,
    /// How long **one statement** may run before the server cancels it.
    ///
    /// Set as a session GUC in the dial options, so every pooled connection
    /// carries it from the moment it exists and no checkout can forget to
    /// apply it. `None` is no bound, which is what a session-scoped
    /// connection outside the pool gets ([`PoolConfig::open`]) and
    /// what an operator sets for a migration window.
    ///
    /// The bound reaches everything that runs on a pooled connection,
    /// including a writer blocked in the chain-append lock and a
    /// maintenance pass over a large table. That is the point of it and it
    /// is also its cost: a deployment whose migration legitimately needs
    /// longer raises the knob for that window rather than discovering the
    /// bound halfway through.
    pub statement_timeout: Option<Duration>,
    /// How long a connection may sit idle before the pool closes it. `None`
    /// keeps every connection it has dialled for the pool's life.
    ///
    /// There is no minimum held open: a pool that has been quiet for this
    /// long holds no connection at all, and the next checkout dials one. A
    /// database per tenant makes that the setting that decides what an
    /// idle tenant costs the server.
    pub idle_timeout: Option<Duration>,
    /// [`WRITE_RETRIES_ENV`]: how many more times a serializable write that
    /// lost a race with another write is tried before it is refused as
    /// `serialization_conflict`. `0` tries once.
    pub write_retries: u32,
    /// [`WRITE_RETRY_MAX_ENV`]: the longest pause between two tries of a
    /// write. The pause before try `n` is a random time up to
    /// `min(this, 4 ms * 2^n)`.
    pub write_retry_max: Duration,
    /// [`WRITE_ALONE_WAIT_ENV`]: how long a request's write that lost to
    /// others waits to hold them up, before it goes on beside them.
    pub write_alone_wait: Duration,
    /// [`WRITE_LOOK_AGAIN_ENV`]: how long a write that found its tenant's
    /// gate free asks again for a snapshot that lacks no commit. Zero never
    /// asks.
    pub write_look_again: Duration,
    /// [`WRITE_ALONE_MAX_ENV`]: how long the body of a run's write may hold
    /// up its tenant's other writes.
    pub write_alone_max: Duration,
    /// [`ERASE_WAIT_ENV`]: how long the erasure of a tenant tries to delete
    /// its rows while other writes are in the way.
    pub erase_wait: Duration,
    /// Where the pool reads the time when it asks whether a connection has
    /// sat idle for [`PoolLimits::idle_timeout`]. The system's monotonic
    /// clock unless a test stands it still ([`PoolClock::manual`]).
    pub clock: PoolClock,
}

/// The clock a pool measures idle connections against.
///
/// The system's monotonic clock by default. A test takes a manual one and
/// moves it by hand, so "closed after one idle period" is asserted on the
/// test's clock and a loaded machine cannot change the answer (owner ruling
/// 2026-11-02, board task `time-sensitive-tests-fail-when-other-tests`).
/// The reaper still wakes on the runtime's timer; only the age of a
/// connection is read here.
#[derive(Clone, Copy, Debug, Default)]
pub struct PoolClock(Option<&'static ManualClock>);

/// A clock that stands still until [`PoolClock::advance`] moves it.
#[derive(Debug)]
pub struct ManualClock {
    start: Instant,
    moved_ms: std::sync::atomic::AtomicU64,
}

impl PoolClock {
    /// The system's monotonic clock.
    pub const SYSTEM: PoolClock = PoolClock(None);

    /// A clock that stands still until a test moves it. Each one lives
    /// until the process ends, which keeps [`PoolLimits`] `Copy`.
    pub fn manual() -> PoolClock {
        PoolClock(Some(Box::leak(Box::new(ManualClock {
            start: Instant::now(),
            moved_ms: std::sync::atomic::AtomicU64::new(0),
        }))))
    }

    /// Move a manual clock forward. Does nothing to the system clock.
    pub fn advance(&self, by: Duration) {
        if let Some(m) = self.0 {
            let ms = u64::try_from(by.as_millis()).unwrap_or(u64::MAX);
            m.moved_ms
                .fetch_add(ms, std::sync::atomic::Ordering::SeqCst);
        }
    }

    pub fn now(&self) -> Instant {
        match self.0 {
            None => Instant::now(),
            Some(m) => {
                m.start
                    + Duration::from_millis(m.moved_ms.load(std::sync::atomic::Ordering::SeqCst))
            }
        }
    }
}

impl PartialEq for PoolClock {
    fn eq(&self, other: &PoolClock) -> bool {
        match (self.0, other.0) {
            (None, None) => true,
            (Some(a), Some(b)) => std::ptr::eq(a, b),
            _ => false,
        }
    }
}

impl Eq for PoolClock {}

/// How many more times a write that lost a serialization race is tried.
pub const WRITE_RETRIES_ENV: &str = "ORDO_WRITE_RETRIES";
/// The longest pause between two tries of a write, in milliseconds.
pub const WRITE_RETRY_MAX_ENV: &str = "ORDO_WRITE_RETRY_MAX_MS";
/// How long a request's write that lost to others waits to be alone, in
/// milliseconds.
pub const WRITE_ALONE_WAIT_ENV: &str = "ORDO_WRITE_ALONE_WAIT_MS";
/// How long a write asks again for a snapshot that lacks no commit, in
/// milliseconds.
pub const WRITE_LOOK_AGAIN_ENV: &str = "ORDO_WRITE_LOOK_AGAIN_MS";
/// How long a run's write may hold up its tenant's others, in seconds.
pub const WRITE_ALONE_MAX_ENV: &str = "ORDO_WRITE_ALONE_MAX_SECS";
/// How long an erasure waits for the tenant's other writes, in seconds.
pub const ERASE_WAIT_ENV: &str = "ORDO_ERASE_WAIT_SECS";

/// The longest `matches` pattern a statement runs, in characters. A longer
/// one, and one holding a backreference, is refused before the regex engine
/// sees it (`ordo_plan`'s `matches` guard), as `invalid_param`.
pub const REGEX_MAX_LEN_ENV: &str = "ORDO_REGEX_MAX_LEN";
/// The most [`REGEX_MAX_LEN_ENV`] may be set to.
pub const REGEX_MAX_LEN_MAX: usize = 10_000;

/// [`REGEX_MAX_LEN_ENV`], read once and checked at boot.
pub fn regex_max_len() -> usize {
    static LEN: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LEN.get_or_init(|| settings::REGEX_MAX_LEN.checked() as usize)
}

impl Default for PoolLimits {
    /// A bound rather than none: an unbounded statement is the half of
    /// 20a that costs nothing to fix and hangs a deployment when it is
    /// missing. Thirty seconds is far past any request the platform means
    /// to serve and far short of a request anybody is still waiting for.
    fn default() -> PoolLimits {
        PoolLimits {
            space_reserve: None,
            statement_timeout: Some(Duration::from_secs(30)),
            idle_timeout: Some(PoolLimits::DEFAULT_IDLE),
            write_retries: PoolLimits::DEFAULT_WRITE_RETRIES,
            write_retry_max: PoolLimits::DEFAULT_WRITE_RETRY_MAX,
            write_alone_wait: PoolLimits::DEFAULT_WRITE_ALONE_WAIT,
            write_look_again: PoolLimits::DEFAULT_WRITE_LOOK_AGAIN,
            write_alone_max: PoolLimits::DEFAULT_WRITE_ALONE_MAX,
            erase_wait: PoolLimits::DEFAULT_ERASE_WAIT,
            clock: PoolClock::SYSTEM,
        }
    }
}

impl PoolLimits {
    /// Five more tries after the first. Small and finite by design
    /// (`implementation.md`: "retry budget is finite (small, with
    /// jitter)"): an unbounded retry under contention is a livelock that
    /// looks like a hang. The client SDK tries again on top of this.
    pub const DEFAULT_WRITE_RETRIES: u32 = 5;
    /// The most retries a deployment may set. Past this a write waits
    /// seconds on one row, which is a design to change rather than a
    /// number to raise.
    pub const MAX_WRITE_RETRIES: u32 = 20;
    /// A quarter second. With five retries the pause windows are 8, 16,
    /// 32, 64 and 128 ms, so this ceiling only bites when the retries are
    /// raised. The worst total pause is about 250 ms, where the old fixed
    /// backoff gave about 90 ms: too little for twenty writers on one row
    /// to spread out (coverage run 39197274294).
    pub const DEFAULT_WRITE_RETRY_MAX: Duration = Duration::from_millis(250);
    /// The longest ceiling a deployment may set, in milliseconds.
    pub const MAX_WRITE_RETRY_MAX_MS: u64 = 10_000;
    /// A quarter second: many short writes one after another, and about as
    /// long as another tenant can wait unnoticed. On a request's last try
    /// every tenant in the database waits behind it.
    pub const DEFAULT_WRITE_ALONE_WAIT: Duration = Duration::from_millis(250);
    /// The range of [`WRITE_ALONE_WAIT_ENV`]. Below 10 ms not even 1 short
    /// write ends in time.
    pub const WRITE_ALONE_WAIT_MS: std::ops::RangeInclusive<u64> = 10..=10_000;
    /// Many round trips on a near database, and a delay nobody notices.
    pub const DEFAULT_WRITE_LOOK_AGAIN: Duration = Duration::from_millis(8);
    /// The most [`WRITE_LOOK_AGAIN_ENV`] may be: the write has a connection
    /// all that time.
    pub const MAX_WRITE_LOOK_AGAIN_MS: u64 = 1_000;
    /// Under the 30 s a page waits by default, so the page outlasts it.
    pub const DEFAULT_WRITE_ALONE_MAX: Duration = Duration::from_secs(20);
    /// The range of [`WRITE_ALONE_MAX_ENV`].
    pub const WRITE_ALONE_MAX_SECS: std::ops::RangeInclusive<u64> = 1..=3_600;
    /// Over the 20 s a run may be in front of it by default, and about as
    /// long as a person waits for an answer.
    pub const DEFAULT_ERASE_WAIT: Duration = Duration::from_secs(30);
    /// The range of [`ERASE_WAIT_ENV`].
    pub const ERASE_WAIT_SECS: std::ops::RangeInclusive<u64> = 1..=3_600;
    /// The idle period when nothing sets it: thirty seconds. Long enough
    /// that a burst of requests reuses the connections it just opened, short
    /// enough that a tenant who stopped using the app stops costing the
    /// server anything within the minute.
    pub const DEFAULT_IDLE: Duration = Duration::from_secs(30);

    /// Environment-driven limits: `ORDO_PG_SPACE_RESERVE`,
    /// `ORDO_PG_STATEMENT_TIMEOUT_MS`, where `0` means no statement bound,
    /// and `ORDO_PG_IDLE_SECS`, where `0` means idle connections are kept.
    ///
    /// Checked at boot by `ordo_host::runtime`, before the first dial.
    pub fn from_env() -> PoolLimits {
        let none_at_zero = |n: ordo_env::Number| match n.checked() {
            0 => None,
            set => Some(n.duration(set)),
        };
        PoolLimits {
            space_reserve: settings::SPACE_RESERVE.checked_given().map(|n| n as usize),
            statement_timeout: none_at_zero(settings::STATEMENT_TIMEOUT),
            idle_timeout: none_at_zero(settings::IDLE),
            write_retries: settings::WRITE_RETRIES.checked() as u32,
            write_retry_max: settings::WRITE_RETRY_MAX.checked_duration(),
            write_alone_wait: settings::WRITE_ALONE_WAIT.checked_duration(),
            write_look_again: settings::WRITE_LOOK_AGAIN.checked_duration(),
            write_alone_max: settings::WRITE_ALONE_MAX.checked_duration(),
            erase_wait: settings::ERASE_WAIT.checked_duration(),
            clock: PoolClock::SYSTEM,
        }
    }

    /// The most connections one space may hold at once, out of `size`.
    ///
    /// `size - reserve`, with `reserve` defaulting to a quarter of the pool
    /// and at least one. The floor is `min(size, 2)`: a pool of two or three
    /// connections cannot both serve a tenant and reserve anything, and a
    /// cap of one there would halve a single-tenant deployment's concurrency
    /// to buy an isolation guarantee that pool is too small to make.
    ///
    /// **What this bounds is one space, not every space.** Two spaces each
    /// at their cap can still reach the pool's own bound, and a third then
    /// waits and takes `Saturated`. That is deliberate: dividing the pool
    /// k ways as k moves needs a fair queue with feedback, and the failure
    /// §2.7 of `audit-topology-gaps.md` describes is one tenant's scan
    /// taking **every** connection, which a fixed cap ends outright. The
    /// reserve is the dial an operator raises when the tenant count per
    /// target goes up.
    pub fn space_max(&self, size: usize) -> usize {
        let reserve = self.space_reserve.unwrap_or_else(|| (size / 4).max(1));
        size.saturating_sub(reserve).max(size.min(2))
    }
}

/// A transaction's isolation level, spelled as Postgres spells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Isolation {
    ReadCommitted,
    /// One snapshot for the whole transaction. Used read-only, where it
    /// cannot fail to serialize.
    RepeatableRead,
    Serializable,
}

/// What class of work a transaction is, from `implementation.md`'s
/// "Isolation level per operation class" table. The table is encoded here
/// rather than at each call site so that a new caller picks a *class* and
/// inherits the pin, instead of picking a level and inventing one.
///
/// | class | isolation | why (the doc's words) |
/// |---|---|---|
/// | [`Read`](OpClass::Read) | READ COMMITTED, read-only | replica-eligible; cross-query consistency comes from log-positioned reads, not the level |
/// | [`SnapshotRead`](OpClass::SnapshotRead) | REPEATABLE READ, read-only | a read that reports the log position it was read at: the rows and the position must share one snapshot, which READ COMMITTED gives each statement separately |
/// | [`AddressedWrite`](OpClass::AddressedWrite) | READ COMMITTED | the conflict detector is `rev` (CAS) and the unique constraint, both exact at any level |
/// | [`ConvergeOrCreate`](OpClass::ConvergeOrCreate) | READ COMMITTED | atomic in one `INSERT … ON CONFLICT` statement |
/// | [`BulkConditional`](OpClass::BulkConditional) | **SERIALIZABLE** | the class whose condition the spec says evaluates atomically; only SERIALIZABLE buys that sentence |
/// | [`MultiStatementGroup`](OpClass::MultiStatementGroup) | **SERIALIZABLE** | a group is atomic across its statements by definition |
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpClass {
    Read,
    /// A read whose rows and command-log position are taken in one
    /// snapshot, so the position is the rows' version and not a later one.
    /// `implementation.md`'s "log-positioned reads" rule, which a client
    /// replica orders its rows by (`plan-client-cache.md` C1).
    SnapshotRead,
    AddressedWrite,
    ConvergeOrCreate,
    BulkConditional,
    MultiStatementGroup,
}

impl OpClass {
    pub fn isolation(self) -> Isolation {
        match self {
            OpClass::Read | OpClass::AddressedWrite | OpClass::ConvergeOrCreate => {
                Isolation::ReadCommitted
            }
            OpClass::SnapshotRead => Isolation::RepeatableRead,
            OpClass::BulkConditional | OpClass::MultiStatementGroup => Isolation::Serializable,
        }
    }

    /// Reads take a read-only transaction. Not a micro-optimization: a
    /// read-only transaction is the thing a deployment can route to a
    /// replica, and it is the level at which "nothing on the read path pays
    /// for SERIALIZABLE" is enforced rather than asserted.
    pub fn read_only(self) -> bool {
        matches!(self, OpClass::Read | OpClass::SnapshotRead)
    }

    /// Only serializable work can produce a `40001`, so only serializable
    /// work is worth retrying.
    pub fn retryable(self) -> bool {
        self.isolation() == Isolation::Serializable
    }

    fn begin_stmt(self) -> &'static str {
        match (self.isolation(), self.read_only()) {
            (Isolation::Serializable, _) => "BEGIN ISOLATION LEVEL SERIALIZABLE",
            (Isolation::ReadCommitted, true) => "BEGIN ISOLATION LEVEL READ COMMITTED READ ONLY",
            (Isolation::ReadCommitted, false) => "BEGIN ISOLATION LEVEL READ COMMITTED",
            (Isolation::RepeatableRead, true) => "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY",
            (Isolation::RepeatableRead, false) => "BEGIN ISOLATION LEVEL REPEATABLE READ",
        }
    }
}

/// How large the per-space share table may grow before a checkout for a
/// space it does not hold sweeps the idle entries out of it.
const SPACE_TABLE_PRUNE_AT: usize = 1024;

/// One checkout's admission: the pool's permit, and the space's share of
/// the pool when the handle is charged to one.
///
/// Held for as long as the connection is, and released by dropping, which
/// is why both live in one value that the transaction owns rather than in
/// two the caller has to keep together.
pub struct Permit {
    _global: OwnedSemaphorePermit,
    _space: Option<OwnedSemaphorePermit>,
    /// This checkout's entry in the pool's record of its holders, on a
    /// pool that keeps one ([`Pool::track_holders`]).
    hold: Option<holders::Hold>,
    /// Where the connection this checkout holds was dialled
    /// ([`holders::here`]): the runtime its socket task runs on. It goes
    /// back to the idle list with the connection.
    origin: Arc<str>,
}

impl Permit {
    /// Mark a statement sent, on a pool that tracks its holders.
    fn statement(&self, sql: &str) {
        if let Some(h) = &self.hold {
            h.statement(sql);
        }
    }

    /// Mark the statement answered.
    fn answered(&self) {
        if let Some(h) = &self.hold {
            h.answered();
        }
    }
}

/// An idle connection: the client, when it was returned, and where it was
/// dialled ([`Permit::origin`]).
type Idle = (Client, Instant, Arc<str>);

struct Shared {
    cfg: PoolConfig,
    /// Idle connections with the instant each was returned, oldest first.
    /// Checkout takes from the back, so the connections a busy pool keeps
    /// are the ones it just used and the ones nothing has wanted age out.
    idle: Mutex<Vec<Idle>>,
    permits: Arc<Semaphore>,
    /// The most connections one tagged space may hold at once
    /// ([`PoolLimits::space_max`]), resolved once at [`Pool::connect`].
    space_max: usize,
    /// One semaphore of [`Shared::space_max`] permits per space that has
    /// checked a connection out through a tagged handle.
    ///
    /// A `std` mutex rather than tokio's: the critical section is a map
    /// lookup with no `await` in it, and the permit itself is waited on
    /// outside the lock.
    spaces: std::sync::Mutex<HashMap<String, Arc<Semaphore>>>,
    /// How the bound is divided, kept for the re-dial at checkout: a
    /// replacement connection must carry the same statement bound as the
    /// one it replaces.
    limits: PoolLimits,
    /// Who holds this pool's connections, once [`Pool::track_holders`]
    /// has asked for it.
    holders: std::sync::OnceLock<Arc<holders::Holders>>,
    /// The `application_name` this pool's connections are dialled with,
    /// once [`Pool::track_holders`] has named the pool, so a Postgres
    /// snapshot can tell its backends from every other.
    application_name: std::sync::OnceLock<String>,
}

impl Shared {
    /// Return a healthy connection to the idle list.
    async fn give_back(&self, client: Client, origin: Arc<str>) {
        if !client.is_closed() {
            self.idle
                .lock()
                .await
                .push((client, self.limits.clock.now(), origin));
        }
    }

    /// Close every idle connection that has been idle for `period`, and
    /// every one whose socket has died.
    async fn reap(&self, period: Duration) {
        let now = self.limits.clock.now();
        let mut idle = self.idle.lock().await;
        idle.retain(|(c, since, _)| {
            !c.is_closed() && now.saturating_duration_since(*since) < period
        });
    }
}

/// Close a pool's idle connections on a timer, until the pool is gone.
///
/// Holds the pool weakly, so the task never keeps a dropped pool's sockets
/// open and ends when the last handle goes. Ticks at a quarter of the idle
/// period, so a connection is closed between one and 1.25 periods after its
/// last use.
fn spawn_reaper(shared: &Arc<Shared>, period: Duration) {
    let weak = Arc::downgrade(shared);
    let tick = (period / 4).max(Duration::from_millis(50));
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(tick).await;
            let Some(shared) = weak.upgrade() else { break };
            shared.reap(period).await;
        }
    });
}

/// The pool. Cloneable handle; all clones share the same connections and
/// the same bound.
#[derive(Clone)]
pub struct Pool {
    shared: Arc<Shared>,
    /// The space this handle's checkouts are **charged to** (20a), set by
    /// [`Pool::for_space`]. Per handle for the reason the observer is: it
    /// is a property of who holds the handle rather than of the sockets,
    /// and the host resolves a space per request onto a handle it then
    /// caches.
    ///
    /// `None` is a checkout charged to no space: a boot-time migration, an
    /// operator command, a loop walking every target. Those are bounded by
    /// the pool's own size and by nothing else, which is what they were
    /// before this field existed.
    space: Option<Arc<str>>,
    /// Where the chain-append lock's timings go (5f). Per **handle**, not
    /// per `Shared`: an observer is a policy of whoever holds the handle,
    /// not a property of the sockets, and keeping it here means reading it
    /// costs no lock on the write path's hottest line.
    observer: Option<Arc<dyn crate::metrics::AppendObserver>>,
    /// Set on a handle made by [`Pool::sweeping`]: a handle for a walker
    /// that touches each tenant once. It keeps no connection after a
    /// checkout (the socket closes instead of returning to the idle list),
    /// and every checkout takes a permit from this gate before a slot of
    /// the pool, holding it until its connection is dialled, so the walkers
    /// of one node together dial at most the gate's size at once.
    sweep: Option<Arc<Semaphore>>,
    /// How long a sweeping handle waits on `sweep` before giving up with
    /// [`PoolError::DialWaitExceeded`].
    sweep_wait: Duration,
    /// Who this handle's checkouts are recorded as on a pool that tracks
    /// its holders ([`Pool::labelled`]).
    label: Option<Arc<str>>,
    /// The pin epoch this handle's writes are made under
    /// (`plan-versions.md` §1.3, V-19), set by [`Pool::with_pin_epoch`] on
    /// a handle already charged to a space. Every write transaction on the
    /// handle checks it against the tenant's database first
    /// ([`PIN_FENCE_DDL`]). `None`: this node has read no pin of the space,
    /// and its writes are refused once the database holds a fence for it.
    pin_epoch: Option<i64>,
    /// The move overlay this handle's writes run (`plan-versions.md`
    /// increment 11a, `ordo_exec::overlay`): set by
    /// `ordo_exec::PoolOverlay::with_overlay` on a tenant's handle while it
    /// moves between versions. `None` writes as the op says and nothing
    /// more.
    ///
    /// Held as `Any` because the overlay's type is the executor's: it is
    /// worked out from the schema, a layer this crate does not reach. The
    /// pool only carries it; `ordo_exec::PoolOverlay` gives it back typed.
    overlay: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

/// **The pin fence**, in each tenant's own database (`plan-versions.md`
/// §1.3, ask 16 ruled 2026-11-04). The newest pin epoch any node wrote a
/// tenant under. A write under an older epoch is refused
/// ([`PoolError::PinMoved`]); a write under a newer one raises it, in the
/// write's own transaction.
///
/// Here and not in the control database's `$spaces`, because a tenant's
/// rows are in its own database and a check must read where the write is.
/// The control database stays the pin's source; this is the high-water
/// mark of what writers have seen of it.
pub const PIN_FENCE_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$pin_fence\" ( \
  \"space\" text PRIMARY KEY, \
  \"epoch\" bigint NOT NULL \
)";

async fn dial(cfg: &PoolConfig, statement_timeout: Option<Duration>) -> Result<Client, PoolError> {
    dial_named(cfg, statement_timeout, None).await
}

/// [`dial`], with an `application_name` when one is given.
async fn dial_named(
    cfg: &PoolConfig,
    statement_timeout: Option<Duration>,
    application_name: Option<&str>,
) -> Result<Client, PoolError> {
    let (client, conn) = cfg
        .open(cfg.pg_named(statement_timeout, application_name))
        .await?;
    // The socket driver: one lightweight task per connection on the
    // shared runtime. It ends when the client drops.
    tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok(client)
}

/// The database `CREATE DATABASE` is issued from. Every Postgres cluster has
/// one by this name, and a new database cannot be created from inside itself.
pub const MAINTENANCE_DB: &str = "postgres";

/// Whether `name` is a database name this platform will create.
///
/// Lowercase letters, digits and underscores, starting with a letter or an
/// underscore, at most 63 bytes (Postgres truncates longer names silently,
/// and a silently different name is a different database). Narrower than
/// Postgres allows, because the name is quoted into a statement and a
/// narrow alphabet is what makes that quoting trivially safe.
pub fn valid_database_name(name: &str) -> bool {
    name.len() <= 63
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Reach the cluster `cfg` points at and say whether `name` is already
/// standing there, **without creating anything**.
///
/// `bootstrap.md` §2 item 26 asks preflight to *"connect and run a probe
/// transaction"* rather than merely parse the target, and this is that
/// probe. It dials exactly the connection [`create_database`] will dial —
/// the cluster's [`MAINTENANCE_DB`], with the target's own credentials —
/// so a target that passes here is one whose host resolves, whose port
/// answers, and whose role can log in. It answers the catalogue question
/// on the same round trip, because that is the difference between a plan
/// that says *"this will create a database"* and one that says *"this will
/// adopt the one already there"*, and an operator reading a dry run is
/// entitled to know which.
///
/// **What it does not prove**, said plainly rather than implied: that the
/// role may `CREATE DATABASE`. Postgres will not tell us without trying,
/// and trying is the write this exists to avoid. A credential that can
/// connect and not create therefore still fails in phase 3, which is the
/// residue `bootstrap.md` §4 is about. What this removes is the far
/// commoner case of a host, a port or a password that was simply wrong,
/// which used to cost a registry row and a `failed` tenant.
pub async fn probe(cfg: &PoolConfig, name: &str) -> Result<bool, PoolError> {
    let client = dial(
        &PoolConfig {
            db: MAINTENANCE_DB.to_string(),
            ..cfg.clone()
        },
        // The same absence of a statement timeout the other maintenance
        // dials take: one round trip on a connection closed immediately
        // afterwards is not a tenant's runaway query.
        None,
    )
    .await?;
    let rows = client
        .query("SELECT 1 FROM pg_database WHERE datname = $1", &[&name])
        .await
        .map_err(driver_error)?;
    Ok(!rows.is_empty())
}

/// Create database `name` on the cluster `cfg` points at, and say whether
/// this call created it.
///
/// **"Already exists" is success**, reported as `Ok(false)`, because this is
/// a step in a provisioning sequence a retry has to be able to complete, and
/// `CREATE DATABASE` cannot run inside a transaction, so there is no
/// rolling it back with the steps around it. A concurrent create can also
/// lose on the catalog's unique index rather than on the existence check,
/// and that is the same answer.
///
/// Dials the cluster's [`MAINTENANCE_DB`] once and closes; it does not use a
/// pool, because a pool creates the platform tables in the database it
/// opens and the maintenance database must not receive them.
/// Drop a database this platform made, for `std.space.reap` (11-15).
///
/// **`WITH (FORCE)`**, which terminates whatever is still connected. A
/// database being reaped belongs to a tenant that never became `active`,
/// so anything holding a session on it is this deployment's own pool from
/// the failed provision, not a caller doing work. Without it a reap races
/// the connection it is trying to clean up and fails intermittently, which
/// is the worst behaviour for the operation whose whole job is to make a
/// mess go away.
///
/// **`IF EXISTS`**, so a reap is idempotent: a create that died before
/// `CREATE DATABASE` leaves a registry row naming a database that was
/// never made, and finishing the cleanup for it must succeed rather than
/// report a problem that is already resolved.
///
/// Returns whether a database was actually dropped, which is what lets the
/// caller record what the compensation did rather than what it attempted.
///
/// The name is validated the same way [`create_database`] validates it.
/// This interpolates into DDL, where a bind parameter is not available, so
/// the check is the boundary.
pub async fn drop_database(cfg: &PoolConfig, name: &str) -> Result<bool, PoolError> {
    if !valid_database_name(name) {
        return Err(PoolError::db(format!(
            "`{name}` is not a database name this platform creates, so it is not one it drops"
        )));
    }
    let client = dial(
        &PoolConfig {
            db: MAINTENANCE_DB.to_string(),
            ..cfg.clone()
        },
        None,
    )
    .await?;
    let before = client
        .simple_query(&format!(
            "SELECT 1 FROM pg_database WHERE datname = {}",
            sql_lit(name)
        ))
        .await
        .map_err(driver_error)?
        .into_iter()
        .filter(|m| matches!(m, tokio_postgres::SimpleQueryMessage::Row(_)))
        .count();
    client
        .simple_query(&format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"))
        .await
        .map_err(driver_error)?;
    Ok(before > 0)
}

/// The advisory-lock namespace that serialises [`Pool::ensure_platform_tables`]
/// across every pool booting on one database ("ORDT"), beside
/// `commandlog::APPEND_LOCK_NS` and `secevent::SECEVENT_LOCK_NS`.
pub const PLATFORM_DDL_LOCK_NS: i32 = 0x4F52_4454;

pub async fn create_database(cfg: &PoolConfig, name: &str) -> Result<bool, PoolError> {
    if !valid_database_name(name) {
        return Err(PoolError::db(format!(
            "`{name}` is not a database name this platform creates"
        )));
    }
    // No statement bound: this dials once, issues one `CREATE DATABASE`
    // and closes, and a provisioning step cancelled halfway is a step a
    // retry has to be able to finish rather than a tenant's runaway query.
    let client = dial(
        &PoolConfig {
            db: MAINTENANCE_DB.to_string(),
            ..cfg.clone()
        },
        None,
    )
    .await?;
    match client
        .simple_query(&format!("CREATE DATABASE \"{name}\""))
        .await
    {
        Ok(_) => Ok(true),
        Err(e)
            if e.code() == Some(&tokio_postgres::error::SqlState::DUPLICATE_DATABASE)
                || e.code() == Some(&tokio_postgres::error::SqlState::UNIQUE_VIOLATION) =>
        {
            Ok(false)
        }
        Err(e) => Err(driver_error(e)),
    }
}

/// The driver's error with its causes. `tokio_postgres::Error` prints only
/// its kind ("invalid configuration"); the reason ("password missing") is in
/// its source chain, and a refusal without the reason cannot be acted on.
fn described(e: &tokio_postgres::Error) -> String {
    let mut out = e.to_string();
    let mut cause = std::error::Error::source(e);
    while let Some(c) = cause {
        out.push_str(": ");
        out.push_str(&c.to_string());
        cause = c.source();
    }
    out
}

/// A driver error as the pool's own, typed by its SQLSTATE, with the driver
/// error kept as the cause and its causes spelled out in the text
/// ([`described`]).
pub(crate) fn driver_error(e: tokio_postgres::Error) -> PoolError {
    let text = described(&e);
    PoolError::from_driver(e, text)
}

/// The quoted table whose plain rows `stmt` hashes ([`stored_key`]), when it is
/// such a statement.
fn converted_table(stmt: &str) -> Option<String> {
    let rest = stmt.strip_prefix("WITH \"plain\" AS (DELETE FROM \"")?;
    rest.split('"').next().map(ordo_schema::ddl::q)
}

/// A query answering `t` when the guarded statement `stmt` would change
/// nothing, or `None` when its shape is not one of the platform's guards.
fn already_in_place(stmt: &str) -> Option<String> {
    fn quoted(s: &str) -> Vec<&str> {
        s.split('"').skip(1).step_by(2).collect()
    }
    fn literal(s: &str) -> String {
        s.replace('\'', "''")
    }
    fn regclass(name: &str) -> String {
        format!("to_regclass('\"{}\"')", literal(name))
    }
    let words = stmt.split_whitespace().collect::<Vec<_>>().join(" ");
    let upper = words.to_uppercase();
    let names = quoted(&words);
    let first = *names.first()?;
    if upper.starts_with("CREATE TABLE IF NOT EXISTS ")
        || upper.starts_with("CREATE INDEX IF NOT EXISTS ")
        || upper.starts_with("CREATE UNIQUE INDEX IF NOT EXISTS ")
    {
        return Some(format!(
            "SELECT CASE WHEN {} IS NOT NULL THEN 't' ELSE 'f' END",
            regclass(first)
        ));
    }
    if upper.starts_with("ALTER TABLE ") && upper.contains(" ADD COLUMN IF NOT EXISTS ") {
        // Every added column is named right after its `IF NOT EXISTS`.
        let mut columns = Vec::new();
        let mut rest = words.as_str();
        let marker = "ADD COLUMN IF NOT EXISTS ";
        while let Some(i) = rest.to_uppercase().find(marker) {
            rest = &rest[i + marker.len()..];
            columns.push(quoted(rest).first().copied()?);
        }
        if columns.is_empty() {
            return None;
        }
        let all = columns
            .iter()
            .map(|c| {
                format!(
                    "EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid = {} \
                     AND attname = '{}' AND NOT attisdropped)",
                    regclass(first),
                    literal(c)
                )
            })
            .collect::<Vec<_>>()
            .join(" AND ");
        return Some(format!("SELECT CASE WHEN {all} THEN 't' ELSE 'f' END"));
    }
    if let Some(table) = converted_table(&words) {
        return Some(format!(
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM {table} WHERE \"key_version\" = 0) \
             THEN 'f' ELSE 't' END"
        ));
    }
    if upper.starts_with("ALTER TABLE ") && upper.contains(" DROP CONSTRAINT IF EXISTS ") {
        let constraint = *names.get(1)?;
        return Some(format!(
            "SELECT CASE WHEN NOT EXISTS (SELECT 1 FROM pg_constraint \
             WHERE conrelid = {} AND conname = '{}') THEN 't' ELSE 'f' END",
            regclass(first),
            literal(constraint)
        ));
    }
    None
}

impl Pool {
    /// Create the platform's own tables once, at startup.
    ///
    /// Not from inside the request path: `CREATE TABLE IF NOT EXISTS`
    /// takes a lock even as a no-op, so running it inside one transaction
    /// blocks every other transaction that runs the same guard.
    pub async fn ensure_platform_tables(&self) -> Result<(), PoolError> {
        // `CREATE TABLE IF NOT EXISTS` is not race-free: two replicas
        // booting together can both pass the existence check and one then
        // fails on the catalog's unique index. The guard is advisory, not
        // atomic, a known Postgres wart that every deployment scaling
        // horizontally meets on its first simultaneous rollout.
        //
        // So every boot takes one transaction-scoped advisory lock and runs
        // the whole list inside it: boots take turns, and the second finds
        // every table made. A retry once was not enough: three pools racing
        // on a fresh database lost twice (CI b15227ea, 2026-10-24,
        // `$commandlog`'s row type).
        //
        // **Each list entry runs in a transaction of its own, and only the
        // statements that would change something run at all.** Every
        // `ALTER TABLE ... ADD COLUMN IF NOT EXISTS` takes `ACCESS
        // EXCLUSIVE` even when the column is there, and one transaction
        // holding that on `$sealedpayload` while it waited for `$blobref`
        // deadlocked with a blob write that holds them in the other order.
        // A dial on a running deployment (the write path's first
        // connection to a tenant) therefore probes the catalog first, with
        // plain reads, and takes no table lock when the shape is already
        // there. When something is missing, the lock is held for one entry
        // and released at its commit, so no transaction waits on a second
        // table while holding the first.
        self.ensure_schema().await?;
        for ddl in [
            REPLAY_DDL,
            crate::jobs::SCHEDULES_DDL,
            platform_ddl::COMMANDLOG_DDL,
            platform_ddl::SECEVENT_DDL,
            platform_ddl::TRIGGERS_DDL,
            ordo_crypto::SEALED_PAYLOAD_DDL,
            // The blob reference store and its tombstone table, beside the
            // sealed payload store for the same reason: `ordo_crypto` owns
            // the shape because two crates that cannot see each other both
            // create it, and this is the one place a running deployment
            // does.
            ordo_crypto::BLOB_REF_DDL,
            ordo_crypto::BLOB_TOMB_DDL,
            // 17n M1b: `$usage_replica` and `$usage`, the metering
            // ledger's durable half. Control-database tables, like every
            // other row in this list.
            crate::usage::USAGE_DDL,
            // The bulk importer's old-id to new-id mapping
            // (`docs/plan-import.md` §4). A control-database table with a
            // `$space` column, so `erase_space`'s information_schema sweep
            // finds it without being told.
            platform_ddl::IMPORTMAP_DDL,
            // The pin fence, in every database a write reaches
            // (`plan-versions.md` §1.3).
            PIN_FENCE_DDL,
            // The renames this database is in the middle of (increment
            // 11a): every write reads them first ([`platform_ddl::RENAMES_DDL`]).
            platform_ddl::RENAMES_DDL,
            // The sealed backfills it is in the middle of (increment 13),
            // read under the same fence ([`platform_ddl::SEALS_DDL`]).
            platform_ddl::SEALS_DDL,
            // The fills a shared database is in the middle of (increment
            // 11b part 4), read under the same fence ([`platform_ddl::FILLS_DDL`]).
            platform_ddl::FILLS_DDL,
            // The checks a shared database holds every space to until a
            // move's close (increment 11b), under the same fence
            // ([`platform_ddl::HELD_DDL`]).
            platform_ddl::HELD_DDL,
        ] {
            self.ensure_ddl(ddl).await?;
        }
        Ok(())
    }

    /// Run one platform DDL list, under the guard every such list shares:
    /// nothing at all when the catalog shows it in place, and otherwise the
    /// statements that would change something, in one transaction that holds
    /// [`PLATFORM_DDL_LOCK_NS`]. For [`Pool::ensure_platform_tables`], and
    /// for a table made on first use by the code that needs it.
    ///
    /// Running such a list bare is not safe beside a second process, even on
    /// tables already made. `CREATE INDEX IF NOT EXISTS` keeps SHARE on the
    /// table, which 2 transactions hold together, and an `ALTER TABLE` after
    /// it wants ACCESS EXCLUSIVE, which each then refuses the other: a
    /// deadlock (`$fnruns`, 2026-12-27).
    pub async fn ensure_ddl(&self, ddl: &str) -> Result<(), PoolError> {
        let pending = self.pending_statements(ddl).await?;
        if pending.is_empty() {
            return Ok(());
        }
        let tx = self.begin().await?;
        // Ordo's own tables are made outside the per-statement bound
        // (owner, 2026-11-04): a slow change to a big table must not
        // stop the host starting, and a boot waiting its turn behind
        // another replica's is not stuck. A wait on a table lock that
        // traffic holds stays bounded, by `lock_timeout` at the same
        // value. The catalog probes above are plain reads and keep the
        // bound.
        tx.rows("SET LOCAL statement_timeout = 0").await?;
        tx.rows(&format!(
            "SELECT pg_advisory_xact_lock({PLATFORM_DDL_LOCK_NS}, 0)"
        ))
        .await?;
        if let Some(bound) = self.shared.limits.statement_timeout {
            tx.rows(&format!("SET LOCAL lock_timeout = {}", bound.as_millis()))
                .await?;
        }
        for stmt in &pending {
            tx.rows(stmt).await?;
        }
        tx.commit().await
    }

    /// Create the deployment's schema ([`PoolConfig::schema`]) if it is
    /// absent. Nothing for [`DEFAULT_SCHEMA`], which every database has.
    ///
    /// Asked first with a read that locks nothing, so a running deployment
    /// takes no lock here. Two first boots racing to create it can both
    /// pass `IF NOT EXISTS` and one then fails on the catalog's unique
    /// index; that loser finds the schema made, which is success. Ordo never
    /// drops the schema.
    async fn ensure_schema(&self) -> Result<(), PoolError> {
        let schema = self.schema();
        if schema == DEFAULT_SCHEMA {
            return Ok(());
        }
        let present = self
            .rows(&format!(
                "SELECT 1 FROM pg_namespace WHERE nspname = {}",
                sql_lit(schema)
            ))
            .await?;
        if !present.is_empty() {
            return Ok(());
        }
        match self
            .rows(&format!(
                "CREATE SCHEMA IF NOT EXISTS {}",
                self.schema_ident()
            ))
            .await
        {
            Ok(_) => Ok(()),
            // 42P06 is `duplicate_schema`.
            Err(e) if e.is_unique_violation() || e.sqlstate() == Some("42P06") => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// The Postgres schema this pool's deployment lives in
    /// ([`PoolConfig::schema`]). Every catalog read about the deployment's
    /// own tables asks this; none reads the setting.
    pub fn schema(&self) -> &str {
        &self.shared.cfg.schema
    }

    /// [`Pool::schema`] as a SQL string literal, for a catalog filter
    /// (`WHERE table_schema = ...`).
    pub fn schema_lit(&self) -> String {
        sql_lit(self.schema())
    }

    /// [`Pool::schema`] as a quoted identifier, for a qualified name.
    pub fn schema_ident(&self) -> String {
        ordo_schema::ddl::q(self.schema())
    }

    /// [`PoolConfig::channel`] for this pool's deployment.
    pub fn channel(&self, name: &str) -> String {
        self.shared.cfg.channel(name)
    }

    /// The shadow schema the load gate builds for this deployment
    /// ([`shape::shadow_for`]).
    pub fn shadow(&self) -> String {
        shape::shadow_for(self.schema())
    }

    /// The statements of `ddl` that would change the database, in order.
    ///
    /// Each statement of a platform DDL list is a `CREATE TABLE`, `CREATE
    /// INDEX`, `ADD COLUMN` or `DROP CONSTRAINT` with an `IF [NOT] EXISTS`
    /// guard, or the conversion of the plain rows of [`stored_key`]; this asks the catalog, with reads that lock nothing, whether
    /// the guard would be a no-op. A statement it does not recognise is
    /// kept. Once one statement is pending, every later one is too, because
    /// it may act on what the earlier one makes.
    async fn pending_statements(&self, ddl: &str) -> Result<Vec<String>, PoolError> {
        let mut pending = Vec::new();
        for stmt in ddl.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            if pending.is_empty() {
                // The probe of a conversion reads the table itself. A role
                // that cannot write rows there never claims a key, so it
                // leaves them to one that can, and still connects.
                let converted = converted_table(stmt);
                if let Some(table) = &converted {
                    if !self.may(table, &["SELECT", "INSERT"]).await? {
                        continue;
                    }
                }
                if let Some(probe) = already_in_place(stmt) {
                    let rows = self.rows(&probe).await?;
                    let done = rows
                        .first()
                        .and_then(|r| r.first())
                        .and_then(|c| c.as_deref())
                        == Some("t");
                    if done {
                        continue;
                    }
                }
                // One that writes rows and cannot convert would miss the ones
                // that are left, and run their requests again.
                if let Some(table) = converted {
                    if !self.may(&table, &["DELETE"]).await? {
                        return Err(PoolError::db(format!(
                            "{table} has rows with the text of their key, which an earlier Ordo \
                             wrote, and the database role `{}` may not replace them by their \
                             hash: it has no DELETE on {table}. Without that, a request sent \
                             before the upgrade and sent again would run twice. Run `GRANT DELETE \
                             ON {table} TO {}`, or start this Ordo once as the role that owns \
                             the table",
                            self.shared.cfg.user,
                            ordo_schema::ddl::q(&self.shared.cfg.user)
                        )));
                    }
                }
            }
            pending.push(stmt.to_string());
        }
        Ok(pending)
    }

    /// Whether this role has all of `rights` on the quoted `table`.
    async fn may(&self, table: &str, rights: &[&str]) -> Result<bool, PoolError> {
        let has = |right: &&str| {
            format!(
                "has_table_privilege(to_regclass({})::oid, '{right}')",
                sql_lit(table)
            )
        };
        let all = rights.iter().map(has).collect::<Vec<_>>().join(" AND ");
        Ok(first_is_true(&self.rows(&format!("SELECT {all}")).await?))
    }

    /// Dial one connection now, so a bad config fails at boot, and the rest
    /// on demand. Divides the bound by [`PoolLimits::from_env`].
    pub async fn connect(cfg: PoolConfig) -> Result<Pool, PoolError> {
        Pool::connect_with(cfg, PoolLimits::from_env()).await
    }

    /// [`Pool::connect`] with the division stated rather than read from the
    /// environment, for `ordo_host::runtime`, which validates the whole
    /// environment itself, and for a test that wants a cap it chose.
    pub async fn connect_with(cfg: PoolConfig, limits: PoolLimits) -> Result<Pool, PoolError> {
        let pool = Pool::open(cfg, limits).await?;
        pool.ensure_platform_tables().await?;
        Ok(pool)
    }

    /// A pool on a database that is **not a deployment's**, so it gets none
    /// of the platform's tables. The console's own database (`ordo-console`,
    /// `plan-console.md` 5.2) is the one caller: it runs its own migrations,
    /// and a deployment's tables there would be rows nothing reads.
    ///
    /// Such a database is not a deployment's, so the deployment's schema
    /// ([`PoolConfig::schema`]) does not reach it: it dials with the
    /// server's own `search_path`.
    pub async fn connect_own(cfg: PoolConfig, limits: PoolLimits) -> Result<Pool, PoolError> {
        let cfg = PoolConfig {
            schema: DEFAULT_SCHEMA.to_string(),
            ..cfg
        };
        Pool::open(cfg, limits).await
    }

    /// A pool on a deployment database **whose platform tables someone else
    /// already made**, for a reader on a hot path that must take no table
    /// lock. The door's read of a tenant's members
    /// (`ordo_host::directory`) is the caller: it dials on every rebuild,
    /// and a rebuild follows every announced write.
    ///
    /// [`Pool::ensure_platform_tables`] holds an `ACCESS EXCLUSIVE` lock on
    /// each table it alters until it commits, even when there is nothing
    /// to add. Run beside writes, it holds `$sealedpayload` and waits for
    /// `$blobref`, while a blob write holds `$blobref` and waits for
    /// `$sealedpayload`: a deadlock, and the door then denied the whole
    /// space (`concurrent_writes_stay_consistent`, 2026-10-27).
    pub async fn connect_without_ddl(cfg: PoolConfig) -> Result<Pool, PoolError> {
        Pool::open(cfg, PoolLimits::from_env()).await
    }

    async fn open(cfg: PoolConfig, limits: PoolLimits) -> Result<Pool, PoolError> {
        // Checked before the first dial: the name goes into the dial options
        // and into DDL. `ordo_host::runtime` refuses the boot on the same
        // check first, naming the setting; this is the backstop for every
        // other caller.
        check_schema_name(&cfg.schema).map_err(PoolError::db)?;
        // One connection now, so that an unreachable database or a wrong
        // password fails here and not on the first request. The rest dial
        // when a checkout finds none idle.
        let first = dial(&cfg, limits.statement_timeout).await?;
        let space_max = limits.space_max(cfg.size);
        let shared = Arc::new(Shared {
            permits: Arc::new(Semaphore::new(cfg.size)),
            idle: Mutex::new(vec![(
                first,
                limits.clock.now(),
                Arc::from(holders::here()),
            )]),
            space_max,
            spaces: std::sync::Mutex::new(HashMap::new()),
            limits,
            cfg,
            holders: std::sync::OnceLock::new(),
            application_name: std::sync::OnceLock::new(),
        });
        if let Some(period) = limits.idle_timeout {
            spawn_reaper(&shared, period);
        }
        Ok(Pool {
            shared,
            observer: None,
            space: None,
            sweep: None,
            sweep_wait: dial_gate::TENANT_DIAL_WAIT_DEFAULT,
            label: None,
            pin_epoch: None,
            overlay: None,
        })
    }

    /// A handle onto the same connections that reports the chain-append
    /// lock's timings to `observer` (5f).
    ///
    /// A new handle rather than a mutation, because `Pool` is `Clone` and
    /// shared: mutating one clone's observer through an `Arc` would need a
    /// lock on the append path, and the whole point of instrumenting the
    /// lock is not to add a second one.
    pub fn observing(&self, observer: Arc<dyn crate::metrics::AppendObserver>) -> Pool {
        Pool {
            shared: self.shared.clone(),
            observer: Some(observer),
            space: self.space.clone(),
            sweep: self.sweep.clone(),
            sweep_wait: self.sweep_wait,
            label: self.label.clone(),
            pin_epoch: self.pin_epoch,
            overlay: self.overlay.clone(),
        }
    }

    /// A handle onto the same connections whose checkouts are **charged to
    /// `space`**: bounded by that space's share of the pool
    /// ([`PoolLimits::space_max`]) and reported under its name (20a).
    ///
    /// A new handle rather than an argument to [`Pool::begin`], for the
    /// reason [`crate::Executor`] carries its space as a field: a space
    /// passed per call is a space a call site can get wrong, and every
    /// request-path caller here already sits below one resolution
    /// (`ordo_host::spaces::Spaces::pool_of`) that knows the answer once.
    ///
    /// Two handles for two spaces are two handles to
    /// [`Pool::same_handle`], because the cached executor above this has to
    /// be re-cut when the space changes.
    pub fn for_space(&self, space: &ordo_crypto::SpaceId) -> Pool {
        Pool {
            shared: self.shared.clone(),
            observer: self.observer.clone(),
            space: Some(Arc::from(space.0.as_str())),
            sweep: self.sweep.clone(),
            sweep_wait: self.sweep_wait,
            label: self.label.clone(),
            // An epoch belongs to one tenant's pin; a handle for another
            // space carries none until it is given one. So does an overlay.
            pin_epoch: None,
            overlay: None,
        }
    }

    /// The same handle, with its writes made under `epoch`, the pin epoch
    /// this node serves the handle's space under. See [`PIN_FENCE_DDL`].
    /// A handle charged to no space checks nothing.
    pub fn with_pin_epoch(&self, epoch: i64) -> Pool {
        Pool {
            pin_epoch: Some(epoch),
            ..self.clone()
        }
    }

    /// The pin epoch this handle writes under, if it was given one.
    pub fn pin_epoch(&self) -> Option<i64> {
        self.pin_epoch
    }

    /// The same handle, with its writes running `overlay` (increment 11a):
    /// the extra columns and guards of a tenant moving between versions.
    /// Untyped; callers use `ordo_exec::PoolOverlay::with_overlay`.
    pub fn with_overlay_any(&self, overlay: Option<Arc<dyn std::any::Any + Send + Sync>>) -> Pool {
        Pool {
            overlay,
            ..self.clone()
        }
    }

    /// The move overlay this handle's writes run, if any. Untyped; callers
    /// use `ordo_exec::PoolOverlay::overlay`.
    pub fn overlay_any(&self) -> Option<&Arc<dyn std::any::Any + Send + Sync>> {
        self.overlay.as_ref()
    }

    /// A handle onto the same pool for a walker that touches each tenant
    /// once (a boot pass, a catch-up sweep, a deploy).
    ///
    /// **Why it exists.** A pool keeps the connection it used until
    /// `ORDO_PG_IDLE_SECS` passes, which is right for a tenant being served
    /// and wrong for a walk over every tenant: a walk of 121 tenants left 121
    /// connections open together. A sweeping handle closes its connection at
    /// the end of each checkout, and takes a permit from `gate` before each
    /// checkout's slot of the pool, until it has its connection, so however
    /// many walkers run, at most the gate's size dial at once, and a walker
    /// waiting on the gate holds no slot. The rest of the pool, and every
    /// other handle, is unchanged.
    pub fn sweeping(&self, gate: Arc<Semaphore>) -> Pool {
        self.sweeping_for(gate, dial_gate::TENANT_DIAL_WAIT_DEFAULT)
    }

    /// [`Pool::sweeping`], giving up on the gate after `wait` with
    /// [`PoolError::DialWaitExceeded`] ([`dial_gate::TENANT_DIAL_WAIT_MS_ENV`]).
    pub fn sweeping_for(&self, gate: Arc<Semaphore>, wait: Duration) -> Pool {
        Pool {
            shared: self.shared.clone(),
            observer: self.observer.clone(),
            space: self.space.clone(),
            sweep: Some(gate),
            sweep_wait: wait,
            label: self.label.clone(),
            pin_epoch: self.pin_epoch,
            overlay: self.overlay.clone(),
        }
    }

    /// Keep a record of who holds this pool's connections, and on every
    /// checkout refused as busy hand it to `report`, at most once per
    /// [`holders::REPORT_EVERY`]. For a small pool every caller depends on,
    /// such as the door's store pool, so that a refusal
    /// names the store holding the connection, for how long, and whether it
    /// is dialling or holding it. Set once; a second call changes nothing.
    ///
    /// The pool's connections are dialled from then on with
    /// `application_name` `ordo: <name>`, and the idle ones are closed so
    /// the next checkout dials one that carries it: a snapshot of
    /// `pg_stat_activity` taken at a refusal can then pick this pool's
    /// backends out ([`incident`]).
    pub fn track_holders(&self, name: &str, report: holders::BusyReport) {
        let _ = self
            .shared
            .holders
            .set(Arc::new(holders::Holders::new(name.to_string(), report)));
        let _ = self
            .shared
            .application_name
            .set(incident::application_name(name));
        if let Ok(mut idle) = self.shared.idle.try_lock() {
            idle.clear();
        }
    }

    /// The `application_name` this pool's connections carry, when
    /// [`Pool::track_holders`] named it.
    pub fn application_name(&self) -> Option<&str> {
        self.shared.application_name.get().map(String::as_str)
    }

    /// A handle whose checkouts are recorded as `label` on a pool that
    /// tracks its holders. The same connections and bound.
    pub fn labelled(&self, label: &str) -> Pool {
        Pool {
            label: Some(Arc::from(label)),
            ..self.clone()
        }
    }

    /// Who holds this pool's connections now, longest first. Empty on a
    /// pool that does not track its holders.
    pub fn holders(&self) -> Vec<holders::Holder> {
        self.shared
            .holders
            .get()
            .map(|h| h.snapshot())
            .unwrap_or_default()
    }

    /// Close every connection this pool is holding idle. Checkouts still
    /// work: the next one dials again.
    pub async fn close_idle(&self) {
        self.shared.idle.lock().await.clear();
    }

    /// Return `client` to the idle list, unless this is a sweeping handle,
    /// which lets the socket close.
    async fn give_back(&self, client: Client, permit: &Permit) {
        if self.sweep.is_none() {
            self.shared.give_back(client, permit.origin.clone()).await;
        }
    }

    /// The space this handle's checkouts are charged to, if any.
    pub fn charged_space(&self) -> Option<&str> {
        self.space.as_deref()
    }

    /// Whether `other` hands out the same connections, whatever space either
    /// is charged to.
    pub fn same_connections(&self, other: &Pool) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    /// Whether `other` is this handle: the same connections, the same
    /// space, and the same observer.
    ///
    /// Both halves, because an observer is a policy of the handle rather
    /// than of the sockets (see [`Pool::observing`]), so two handles over
    /// one set of connections that report to different places are two
    /// handles. A cached per-space executor asks this to learn whether the
    /// resolver still answers what it answered when the executor was cut.
    pub fn same_handle(&self, other: &Pool) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
            && self.space == other.space
            && self.pin_epoch == other.pin_epoch
            && match (&self.overlay, &other.overlay) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
            && self.sweep.is_some() == other.sweep.is_some()
            && match (&self.observer, &other.observer) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
    }

    /// The configuration this pool dials with.
    ///
    /// For a caller that needs a connection of its own to the same database
    /// rather than one of the pool's, which is what a `LISTEN` session is:
    /// session state that a pooled connection would lose the moment it went
    /// back to the idle list. The password it carries is redacted from the
    /// config's `Debug`.
    pub fn config(&self) -> PoolConfig {
        self.shared.cfg.clone()
    }

    /// Whether two pools reach one database.
    pub fn same_database(&self, other: &Pool) -> bool {
        let (a, b) = (&self.shared.cfg, &other.shared.cfg);
        a.host == b.host && a.port == b.port && a.db == b.db
    }

    /// The observer this handle reports to, if any.
    pub fn observer(&self) -> Option<&dyn crate::metrics::AppendObserver> {
        self.observer.as_deref()
    }

    /// The semaphore holding `space`'s share, minted on first checkout.
    ///
    /// The table is pruned when it grows past [`SPACE_TABLE_PRUNE_AT`],
    /// dropping the entries no checkout holds and none is waiting on. A
    /// deployment serving tens of thousands of spaces would otherwise keep
    /// one semaphore per space it has ever served, and the live population
    /// is bounded by the pool's own size rather than by the tenant count.
    fn space_share(&self, space: &str) -> Arc<Semaphore> {
        let mut table = self.shared.spaces.lock().unwrap_or_else(|p| p.into_inner());
        if table.len() >= SPACE_TABLE_PRUNE_AT && !table.contains_key(space) {
            let max = self.shared.space_max;
            table.retain(|_, s| Arc::strong_count(s) > 1 || s.available_permits() != max);
        }
        table
            .entry(space.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(self.shared.space_max)))
            .clone()
    }

    /// Admission for one checkout: the space's share first, then the pool's
    /// own bound, both inside one [`PoolConfig::acquire_timeout`].
    ///
    /// **The order is the whole mechanism.** A checkout that took the pool's
    /// permit first and then waited on its space's share would be holding a
    /// connection it cannot use while a space that has one waits behind it,
    /// which is the starvation this exists to end wearing a different
    /// shape. Waiting on the space's share costs the pool nothing.
    ///
    /// One budget rather than two, because `acquire_timeout` is a promise
    /// made to the caller: a request must not be able to wait twice as long
    /// as the deployment declared because it queued in two places.
    async fn admit(&self, started: Instant) -> Result<Permit, PoolError> {
        let budget = self.shared.cfg.acquire_timeout;
        let space_permit = match self.space.as_deref() {
            Some(space) if self.shared.space_max < self.shared.cfg.size => {
                let share = self.space_share(space);
                match share.clone().try_acquire_owned() {
                    Ok(p) => Some(p),
                    // At its cap. Everything past here is this space
                    // queueing behind itself, which is the point.
                    Err(_) => {
                        if let Some(o) = self.observer() {
                            o.pool_capped(space);
                        }
                        Some(
                            tokio::time::timeout(
                                budget.saturating_sub(started.elapsed()),
                                share.acquire_owned(),
                            )
                            .await
                            .map_err(|_| self.saturated(PoolError::SpaceSaturated))?
                            .expect("space share semaphore never closes"),
                        )
                    }
                }
            }
            _ => None,
        };
        let global = tokio::time::timeout(
            budget.saturating_sub(started.elapsed()),
            self.shared.permits.clone().acquire_owned(),
        )
        .await
        .map_err(|_| self.saturated(PoolError::Saturated))?
        .expect("pool semaphore never closes");
        Ok(Permit {
            _global: global,
            _space: space_permit,
            origin: Arc::from(""),
            hold: self
                .shared
                .holders
                .get()
                .map(|h| h.enter(self.label.as_ref())),
        })
    }

    /// Report the refusal under the space that was refused, then be the
    /// refusal.
    fn saturated(&self, refusal: PoolError) -> PoolError {
        if let (Some(o), Some(space)) = (self.observer(), self.space.as_deref()) {
            o.pool_saturated(space);
        }
        if let Some(h) = self.shared.holders.get() {
            h.refused(self.label.as_ref());
        }
        refusal
    }

    async fn acquire(&self) -> Result<(Client, Permit), PoolError> {
        // **A sweeping handle queues on the node's gate before it takes a
        // slot of this pool**, and gives the gate back once it has its
        // connection. The other order held a slot of this tenant's pool
        // while waiting behind every other walker's dials, so a request or
        // another walker on this tenant was refused `Saturated` for a queue
        // that had nothing to do with it. This order is safe: the gate is
        // held for at most the acquire budget and one dial, and nothing
        // waits on the gate while holding a slot. The wait on the gate is
        // outside the acquire budget, because a walker is background work
        // that should wait its turn. It has its own limit,
        // `ORDO_PG_TENANT_DIAL_WAIT_MS`, after which the step fails.
        let gate = match &self.sweep {
            Some(g) => Some(dial_gate::wait_for_dial_gate(g, self.sweep_wait).await?),
            None => None,
        };
        let started = Instant::now();
        let permit = self.admit(started).await?;
        if let (Some(o), Some(space)) = (self.observer(), self.space.as_deref()) {
            o.pool_wait(space, started.elapsed().as_secs_f64());
        }
        let mut permit = permit;
        let existing = self.shared.idle.lock().await.pop();
        let client = match existing {
            Some((c, _, origin)) if !c.is_closed() => {
                permit.origin = origin;
                c
            }
            // Health at checkout: a dead (or discarded) connection is
            // replaced here, where the caller is already paying latency.
            // Its socket task is spawned on the runtime this runs on, which
            // is recorded with it.
            _ => {
                let c = dial_named(
                    &self.shared.cfg,
                    self.shared.limits.statement_timeout,
                    self.application_name(),
                )
                .await?;
                permit.origin = Arc::from(holders::here());
                c
            }
        };
        drop(gate);
        if let Some(h) = &permit.hold {
            h.holding(&permit.origin);
        }
        Ok((client, permit))
    }

    /// One-shot text-protocol query on a pooled connection.
    pub async fn rows(&self, sql: &str) -> Result<Vec<TextRow>, PoolError> {
        let (client, permit) = self.acquire().await?;
        permit.statement(sql);
        let out = simple_rows(&client, sql).await;
        permit.answered();
        self.give_back(client, &permit).await;
        out
    }

    /// Whether the table `name` exists, resolved on the search path.
    /// See [`table_exists_sql`] for why it is asked this way.
    pub async fn table_exists(&self, name: &str) -> Result<bool, PoolError> {
        Ok(first_is_true(
            &self.rows(&table_exists_sql(None, name)).await?,
        ))
    }

    /// **The pin fence of `space`** in this database ([`PIN_FENCE_DDL`]).
    /// `None` when nothing raised one here.
    pub async fn pin_fence(&self, space: &str) -> Result<Option<i64>, PoolError> {
        match self
            .rows(&format!(
                "SELECT \"epoch\" FROM \"$pin_fence\" WHERE \"space\" = {}",
                sql_lit(space)
            ))
            .await
        {
            Ok(r) => Ok(r
                .first()
                .and_then(|r| r.first().cloned().flatten())
                .and_then(|e| e.parse().ok())),
            Err(e) if e.is_missing_table() => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Whether the table `name` exists in the Postgres schema `schema`.
    pub async fn table_exists_in(&self, schema: &str, name: &str) -> Result<bool, PoolError> {
        Ok(first_is_true(
            &self.rows(&table_exists_sql(Some(schema), name)).await?,
        ))
    }

    /// `statements` in order on ONE pooled connection, each as its own
    /// query. The rows of the last one come back.
    ///
    /// For a statement that may not run inside a transaction block and
    /// still needs a session setting in force: `CREATE INDEX CONCURRENTLY`
    /// under `SET lock_timeout`. Several statements in one [`Pool::rows`]
    /// string run as one implicit transaction, which that statement
    /// refuses, and a `SET` sent through a second `rows` call lands on
    /// whichever connection the pool hands out next.
    ///
    /// The connection returns to the pool only when every statement
    /// succeeded, so the caller's last statement is the `RESET` that undoes
    /// the first. A failure drops the connection instead, and with it the
    /// setting: a session setting never outlives this call on a pooled
    /// socket.
    pub async fn rows_in_session(&self, statements: &[&str]) -> Result<Vec<TextRow>, PoolError> {
        let (client, permit) = self.acquire().await?;
        let mut out = Vec::new();
        for sql in statements {
            // `?` drops `client`: its socket closes and the pool dials a
            // fresh one at the next checkout.
            permit.statement(sql);
            out = simple_rows(&client, sql).await?;
            permit.answered();
        }
        self.give_back(client, &permit).await;
        Ok(out)
    }

    /// Begin a transaction on a dedicated connection. Statements run
    /// through the returned guard; [`TxConn::commit`] returns the
    /// connection to the pool, drop-without-commit discards it (the
    /// server aborts the open transaction when the socket closes).
    ///
    /// This is the addressed-write level (READ COMMITTED), stated rather
    /// than inherited: a bare `BEGIN` picks up whatever
    /// `default_transaction_isolation` happens to be, and an isolation
    /// level the spec pins must not depend on a server setting — the same
    /// discipline `standard_conforming_strings` gets in [`PoolConfig::pg`].
    pub async fn begin(&self) -> Result<TxConn, PoolError> {
        self.begin_for(OpClass::AddressedWrite).await
    }

    /// Begin at the level `implementation.md` pins for this class of work.
    pub async fn begin_for(&self, class: OpClass) -> Result<TxConn, PoolError> {
        let (client, permit) = self.acquire().await?;
        permit.statement(class.begin_stmt());
        simple_rows(&client, class.begin_stmt()).await?;
        permit.answered();
        Ok(TxConn {
            client: Some(client),
            pool: self.clone(),
            _permit: permit,
        })
    }

    /// Run a unit of work at its pinned isolation, retrying the **whole
    /// unit** on a serialization failure.
    ///
    /// The boundary is deliberate. `implementation.md` names three
    /// properties that make re-executing a command group safe, and each one
    /// is a property of this shape rather than a hope:
    ///
    /// - **Triggers and invalidations fire on commit.** They are enqueued
    ///   inside the transaction ([`TxConn::enqueue`], `pg_notify`), so an
    ///   aborted attempt fires nothing and leaves nothing to compensate.
    /// - **The idempotency record is written in the same transaction as the
    ///   group.** A retried attempt re-reads the journal from scratch inside
    ///   its own transaction, so it cannot consume its key twice.
    /// - **The chain append happens once, for the attempt that commits.**
    ///   It is inside the transaction too, so an aborted attempt's link
    ///   rolls back with the effect it described.
    ///
    /// `body` therefore receives a *fresh* transaction each attempt and
    /// must build everything it needs inside it. It returns the transaction
    /// back so that **commit is ours**: SSI reports most conflicts at
    /// `COMMIT`, and a helper that let the body commit would miss exactly
    /// the failures it exists to retry.
    pub async fn retrying<F, Fut, T>(&self, class: OpClass, mut body: F) -> Result<T, PoolError>
    where
        F: FnMut(TxConn) -> Fut,
        Fut: std::future::Future<Output = Result<(T, TxConn), PoolError>>,
    {
        let attempts = self.write_attempts();
        let space = self.space.as_deref().unwrap_or("").to_string();
        let mut last = None;
        for attempt in 1..=attempts {
            let tx = self.begin_for(class).await?;
            match body(tx).await {
                Ok((value, tx)) => match tx.commit().await {
                    Ok(()) => return Ok(value),
                    Err(e) if class.retryable() && e.is_retryable() => last = Some(e),
                    Err(e) => return Err(e),
                },
                // The transaction is dropped by `body`'s error path, which
                // closes its socket and aborts it server-side.
                Err(e) if class.retryable() && e.is_retryable() => last = Some(e),
                Err(e) => return Err(e),
            }
            self.lost_race(&space, attempt, attempts).await;
        }
        Err(PoolError::exhausted(attempts, last))
    }

    /// The limits this pool was opened with.
    pub fn limits(&self) -> PoolLimits {
        self.shared.limits
    }

    /// [`PoolLimits::statement_timeout`]: `None` for no bound.
    pub fn statement_timeout(&self) -> Option<Duration> {
        self.shared.limits.statement_timeout
    }

    /// Every try a serializable write gets: the first, plus
    /// [`PoolLimits::write_retries`].
    pub fn write_attempts(&self) -> u32 {
        self.shared.limits.write_retries.saturating_add(1)
    }

    /// Try `attempt` of `attempts` lost a serialization race: report it,
    /// and pause before the next try when there is one.
    pub async fn lost_race(&self, space: &str, attempt: u32, attempts: u32) {
        if let Some(o) = self.observer() {
            o.write_conflict(space);
        }
        if attempt < attempts {
            backoff(attempt, self.shared.limits.write_retry_max).await;
        }
    }
}

/// Whether try `attempt` of `attempts` takes its turn alone
/// (`ordo_exec`'s `turn::open` says beside whom): from the third try, and always the last try
/// when there is more than one. Two lost tries is the point where losing
/// again is no longer bad luck: the writes beside it keep winning
/// (writes during a seal, Reported fix 2026-11-24). A first try never
/// waits for anyone.
pub fn runs_alone(attempt: u32, attempts: u32) -> bool {
    attempt > 1 && (attempt >= 3 || attempt == attempts)
}

/// The first pause window, doubled on each try after it. It is the scale of
/// one short write transaction, so the first retry spreads writers over a
/// few of them.
const BACKOFF_UNIT: Duration = Duration::from_millis(4);

/// The pause after try `attempt` lost: exponential backoff with full
/// jitter, a random time from zero to `min(max, 4 ms * 2^attempt)`.
///
/// Without the jitter two conflicting writers re-collide in lockstep, which
/// turns a retry budget into a countdown to failure rather than a way of
/// succeeding. The draw is from the operating system's random source. The
/// clock's sub-millisecond noise used before is the same for writers in one
/// process that lost the same race at the same instant, which is exactly
/// the case jitter is for (coverage run 39197274294).
async fn backoff(attempt: u32, max: Duration) {
    tokio::time::sleep(backoff_pause(attempt, max, random_u64())).await;
}

/// [`backoff`]'s arithmetic, with the random draw passed in.
fn backoff_pause(attempt: u32, max: Duration, draw: u64) -> Duration {
    let window = BACKOFF_UNIT
        .saturating_mul(1u32 << attempt.min(16))
        .min(max);
    let micros = u64::try_from(window.as_micros()).unwrap_or(u64::MAX);
    Duration::from_micros(draw % micros.saturating_add(1))
}

/// A random number from the operating system. When that fails, the clock's
/// noise, which still differs between processes.
pub fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    match getrandom::getrandom(&mut b) {
        Ok(()) => u64::from_le_bytes(b),
        Err(_) => std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| u64::from(d.subsec_nanos()))
            .unwrap_or(0),
    }
}

/// The one "does this table exist?" query, behind [`Pool::table_exists`],
/// [`Pool::table_exists_in`] and [`TxConn::table_exists`].
///
/// Asked with `to_regclass` rather than by reading the table and matching
/// the error: a table that does not exist is a state (a deployment not yet
/// applied, a tier never set up), and a table that exists and will not read
/// is a failure and stays one. `to_regclass` answers NULL for a missing
/// name instead of raising, so the question cannot abort a transaction.
fn table_exists_sql(schema: Option<&str>, name: &str) -> String {
    let qualified = match schema {
        Some(s) => format!("{}.{}", ordo_schema::ddl::q(s), ordo_schema::ddl::q(name)),
        None => ordo_schema::ddl::q(name),
    };
    format!("SELECT to_regclass({}) IS NOT NULL", sql_lit(&qualified))
}

/// The first cell of `rows` read as a boolean the text protocol sent.
fn first_is_true(rows: &[TextRow]) -> bool {
    matches!(
        rows.first()
            .and_then(|r| r.first())
            .and_then(|c| c.as_deref()),
        Some("t") | Some("true")
    )
}

async fn simple_rows(client: &Client, sql: &str) -> Result<Vec<TextRow>, PoolError> {
    let msgs = client.simple_query(sql).await.map_err(|e| {
        // The driver's Display is "db error"; the server's message is in
        // the source. Swallowing it turns every failure into a shrug. The
        // SQLSTATE picks the variant (`PoolError::from_driver`), and the
        // driver error itself is kept as the cause.
        let detail = std::error::Error::source(&e)
            .map(|s| s.to_string())
            .unwrap_or_else(|| e.to_string());
        PoolError::from_driver(e, detail)
    })?;
    Ok(msgs
        .into_iter()
        .filter_map(|m| match m {
            SimpleQueryMessage::Row(r) => Some(
                (0..r.len())
                    .map(|i| r.get(i).map(String::from))
                    .collect::<TextRow>(),
            ),
            _ => None,
        })
        .collect())
}

/// An open transaction owning its connection.
pub struct TxConn {
    client: Option<Client>,
    pool: Pool,
    _permit: Permit,
}

/// Ends the statement a transaction is in, from outside it
/// ([`TxConn::canceller`]).
pub struct Canceller {
    token: tokio_postgres::CancelToken,
    cfg: PoolConfig,
}

/// How long a cancel may take to reach the database.
const CANCEL_WITHIN: Duration = Duration::from_secs(2);

impl Canceller {
    /// Ask the database to end the statement in flight. It goes over a socket
    /// of its own, so a full pool does not stop it. The answer says only that
    /// it was sent: it can arrive when no statement is in flight, and then
    /// ends none, or the next one. So send it again until the statement has
    /// ended, and do not give the connection back to the pool afterwards.
    pub async fn cancel(&self) -> Result<(), PoolError> {
        let tls = tls::Dialling::of(&self.cfg)?.connector();
        // On the heap, as a dial is: it makes a handshake of its own.
        let sent = Box::pin(self.token.cancel_query(tls));
        match tokio::time::timeout(CANCEL_WITHIN, sent).await {
            Ok(sent) => sent.map_err(driver_error),
            Err(_) => Err(PoolError::db(format!(
                "a cancel did not reach the database within {} s",
                CANCEL_WITHIN.as_secs()
            ))),
        }
    }
}

/// How a transaction ended, asked of the database afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Committed,
    /// Nothing of it is there, or ever will be.
    Aborted,
    InProgress,
    /// It ended too long ago for the database to say how.
    Forgotten,
}

impl Pool {
    /// How the transaction `id` ([`TxConn::id`]) ended. A commit that fails
    /// can have been made: the connection went after the database wrote it
    /// and before it answered. What must not be done twice asks this first.
    ///
    /// An id this database has not reached yet is one a failover lost, so it
    /// is [`Outcome::Aborted`].
    pub async fn outcome(&self, id: &str) -> Result<Outcome, PoolError> {
        let id = sql_lit(id);
        let rows = self
            .rows(&format!(
                "SELECT CASE WHEN {id}::xid8 > pg_current_xact_id() THEN 'aborted' \
                 ELSE pg_xact_status({id}::xid8) END"
            ))
            .await?;
        let said = rows.into_iter().next().and_then(|r| r.into_iter().next());
        Ok(match said.flatten().as_deref() {
            Some("committed") => Outcome::Committed,
            Some("aborted") => Outcome::Aborted,
            Some(_) => Outcome::InProgress,
            None => Outcome::Forgotten,
        })
    }
}

impl TxConn {
    /// What ends a statement of this transaction while something else waits
    /// for it.
    pub fn canceller(&self) -> Canceller {
        Canceller {
            token: self
                .client
                .as_ref()
                .expect("live until consumed")
                .cancel_token(),
            cfg: self.pool.config(),
        }
    }

    /// The handle this transaction was begun on: its observer, its space.
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    pub async fn rows(&self, sql: &str) -> Result<Vec<TextRow>, PoolError> {
        self._permit.statement(sql);
        let out = simple_rows(self.client.as_ref().expect("live until consumed"), sql).await;
        self._permit.answered();
        out
    }

    /// This transaction's id, for [`Pool::outcome`] when its commit fails.
    pub async fn id(&self) -> Result<String, PoolError> {
        let rows = self.rows("SELECT pg_current_xact_id()::text").await?;
        let id = rows.into_iter().next().and_then(|r| r.into_iter().next());
        id.flatten()
            .ok_or_else(|| PoolError::db("the transaction has no id"))
    }

    /// [`Pool::table_exists`] inside this transaction. The lookup cannot
    /// fail on a missing table, so it never aborts the transaction.
    pub async fn table_exists(&self, name: &str) -> Result<bool, PoolError> {
        Ok(first_is_true(
            &self.rows(&table_exists_sql(None, name)).await?,
        ))
    }

    /// Run `work`, statements of this transaction, so that a failure undoes
    /// them alone and the transaction goes on. The outer error is the
    /// transaction's own end.
    pub async fn attempt<T>(
        &self,
        work: impl std::future::Future<Output = Result<T, PoolError>>,
    ) -> Result<Result<T, PoolError>, PoolError> {
        self.rows("SAVEPOINT ordo_attempt").await?;
        let done = work.await;
        if done.is_err() {
            self.rows("ROLLBACK TO SAVEPOINT ordo_attempt").await?;
        }
        self.rows("RELEASE SAVEPOINT ordo_attempt").await?;
        Ok(done)
    }

    /// Commit and return the connection to the pool.
    pub async fn commit(mut self) -> Result<(), PoolError> {
        let client = self.client.take().expect("live until consumed");
        simple_rows(&client, "COMMIT").await?;
        self.pool.give_back(client, &self._permit).await;
        Ok(())
    }

    /// Explicit rollback — same connection-return path as commit. The
    /// implicit path (drop) also aborts, by discarding the connection.
    pub async fn rollback(mut self) -> Result<(), PoolError> {
        let client = self.client.take().expect("live until consumed");
        simple_rows(&client, "ROLLBACK").await?;
        self.pool.give_back(client, &self._permit).await;
        Ok(())
    }
}

// Drop: the client (if still held) is simply dropped — its socket closes,
// the server aborts the transaction, and the permit frees a slot the next
// checkout will re-dial. No async work is smuggled into Drop.

/// The one blessed SQL string literal.
///
/// Public because `ordo plan --against` reads the grant registry's table to
/// count what a deploy revokes, and a second quoter in the CLI would be a
/// second escaping story — the thing `standard_conforming_strings` is pinned
/// to make impossible to get wrong once.
pub fn sql_lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[cfg(test)]
mod table_exists_tests {
    use super::{first_is_true, table_exists_sql};

    #[test]
    fn the_name_is_quoted_and_escaped() {
        assert_eq!(
            table_exists_sql(None, "$places"),
            r#"SELECT to_regclass('"$places"') IS NOT NULL"#
        );
        assert_eq!(
            table_exists_sql(Some("ten'ant"), "a\"b"),
            r#"SELECT to_regclass('"ten''ant"."a""b"') IS NOT NULL"#
        );
    }

    #[test]
    fn only_a_true_first_cell_is_true() {
        let row = |v: Option<&str>| vec![vec![v.map(String::from)]];
        assert!(first_is_true(&row(Some("t"))));
        assert!(first_is_true(&row(Some("true"))));
        assert!(!first_is_true(&row(Some("f"))));
        assert!(!first_is_true(&row(None)));
        assert!(!first_is_true(&[]));
    }
}

#[cfg(test)]
mod backoff_tests {
    use super::*;

    /// The window doubles from 8 ms, stops at the ceiling, and the pause is
    /// anywhere from zero to the window.
    #[test]
    fn the_pause_is_full_jitter_under_the_ceiling() {
        let max = Duration::from_millis(250);
        for (attempt, window) in [(1, 8), (2, 16), (3, 32), (5, 128), (6, 250), (40, 250)] {
            let micros: u64 = window * 1000;
            // The largest draw that fits lands on the window itself; one
            // more wraps to zero.
            assert_eq!(
                backoff_pause(attempt, max, micros),
                Duration::from_millis(window),
                "attempt {attempt}"
            );
            assert_eq!(backoff_pause(attempt, max, micros + 1), Duration::ZERO);
            assert_eq!(backoff_pause(attempt, max, 0), Duration::ZERO);
        }
        assert!(backoff_pause(3, Duration::from_millis(1), u64::MAX) <= Duration::from_millis(1));
    }

    /// Two draws in a row differ: the source is not the clock, which two
    /// writers in one process read alike.
    #[test]
    fn the_draw_is_random() {
        let draws: std::collections::HashSet<u64> = (0..64).map(|_| random_u64()).collect();
        assert!(draws.len() > 60, "{}", draws.len());
    }

    /// A first try never runs alone; from the third try every try does, and
    /// a budget of one retry gives its last try the turn.
    #[test]
    fn a_write_that_lost_twice_runs_alone() {
        let alone = |attempts: u32| -> Vec<bool> {
            (1..=attempts).map(|a| runs_alone(a, attempts)).collect()
        };
        assert_eq!(alone(1), [false]);
        assert_eq!(alone(2), [false, true]);
        assert_eq!(alone(6), [false, false, true, true, true, true]);
    }
}
