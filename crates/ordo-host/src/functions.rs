//! Backend functions in the host (`plan-backend-functions.md` increment 1).
//!
//! - **The code store.** `ordo apply` reads each function's code file and
//!   stores it in `$fncode` by its SHA-256. The program's manifest carries
//!   the hash, so one version of the program is one version of its code, and
//!   an old version's code is still there on a rollback.
//! - **The table.** The serving version's functions, each with its code read
//!   back by hash, its limits and its door spec. Rebuilt when the version
//!   changes.
//! - **The runner.** [`HostFunctions`] is the door's
//!   [`ordo_api::functions::FunctionRunner`]: the pause gate, one run in a
//!   fresh instance ([`ordo_fn::FnHost`]), one `$fnruns` row, and the one
//!   mapping from [`ordo_fn::FnError`] to the door's [`ExecError`].
//!
//! **Who it runs as.** A page call runs as the signed-in person: the door's
//! access check resolved them, and the run is recorded as
//! `function:<name>@<version>` on behalf of that person.
//!
//! **Ops from functions** (increment 4). [`CallerOps`] is the one-call
//! delegation `ctx.op` runs through (ruled 2026-10-08, ask 4: no consent
//! screen; pressing the button is the consent). An op runs only when all of
//! these hold:
//!
//! - the call has not ended ([`CallerOps::end`], called as the run
//!   finishes);
//! - the function's `uses` lists it;
//! - it deletes no row, unless the app developer opened it with
//!   `ORDO_DELEGABLE_OPS`, as for every delegated caller;
//! - the tenant is not paused, unless the op is `nopause`;
//! - the person may call it themselves: the op door's own steps, through
//!   [`ordo_api::functions::CallerDoor`], with `$caller` set to them.
//!
//! So the function reaches `uses` intersected with what the person can do,
//! and never more. Each write lands in the chain as
//! `agent:function:<name>@<version> on behalf of user:<id>`: the existing
//! delegation form, so a chain written now reads in any earlier Ordo.
//!
//! **Ops from a triggered function** (increment 5). No person is calling, so
//! there is no delegation. [`WokenOps`] runs each op by a routine's rules,
//! through the routine's own path ([`crate::woken::run_used_op`]): guards
//! pass, and a change run reaches only the rows of the change unless the
//! function is `unguarded`. Each write lands as `function:<name>@<version>`.
//!
//! **Files in** (increment 2). A `$file: blob` argument is a handle from
//! the blob door. [`CallerBlobs`] reads it through the blob door's own
//! port ([`BlobPort`]) as that same person: the row guard runs, and a file
//! they may not see is `not_found`. The door already checked
//! `std.$blob.get` before the call reached here.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::future::BoxFuture;
use ordo_api::blob::{BlobPort, BlobRequest, BlobVerb};
use ordo_api::functions::{CallerDoor, FnInvocation, FunctionRunner, FN_BODY_BYTES_ENV};
use ordo_api::spec::{
    ExecError, NotSyncable, OpCost, OpKind, OpSpec, ParamSpec, ParamTy, RefineTier, Syncability,
};
use ordo_api::ErrorCode;
use ordo_exec::{sql_lit, Pool, PoolError};
use ordo_fault::{StoreFault, Words};
use ordo_fn::{
    BlobError, FnBlob, FnBlobs, FnCall, FnError, FnFetch, FnHost, FnOpAnswer, FnOps, HostConfig,
    Limits, NoBlobs, NoOps, OpError, Scrub, Wake, BLOB_BYTES_ENV,
};
use ordo_schema::Schema;
use ordo_syntax::{FunctionDecl, ScalarTy};
use serde_json::Value;

use crate::settings_declared::TRIGGERS_BUSY_WAIT;
use crate::spaces::Spaces;

pub use crate::fn_runs::tables::{ensure_tables, FUNCTIONS_DDL};

/// The largest code file `ordo apply` stores (§9).
pub const MAX_CODE_BYTES: usize = 20 * 1024 * 1024;

/// Stores one code file by its hash. Idempotent: the same bytes under the
/// same hash are already there. A database failure keeps its class and
/// error (`ordo_exec::store_fault`).
pub async fn store_code(pool: &Pool, code: &[u8]) -> Result<String, ordo_fault::StoreFault> {
    if code.len() > MAX_CODE_BYTES {
        return Err(format!(
            "a function's code is {} bytes, over the limit of {MAX_CODE_BYTES}",
            code.len()
        )
        .into());
    }
    let text = std::str::from_utf8(code).map_err(|_| {
        ordo_fault::StoreFault::from(
            "a function's code is not UTF-8 text: bundle it as one ES module",
        )
    })?;
    let hash = ordo_plan::artifact::code_hash(code);
    ensure_tables(pool).await.map_err(ordo_exec::store_fault)?;
    pool.rows(&format!(
        "INSERT INTO \"$fncode\" (\"hash\", \"code\", \"size\", \"stored_at\") \
         VALUES ({}, {}, {}, {}) ON CONFLICT (\"hash\") DO NOTHING",
        sql_lit(&hash),
        sql_lit(text),
        code.len(),
        now_secs()
    ))
    .await
    .map_err(ordo_exec::store_fault)?;
    Ok(hash)
}

/// One code file by hash.
pub async fn load_code(pool: &Pool, hash: &str) -> Result<Option<Vec<u8>>, PoolError> {
    let rows = pool
        .rows(&format!(
            "SELECT \"code\" FROM \"$fncode\" WHERE \"hash\" = {}",
            sql_lit(hash)
        ))
        .await?;
    Ok(rows
        .into_iter()
        .next()
        .and_then(|r| r.into_iter().next().flatten())
        .map(String::into_bytes))
}

/// One function the serving version declares.
#[derive(Clone)]
pub struct FnEntry {
    pub decl: FunctionDecl,
    /// The program version it belongs to.
    pub version: String,
    pub code_hash: String,
    pub code: Arc<[u8]>,
    pub spec: OpSpec,
}

impl FnEntry {
    /// Its limits: the declaration's, over the defaults.
    pub fn limits(&self) -> Limits {
        let mut l = Limits::default();
        if let Some(ms) = self.decl.limits.wall_ms {
            l.wall = Duration::from_millis(ms);
        }
        if let Some(ms) = self.decl.limits.cpu_ms {
            l.cpu = Duration::from_millis(ms);
        }
        if let Some(b) = self.decl.limits.memory_bytes {
            l.memory_bytes = b as usize;
        }
        l
    }
}

/// The serving version's functions, by name.
#[derive(Clone, Default)]
pub struct FnTable {
    pub by_name: BTreeMap<String, FnEntry>,
}

/// The boot log line for a function whose limit is over a ceiling lowered
/// since its version was accepted.
fn held_line(function: &str, version: &str, why: &str) -> String {
    format!(
        "function `{function}` of version {version} is held under this deployment's ceiling: {why}"
    )
}

impl FnTable {
    /// Builds the table from the compiled schema, the stored artifact
    /// document (which holds each code hash) and the code by hash.
    pub fn build(
        schema: &Schema,
        doc: &Value,
        version: &str,
        code: &BTreeMap<String, Vec<u8>>,
        ceilings: &ordo_schema::function::FnCeilings,
        accepting: bool,
    ) -> Result<FnTable, String> {
        let mut by_name = BTreeMap::new();
        for f in &schema.functions {
            // The one limit check (`ordo check` runs it too), against this
            // deployment's ceilings. A version being accepted (`accepting`:
            // apply and the release check) is refused when no ceiling
            // allows a limit, naming the setting to raise. A version
            // already accepted loads either way: a ceiling lowered since
            // holds the function under it when it runs
            // (`Limits::within`), and the log says so.
            if let Err(e) = ordo_schema::function::check_limits(f, ceilings) {
                if accepting {
                    return Err(e.message);
                }
                eprintln!("{}", held_line(&f.name.name, version, &e.message));
            }
            let hash = code_hash_in(doc, &f.name.name).ok_or_else(|| {
                format!(
                    "function `{}` has no code hash in version {version}: apply it with \
                     `ordo apply`, which reads its code file",
                    f.name.name
                )
            })?;
            let bytes = code.get(&hash).ok_or_else(|| {
                format!(
                    "function `{}`: code {hash} is not in `$fncode`",
                    f.name.name
                )
            })?;
            by_name.insert(
                f.name.name.clone(),
                FnEntry {
                    spec: door_spec(f, version, &hash),
                    decl: f.clone(),
                    version: version.to_string(),
                    code_hash: hash,
                    code: Arc::from(bytes.as_slice()),
                },
            );
        }
        Ok(FnTable { by_name })
    }

    /// [`Self::build`], reading the code from `$fncode`. A failure is the
    /// store's, its class kept (AGENTS.md rule 9): a busy `$fncode` stays
    /// busy, and stored code that does not build is a broken store.
    pub async fn load(
        pool: &Pool,
        schema: &Schema,
        doc: &Value,
        version: &str,
        ceilings: &ordo_schema::function::FnCeilings,
    ) -> Result<FnTable, StoreFault> {
        if schema.functions.is_empty() {
            return Ok(FnTable::default());
        }
        ensure_tables(pool).await.map_err(ordo_exec::store_fault)?;
        let mut code = BTreeMap::new();
        for f in &schema.functions {
            if let Some(h) = code_hash_in(doc, &f.name.name) {
                if let Some(bytes) = load_code(pool, &h).await.map_err(ordo_exec::store_fault)? {
                    code.insert(h, bytes);
                }
            }
        }
        FnTable::build(schema, doc, version, &code, ceilings, false)
            .map_err(StoreFault::unavailable)
    }
}

/// A backfill's function table that could not be read: a busy store is
/// asked again with backoff (`busy`), anything else stops the fill.
fn fill_failure(f: StoreFault) -> crate::backfill::FunctionFailure {
    if f.is_busy() {
        crate::backfill::FunctionFailure::Transient {
            class: "busy".into(),
            message: f.to_string(),
        }
    } else {
        crate::backfill::FunctionFailure::Unavailable(f.to_string())
    }
}

fn code_hash_in(doc: &Value, name: &str) -> Option<String> {
    doc["functions"]
        .as_array()?
        .iter()
        .find(|f| f["name"] == name)?["code_hash"]
        .as_str()
        .map(str::to_string)
}

/// The door's view of a function: a write (so `POST`), typed like an op.
fn door_spec(f: &FunctionDecl, version: &str, code_hash: &str) -> OpSpec {
    let params = f
        .params
        .iter()
        .filter_map(|p| {
            Some(ParamSpec {
                name: p.name.name.clone(),
                // A function takes a file's handle; an op never does
                // (`crate::param_ty_of`'s `None`).
                ty: match p.ty {
                    ScalarTy::Blob => ParamTy::Blob,
                    _ => crate::param_ty_of(p)?,
                },
                required: p.default.is_none(),
                bounds: None,
            })
        })
        .collect();
    let short = code_hash.trim_start_matches("sha256:");
    OpSpec {
        name: f.name.name.clone(),
        version_hash: format!("{version}.{}", &short[..short.len().min(16)]),
        kind: OpKind::Write,
        params,
        output_fields: Vec::new(),
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(NotSyncable::NoAnchor),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    }
}

/// What scrubs one call's log lines and error messages: a scrubber made
/// for the call, from the values of the secrets the function declares.
#[async_trait::async_trait]
pub trait CallScrub: Send + Sync {
    async fn for_call(&self, space: &str, secrets: &[String]) -> Arc<dyn Scrub>;
}

/// Scrubs nothing. For a host that holds no secrets, and for tests.
pub struct NoCallScrub;

#[async_trait::async_trait]
impl CallScrub for NoCallScrub {
    async fn for_call(&self, _space: &str, _secrets: &[String]) -> Arc<dyn Scrub> {
        Arc::new(ordo_fn::NoScrub)
    }
}

/// Replaces each held value with `[secret]`.
pub struct ValueScrub {
    values: Vec<String>,
}

impl ValueScrub {
    /// Values shorter than 4 bytes are not held: replacing them would
    /// shred ordinary text and hide nothing worth hiding.
    pub fn new(values: Vec<String>) -> ValueScrub {
        let mut values: Vec<String> = values.into_iter().filter(|v| v.len() >= 4).collect();
        // Longest first, so a value that contains another is replaced whole.
        values.sort_by_key(|v| std::cmp::Reverse(v.len()));
        ValueScrub { values }
    }
}

impl Scrub for ValueScrub {
    fn scrub(&self, _space: &str, text: &str) -> String {
        let mut out = text.to_owned();
        for v in &self.values {
            if out.contains(v.as_str()) {
                out = out.replace(v.as_str(), "[secret]");
            }
        }
        out
    }
}

#[cfg(test)]
mod scrub_tests {
    use super::ValueScrub;
    use ordo_fn::Scrub;

    #[test]
    fn every_held_value_is_replaced_and_short_ones_are_not_held() {
        let s = ValueScrub::new(vec![
            "sk-abcdef".into(),
            "sk-abcdef-long".into(),
            "ab".into(),
        ]);
        assert_eq!(
            s.scrub("acme", "a sk-abcdef-long and sk-abcdef, ab"),
            "a [secret] and [secret], ab"
        );
    }
}

/// Where the compiled function engine is kept between starts.
pub const ENGINE_CACHE_ENV: &str = "ORDO_FN_CACHE_DIR";

/// `ORDO_FN_CACHE_DIR`, read through `get`.
///
/// - `off`: no cache; every start compiles the engine (about a second).
/// - an absolute path: that directory. Ordo makes it with mode 0700 and
///   uses it only while this user owns it and no one else can write to it.
/// - unset: `$XDG_CACHE_HOME/ordo/fn`, else `$HOME/.cache/ordo/fn`, else
///   no cache.
///
/// A relative path refuses the boot: where compiled code is loaded from
/// should not depend on the directory the binary was started in.
pub fn engine_cache_from_vars(
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<std::path::PathBuf>, (&'static str, String)> {
    use std::path::PathBuf;
    let absolute = |v: Option<String>| {
        v.map(|s| PathBuf::from(s.trim()))
            .filter(|p| p.is_absolute())
    };
    match get(ENGINE_CACHE_ENV).map(|v| v.trim().to_owned()) {
        Some(v) if v.eq_ignore_ascii_case("off") => Ok(None),
        Some(v) => {
            let p = PathBuf::from(&v);
            if p.is_absolute() {
                Ok(Some(p))
            } else {
                Err((
                    ENGINE_CACHE_ENV,
                    format!(
                        "`{v}` is not an absolute path; set an absolute directory, or `off` \
                         to compile the function engine at every start"
                    ),
                ))
            }
        }
        None => Ok(absolute(get("XDG_CACHE_HOME"))
            .or_else(|| absolute(get("HOME")).map(|h| h.join(".cache")))
            .map(|base| base.join("ordo").join("fn"))),
    }
}

#[cfg(test)]
mod engine_cache_tests {
    use super::engine_cache_from_vars;
    use std::path::PathBuf;

    fn read(vars: &[(&str, &str)]) -> Result<Option<PathBuf>, (&'static str, String)> {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        engine_cache_from_vars(&move |k| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()))
    }

    #[test]
    fn the_cache_directory_has_a_default_and_can_be_turned_off() {
        assert_eq!(
            read(&[("HOME", "/home/ordo")]).unwrap(),
            Some(PathBuf::from("/home/ordo/.cache/ordo/fn"))
        );
        assert_eq!(
            read(&[("HOME", "/home/ordo"), ("XDG_CACHE_HOME", "/var/cache/me")]).unwrap(),
            Some(PathBuf::from("/var/cache/me/ordo/fn"))
        );
        assert_eq!(read(&[]).unwrap(), None);
        assert_eq!(read(&[("HOME", "relative")]).unwrap(), None);
        assert_eq!(
            read(&[("HOME", "/home/ordo"), ("ORDO_FN_CACHE_DIR", "off")]).unwrap(),
            None
        );
        assert_eq!(
            read(&[("ORDO_FN_CACHE_DIR", "/var/cache/ordo-fn")]).unwrap(),
            Some(PathBuf::from("/var/cache/ordo-fn"))
        );
        let (var, detail) = read(&[("ORDO_FN_CACHE_DIR", "cache")]).unwrap_err();
        assert_eq!(var, "ORDO_FN_CACHE_DIR");
        assert!(detail.contains("absolute"), "{detail}");
    }
}

/// The three settings of increment 2, read at boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FnSettings {
    /// `ORDO_FN_BODY_BYTES`: the largest body `POST /fn/<name>` reads.
    pub body_bytes: usize,
    /// `ORDO_FN_BLOB_BYTES`: bytes one call may read through `ctx.blob`.
    pub blob_bytes: u64,
    /// `ORDO_FN_FETCH_BODY_BYTES`: the largest body one `fetch` sends.
    pub fetch_body_bytes: usize,
    /// `ORDO_FN_LOG_BLOCKED`: whether a blocked outbound call also goes to
    /// the security log. On by default. The run's own record keeps it
    /// either way.
    pub log_blocked: bool,
    /// `ORDO_FN_FETCHES`: outbound calls one call may make.
    pub fetches: u32,
    /// `ORDO_FN_FETCHES_CEILING`: the most `ORDO_FN_FETCHES` may be, and
    /// what a function's own value would be held to.
    pub fetches_ceiling: u32,
    /// `ORDO_FN_MEMORY_BYTES`: memory a function gets without a `limit`.
    pub memory_bytes: u64,
    /// `ORDO_FN_MEMORY_CEILING_BYTES`: what a function's own `limit` is
    /// held to.
    pub memory_ceiling_bytes: u64,
    /// `ORDO_FN_CPU_SECS`: CPU time a function gets without a `limit`.
    pub cpu_secs: u64,
    /// `ORDO_FN_CPU_CEILING_SECS`.
    pub cpu_ceiling_secs: u64,
    /// `ORDO_FN_WALL_SECS`: wall time a function gets without a `limit`.
    pub wall_secs: u64,
    /// `ORDO_FN_TRIGGER_WALL_SECS`: the same, for a function a schedule or
    /// a change wakes (`plan-backend-functions.md` §9).
    pub trigger_wall_secs: u64,
    /// `ORDO_FN_WALL_CEILING_SECS`.
    pub wall_ceiling_secs: u64,
    /// `ORDO_FN_PER_TENANT`: the most calls at once for 1 tenant on this
    /// replica. `None` when unset: as many as the replica may run.
    pub per_tenant: Option<usize>,
    /// `ORDO_FN_PER_REPLICA`: calls at once on this replica.
    pub per_replica: usize,
    /// `ORDO_TRIGGERS_BUSY_WAIT_SECS`: how long a run its trigger woke waits
    /// for a slot here before it is put back.
    pub slot_wait: Duration,
}

/// A function's memory, CPU and wall time, by default and at most (owner,
/// 2026-12-24: a number is a setting). The ceilings may be raised to the
/// caps in `ordo_schema::function` (`CAP_*`). A `limit` over the ceiling
/// is refused at apply (`FnTable::build`), naming the setting.
pub const MEMORY_ENV: &str = "ORDO_FN_MEMORY_BYTES";
pub const MEMORY_CEILING_ENV: &str = "ORDO_FN_MEMORY_CEILING_BYTES";
pub const CPU_ENV: &str = "ORDO_FN_CPU_SECS";
pub const CPU_CEILING_ENV: &str = "ORDO_FN_CPU_CEILING_SECS";
pub const WALL_ENV: &str = "ORDO_FN_WALL_SECS";
pub const TRIGGER_WALL_ENV: &str = "ORDO_FN_TRIGGER_WALL_SECS";
pub const WALL_CEILING_ENV: &str = "ORDO_FN_WALL_CEILING_SECS";

/// Outbound calls one function call may make (owner, 2026-12-24: a number
/// is a setting).
pub const FETCHES_ENV: &str = "ORDO_FN_FETCHES";

/// The most outbound calls one function call may make.
pub const FETCHES_CEILING_ENV: &str = "ORDO_FN_FETCHES_CEILING";

/// The highest `ORDO_FN_FETCHES_CEILING`. Each outbound call can hold the
/// call open for the egress timeout, and the run record keeps a line per
/// blocked host up to this number, so a call is held to 10000.
pub const MAX_FETCHES_CEILING: u32 = 10_000;

/// Whether a function's blocked outbound calls go to the security log:
/// `on` (the default) or `off` (owner, 2026-12-24).
pub const LOG_BLOCKED_ENV: &str = "ORDO_FN_LOG_BLOCKED";

impl Default for FnSettings {
    fn default() -> Self {
        FnSettings {
            body_bytes: ordo_api::router::FN_BODY_LIMIT,
            blob_bytes: ordo_fn::DEFAULT_BLOB_BYTES,
            fetch_body_bytes: ordo_egress::DEFAULT_REQUEST_BODY_CAP,
            log_blocked: true,
            fetches: ordo_fn::DEFAULT_MAX_FETCHES,
            fetches_ceiling: ordo_fn::MAX_FETCHES_CEILING,
            memory_bytes: Limits::default().memory_bytes as u64,
            memory_ceiling_bytes: ordo_schema::function::MAX_MEMORY_BYTES,
            cpu_secs: Limits::default().cpu.as_secs(),
            cpu_ceiling_secs: ordo_schema::function::MAX_CPU_MS / 1000,
            wall_secs: Limits::default().wall.as_secs(),
            trigger_wall_secs: DEFAULT_TRIGGER_WALL_SECS,
            wall_ceiling_secs: ordo_schema::function::MAX_WALL_MS / 1000,
            per_tenant: None,
            per_replica: ordo_fn::PER_REPLICA.default() as usize,
            slot_wait: TRIGGERS_BUSY_WAIT.duration(TRIGGERS_BUSY_WAIT.default()),
        }
    }
}

/// The default of [`TRIGGER_WALL_ENV`]: 15 minutes. No one waits on the
/// answer.
pub const DEFAULT_TRIGGER_WALL_SECS: u64 = 900;

/// The largest `ORDO_FN_FETCH_BODY_BYTES`: the body is held in memory whole.
pub const MAX_FETCH_BODY_BYTES: u64 = 256 * 1024 * 1024;

/// The largest `ORDO_FN_BODY_BYTES`: a call's JSON is held in memory whole.
pub const MAX_BODY_BYTES: u64 = 64 * 1024 * 1024;

impl FnSettings {
    /// Reads both through `get`. Each is a whole number of bytes. A value
    /// out of range refuses the boot and names the setting.
    pub fn from_vars(
        get: &dyn Fn(&str) -> Option<String>,
    ) -> Result<FnSettings, (&'static str, String)> {
        let d = FnSettings::default();
        let bytes = |var: &'static str, default: u64, min: u64, max: u64| {
            match get(var).map(|v| v.trim().to_owned()) {
                None => Ok(default),
                Some(v) => match v.parse::<u64>() {
                    Ok(n) if (min..=max).contains(&n) => Ok(n),
                    _ => Err((
                        var,
                        format!("`{v}` is not a number of bytes from {min} to {max}; the default is {default}"),
                    )),
                },
            }
        };
        let body = bytes(FN_BODY_BYTES_ENV, d.body_bytes as u64, 1024, MAX_BODY_BYTES)?;
        let blob = bytes(
            BLOB_BYTES_ENV,
            d.blob_bytes,
            0,
            Limits::ceilings().blob_bytes,
        )?;
        let fetch = bytes(
            ordo_egress::REQUEST_BODY_ENV,
            d.fetch_body_bytes as u64,
            1024,
            MAX_FETCH_BODY_BYTES,
        )?;
        let log_blocked = ordo_env::switch_from(get(LOG_BLOCKED_ENV).as_deref(), d.log_blocked)
            .map_err(|why| (LOG_BLOCKED_ENV, why))?;
        let count = |var: &'static str, default: u32, min: u32, max: u32| match get(var)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
        {
            None => Ok(default),
            Some(v) => match v.parse::<u32>() {
                Ok(n) if (min..=max).contains(&n) => Ok(n),
                _ => Err((
                    var,
                    format!(
                        "`{v}` is not a whole number from {min} to {max}; the default is {default}"
                    ),
                )),
            },
        };
        let fetches_ceiling = count(
            FETCHES_CEILING_ENV,
            d.fetches_ceiling,
            1,
            MAX_FETCHES_CEILING,
        )?;
        let fetches = count(
            FETCHES_ENV,
            d.fetches.min(fetches_ceiling),
            1,
            fetches_ceiling,
        )?;
        // A whole number from `min` to `max`; the refusal names the range
        // and the default.
        let whole = |var: &'static str, default: u64, min: u64, max: u64| match get(var)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
        {
            None => Ok(default),
            Some(v) => match v.parse::<u64>() {
                Ok(n) if (min..=max).contains(&n) => Ok(n),
                _ => Err((
                    var,
                    format!(
                        "`{v}` is not a whole number from {min} to {max}; the default is {default}"
                    ),
                )),
            },
        };
        let min_memory = ordo_schema::function::MIN_MEMORY_BYTES;
        let memory_ceiling_bytes = whole(
            MEMORY_CEILING_ENV,
            d.memory_ceiling_bytes,
            min_memory,
            ordo_schema::function::CAP_MEMORY_BYTES,
        )?;
        let memory_bytes = whole(
            MEMORY_ENV,
            d.memory_bytes.min(memory_ceiling_bytes),
            min_memory,
            memory_ceiling_bytes,
        )?;
        let cpu_ceiling_secs = whole(
            CPU_CEILING_ENV,
            d.cpu_ceiling_secs,
            1,
            ordo_schema::function::CAP_CPU_MS / 1000,
        )?;
        let cpu_secs = whole(
            CPU_ENV,
            d.cpu_secs.min(cpu_ceiling_secs),
            1,
            cpu_ceiling_secs,
        )?;
        let wall_ceiling_secs = whole(
            WALL_CEILING_ENV,
            d.wall_ceiling_secs,
            1,
            ordo_schema::function::CAP_WALL_MS / 1000,
        )?;
        let wall_secs = whole(
            WALL_ENV,
            d.wall_secs.min(wall_ceiling_secs),
            1,
            wall_ceiling_secs,
        )?;
        let trigger_wall_secs = whole(
            TRIGGER_WALL_ENV,
            d.trigger_wall_secs.min(wall_ceiling_secs),
            1,
            wall_ceiling_secs,
        )?;
        let per_tenant = ordo_fn::PER_TENANT.given(get(ordo_fn::PER_TENANT.name).as_deref())?;
        let per_replica =
            ordo_fn::PER_REPLICA.from_raw(get(ordo_fn::PER_REPLICA.name).as_deref())?;
        let slot_wait = TRIGGERS_BUSY_WAIT.from_raw(get(TRIGGERS_BUSY_WAIT.name).as_deref())?;
        Ok(FnSettings {
            slot_wait: TRIGGERS_BUSY_WAIT.duration(slot_wait),
            per_tenant: per_tenant.map(|n| n as usize),
            per_replica: per_replica as usize,
            memory_bytes,
            memory_ceiling_bytes,
            cpu_secs,
            cpu_ceiling_secs,
            wall_secs,
            trigger_wall_secs,
            wall_ceiling_secs,
            body_bytes: body as usize,
            blob_bytes: blob,
            fetch_body_bytes: fetch as usize,
            log_blocked,
            fetches,
            fetches_ceiling,
        })
    }

    /// What the boot says when `ORDO_FN_PER_TENANT` has no effect: it is over
    /// the replica's limit, which is met first.
    pub fn slots_note(&self) -> Option<String> {
        let (tenant, replica) = (ordo_fn::PER_TENANT.name, ordo_fn::PER_REPLICA.name);
        let cap = self.per_tenant.filter(|n| *n > self.per_replica)?;
        Some(format!(
            "{tenant} is {cap} and {replica} is {}: a tenant is held to {}. Raise {replica} to \
             give 1 tenant more",
            self.per_replica, self.per_replica
        ))
    }

    /// A function's limits with this deployment's settings applied: the
    /// file read cap and the outbound-call count.
    pub fn apply(&self, mut l: Limits) -> Limits {
        l.blob_bytes = self.blob_bytes;
        l.max_fetches = self.fetches;
        l
    }

    /// What a function's own limits may reach, with this deployment's
    /// outbound-call ceiling.
    pub fn schema_ceilings(&self) -> ordo_schema::function::FnCeilings {
        ordo_schema::function::FnCeilings {
            wall_ms: self.wall_ceiling_secs * 1000,
            cpu_ms: self.cpu_ceiling_secs * 1000,
            memory_bytes: self.memory_ceiling_bytes,
        }
    }

    pub fn ceilings(&self) -> Limits {
        Limits {
            max_fetches: self.fetches_ceiling,
            memory_bytes: self.memory_ceiling_bytes as usize,
            cpu: Duration::from_secs(self.cpu_ceiling_secs),
            wall: Duration::from_secs(self.wall_ceiling_secs),
            ..Limits::ceilings()
        }
    }

    /// One function's limits: its own `limit` where it has one, else this
    /// deployment's defaults, then [`FnSettings::apply`]. The wall time
    /// default follows what wakes it.
    pub fn limits_of(&self, entry: &FnEntry) -> Limits {
        let wall = match &entry.decl.trigger {
            Some(_) => self.trigger_wall_secs,
            None => self.wall_secs,
        };
        let mut l = Limits {
            memory_bytes: self.memory_bytes as usize,
            cpu: Duration::from_secs(self.cpu_secs),
            wall: Duration::from_secs(wall),
            ..Limits::default()
        };
        if let Some(ms) = entry.decl.limits.wall_ms {
            l.wall = Duration::from_millis(ms);
        }
        if let Some(ms) = entry.decl.limits.cpu_ms {
            l.cpu = Duration::from_millis(ms);
        }
        if let Some(b) = entry.decl.limits.memory_bytes {
            l.memory_bytes = b as usize;
        }
        self.apply(l)
    }

    /// What gives a triggered function that ran out of wall time more of it,
    /// for its dead letter: the function's own `limit wall`, or the setting
    /// its default came from, and the ceiling over both.
    fn wall_fix(&self, entry: &FnEntry) -> String {
        let own = match entry.decl.limits.wall_ms {
            Some(_) => "Raise its `limit wall`".to_string(),
            None => format!(
                "Give it a `limit wall`, or raise {TRIGGER_WALL_ENV} ({})",
                self.trigger_wall_secs
            ),
        };
        format!(
            ". {own}. Neither goes over {WALL_CEILING_ENV} ({})",
            self.wall_ceiling_secs
        )
    }

    /// The egress kernel's limits for functions, with this request cap.
    pub fn fetch_limits(&self) -> ordo_egress::FnLimits {
        ordo_egress::FnLimits {
            request_body: self.fetch_body_bytes,
            ..ordo_egress::FnLimits::default()
        }
    }
}

#[cfg(test)]
mod settings_tests {
    use super::FnSettings;

    fn read(vars: &[(&str, &str)]) -> Result<FnSettings, (&'static str, String)> {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        FnSettings::from_vars(&move |k| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()))
    }

    #[test]
    fn the_body_and_blob_caps_have_defaults_and_refuse_by_name() {
        let d = read(&[]).unwrap();
        assert_eq!(d.body_bytes, 1024 * 1024);
        assert_eq!(d.blob_bytes, 20 * 1024 * 1024);
        assert_eq!(d.fetch_body_bytes, 32 * 1024 * 1024);
        // A whole default file fits out as base64, with room for its JSON.
        assert!(d.fetch_body_bytes as u64 > d.blob_bytes.div_ceil(3) * 4 + 4096);
        assert_eq!(
            read(&[("ORDO_FN_FETCH_BODY_BYTES", "67108864")])
                .unwrap()
                .fetch_limits()
                .request_body,
            64 * 1024 * 1024
        );
        let (var, _) = read(&[("ORDO_FN_FETCH_BODY_BYTES", "12")]).unwrap_err();
        assert_eq!(var, "ORDO_FN_FETCH_BODY_BYTES");
        let s = read(&[
            ("ORDO_FN_BODY_BYTES", "2097152"),
            ("ORDO_FN_BLOB_BYTES", "0"),
        ])
        .unwrap();
        assert_eq!(s.body_bytes, 2 * 1024 * 1024);
        assert_eq!(s.blob_bytes, 0, "0 turns file reads off");
        let (var, why) = read(&[("ORDO_FN_BODY_BYTES", "1mb")]).unwrap_err();
        assert_eq!(var, "ORDO_FN_BODY_BYTES");
        assert!(why.contains("number of bytes"), "{why}");
        let (var, _) = read(&[("ORDO_FN_BLOB_BYTES", "99999999999")]).unwrap_err();
        assert_eq!(var, "ORDO_FN_BLOB_BYTES");
    }

    /// The calls at once are settings: 100 a replica unset, and a tenant may
    /// use all of them (owner, 2026-12-27).
    #[test]
    fn the_calls_at_once_are_settings_with_a_floor_and_a_cap() {
        let d = read(&[]).unwrap();
        assert_eq!((d.per_tenant, d.per_replica), (None, 100));
        assert_eq!(d.slots_note(), None);
        let s = read(&[
            ("ORDO_FN_PER_TENANT", "25"),
            ("ORDO_FN_PER_REPLICA", "10000"),
        ])
        .unwrap();
        assert_eq!((s.per_tenant, s.per_replica), (Some(25), 10_000));
        assert_eq!(s.slots_note(), None);
        let over = read(&[("ORDO_FN_PER_TENANT", "200")]).unwrap();
        let note = over.slots_note().expect("it has no effect, and says so");
        assert!(
            note.contains("ORDO_FN_PER_TENANT is 200") && note.contains("held to 100"),
            "{note}"
        );
        for name in ["ORDO_FN_PER_TENANT", "ORDO_FN_PER_REPLICA"] {
            for bad in ["0", "10001", "many"] {
                let (var, why) = read(&[(name, bad)]).unwrap_err();
                assert_eq!(var, name);
                assert!(why.contains("from 1 to 10000"), "{why}");
            }
        }
    }

    /// Owner, 2026-12-24: the outbound-call count and its ceiling are
    /// settings, 50 and 500 unset.
    #[test]
    fn the_outbound_call_count_and_its_ceiling_are_settings() {
        use super::{FETCHES_CEILING_ENV as CEIL, FETCHES_ENV as N};
        let d = read(&[]).unwrap();
        assert_eq!((d.fetches, d.fetches_ceiling), (50, 500));
        assert_eq!(d.ceilings().max_fetches, 500);
        let l = d.apply(ordo_fn::Limits::default());
        assert_eq!((l.max_fetches, l.blob_bytes), (50, d.blob_bytes));
        let s = read(&[(N, "200"), (CEIL, "1000")]).unwrap();
        assert_eq!((s.fetches, s.ceilings().max_fetches), (200, 1000));
        assert_eq!(s.apply(ordo_fn::Limits::default()).max_fetches, 200);
        // A lower ceiling holds the default under it.
        assert_eq!(read(&[(CEIL, "20")]).unwrap().fetches, 20);
        assert_eq!(read(&[(CEIL, "10000")]).unwrap().fetches_ceiling, 10_000);
        for (var, v) in [
            (N, "0"),
            (N, "501"),
            (N, "ten"),
            (CEIL, "0"),
            (CEIL, "10001"),
        ] {
            let (got, why) = read(&[(var, v)]).unwrap_err();
            assert_eq!(got, var, "{v}");
            assert!(why.contains("whole number from"), "{why}");
        }
        // Over a ceiling the deployment set, the refusal names the count.
        let (got, why) = read(&[(N, "30"), (CEIL, "20")]).unwrap_err();
        assert_eq!(got, N);
        assert!(why.contains("from 1 to 20"), "{why}");
    }

    /// Owner, 2026-12-24: a function's memory, CPU and wall time, by
    /// default and at most, are settings with the language's maximum as cap.
    #[test]
    fn a_functions_memory_cpu_and_wall_time_are_settings() {
        use super::{
            CPU_CEILING_ENV, CPU_ENV, MEMORY_CEILING_ENV, MEMORY_ENV, WALL_CEILING_ENV, WALL_ENV,
        };
        let d = read(&[]).unwrap();
        assert_eq!(d.memory_bytes, 128 * 1024 * 1024);
        assert_eq!((d.cpu_secs, d.wall_secs), (10, 60));
        let c = d.ceilings();
        assert_eq!(c.memory_bytes, 512 * 1024 * 1024);
        assert_eq!(c.cpu.as_secs(), 60);
        assert_eq!(c.wall.as_secs(), 900);
        let s = read(&[
            (MEMORY_ENV, "67108864"),
            (CPU_ENV, "5"),
            (WALL_ENV, "30"),
            (WALL_CEILING_ENV, "120"),
            (CPU_CEILING_ENV, "20"),
            (MEMORY_CEILING_ENV, "268435456"),
        ])
        .unwrap();
        let c = s.ceilings();
        assert_eq!(c.wall.as_secs(), 120);
        assert_eq!(c.cpu.as_secs(), 20);
        assert_eq!(c.memory_bytes, 256 * 1024 * 1024);
        // A lower ceiling holds the default under it.
        let low = read(&[(WALL_CEILING_ENV, "30")]).unwrap();
        assert_eq!(low.wall_secs, 30);
        for (var, v) in [
            (MEMORY_ENV, "1048576"),
            (MEMORY_CEILING_ENV, "4294967297"),
            (MEMORY_CEILING_ENV, "1048576"),
            (CPU_ENV, "0"),
            (CPU_CEILING_ENV, "86401"),
            (WALL_ENV, "0"),
            (WALL_CEILING_ENV, "86401"),
            (WALL_ENV, "soon"),
        ] {
            let (got, why) = read(&[(var, v)]).unwrap_err();
            assert_eq!(got, var, "{v}");
            assert!(
                why.contains("whole number") && why.contains(" to "),
                "{why}"
            );
        }
        // Over a ceiling the deployment set, the refusal names the default.
        let (got, why) = read(&[(WALL_ENV, "100"), (WALL_CEILING_ENV, "90")]).unwrap_err();
        assert_eq!(got, WALL_ENV);
        assert!(why.contains("from 1 to 90"), "{why}");
    }

    /// A function a schedule or a change wakes gets 15 minutes by default
    /// (plan §9), under its own setting; its `limit wall` still wins, and
    /// the ceiling holds both.
    #[test]
    fn a_triggered_function_has_its_own_wall_time_default() {
        use super::{FnEntry, TRIGGER_WALL_ENV, WALL_CEILING_ENV, WALL_ENV};
        let entry = |clauses: &str| {
            let src = format!("function f {{\n  {clauses}\n  code \"fn/f.js\"\n}}\n");
            let decl = ordo_syntax::parse_program(&src)
                .unwrap()
                .functions
                .remove(0);
            FnEntry {
                spec: super::door_spec(&decl, "v1", "h"),
                decl,
                version: "v1".into(),
                code_hash: "h".into(),
                code: std::sync::Arc::from(&b"x"[..]),
            }
        };
        let page = entry("call() -> json");
        let every = entry("trigger every 5m");
        let when = entry("trigger when shop.orders.created");
        let limited = entry("trigger every 5m\n  limit wall 30s");
        let wall =
            |s: &FnSettings, e: &FnEntry| s.limits_of(e).within(&s.ceilings()).wall.as_secs();

        let d = read(&[]).unwrap();
        assert_eq!((wall(&d, &page), d.trigger_wall_secs), (60, 900));
        assert_eq!((wall(&d, &every), wall(&d, &when)), (900, 900));
        assert_eq!(wall(&d, &limited), 30, "its own `limit wall` wins");
        // Each setting moves its own kind of start.
        let s = read(&[(TRIGGER_WALL_ENV, "120"), (WALL_ENV, "20")]).unwrap();
        assert_eq!((wall(&s, &page), wall(&s, &every)), (20, 120));
        assert_eq!(wall(&s, &limited), 30);
        // A lower ceiling holds the default under it; a raised one is the cap.
        let low = read(&[(WALL_CEILING_ENV, "300")]).unwrap();
        assert_eq!(wall(&low, &every), 300);
        let high = read(&[(TRIGGER_WALL_ENV, "3600"), (WALL_CEILING_ENV, "3600")]).unwrap();
        assert_eq!(wall(&high, &every), 3600);
        // Floor 1, cap the ceiling; a refusal names the setting and range.
        assert_eq!(
            read(&[(TRIGGER_WALL_ENV, "1")]).unwrap().trigger_wall_secs,
            1
        );
        for v in ["0", "901", "soon"] {
            let (var, why) = read(&[(TRIGGER_WALL_ENV, v)]).unwrap_err();
            assert_eq!(var, TRIGGER_WALL_ENV, "{v}");
            assert!(why.contains("from 1 to 900"), "{why}");
        }
        // A run out of time names what gives it more.
        let fix = d.wall_fix(&every);
        assert!(
            fix.contains("ORDO_FN_TRIGGER_WALL_SECS (900)")
                && fix.contains("ORDO_FN_WALL_CEILING_SECS (900)"),
            "{fix}"
        );
        assert!(d.wall_fix(&limited).contains("Raise its `limit wall`"));
    }

    /// Owner, 2026-12-24: the deployment's ceiling is the bound. A `limit`
    /// over it is refused when the table is built (apply and the release
    /// check), naming the setting. With the ceiling raised it applies and
    /// runs under the raised limit.
    #[test]
    fn a_limit_over_the_ceiling_is_refused_until_the_ceiling_is_raised() {
        use super::{FnTable, WALL_CEILING_ENV};
        let src = "domain notes\nentity notes { title: text }\n\
            function suggestTitle in notes {\n  call($text: text) -> json\n  \
            code \"fn/s.js\"\n  limit wall 20m\n}\n";
        let program = ordo_syntax::parse_program(src).unwrap();
        let schema = ordo_schema::build_with_ceilings(
            &program,
            &ordo_schema::KeyTable::default(),
            &ordo_schema::function::FnCeilings::caps(),
        )
        .unwrap();
        let doc = serde_json::json!({"functions": [{"name": "suggestTitle", "code_hash": "h"}]});
        let code = std::collections::BTreeMap::from([("h".to_string(), b"x".to_vec())]);
        let by_default = read(&[]).unwrap();
        let Err(why) = FnTable::build(
            &schema,
            &doc,
            "v1",
            &code,
            &by_default.schema_ceilings(),
            true,
        ) else {
            panic!("20m is over the default ceiling of 15m");
        };
        assert!(why.contains("ORDO_FN_WALL_CEILING_SECS"), "{why}");
        assert!(why.contains("ceiling of 15m"), "{why}");
        let raised = read(&[(WALL_CEILING_ENV, "1800")]).unwrap();
        let table =
            FnTable::build(&schema, &doc, "v1", &code, &raised.schema_ceilings(), true).unwrap();
        let entry = &table.by_name["suggestTitle"];
        assert_eq!(raised.limits_of(entry).wall.as_secs(), 1200);
        // The run holds it to the ceiling in force, which now allows it.
        let held = raised.limits_of(entry).within(&raised.ceilings());
        assert_eq!(held.wall.as_secs(), 1200);
        let held = by_default.limits_of(entry).within(&by_default.ceilings());
        assert_eq!(held.wall.as_secs(), 900);
        // The ceiling is lowered after the apply: the version still loads,
        // and the run is held to the ceiling.
        let lowered = read(&[(WALL_CEILING_ENV, "600")]).unwrap();
        let table = FnTable::build(
            &schema,
            &doc,
            "v1",
            &code,
            &lowered.schema_ceilings(),
            false,
        )
        .unwrap();
        let entry = &table.by_name["suggestTitle"];
        assert_eq!(entry.limits().wall.as_secs(), 1200, "its own limit is kept");
        let held = lowered.limits_of(entry).within(&lowered.ceilings());
        assert_eq!(held.wall.as_secs(), 600);
        // A new version over the lowered ceiling is still refused.
        let Err(why) = FnTable::build(&schema, &doc, "v2", &code, &lowered.schema_ceilings(), true)
        else {
            panic!("a new version over the ceiling is refused");
        };
        assert!(why.contains("ORDO_FN_WALL_CEILING_SECS"), "{why}");
        // Each ceiling's cap is accepted.
        for (var, cap) in [
            (super::MEMORY_CEILING_ENV, "4294967296"),
            (super::CPU_CEILING_ENV, "86400"),
            (WALL_CEILING_ENV, "86400"),
        ] {
            assert!(read(&[(var, cap)]).is_ok(), "{var}");
        }
    }

    /// The boot line for a function held under a lowered ceiling names the
    /// function, the version and the setting to raise (PR 229).
    #[test]
    fn the_boot_line_for_a_function_held_under_a_lowered_ceiling_names_the_setting() {
        use super::{held_line, WALL_CEILING_ENV};
        let src = "domain notes\nentity notes { title: text }\n\
            function suggestTitle in notes {\n  call($text: text) -> json\n  \
            code \"fn/s.js\"\n  limit wall 20m\n}\n";
        let program = ordo_syntax::parse_program(src).unwrap();
        let schema = ordo_schema::build_with_ceilings(
            &program,
            &ordo_schema::KeyTable::default(),
            &ordo_schema::function::FnCeilings::caps(),
        )
        .unwrap();
        let lowered = read(&[(WALL_CEILING_ENV, "600")]).unwrap();
        let f = &schema.functions[0];
        let e = ordo_schema::function::check_limits(f, &lowered.schema_ceilings())
            .expect_err("20m is over a lowered ceiling");
        let line = held_line(&f.name.name, "v1", &e.message);
        assert!(
            line.starts_with(
                "function `suggestTitle` of version v1 is held under this deployment's ceiling: "
            ),
            "{line}"
        );
        assert!(line.contains(WALL_CEILING_ENV), "{line}");
    }

    /// Owner, 2026-12-24: blocked calls go to the security log, "on by
    /// default", with a toggle.
    #[test]
    fn the_blocked_call_log_is_on_by_default_and_a_switch() {
        assert!(read(&[]).unwrap().log_blocked);
        assert!(
            !read(&[(super::LOG_BLOCKED_ENV, "off")])
                .unwrap()
                .log_blocked
        );
        assert!(read(&[(super::LOG_BLOCKED_ENV, "on")]).unwrap().log_blocked);
        let (var, why) = read(&[(super::LOG_BLOCKED_ENV, "maybe")]).unwrap_err();
        assert_eq!(var, super::LOG_BLOCKED_ENV);
        assert!(why.contains("on or off"), "{why}");
    }
}

/// Reads one call's files as the person calling, through the blob door's
/// port. The row guard runs inside the port on both the size check and the
/// read, so a file the person may not see is [`BlobError::NotFound`].
pub struct CallerBlobs {
    pub port: Arc<dyn BlobPort>,
    pub space: String,
    pub principal: String,
    pub agent: Option<String>,
    /// The function, for the key release's correlation.
    pub function: String,
}

impl CallerBlobs {
    fn request(&self, handle: &str) -> BlobRequest {
        BlobRequest {
            space: self.space.clone(),
            principal: self.principal.clone(),
            agent: self.agent.clone(),
            verb: BlobVerb::Read,
            entity: None,
            field: None,
            row_id: None,
            handle_hex: Some(handle.to_string()),
            // Derived, never the caller's: the key release is attributed to
            // this function's read for this person.
            correlation: format!("fn.{}.blob:{}:{handle}", self.function, self.principal),
        }
    }
}

/// A refusal's words as function code may read them. Function code is a
/// caller, and no envelope is built on its path, so the one strip runs here
/// (owner, 2027-01-02).
fn guest_words(message: &str, words: Words) -> String {
    ordo_api::error::caller_safe(message, words).into_owned()
}

/// The blob door's answer as the function sees it. The door's words are
/// kept as the cause ([`guest_words`]).
fn blob_error(e: ordo_api::ApiError) -> BlobError {
    match e.code {
        ErrorCode::NotFound | ErrorCode::AccessDenied | ErrorCode::AccessGuard => {
            BlobError::NotFound
        }
        ErrorCode::ServerBusy | ErrorCode::SpaceUnavailable => BlobError::Unavailable {
            cause: format!("{}: {}", e.code.as_str(), guest_words(&e.message, e.words)),
        },
        _ => BlobError::Failed {
            cause: format!("{}: {}", e.code.as_str(), guest_words(&e.message, e.words)),
        },
    }
}

#[async_trait::async_trait]
impl FnBlobs for CallerBlobs {
    async fn read(&self, handle: &str, max: u64) -> Result<FnBlob, BlobError> {
        let req = self.request(handle);
        // The size first, under the same guard, so a file over the cap is
        // refused before a byte of it is opened.
        let meta = self.port.meta(&req).await.map_err(blob_error)?;
        if meta.size > max {
            return Err(BlobError::TooLarge {
                size: meta.size,
                left: max,
                limit: max,
            });
        }
        let read = self.port.read(&req, 0, None).await.map_err(blob_error)?;
        Ok(FnBlob {
            mime: read.mime,
            bytes: read.bytes,
        })
    }
}

/// What every op call from a function passes, whoever the run is for: the
/// call it was made for is still running, `uses` lists the op, and the
/// tenant is not paused.
struct OpGate {
    uses: Vec<String>,
    spaces: Arc<Spaces>,
    space: String,
    live: AtomicBool,
}

impl OpGate {
    fn new(entry: &FnEntry, spaces: &Arc<Spaces>, space: &str) -> OpGate {
        OpGate {
            uses: entry.decl.uses.iter().map(|u| u.name.clone()).collect(),
            spaces: spaces.clone(),
            space: space.to_string(),
            live: AtomicBool::new(true),
        }
    }

    fn end(&self) {
        self.live.store(false, Ordering::SeqCst);
    }

    fn admit(&self, op: &str) -> Result<(), OpError> {
        if !self.live.load(Ordering::SeqCst) {
            return Err(OpError::Ended);
        }
        if !self.uses.iter().any(|u| u == op) {
            return Err(OpError::NotUsed { op: op.to_string() });
        }
        Ok(())
    }

    fn paused(&self, op: &str) -> Result<(), OpError> {
        crate::pause::gate(&self.spaces, op, &self.space).map_err(|e| OpError::Refused {
            op: op.to_string(),
            code: e.code.as_str().to_string(),
            message: guest_words(&e.message, e.words),
            retry: false,
        })
    }
}

fn no_such_op(op: &str) -> OpError {
    OpError::Refused {
        op: op.to_string(),
        code: ErrorCode::UnknownOp.as_str().to_string(),
        message: "the serving program has no such op".into(),
        retry: false,
    }
}

/// An op's rows, with the names of its sealed fields: the function gets a
/// handle for each.
fn op_answer(spec: &OpSpec, rows: Vec<Value>) -> FnOpAnswer {
    FnOpAnswer {
        rows,
        sealed: spec
            .output_fields
            .iter()
            .filter(|f| f.sealed)
            .map(|f| f.name.clone())
            .collect(),
    }
}

/// The one-call delegation a function's `ctx.op` runs through: the person
/// calling, bounded by the function's `uses`, alive until the call ends.
/// See the module notes for every check, in order.
pub struct CallerOps {
    door: Option<CallerDoor>,
    gate: OpGate,
    /// Who the chain names as acting: `function:<name>@<version>`, and
    /// `via <agent>` when the caller was itself a delegated token.
    acting: String,
}

impl CallerOps {
    /// End the delegation. Every later op call is [`OpError::Ended`].
    pub fn end(&self) {
        self.gate.end();
    }

    /// Who the chain names as acting for the person.
    pub fn acting(&self) -> &str {
        &self.acting
    }
}

/// The door's answer to an op call, as the function sees it. The door's
/// class is kept, and its words as any caller reads them ([`guest_words`]).
fn op_error(op: &str, e: ordo_api::ApiError) -> OpError {
    match e.code {
        ErrorCode::AccessDenied => OpError::Denied { op: op.to_string() },
        code => OpError::Refused {
            op: op.to_string(),
            code: code.as_str().to_string(),
            message: guest_words(&e.message, e.words),
            retry: matches!(code, ErrorCode::ServerBusy | ErrorCode::SpaceUnavailable),
        },
    }
}

#[async_trait::async_trait]
impl FnOps for CallerOps {
    async fn call(
        &self,
        op: &str,
        args: serde_json::Map<String, Value>,
    ) -> Result<FnOpAnswer, OpError> {
        self.gate.admit(op)?;
        // A call with no token to bind cannot act for anyone.
        let Some(door) = &self.door else {
            return Err(OpError::Denied { op: op.to_string() });
        };
        let Some(spec) = door.spec(op) else {
            return Err(no_such_op(op));
        };
        // SH-20, as for every caller acting for a person: a delete is
        // closed unless the app developer named it.
        if spec.deletes_rows() && !crate::delegable::current().opens(op) {
            return Err(OpError::NotDelegable {
                op: op.to_string(),
                setting: crate::delegable::ENV,
            });
        }
        self.gate.paused(op)?;
        let rows = door
            .run(&spec, &args, &self.acting)
            .await
            .map_err(|e| op_error(op, e))?;
        Ok(op_answer(&spec, rows))
    }
}

/// The ops of a run its trigger woke: no person, a routine's rules, alive
/// until the run ends.
///
/// A delete is not closed to it as to a delegated caller: no person's
/// authority is lent, and a routine deletes too. What it may do is its
/// `uses`, and under a change the rows [`crate::woken::RowBound`] reaches.
struct WokenOps {
    gate: OpGate,
    /// `nopause` on the function, as on a routine: its ops run in a paused
    /// tenant too.
    nopause: bool,
    /// The version the function belongs to. Its ops are that version's.
    version: String,
    /// `<name>@<version>`: who the chain names.
    actor: String,
    bound_by: crate::woken::RowBound,
    /// The run's own instant, in seconds.
    at: u64,
}

#[async_trait::async_trait]
impl FnOps for WokenOps {
    async fn call(
        &self,
        op: &str,
        args: serde_json::Map<String, Value>,
    ) -> Result<FnOpAnswer, OpError> {
        self.gate.admit(op)?;
        if !self.nopause {
            self.gate.paused(op)?;
        }
        let refused = |e: ExecError| OpError::Refused {
            op: op.to_string(),
            retry: matches!(e.code, ErrorCode::ServerBusy | ErrorCode::SpaceUnavailable),
            code: e.code.as_str().to_string(),
            message: guest_words(&e.message, e.words),
        };
        let bound = self
            .gate
            .spaces
            .resolve(&self.gate.space)
            .await
            .map_err(|e| refused(crate::executor::space_refusal(e)))?;
        // The tenant moved to another version while the function ran. The
        // chain would name a version that did not write, so the run ends
        // and its retry runs whole under the new one.
        if bound.live.version != self.version {
            return Err(refused(ExecError::new(
                ErrorCode::SpaceUnavailable,
                format!(
                    "the tenant moved to version {} while this function of version {} ran",
                    bound.live.version, self.version
                ),
            )));
        }
        let spec = bound.live.specs.get(op).ok_or_else(|| no_such_op(op))?;
        let params = ordo_api::bind::bind_params(&spec, &args).map_err(|e| op_error(op, e))?;
        let call = crate::FixtureExecutor::call_source(&spec, &params).map_err(refused)?;
        let rows = crate::woken::run_used_op(
            &self.gate.spaces,
            &bound,
            op,
            call,
            ordo_commandlog::Actor::Function(self.actor.clone()),
            self.bound_by.clone(),
            self.at,
        )
        .await
        .map_err(|e| {
            op_error(
                op,
                ordo_api::ApiError::from_exec(&spec, crate::executor::exec_failure(e)),
            )
        })?;
        Ok(op_answer(&spec, rows))
    }
}

/// The door's function runner.
pub struct HostFunctions {
    /// Made on the first call: compiling the engine takes about a second,
    /// and a deployment that declares no function never pays it. With the
    /// engine cache (`ORDO_FN_CACHE_DIR`) a later start loads it instead.
    host: tokio::sync::OnceCell<FnHost>,
    config: HostConfig,
    /// The active version's functions, and the version they are.
    table: RwLock<(String, Arc<FnTable>)>,
    /// **One table per version served beside the active one**
    /// (`plan-versions.md` §1.10, increment 3 session 3), by version. Kept
    /// to the deployment's served versions by [`HostFunctions::sync`].
    others: RwLock<HashMap<String, Arc<FnTable>>>,
    /// Which version serves each tenant. Unset (tests, a single-program
    /// embedding): every tenant is served the active table.
    versions: std::sync::OnceLock<Arc<crate::deploy::Deployment>>,
    spaces: Arc<Spaces>,
    control: Pool,
    fetch: Arc<dyn FnFetch>,
    scrub: Arc<dyn CallScrub>,
    /// The blob door's port, when the deployment stores files.
    blobs: Option<Arc<dyn BlobPort>>,
    settings: FnSettings,
    /// The deployment's security log, where a blocked outbound call is
    /// recorded when [`FnSettings::log_blocked`] is on.
    stream: Option<Arc<ordo_secevent::Recorder>>,
    /// The tables of versions a backfill calls into (10b), by version.
    backfill_tables: std::sync::Mutex<HashMap<String, Arc<FnTable>>>,
}

impl HostFunctions {
    pub fn new(
        config: HostConfig,
        table: FnTable,
        spaces: Arc<Spaces>,
        control: Pool,
        fetch: Arc<dyn FnFetch>,
        scrub: Arc<dyn CallScrub>,
    ) -> HostFunctions {
        HostFunctions {
            host: tokio::sync::OnceCell::new(),
            config,
            table: RwLock::new((String::new(), Arc::new(table))),
            others: RwLock::new(HashMap::new()),
            versions: std::sync::OnceLock::new(),
            spaces,
            control,
            fetch,
            scrub,
            blobs: None,
            settings: FnSettings::default(),
            stream: None,
            backfill_tables: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// The function engine, made now if this is its first use.
    pub async fn host(&self) -> Result<&FnHost, FnError> {
        self.host
            .get_or_try_init(|| FnHost::new(self.config.clone()))
            .await
    }

    /// Reads `blob` arguments through `port`, the blob door's own. Without
    /// it a function's `ctx.blob` answers `blob_no_store`.
    pub fn with_blobs(mut self, port: Option<Arc<dyn BlobPort>>) -> HostFunctions {
        self.blobs = port;
        self
    }

    /// Record blocked outbound calls in `stream`, the deployment's security
    /// log, as well as on the run (`ORDO_FN_LOG_BLOCKED`).
    pub fn with_security_log(mut self, stream: Arc<ordo_secevent::Recorder>) -> HostFunctions {
        self.stream = Some(stream);
        self
    }

    /// Keep one finished call: its `$fnruns` row, and each blocked outbound
    /// call in the security log when that is on. A failure to write the row
    /// is reported in the log and never turns a finished call into a failed
    /// one.
    async fn keep_run(
        &self,
        entry: &FnEntry,
        space: &str,
        by: RunBy<'_>,
        started_at: u64,
        run: &ordo_fn::FnRun,
    ) {
        if let Err(e) = record_run(&self.control, entry, space, by, started_at, run).await {
            eprintln!(
                "ordo: $fnruns write failed for {}: {e}",
                entry.decl.name.name
            );
        }
        if !self.settings.log_blocked {
            return;
        }
        let Some(stream) = &self.stream else {
            return;
        };
        for b in &run.report.blocked {
            stream.egress_blocked(ordo_secevent::BlockedEgress {
                space: ordo_commandlog::SpaceId(space.to_string()),
                function: entry.decl.name.name.clone(),
                host: b.host.clone(),
                reason: b.reason.clone(),
                first: ordo_commandlog::Timestamp(b.first_ms / 1000),
                last: ordo_commandlog::Timestamp(b.last_ms / 1000),
                count: b.count,
            });
        }
    }

    /// The body and file caps (`ORDO_FN_BODY_BYTES`, `ORDO_FN_BLOB_BYTES`).
    pub fn with_settings(mut self, settings: FnSettings) -> HostFunctions {
        self.settings = settings;
        self
    }

    /// Serve another version's functions. Calls in flight finish on the
    /// entry they started with.
    pub fn replace(&self, table: FnTable) {
        let mut slot = self.table.write().unwrap_or_else(|p| p.into_inner());
        slot.1 = Arc::new(table);
    }

    /// Answer each tenant from its own version's table: the version
    /// `deployment` serves it ([`crate::deploy::Deployment::for_space`]).
    /// Set once, by the runtime.
    pub fn with_versions(self, deployment: Arc<crate::deploy::Deployment>) -> HostFunctions {
        let _ = self.versions.set(deployment);
        self
    }

    /// Serve `version`'s functions: its manifest from the registry, its code
    /// from `$fncode`. On a failure the table is emptied, so no function of
    /// another version answers for this one, and the reason is answered.
    pub async fn reload(
        &self,
        pool: &Pool,
        version: &str,
        schema: &Schema,
    ) -> Result<usize, StoreFault> {
        let (table, outcome) = match self.read_table(pool, version, schema).await {
            Ok(t) => {
                let n = t.by_name.len();
                (t, Ok(n))
            }
            Err(e) => (FnTable::default(), Err(e)),
        };
        let mut slot = self.table.write().unwrap_or_else(|p| p.into_inner());
        let was = std::mem::replace(&mut *slot, (version.to_string(), Arc::new(table)));
        drop(slot);
        // The version replaced may still serve tenants pinned to it: its
        // table is kept until `sync` finds it no longer served.
        let mut others = self.others.write().unwrap_or_else(|p| p.into_inner());
        others.remove(version);
        if !was.0.is_empty() && was.0 != version {
            others.insert(was.0, was.1);
        }
        outcome
    }

    /// One version's table, read from the registry and `$fncode`.
    async fn read_table(
        &self,
        pool: &Pool,
        version: &str,
        schema: &Schema,
    ) -> Result<FnTable, StoreFault> {
        if schema.functions.is_empty() {
            return Ok(FnTable::default());
        }
        let stored = crate::versions::Versions::on(pool)
            .get(version)
            .await
            .map_err(StoreFault::from)?
            .ok_or_else(|| {
                StoreFault::unavailable(format!("version {version} is not in the registry"))
            })?;
        let doc: Value = serde_json::from_str(&stored.artifact)
            .map_err(|e| StoreFault::unavailable(e.to_string()))?;
        FnTable::load(
            pool,
            schema,
            &doc,
            version,
            &self.settings.schema_ceilings(),
        )
        .await
    }

    /// **One table per served version** (`plan-versions.md` §1.10): read
    /// the table of every version `deployment` serves beside the active one
    /// that this runner does not hold, and drop the tables of versions it
    /// no longer serves. Called after each change to the served versions.
    /// A version whose table cannot be read gets an empty one, so none of
    /// another version's functions answers for its tenants. Answers one
    /// line per version read or refused.
    pub async fn sync(&self, pool: &Pool, deployment: &crate::deploy::Deployment) -> Vec<String> {
        let served = deployment.others();
        let mut lines = Vec::new();
        for loaded in &served {
            let held = self
                .others
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .contains_key(&loaded.version);
            if held {
                continue;
            }
            let table = match self
                .read_table(pool, &loaded.version, &loaded.fixture.schema)
                .await
            {
                Ok(t) => {
                    if !t.by_name.is_empty() {
                        lines.push(format!(
                            "functions: {} loaded for version {}",
                            t.by_name.len(),
                            loaded.version
                        ));
                    }
                    t
                }
                Err(e) => {
                    lines.push(format!(
                        "functions: none served for version {}: {e}",
                        loaded.version
                    ));
                    FnTable::default()
                }
            };
            self.others
                .write()
                .unwrap_or_else(|p| p.into_inner())
                .insert(loaded.version.clone(), Arc::new(table));
        }
        let keep: std::collections::HashSet<&str> =
            served.iter().map(|l| l.version.as_str()).collect();
        self.others
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|v, _| keep.contains(v.as_str()));
        lines
    }

    /// The versions whose tables this runner holds: the active one first,
    /// then the others by name.
    pub fn table_versions(&self) -> Vec<String> {
        let mut out = vec![self
            .table
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .0
            .clone()];
        let mut others: Vec<String> = self
            .others
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .cloned()
            .collect();
        others.sort();
        out.extend(others);
        out
    }

    /// The table that serves `space`. With no tenant named, or no
    /// deployment to ask, the active one. `Err` when the tenant is pinned
    /// to a version this node does not serve.
    fn table_for(&self, space: Option<&str>) -> Result<Arc<FnTable>, crate::deploy::Unserved> {
        let active = self.table.read().unwrap_or_else(|p| p.into_inner()).clone();
        let (Some(space), Some(deployment)) = (space, self.versions.get()) else {
            return Ok(active.1);
        };
        let (loaded, _) = deployment.for_space(space)?;
        if loaded.version == active.0 {
            return Ok(active.1);
        }
        Ok(self
            .others
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(&loaded.version)
            .cloned()
            // Served, and its table not read yet: none of its functions
            // answers until `sync` reads it, and no other version's does.
            .unwrap_or_default())
    }

    fn entry_in(&self, space: Option<&str>, name: &str) -> Option<FnEntry> {
        self.table_for(space).ok()?.by_name.get(name).cloned()
    }

    /// The one-call delegation for `call`: its function's `uses`, its
    /// caller, its tenant. `None` when the serving program has no such
    /// function. The runner ends it as the run finishes.
    pub fn delegation(&self, call: &FnInvocation) -> Option<Arc<CallerOps>> {
        let entry = self.entry_in(Some(&call.space), &call.name)?;
        let mut acting = format!("function:{}@{}", entry.decl.name.name, entry.version);
        if let Some(agent) = &call.agent {
            acting.push_str(&format!(" via {agent}"));
        }
        Some(Arc::new(CallerOps {
            door: call.door.clone(),
            gate: OpGate::new(&entry, &self.spaces, &call.space),
            acting,
        }))
    }
}

impl HostFunctions {
    /// **One run its trigger woke** (increment 5), in `space`, under the
    /// function `name` of the version that serves the tenant. The trigger
    /// engine has already gated it ([`crate::routines::RoutineRunner`]):
    /// the tenant exists, its version declares the function, and a pause
    /// skipped it unless the function is `nopause`.
    ///
    /// It runs as `function:<name>@<version>`, with no person: no file is
    /// read, and an op in its `uses` runs by a routine's rules
    /// ([`WokenOps`]). `ctx.runId` is the run's key, the same on
    /// every attempt. The input is the trigger: what woke it, the changed
    /// row ids and events for a change, the attempt and the time. A
    /// failure is answered, so the engine retries it and dead-letters it
    /// at its last attempt; the run is a `$fnruns` row on every attempt,
    /// with its blocked outbound calls, as a call's is.
    ///
    /// While this replica runs all the calls it may, the run waits for a slot
    /// ([`FnSettings::slot_wait`]), and a freed one goes to the waiting tenant
    /// that holds the fewest ([`ordo_fn::slots`]). `start` is told just before
    /// the code runs. A run this node cannot take yet, or still has no room
    /// for (`FnError::Busy`), executed nothing: it answers its store class, so
    /// the engine puts it back and counts no attempt.
    pub async fn run_triggered(
        &self,
        space: &str,
        name: &str,
        run: &ordo_exec::triggers::Run,
        at: u64,
        start: Option<&crate::worker::Start>,
    ) -> Result<(), ordo_fault::Fail> {
        let not_yet = |why: String| ordo_fault::Fail::from(StoreFault::unavailable(why));
        let table = self.table_for(Some(space)).map_err(|_| {
            not_yet(format!(
                "tenant {space} is not served on this node right now"
            ))
        })?;
        let entry = table
            .by_name
            .get(name)
            .filter(|e| e.decl.trigger.is_some())
            .cloned()
            .ok_or_else(|| {
                // The tenant's version declares it, so its code is still to
                // be read here.
                not_yet(format!(
                    "function `{name}` is not loaded yet for tenant {space} on this node"
                ))
            })?;
        let Some((trigger, _)) = &entry.decl.trigger else {
            return Err(format!("function `{name}` has no trigger").into());
        };
        let wake = match trigger {
            ordo_syntax::RoutineTrigger::Clock(_) => Wake::Schedule,
            ordo_syntax::RoutineTrigger::Change { .. } => Wake::Change,
        };
        let ops = Arc::new(WokenOps {
            gate: OpGate::new(&entry, &self.spaces, space),
            nopause: entry.decl.nopause,
            version: entry.version.clone(),
            actor: format!("{name}@{}", entry.version),
            bound_by: crate::woken::RowBound::of(trigger, entry.decl.unguarded, &run.ids),
            at,
        });
        let input = serde_json::json!({
            "trigger": trigger.render(),
            "runKey": run.run_key,
            "attempt": run.attempts,
            "ids": run.ids,
            "events": run.events,
            "at": at,
        });
        let host = self.host().await.map_err(|e| e.to_string())?;
        let failed = |e: &FnError, fix: String| {
            format!(
                "function {name}@{} in {space}: {}: {e}{fix}",
                entry.version,
                e.code()
            )
        };
        // No longer than a claim counts as waiting to begin
        // (`trigger_runs`), so the runs that wait here are bounded.
        let slot_wait = self
            .settings
            .slot_wait
            .min(self.control.config().acquire_timeout);
        // No room for it: it did not run, so it leaves no `$fnruns` row.
        let slot = host.slot_within(space, slot_wait).await.map_err(|e| {
            StoreFault::of_class(ordo_fault::FaultClass::Busy, failed(&e, String::new()))
        })?;
        let secrets: Vec<String> = entry.decl.secrets.iter().map(|s| s.name.clone()).collect();
        let scrub = self.scrub.for_call(space, &secrets).await;
        if let Some(start) = start {
            start.begin().await?;
        }
        let started_at = now_secs();
        let out = host
            .call_in(
                slot,
                FnCall {
                    space: space.to_string(),
                    function: entry.decl.name.name.clone(),
                    version: entry.version.clone(),
                    run_id: run.run_key.clone(),
                    wake,
                    code: entry.code.clone(),
                    input,
                    egress: entry.decl.egress.iter().map(|h| h.name.clone()).collect(),
                    secrets,
                    limits: self.settings.limits_of(&entry),
                    fetch: self.fetch.clone(),
                    scrub,
                    blobs: Arc::new(NoBlobs),
                    blob_args: Vec::new(),
                    uses: ops.gate.uses.clone(),
                    ops: ops.clone(),
                    held: Vec::new(),
                    sealed_fields: Vec::new(),
                },
            )
            .await;
        // Its ops last this one run.
        ops.gate.end();
        let by = RunBy::Trigger {
            run_key: &run.run_key,
            attempt: run.attempts,
        };
        self.keep_run(&entry, space, by, started_at, &out).await;
        out.outcome.map(|_| ()).map_err(|e| {
            let fix = match &e {
                FnError::Timeout {
                    limit: ordo_fn::Limit::Wall,
                    ..
                } => self.settings.wall_fix(&entry),
                _ => String::new(),
            };
            failed(&e, fix).into()
        })
    }
}

impl FunctionRunner for HostFunctions {
    // A triggered function has no door: its trigger wakes it, never a page.
    fn spec(&self, name: &str) -> Option<OpSpec> {
        self.entry_in(None, name)
            .filter(|e| e.decl.trigger.is_none())
            .map(|e| e.spec)
    }

    fn spec_in(&self, space: Option<&str>, name: &str) -> Option<OpSpec> {
        self.entry_in(space, name)
            .filter(|e| e.decl.trigger.is_none())
            .map(|e| e.spec)
    }

    fn body_limit(&self) -> usize {
        self.settings.body_bytes
    }

    fn call<'a>(&'a self, call: FnInvocation) -> BoxFuture<'a, Result<Value, ExecError>> {
        Box::pin(async move {
            // The function the tenant's own version declares, as
            // `function:<name>@<that version>` (§1.10). A tenant pinned to
            // a version this node does not serve is closed for a moment,
            // as for an op; one whose version lacks the function never
            // reaches another version's.
            let table = self.table_for(Some(&call.space)).map_err(|_| {
                ExecError::new(
                    ErrorCode::SpaceUnavailable,
                    "this tenant is not served on this node right now; try again",
                )
            })?;
            let entry = table
                .by_name
                .get(&call.name)
                .filter(|e| e.decl.trigger.is_none())
                .cloned()
                .ok_or_else(|| {
                    ExecError::new(
                        ErrorCode::AccessDenied,
                        format!("no function `{}` in this tenant's program", call.name),
                    )
                })?;
            // §9: a paused tenant refuses with its pause answer, unless the
            // function says `nopause`. Below the door, as for an op.
            if !entry.decl.nopause {
                crate::pause::gate(&self.spaces, &entry.decl.name.name, &call.space)?;
            }
            let run_id = call.idempotency_key.clone().unwrap_or_else(fresh_run_id);
            let started_at = now_secs();
            let host = self.host().await.map_err(exec_error)?;
            let secrets: Vec<String> = entry.decl.secrets.iter().map(|s| s.name.clone()).collect();
            let scrub = self.scrub.for_call(&call.space, &secrets).await;
            // The handles in the call's `blob` arguments: the only files
            // its `ctx.blob` may read, each as this person.
            let blob_args: Vec<String> = entry
                .spec
                .params
                .iter()
                .filter(|p| p.ty == ParamTy::Blob)
                .filter_map(|p| call.args.get(&p.name)?.as_str().map(str::to_string))
                .collect();
            let blobs: Arc<dyn FnBlobs> = match &self.blobs {
                Some(port) => Arc::new(CallerBlobs {
                    port: port.clone(),
                    space: call.space.clone(),
                    principal: call.principal.clone(),
                    agent: call.agent.clone(),
                    function: entry.decl.name.name.clone(),
                }),
                None => Arc::new(NoBlobs),
            };
            let limits = self.settings.limits_of(&entry);
            let uses: Vec<String> = entry.decl.uses.iter().map(|u| u.name.clone()).collect();
            // A function without `uses` reaches no op, and pays for no
            // delegation.
            let delegation = if uses.is_empty() {
                None
            } else {
                self.delegation(&call)
            };
            let ops: Arc<dyn FnOps> = match &delegation {
                Some(d) => d.clone(),
                None => Arc::new(NoOps),
            };
            let run = host
                .call(FnCall {
                    space: call.space.clone(),
                    function: entry.decl.name.name.clone(),
                    version: entry.version.clone(),
                    run_id,
                    wake: Wake::Call,
                    code: entry.code.clone(),
                    input: Value::Object(call.args.clone()),
                    egress: entry.decl.egress.iter().map(|h| h.name.clone()).collect(),
                    secrets,
                    limits,
                    fetch: self.fetch.clone(),
                    scrub,
                    blobs,
                    blob_args,
                    uses,
                    ops,
                    held: Vec::new(),
                    sealed_fields: Vec::new(),
                })
                .await;
            // The delegation lasts this one call.
            if let Some(d) = &delegation {
                d.end();
            }
            let principal = match &call.agent {
                Some(agent) => format!("{} via {agent}", call.principal),
                None => call.principal.clone(),
            };
            // The run record is operational: a failure to write it is
            // reported in the log and never turns a finished call into a
            // failed one.
            self.keep_run(
                &entry,
                &call.space,
                RunBy::OnBehalfOf(&principal),
                started_at,
                &run,
            )
            .await;
            run.outcome.map_err(exec_error)
        })
    }
}

/// **Backfill functions** (`plan-versions.md` increment 10b, B6; D16): the
/// worker calls a function of the version a step goes to, once per chunk.
///
/// - The version need not be served yet: a step runs before the switch, so
///   its table is read from the registry and kept for the next chunk.
/// - It reaches exactly the secrets and hosts the plan declares (ruled
///   2026-11-23, Q14), never the function's own wider lists. A fetch to
///   another host, or a secret not declared, is refused by the runtime.
/// - It calls no op and reads no file: there is no person calling.
/// - Each call is a `$fnruns` row, attributed `system:backfill`.
#[async_trait::async_trait]
impl crate::backfill::BackfillFunctions for HostFunctions {
    async fn call(
        &self,
        chunk: crate::backfill::FunctionChunk,
    ) -> Result<Value, crate::backfill::FunctionFailure> {
        use crate::backfill::FunctionFailure;
        let cached = self
            .backfill_tables
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&chunk.version)
            .cloned();
        let table = match cached {
            Some(t) => t,
            None => {
                let stored = crate::versions::Versions::on(&self.control)
                    .get(&chunk.version)
                    .await
                    .map_err(|e| fill_failure(e.into()))?
                    .ok_or_else(|| {
                        FunctionFailure::Unavailable(format!(
                            "version {} is not stored",
                            chunk.version
                        ))
                    })?;
                let program = crate::schema_apply::Program::from_artifact(&stored)
                    .map_err(FunctionFailure::Unavailable)?;
                let t = Arc::new(
                    self.read_table(&self.control, &chunk.version, &program.schema)
                        .await
                        .map_err(fill_failure)?,
                );
                self.backfill_tables
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(chunk.version.clone(), t.clone());
                t
            }
        };
        let entry = table.by_name.get(&chunk.name).cloned().ok_or_else(|| {
            FunctionFailure::Unavailable(format!(
                "version {} declares no function `{}`",
                chunk.version, chunk.name
            ))
        })?;
        let host = self
            .host()
            .await
            .map_err(|e| FunctionFailure::Unavailable(e.to_string()))?;
        let scrub = self.scrub.for_call(&chunk.space, &chunk.secrets).await;
        let started_at = now_secs();
        let run = host
            .call(FnCall {
                space: chunk.space.clone(),
                function: entry.decl.name.name.clone(),
                version: entry.version.clone(),
                run_id: fresh_run_id(),
                wake: Wake::Call,
                code: entry.code.clone(),
                input: chunk.input,
                egress: chunk.hosts,
                secrets: chunk.secrets,
                limits: self.settings.limits_of(&entry),
                fetch: self.fetch.clone(),
                scrub,
                blobs: Arc::new(NoBlobs),
                blob_args: Vec::new(),
                uses: Vec::new(),
                ops: Arc::new(NoOps),
                held: chunk.held,
                sealed_fields: chunk.sealed_fields,
            })
            .await;
        self.keep_run(
            &entry,
            &chunk.space,
            RunBy::OnBehalfOf("system:backfill"),
            started_at,
            &run,
        )
        .await;
        run.outcome.map_err(backfill_failure)
    }
}

/// A function's outcome as a backfill reads it (owner ruling 2026-11-30):
/// a timeout, an outside call or a full engine may pass if asked again; a
/// throw or a bad answer is the function's, on the rows it was given; an
/// engine fault stops the fill. The message is kept for the run's record,
/// never for the fill's list.
fn backfill_failure(e: FnError) -> crate::backfill::FunctionFailure {
    use crate::backfill::FunctionFailure as F;
    let message = e.to_string();
    let failed = |class: &str| F::Failed {
        class: class.into(),
        message: message.clone(),
    };
    let transient = |class: &str| F::Transient {
        class: class.into(),
        message: message.clone(),
    };
    match &e {
        FnError::Timeout { .. } => transient("timeout"),
        FnError::Fetch { .. } => transient("outside_call"),
        FnError::Busy { .. } => transient("busy"),
        FnError::Threw { .. } => failed("threw"),
        FnError::BadOutput { .. } => failed("bad_output"),
        FnError::OutOfMemory { .. } => failed("out_of_memory"),
        FnError::BadInput { .. } => failed("bad_input"),
        FnError::Blob(_) | FnError::Op(_) => failed("threw"),
        FnError::Engine { .. } => F::Unavailable(message),
    }
}

/// The one mapping from a function's outcome to the door's error.
pub fn exec_error(e: FnError) -> ExecError {
    let code = match &e {
        FnError::Threw { .. } | FnError::BadOutput { .. } => ErrorCode::FunctionError,
        FnError::Timeout { .. } => ErrorCode::FunctionTimeout,
        FnError::OutOfMemory { .. } => ErrorCode::FunctionOom,
        FnError::Busy { .. } => ErrorCode::FunctionBusy,
        FnError::Fetch { .. } => ErrorCode::EgressRefused,
        // A file the caller may not read is the blob door's own answer.
        FnError::Blob(BlobError::NotFound) => ErrorCode::NotFound,
        // The page sent a file over the cap; the message names the setting.
        FnError::Blob(BlobError::TooLarge { .. }) => ErrorCode::InvalidParam,
        FnError::Blob(BlobError::Unavailable { .. }) => ErrorCode::ServerBusy,
        // The code read a file it was not given: the function's own fault.
        FnError::Blob(BlobError::NotArgument) => ErrorCode::FunctionError,
        FnError::Blob(BlobError::NoStore | BlobError::Failed { .. }) => ErrorCode::Internal,
        FnError::BadInput { .. } => ErrorCode::InvalidParam,
        FnError::Engine { .. } => ErrorCode::Internal,
        // The program could fix these: an op not in `uses`, too many op
        // calls, a delegation used after its call.
        FnError::Op(OpError::NotUsed { .. } | OpError::TooMany { .. } | OpError::Ended) => {
            ErrorCode::FunctionError
        }
        // The person may not do it, so the function may not do it for
        // them: a guard's refusal, 403. The message names the setting
        // when one would open it.
        FnError::Op(OpError::Denied { .. } | OpError::NotDelegable { .. }) => {
            ErrorCode::AccessGuard
        }
        // The op's own refusal keeps its class when an op may raise it.
        FnError::Op(OpError::Refused { code, .. }) => ErrorCode::ALL
            .iter()
            .copied()
            .find(|c| c.as_str() == code && c.executor_raisable())
            .unwrap_or(ErrorCode::FunctionError),
    };
    // What the function threw or answered, and the limits it met, are the
    // app's to read. The rest may quote a store or an op below, whose type
    // is gone by here.
    let words = match &e {
        FnError::Threw { .. }
        | FnError::BadOutput { .. }
        | FnError::BadInput { .. }
        | FnError::Timeout { .. }
        | FnError::OutOfMemory { .. }
        | FnError::Busy { .. } => Words::Own,
        FnError::Fetch { .. } | FnError::Blob(_) | FnError::Op(_) | FnError::Engine { .. } => {
            Words::Unmarked
        }
    };
    ExecError::new(code, e.to_string()).with_words(words)
}

/// Who a run was for, as `$fnruns` records it in `wake` and `principal`.
#[derive(Debug, Clone, Copy)]
pub enum RunBy<'a> {
    /// A call: from the page, or a backfill. Recorded as `wake` `call`,
    /// `function:<name>@<version> on behalf of <principal>`.
    OnBehalfOf(&'a str),
    /// A run its `trigger` woke (increment 5). Recorded as `wake`
    /// `trigger`, `function:<name>@<version>`: no person started it. The
    /// run's key and attempt are kept beside it.
    Trigger { run_key: &'a str, attempt: i32 },
}

/// One `$fnruns` row. Never the input, the answer or a body.
pub async fn record_run(
    pool: &Pool,
    entry: &FnEntry,
    space: &str,
    by: RunBy<'_>,
    started_at: u64,
    run: &ordo_fn::FnRun,
) -> Result<(), PoolError> {
    let acting = format!("function:{}@{}", entry.decl.name.name, entry.version);
    let null = || "NULL".to_string();
    let (wake, principal, run_key, attempt) = match by {
        RunBy::OnBehalfOf(p) => ("call", format!("{acting} on behalf of {p}"), null(), null()),
        RunBy::Trigger { run_key, attempt } => {
            ("trigger", acting, sql_lit(run_key), attempt.to_string())
        }
    };
    let r = &run.report;
    let message = match &run.outcome {
        Ok(_) => String::new(),
        Err(e) => e.to_string(),
    };
    let logs = serde_json::to_string(
        &r.logs
            .iter()
            .map(|l| serde_json::json!({ "level": l.level, "text": l.text }))
            .collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".into());
    // Only the host and port of each blocked call, never its path.
    let blocked = serde_json::to_string(
        &r.blocked
            .iter()
            .map(|b| {
                serde_json::json!({
                    "host": b.host,
                    "reason": b.reason,
                    "count": b.count,
                    "firstMs": b.first_ms,
                    "lastMs": b.last_ms,
                })
            })
            .collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".into());
    pool.rows(&format!(
        "INSERT INTO \"$fnruns\" (\"function\", \"version\", \"space\", \"wake\", \"principal\", \
           \"started_at\", \"wall_ms\", \"cpu_ms\", \"peak_memory\", \"fetches\", \"hosts\", \
           \"bytes_out\", \"bytes_in\", \"outcome\", \"message\", \"logs\", \"blocked\", \
           \"blocked_more\", \"run_key\", \"attempt\") \
         VALUES ({}, {}, {}, {}, {}, {started_at}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, \
           {run_key}, {attempt})",
        sql_lit(&entry.decl.name.name),
        sql_lit(&entry.version),
        sql_lit(space),
        sql_lit(wake),
        sql_lit(&principal),
        r.wall.as_millis(),
        r.cpu_ms,
        r.peak_memory,
        r.fetches,
        sql_lit(&r.hosts.join(",")),
        r.bytes_out,
        r.bytes_in,
        sql_lit(run.class()),
        sql_lit(&message),
        sql_lit(&logs),
        sql_lit(&blocked),
        r.blocked_more,
    ))
    .await
    .map(|_| ())
}

/// One `$fnruns` row, read back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRow {
    pub function: String,
    pub version: String,
    pub space: String,
    pub principal: String,
    pub outcome: String,
    pub fetches: u64,
    pub hosts: String,
    pub logs: String,
    /// The blocked outbound calls, as JSON: host, reason, count, first and
    /// last time.
    pub blocked: String,
}

/// Every run in `space`, oldest first.
pub async fn runs(pool: &Pool, space: &str) -> Result<Vec<RunRow>, PoolError> {
    let rows = pool
        .rows(&format!(
            "SELECT \"function\", \"version\", \"space\", \"principal\", \"outcome\", \
               \"fetches\", \"hosts\", \"logs\", \"blocked\" \
             FROM \"$fnruns\" WHERE \"space\" = {} ORDER BY \"seq\"",
            sql_lit(space)
        ))
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let cell = |i: usize| r.get(i).cloned().flatten().unwrap_or_default();
            RunRow {
                function: cell(0),
                version: cell(1),
                space: cell(2),
                principal: cell(3),
                outcome: cell(4),
                fetches: cell(5).parse().unwrap_or(0),
                hosts: cell(6),
                logs: cell(7),
                blocked: cell(8),
            }
        })
        .collect())
}

/// A run id for a call that sent no `Idempotency-Key`.
fn fresh_run_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("run-{nanos:x}-{}", N.fetch_add(1, Ordering::Relaxed))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod refusal_tests {
    use super::*;

    /// A function reads an op's refusal as any caller does: the database's
    /// words are gone, the class and Ordo's own words are kept.
    #[test]
    fn an_ops_refusal_reaches_a_function_without_the_databases_words() {
        let refusal = |message: &str, words| {
            let e = ordo_api::ApiError::new(ErrorCode::SpaceUnavailable, message).with_words(words);
            match op_error("addNote", e) {
                OpError::Refused { code, message, .. } => (code, message),
                other => panic!("{other:?}"),
            }
        };
        let (code, said) = refusal("relation \"notes\" is missing", Words::Database);
        assert_eq!(code, ErrorCode::SpaceUnavailable.as_str());
        assert_eq!(said, ordo_api::error::DATABASE_WORDS_HIDDEN);
        assert_eq!(refusal("try at noon", Words::Own).1, "try at noon");
    }
}
