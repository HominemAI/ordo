//! The function host: runs one backend function call in a fresh WebAssembly
//! instance.
//!
//! - **The engine.** One JS engine module (Boa, `crates/ordo-fn-js`) is
//!   compiled once per process, booted once, and snapshotted with wizer. The
//!   snapshot is the module every call instantiates, so a call starts with the
//!   engine already built. Its memory comes from the snapshot copy-on-write.
//!   The compiled snapshot is kept on disk ([`HostConfig::engine_cache`],
//!   `src/cache.rs`), so a restart loads it instead of compiling.
//! - **A fresh instance per call** (ruled 2026-10-11). A new store, a new
//!   instance, the function's code evaluated in it, then all of it dropped.
//!   Nothing survives from one call to the next.
//! - **Limits** (plan §9): memory through a resource limiter, CPU as fuel, and
//!   wall time through epoch interruption plus a timeout around the network
//!   waits.
//! - **Nine imports** and nothing else: `fetch` and `mac` (both through
//!   [`FnFetch`]), `blob` (through [`FnBlobs`]), `op` (through [`FnOps`]),
//!   `take_reply`, `log`, `result`, `now_ms`, `random`. No file, socket,
//!   environment or secret value is reachable. `mac` signs or verifies an
//!   HMAC with a secret as the key; the key stays in the host. `blob` reads
//!   a file the call was given as a `blob` argument, as the person calling
//!   (`src/blob.rs`). `op` calls an op in the function's `uses`, as the
//!   person calling (`src/ops.rs`).
//!
//! The door (`ordo-api`) does sign-in, access, quotas, idempotency and pause
//! before a call gets here, and turns an [`FnError`] into an HTTP answer.

pub mod blob;
mod cache;
pub mod error;
pub mod ops;
pub mod seam;
pub mod slots;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ordo_env::{Number, Unit};
use serde_json::Value;
use tokio::sync::OnceCell;
use wasmtime::{
    Caller, Config, Engine, Extern, Instance, InstancePre, Linker, Memory, Module, ResourceLimiter,
    Store, Trap, Val,
};
use wasmtime_wizer::{InstanceState, SnapshotVal, ValType, Wizer};

pub use blob::{BlobError, FnBlob, FnBlobs, NoBlobs, BLOB_BYTES_ENV, DEFAULT_BLOB_BYTES};
pub use cache::{CacheOutcome, CacheWrite};
pub use error::{BusyScope, FnError, Limit, Remedy};
pub use ops::{FnOpAnswer, FnOps, NoOps, OpError, DEFAULT_MAX_OPS};
pub use seam::{
    FetchError, FnFetch, FnFetchRequest, FnFetchResponse, FnMacAnswer, FnMacRequest, HeaderValue,
    HeldValue, MacHash,
};
pub use slots::Slot;

/// The engine module, built by `scripts/build-fn-engine.sh`.
pub const ENGINE_WASM: &[u8] = include_bytes!("../engine/ordo_fn_js.wasm");

/// How often the epoch ticks. Wall time is enforced to this granularity.
const TICK: Duration = Duration::from_millis(10);

/// Outbound calls one call may make when nothing is set
/// (`ORDO_FN_FETCHES`).
pub const DEFAULT_MAX_FETCHES: u32 = 50;

/// The most outbound calls a deployment lets one call make when nothing is
/// set (`ORDO_FN_FETCHES_CEILING`).
pub const MAX_FETCHES_CEILING: u32 = 500;

/// The limits one call runs under. Plan §9 gives the defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    pub memory_bytes: usize,
    pub cpu: Duration,
    pub wall: Duration,
    /// Outbound calls per call.
    pub max_fetches: u32,
    /// Log kept per call; the rest is dropped and the log marked truncated.
    pub log_bytes: usize,
    /// The function's answer, as JSON text.
    pub output_bytes: usize,
    /// Bytes read through `ctx.blob`, all files together
    /// ([`BLOB_BYTES_ENV`]).
    pub blob_bytes: u64,
    /// Op calls through `ctx.op` per call.
    pub max_ops: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            memory_bytes: 128 * 1024 * 1024,
            cpu: Duration::from_secs(10),
            wall: Duration::from_secs(60),
            max_fetches: DEFAULT_MAX_FETCHES,
            log_bytes: 64 * 1024,
            output_bytes: 1024 * 1024,
            blob_bytes: DEFAULT_BLOB_BYTES,
            max_ops: DEFAULT_MAX_OPS,
        }
    }
}

impl Limits {
    /// The ceilings a deployment owner sets by default: a function's own
    /// `limit` may ask for up to these.
    pub fn ceilings() -> Self {
        Self {
            memory_bytes: 512 * 1024 * 1024,
            cpu: Duration::from_secs(60),
            wall: Duration::from_secs(15 * 60),
            max_fetches: MAX_FETCHES_CEILING,
            log_bytes: 1024 * 1024,
            output_bytes: 16 * 1024 * 1024,
            blob_bytes: 1024 * 1024 * 1024,
            max_ops: 500,
        }
    }

    /// These limits, each held to `ceiling`.
    pub fn within(&self, ceiling: &Limits) -> Limits {
        Limits {
            memory_bytes: self.memory_bytes.min(ceiling.memory_bytes),
            cpu: self.cpu.min(ceiling.cpu),
            wall: self.wall.min(ceiling.wall),
            max_fetches: self.max_fetches.min(ceiling.max_fetches),
            log_bytes: self.log_bytes.min(ceiling.log_bytes),
            output_bytes: self.output_bytes.min(ceiling.output_bytes),
            blob_bytes: self.blob_bytes.min(ceiling.blob_bytes),
            max_ops: self.max_ops.min(ceiling.max_ops),
        }
    }
}

/// The most function calls at once for 1 tenant on 1 replica. Unset, a tenant
/// may use every slot the replica has (owner, 2026-12-27): the replica's limit
/// bounds the memory, and [`slots`] shares it out when tenants compete. Floor
/// 1: 0 would let nothing run.
pub const PER_TENANT: Number = Number::optional(
    "ORDO_FN_PER_TENANT",
    Unit::Count,
    "the replica's own limit, ORDO_FN_PER_REPLICA",
)
.at_least(1)
.at_most(10_000);

/// Function calls at once on 1 replica, every tenant together. Floor 1, for
/// the same reason. Cap 10000: each call holds an engine instance in memory.
pub const PER_REPLICA: Number = Number::new("ORDO_FN_PER_REPLICA", Unit::Count, 100)
    .at_least(1)
    .at_most(10_000);

/// Settings for the host as a whole.
#[derive(Debug, Clone)]
pub struct HostConfig {
    /// The most calls running at once for one tenant ([`PER_TENANT`]).
    /// `None`: as many as the process may run.
    pub per_space: Option<usize>,
    /// Calls running at once in this process ([`PER_REPLICA`]).
    pub per_process: usize,
    /// Fuel that stands for one millisecond of CPU. Measured on the Boa
    /// engine on 2026-10-31 (Apple M-series): 5 to 8 million per ms, so the
    /// default is 6 million. See `tests/run.rs`, `fuel_rate_is_measured`.
    pub fuel_per_cpu_ms: u64,
    /// What a function's `limit` may reach.
    pub ceilings: Limits,
    /// Where the compiled engine is kept between starts (`src/cache.rs`).
    /// `None` compiles at every start. The engine is shared per process, so
    /// the first host made decides.
    pub engine_cache: Option<PathBuf>,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            per_space: None,
            per_process: PER_REPLICA.default() as usize,
            fuel_per_cpu_ms: 6_000_000,
            ceilings: Limits::ceilings(),
            engine_cache: None,
        }
    }
}

/// How this process got its engine: loaded from the cache or compiled.
#[derive(Debug, Clone)]
pub struct EngineStart {
    /// From the start of the build to an engine ready to instantiate.
    pub took: Duration,
    pub cache: CacheOutcome,
    pub write: CacheWrite,
}

/// What started a run: `ctx.trigger`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    /// The page called it, or a backfill did.
    Call,
    /// `trigger every ...`
    Schedule,
    /// `trigger when ...`
    Change,
}

impl Wake {
    /// The word the function reads.
    pub fn as_str(self) -> &'static str {
        match self {
            Wake::Call => "call",
            Wake::Schedule => "schedule",
            Wake::Change => "change",
        }
    }
}

/// One call to run.
pub struct FnCall {
    pub space: String,
    pub function: String,
    /// The program version the code belongs to.
    pub version: String,
    /// Stable across retries; the function may use it as an idempotency key.
    pub run_id: String,
    /// What started it, as the function reads it in `ctx.trigger`.
    pub wake: Wake,
    /// The bundled ES module.
    pub code: Arc<[u8]>,
    pub input: Value,
    /// Hosts the function may reach, exactly as declared.
    pub egress: Vec<String>,
    /// Secret names the function may use.
    pub secrets: Vec<String>,
    pub limits: Limits,
    pub fetch: Arc<dyn FnFetch>,
    /// Removes live secret values from log lines and error messages.
    pub scrub: Arc<dyn Scrub>,
    /// Reads files as the person calling. [`NoBlobs`] when the deployment
    /// has no file storage.
    pub blobs: Arc<dyn FnBlobs>,
    /// The handles in the call's `blob` arguments: the only files
    /// `ctx.blob` may read.
    pub blob_args: Vec<String>,
    /// The ops `ctx.op` may call: the function's `uses`, exactly as
    /// declared. Empty reaches no op.
    pub uses: Vec<String>,
    /// Calls ops as the person calling. [`NoOps`] for a function with no
    /// `uses`.
    pub ops: Arc<dyn FnOps>,
    /// **Sealed values the input carries as handles** (a backfill function,
    /// owner ruling 2026-11-30): each input row's field named in
    /// `sealed_fields` holds `{"$sealed": n}`, and `held[n]` is its value.
    /// The value stays here: the code gets a handle, as for a sealed field
    /// an op answered, and `ctx.sealed` puts it in a header. Empty for a
    /// call from the door.
    pub held: Vec<Vec<u8>>,
    pub sealed_fields: Vec<String>,
}

/// Removes every live secret value of a tenant from text the function
/// wrote. The egress kernel already replaces a value an outside API echoes
/// back, so this is the second line, for logs and thrown messages.
pub trait Scrub: Send + Sync {
    fn scrub(&self, space: &str, text: &str) -> String;
}

/// Scrubs nothing: for a host with no secret store.
pub struct NoScrub;

impl Scrub for NoScrub {
    fn scrub(&self, _space: &str, text: &str) -> String {
        text.to_owned()
    }
}

/// One log line the function wrote, already scrubbed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    /// 0 debug, 1 info, 2 warn, 3 error.
    pub level: u8,
    pub text: String,
}

/// What a call did, for `$fnruns` and metrics. Never the input or output.
#[derive(Debug, Clone, Default)]
pub struct RunReport {
    pub wall: Duration,
    /// Making the fresh instance from the snapshot.
    pub instantiate: Duration,
    pub fuel: u64,
    pub cpu_ms: u64,
    pub peak_memory: usize,
    pub fetches: u32,
    pub hosts: Vec<String>,
    /// Outbound calls refused for where they go, kept even when the code
    /// caught the refusal (owner, 2026-12-24). One entry per host and
    /// reason, with a count and the first and last time. At most
    /// [`Limits::max_fetches`] entries; [`RunReport::blocked_more`] counts
    /// the attempts past that.
    pub blocked: Vec<BlockedCall>,
    /// Blocked attempts at a host and reason past the entry cap.
    pub blocked_more: u64,
    pub bytes_out: u64,
    pub bytes_in: u64,
    /// Files read through `ctx.blob`, and their bytes.
    pub blob_reads: u32,
    pub blob_bytes: u64,
    /// Ops called through `ctx.op`, refused ones included.
    pub op_calls: u32,
    pub logs: Vec<LogLine>,
    pub logs_truncated: bool,
}

/// Repeated blocked attempts at one host for one reason, collapsed.
///
/// Only the host, and the port when it is not 443: a URL's path and query
/// may hold a secret, so they are never kept. Never a header or a body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedCall {
    /// `api.example.com`, or `api.example.com:8443`.
    pub host: String,
    /// The reason word the function was given: `host_not_allowed`,
    /// `host_denied` or `secret_host_mismatch`.
    pub reason: String,
    pub count: u64,
    /// Unix milliseconds.
    pub first_ms: u64,
    pub last_ms: u64,
}

/// A finished call.
#[derive(Debug)]
pub struct FnRun {
    pub outcome: Result<Value, FnError>,
    pub report: RunReport,
}

impl FnRun {
    /// The outcome class `$fnruns` records.
    pub fn class(&self) -> &str {
        match &self.outcome {
            Ok(_) => "ok",
            Err(e) => e.code(),
        }
    }
}

/// The compiled, snapshotted engine. One per process.
struct FnEngine {
    engine: Engine,
    pre: InstancePre<Guest>,
    stop: Arc<AtomicBool>,
    start: EngineStart,
}

impl Drop for FnEngine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

static SHARED: OnceCell<Arc<FnEngine>> = OnceCell::const_new();

impl FnEngine {
    async fn shared(cache: Option<&Path>) -> Result<Arc<FnEngine>, FnError> {
        SHARED
            .get_or_try_init(|| async { FnEngine::build(cache).await.map(Arc::new) })
            .await
            .cloned()
    }

    async fn build(cache_dir: Option<&Path>) -> Result<FnEngine, FnError> {
        let started = Instant::now();
        let engine_err = |what: &str, e: wasmtime::Error| FnError::Engine {
            message: format!("{what}: {e:#}"),
        };
        let mut cfg = Config::new();
        cfg.consume_fuel(true);
        cfg.epoch_interruption(true);
        cfg.memory_init_cow(true);
        let engine = Engine::new(&cfg).map_err(|e| engine_err("engine config", e))?;
        let mut linker = Linker::<Guest>::new(&engine);
        define_imports(&mut linker).map_err(|e| engine_err("imports", e))?;

        let cache = cache_dir.map(|d| cache::EngineCache::new(d, &engine, ENGINE_WASM));
        let found = match &cache {
            Some(c) => c.load(&engine),
            None => Err(CacheOutcome::Off),
        };
        let (module, outcome, write) = match found {
            Ok(m) => {
                let path = cache
                    .as_ref()
                    .map(|c| c.path().to_owned())
                    .unwrap_or_default();
                (m, CacheOutcome::Hit(path), CacheWrite::Skipped)
            }
            Err(outcome) => {
                let mut m = snapshot_engine(&engine, &linker).await?;
                let write = match &cache {
                    Some(c) => c.store(&m),
                    None => CacheWrite::Skipped,
                };
                // Run from the file just written, as a restart would: a
                // module mapped from a file shares its memory image
                // copy-on-write on every platform (8 µs an instance on
                // macOS, against about 90 µs copied).
                if let (Some(c), CacheWrite::Written(_)) = (&cache, &write) {
                    if let Ok(loaded) = c.load(&engine) {
                        m = loaded;
                    }
                }
                (m, outcome, write)
            }
        };
        let pre = linker
            .instantiate_pre(&module)
            .map_err(|e| engine_err("pre-instantiate", e))?;

        let stop = Arc::new(AtomicBool::new(false));
        {
            let engine = engine.clone();
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("ordo-fn-epoch".into())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(TICK);
                        engine.increment_epoch();
                    }
                })
                .map_err(|e| FnError::Engine {
                    message: format!("epoch thread: {e}"),
                })?;
        }
        let start = EngineStart {
            took: started.elapsed(),
            cache: outcome,
            write,
        };
        Ok(FnEngine {
            engine,
            pre,
            stop,
            start,
        })
    }
}

/// Compiles the engine, boots it once, and compiles the snapshot: the
/// module every call starts from. About a second; the cache skips it.
async fn snapshot_engine(engine: &Engine, linker: &Linker<Guest>) -> Result<Module, FnError> {
    let engine_err = |what: &str, e: wasmtime::Error| FnError::Engine {
        message: format!("{what}: {e:#}"),
    };
    let mut wizer = Wizer::new();
    wizer.init_func("ordo_init");
    let (cx, instrumented) = wizer
        .instrument(ENGINE_WASM)
        .map_err(|e| engine_err("instrument", e))?;
    let module = Module::new(engine, &instrumented).map_err(|e| engine_err("compile engine", e))?;
    let mut store = Store::new(engine, Guest::boot());
    store.limiter(|g| &mut g.limiter);
    store
        .set_fuel(u64::MAX / 2)
        .map_err(|e| engine_err("fuel", e))?;
    store.set_epoch_deadline(u64::MAX / 2);
    let instance = linker
        .instantiate_async(&mut store, &module)
        .await
        .map_err(|e| engine_err("instantiate engine", e))?;
    let init = instance
        .get_typed_func::<(), ()>(&mut store, "ordo_init")
        .map_err(|e| engine_err("ordo_init", e))?;
    init.call_async(&mut store, ())
        .await
        .map_err(|e| engine_err("engine boot", e))?;
    let snapshot = wizer
        .snapshot(
            &cx,
            &mut Snap {
                store: &mut store,
                instance,
            },
        )
        .await
        .map_err(|e| engine_err("snapshot", e))?;
    drop(store);
    Module::new(engine, &snapshot).map_err(|e| engine_err("compile snapshot", e))
}

/// wizer reads the booted instance's state through this.
struct Snap<'a> {
    store: &'a mut Store<Guest>,
    instance: Instance,
}

impl InstanceState for Snap<'_> {
    async fn global_get(&mut self, name: &str, _: ValType) -> SnapshotVal {
        let global = self
            .instance
            .get_global(&mut *self.store, name)
            .expect("wizer names an exported global");
        match global.get(&mut *self.store) {
            Val::I32(x) => SnapshotVal::I32(x),
            Val::I64(x) => SnapshotVal::I64(x),
            Val::F32(x) => SnapshotVal::F32(x),
            Val::F64(x) => SnapshotVal::F64(x),
            Val::V128(x) => SnapshotVal::V128(x.as_u128()),
            _ => panic!("the engine has a global wizer cannot snapshot"),
        }
    }

    async fn memory_contents(&mut self, name: &str, contents: impl FnOnce(&[u8]) + Send) {
        let memory = self
            .instance
            .get_memory(&mut *self.store, name)
            .expect("wizer names an exported memory");
        contents(memory.data(&*self.store))
    }
}

/// Runs function calls. Cheap to make: the engine is shared per process.
pub struct FnHost {
    engine: Arc<FnEngine>,
    config: HostConfig,
    slots: Arc<slots::Slots>,
}

impl FnHost {
    /// The first host in a process compiles and snapshots the engine, which
    /// takes seconds. Every later one reuses it.
    pub async fn new(config: HostConfig) -> Result<FnHost, FnError> {
        let engine = FnEngine::shared(config.engine_cache.as_deref()).await?;
        Ok(FnHost::with(engine, config))
    }

    /// A host with an engine of its own, built now and never shared. For
    /// tests and measurements of the engine start; a server uses [`FnHost::new`].
    #[doc(hidden)]
    pub async fn unshared(config: HostConfig) -> Result<FnHost, FnError> {
        let engine = FnEngine::build(config.engine_cache.as_deref()).await?;
        Ok(FnHost::with(Arc::new(engine), config))
    }

    fn with(engine: Arc<FnEngine>, config: HostConfig) -> FnHost {
        FnHost {
            engine,
            slots: slots::Slots::new(config.per_process, config.per_space),
            config,
        }
    }

    /// How this process's engine was built or loaded.
    pub fn engine_start(&self) -> &EngineStart {
        &self.engine.start
    }

    pub fn config(&self) -> &HostConfig {
        &self.config
    }

    /// A slot for a call that does not wait: a page call. Refused when the
    /// replica is full, or when `space` is at a cap of its own.
    pub fn slot(&self, space: &str) -> Result<Slot, FnError> {
        self.slots.now(space)
    }

    /// A slot for a call that may wait for one: a run its trigger woke. While
    /// the replica is full it waits for at most `at_most`, and a freed slot
    /// goes to the waiting tenant that holds the fewest.
    pub async fn slot_within(&self, space: &str, at_most: Duration) -> Result<Slot, FnError> {
        self.slots.wait(space, at_most).await
    }

    /// [`FnHost::call_in`] a slot taken now, or the refusal.
    pub async fn call(&self, call: FnCall) -> FnRun {
        match self.slot(&call.space) {
            Ok(slot) => self.call_in(slot, call).await,
            Err(e) => FnRun {
                outcome: Err(e),
                report: RunReport::default(),
            },
        }
    }

    /// Runs one call in a fresh instance, holding `_slot` until it ends.
    /// Never panics on the function's account: every failure is an
    /// [`FnError`] in the outcome.
    pub async fn call_in(&self, _slot: Slot, call: FnCall) -> FnRun {
        let started = Instant::now();
        let limits = call.limits.within(&self.config.ceilings);
        let wall = limits.wall;
        let fuel_per_ms = self.config.fuel_per_cpu_ms.max(1);
        let fuel = (limits.cpu.as_millis() as u64).saturating_mul(fuel_per_ms);
        let scrub = call.scrub.clone();
        let space = call.space.clone();

        let mut store = Store::new(&self.engine.engine, Guest::for_call(&call, &limits));
        store.limiter(|g| &mut g.limiter);
        let mut report = RunReport::default();
        if let Err(e) = store.set_fuel(fuel) {
            return FnRun {
                outcome: Err(FnError::Engine {
                    message: format!("fuel: {e:#}"),
                }),
                report,
            };
        }
        store.set_epoch_deadline(wall.as_millis() as u64 / TICK.as_millis() as u64 + 1);
        store.epoch_deadline_trap();

        let run = run_in(&self.engine.pre, &mut store, &call, &mut report);
        let outcome = match tokio::time::timeout(wall, run).await {
            Ok(r) => r,
            Err(_) => Err(FnError::Timeout {
                limit: Limit::Wall,
                after: wall,
            }),
        };
        let used = fuel.saturating_sub(store.get_fuel().unwrap_or(0));
        let outcome = outcome.map_err(|e| match e {
            // A fuel trap and a wall trap look alike from inside; the fuel
            // count says which it was.
            FnError::Timeout { .. } if used >= fuel => FnError::Timeout {
                limit: Limit::Cpu,
                after: limits.cpu,
            },
            // The trap knows which limit stopped it, not how long that was.
            FnError::Timeout {
                limit: Limit::Wall, ..
            } => FnError::Timeout {
                limit: Limit::Wall,
                after: wall,
            },
            FnError::Threw { message, stack } => FnError::Threw {
                message: scrub.scrub(&space, &message),
                stack: scrub.scrub(&space, &stack),
            },
            other => other,
        });
        let guest = store.into_data();
        report.wall = started.elapsed();
        report.fuel = used;
        report.cpu_ms = used / fuel_per_ms;
        report.peak_memory = guest.limiter.peak;
        report.fetches = guest.fetches;
        report.hosts = guest.hosts;
        report.blocked = guest.blocked;
        report.blocked_more = guest.blocked_more;
        report.bytes_out = guest.bytes_out;
        report.bytes_in = guest.bytes_in;
        report.blob_reads = guest.blob_reads;
        report.blob_bytes = guest.blob_bytes;
        report.op_calls = guest.op_calls;
        report.logs = guest.logs;
        report.logs_truncated = guest.logs_truncated;
        FnRun { outcome, report }
    }
}

async fn run_in(
    pre: &InstancePre<Guest>,
    store: &mut Store<Guest>,
    call: &FnCall,
    report: &mut RunReport,
) -> Result<Value, FnError> {
    let t = Instant::now();
    let instance = pre
        .instantiate_async(&mut *store)
        .await
        .map_err(|e| classify(store, e))?;
    report.instantiate = t.elapsed();

    let env = serde_json::json!({
        "input": call.input,
        "sealedFields": call.sealed_fields,
        "ctx": {
            "tenant": call.space,
            "function": call.function,
            "version": call.version,
            "runId": call.run_id,
            "trigger": call.wake.as_str(),
        }
    })
    .to_string();
    let memory = instance
        .get_memory(&mut *store, "memory")
        .ok_or_else(|| FnError::Engine {
            message: "the engine exports no memory".into(),
        })?;
    let code_ptr = place(store, &instance, &memory, &call.code).await?;
    let env_ptr = place(store, &instance, &memory, env.as_bytes()).await?;
    let run = instance
        .get_typed_func::<(i32, i32, i32, i32), i32>(&mut *store, "ordo_run")
        .map_err(|e| FnError::Engine {
            message: format!("ordo_run: {e:#}"),
        })?;
    run.call_async(
        &mut *store,
        (code_ptr, call.code.len() as i32, env_ptr, env.len() as i32),
    )
    .await
    .map_err(|e| classify(store, e))?;

    let guest = store.data_mut();
    if guest.output_over {
        return Err(FnError::BadOutput {
            reason: format!(
                "the answer is over the limit of {} bytes",
                guest.limits_output
            ),
        });
    }
    let raw = guest.result.take().ok_or_else(|| FnError::Engine {
        message: "the engine returned no answer".into(),
    })?;
    // A live secret value in the answer is replaced like one in a log
    // line. A replacement that leaves the answer unreadable refuses it.
    let raw = match &guest.scrub {
        Some(f) => {
            let text = String::from_utf8_lossy(&raw);
            let clean = guest.scrub_held(&f.scrub(&guest.space, &text));
            if clean == text {
                raw
            } else {
                clean.into_bytes()
            }
        }
        None => raw,
    };
    let answer: Value = serde_json::from_slice(&raw).map_err(|e| FnError::BadOutput {
        reason: format!("not JSON: {e}"),
    })?;
    if let Some(v) = answer.get("ok") {
        return Ok(v.clone());
    }
    let err = answer.get("error").cloned().unwrap_or(Value::Null);
    let text = |k: &str| err.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let code = text("code");
    // Only a refusal the host itself issued in this call may set the
    // outcome class; a function cannot claim one by throwing `{code}`.
    if let Some(e) = guest.blob_refusals.iter().find(|e| e.kind() == code) {
        return Err(FnError::Blob(e.clone()));
    }
    if let Some(e) = guest.op_refusals.iter().find(|e| e.kind() == code) {
        return Err(FnError::Op(e.clone()));
    }
    if !code.is_empty() && guest.issued.contains(&code) {
        return Err(FnError::Fetch {
            code,
            message: text("message"),
        });
    }
    Err(FnError::Threw {
        message: guest.scrub_held(&text("message")),
        stack: guest.scrub_held(&text("stack")),
    })
}

/// Copies `bytes` into the guest through its allocator.
async fn place(
    store: &mut Store<Guest>,
    instance: &Instance,
    memory: &Memory,
    bytes: &[u8],
) -> Result<i32, FnError> {
    let alloc = instance
        .get_typed_func::<i32, i32>(&mut *store, "ordo_alloc")
        .map_err(|e| FnError::Engine {
            message: format!("ordo_alloc: {e:#}"),
        })?;
    let ptr = alloc
        .call_async(&mut *store, bytes.len() as i32)
        .await
        .map_err(|e| classify(store, e))?;
    memory
        .write(&mut *store, ptr as u32 as usize, bytes)
        .map_err(|e| FnError::Engine {
            message: format!("write input: {e}"),
        })?;
    Ok(ptr)
}

/// Turns a trap into the limit or failure behind it.
fn classify(store: &Store<Guest>, e: wasmtime::Error) -> FnError {
    if store.data().limiter.hit {
        return FnError::OutOfMemory {
            limit_bytes: store.data().limiter.limit,
        };
    }
    match e.downcast_ref::<Trap>() {
        Some(Trap::OutOfFuel) => FnError::Timeout {
            limit: Limit::Cpu,
            after: Duration::ZERO,
        },
        Some(Trap::Interrupt) => FnError::Timeout {
            limit: Limit::Wall,
            after: Duration::ZERO,
        },
        Some(Trap::StackOverflow) => FnError::Threw {
            message: "stack overflow".into(),
            stack: String::new(),
        },
        _ => FnError::Engine {
            message: format!("{e:#}"),
        },
    }
}

/// Memory limit, and the peak a call reached.
struct MemLimiter {
    limit: usize,
    peak: usize,
    hit: bool,
}

impl ResourceLimiter for MemLimiter {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        if desired > self.limit {
            self.hit = true;
            return Ok(false);
        }
        self.peak = self.peak.max(desired);
        Ok(true)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(desired <= 1_000_000)
    }
}

/// The state one instance's imports see.
struct Guest {
    limiter: MemLimiter,
    space: String,
    egress: Vec<String>,
    /// `egress`, read by the one matcher (`ordo_egress::HostPattern`).
    allow: ordo_egress::Allowlist,
    secrets: Vec<String>,
    fetch: Option<Arc<dyn FnFetch>>,
    scrub: Option<Arc<dyn Scrub>>,
    max_fetches: u32,
    fetches: u32,
    hosts: Vec<String>,
    blocked: Vec<BlockedCall>,
    blocked_more: u64,
    bytes_out: u64,
    bytes_in: u64,
    reply: Vec<u8>,
    /// Refusal codes this host issued during the call.
    issued: Vec<String>,
    blobs: Option<Arc<dyn FnBlobs>>,
    /// Lowercase hex, as the door bound them.
    blob_args: Vec<String>,
    blob_limit: u64,
    blob_reads: u32,
    blob_bytes: u64,
    /// The `ctx.blob` refusals issued during the call.
    blob_refusals: Vec<BlobError>,
    ops: Option<Arc<dyn FnOps>>,
    uses: Vec<String>,
    max_ops: u32,
    op_calls: u32,
    /// The `ctx.op` refusals issued during the call.
    op_refusals: Vec<OpError>,
    /// Sealed values ops answered, or the input carried, by handle number.
    /// They never enter the instance.
    held: Vec<Vec<u8>>,
    result: Option<Vec<u8>>,
    limits_output: usize,
    output_over: bool,
    logs: Vec<LogLine>,
    log_bytes: usize,
    log_limit: usize,
    logs_truncated: bool,
}

impl Guest {
    /// The state the engine boots in, before the snapshot. It can reach
    /// nothing.
    fn boot() -> Guest {
        Guest {
            limiter: MemLimiter {
                limit: 512 * 1024 * 1024,
                peak: 0,
                hit: false,
            },
            space: String::new(),
            egress: Vec::new(),
            allow: ordo_egress::Allowlist::of(&[]),
            secrets: Vec::new(),
            fetch: None,
            scrub: None,
            max_fetches: 0,
            fetches: 0,
            hosts: Vec::new(),
            blocked: Vec::new(),
            blocked_more: 0,
            bytes_out: 0,
            bytes_in: 0,
            reply: Vec::new(),
            issued: Vec::new(),
            blobs: None,
            blob_args: Vec::new(),
            blob_limit: 0,
            blob_reads: 0,
            blob_bytes: 0,
            blob_refusals: Vec::new(),
            ops: None,
            uses: Vec::new(),
            max_ops: 0,
            op_calls: 0,
            op_refusals: Vec::new(),
            held: Vec::new(),
            result: None,
            limits_output: 0,
            output_over: false,
            logs: Vec::new(),
            log_bytes: 0,
            log_limit: 64 * 1024,
            logs_truncated: false,
        }
    }

    fn for_call(call: &FnCall, limits: &Limits) -> Guest {
        let mut g = Guest::boot();
        g.limiter.limit = limits.memory_bytes;
        g.space = call.space.clone();
        g.egress = call.egress.iter().map(|h| h.to_ascii_lowercase()).collect();
        g.allow = ordo_egress::Allowlist::of(&g.egress);
        g.secrets = call.secrets.clone();
        g.fetch = Some(call.fetch.clone());
        g.scrub = Some(call.scrub.clone());
        g.blobs = Some(call.blobs.clone());
        g.blob_args = call
            .blob_args
            .iter()
            .map(|h| h.to_ascii_lowercase())
            .collect();
        g.blob_limit = limits.blob_bytes;
        g.ops = Some(call.ops.clone());
        g.uses = call.uses.clone();
        g.held = call.held.clone();
        g.max_ops = limits.max_ops;
        g.max_fetches = limits.max_fetches;
        g.limits_output = limits.output_bytes;
        g.log_limit = limits.log_bytes;
        g
    }

    /// `text` with each held value replaced, as a live secret's is. The
    /// instance never holds one, so this is a second line, for a value an
    /// outside answer or another field carried in.
    fn scrub_held(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for v in &self.held {
            let Ok(v) = std::str::from_utf8(v) else {
                continue;
            };
            if v.len() >= 4 && out.contains(v) {
                out = out.replace(v, "[secret]");
            }
        }
        out
    }

    fn push_log(&mut self, level: u8, text: String) {
        if self.logs_truncated {
            return;
        }
        if self.log_bytes + text.len() > self.log_limit {
            self.logs_truncated = true;
            self.logs.push(LogLine {
                level: 2,
                text: "[log truncated: the per-call limit was reached]".into(),
            });
            return;
        }
        self.log_bytes += text.len();
        self.logs.push(LogLine { level, text });
    }
}

fn guest_bytes(caller: &mut Caller<'_, Guest>, ptr: i32, len: i32) -> Option<Vec<u8>> {
    let mem = match caller.get_export("memory") {
        Some(Extern::Memory(m)) => m,
        _ => return None,
    };
    let (ptr, len) = (ptr as u32 as usize, len as u32 as usize);
    mem.data(&*caller)
        .get(ptr..ptr.checked_add(len)?)
        .map(<[u8]>::to_vec)
}

fn define_imports(linker: &mut Linker<Guest>) -> wasmtime::Result<()> {
    linker.func_wrap_async(
        "ordo",
        "fetch",
        |mut caller: Caller<'_, Guest>, (ptr, len, body_ptr, body_len): (i32, i32, i32, i32)| {
            Box::new(async move {
                let req = guest_bytes(&mut caller, ptr, len).unwrap_or_default();
                let body = guest_bytes(&mut caller, body_ptr, body_len).unwrap_or_default();
                let reply = guest_fetch(caller.data_mut(), &req, body).await;
                let g = caller.data_mut();
                let (bytes, refused) = match reply {
                    Ok(b) => (b, false),
                    Err(e) => {
                        g.issued.push(e.code.clone());
                        let b = serde_json::json!({ "code": e.code, "message": e.message })
                            .to_string()
                            .into_bytes();
                        (b, true)
                    }
                };
                let n = bytes.len() as i32;
                g.reply = bytes;
                if refused {
                    -n
                } else {
                    n
                }
            })
        },
    )?;
    linker.func_wrap_async(
        "ordo",
        "mac",
        |mut caller: Caller<'_, Guest>,
         (req_ptr, req_len, data_ptr, data_len): (i32, i32, i32, i32)| {
            Box::new(async move {
                let req = guest_bytes(&mut caller, req_ptr, req_len).unwrap_or_default();
                let data = guest_bytes(&mut caller, data_ptr, data_len).unwrap_or_default();
                let reply = guest_mac(caller.data_mut(), &req, data).await;
                let g = caller.data_mut();
                let (bytes, refused) = match reply {
                    Ok(b) => (b, false),
                    Err(e) => {
                        g.issued.push(e.code.clone());
                        let b = serde_json::json!({ "code": e.code, "message": e.message })
                            .to_string()
                            .into_bytes();
                        (b, true)
                    }
                };
                let n = bytes.len() as i32;
                g.reply = bytes;
                if refused {
                    -n
                } else {
                    n
                }
            })
        },
    )?;
    linker.func_wrap_async(
        "ordo",
        "blob",
        |mut caller: Caller<'_, Guest>, (ptr, len): (i32, i32)| {
            Box::new(async move {
                let req = guest_bytes(&mut caller, ptr, len).unwrap_or_default();
                let reply = guest_blob(caller.data_mut(), &req).await;
                let g = caller.data_mut();
                let (bytes, refused) = match reply {
                    Ok(b) => (b, false),
                    Err(e) => {
                        let b = serde_json::json!({ "code": e.kind(), "message": e.to_string() })
                            .to_string()
                            .into_bytes();
                        g.blob_refusals.push(e);
                        (b, true)
                    }
                };
                let n = bytes.len() as i32;
                g.reply = bytes;
                if refused {
                    -n
                } else {
                    n
                }
            })
        },
    )?;
    linker.func_wrap_async(
        "ordo",
        "op",
        |mut caller: Caller<'_, Guest>, (ptr, len): (i32, i32)| {
            Box::new(async move {
                let req = guest_bytes(&mut caller, ptr, len).unwrap_or_default();
                let reply = guest_op(caller.data_mut(), &req).await;
                let g = caller.data_mut();
                let (bytes, refused) = match reply {
                    Ok(b) => (b, false),
                    Err(e) => {
                        let b = serde_json::json!({ "code": e.kind(), "message": e.to_string() })
                            .to_string()
                            .into_bytes();
                        g.op_refusals.push(e);
                        (b, true)
                    }
                };
                let n = bytes.len() as i32;
                g.reply = bytes;
                if refused {
                    -n
                } else {
                    n
                }
            })
        },
    )?;
    linker.func_wrap(
        "ordo",
        "take_reply",
        |mut caller: Caller<'_, Guest>, ptr: i32| -> wasmtime::Result<()> {
            let reply = std::mem::take(&mut caller.data_mut().reply);
            let mem = match caller.get_export("memory") {
                Some(Extern::Memory(m)) => m,
                _ => wasmtime::bail!("no memory"),
            };
            mem.write(&mut caller, ptr as u32 as usize, &reply)?;
            Ok(())
        },
    )?;
    linker.func_wrap(
        "ordo",
        "log",
        |mut caller: Caller<'_, Guest>, level: i32, ptr: i32, len: i32| {
            let bytes = guest_bytes(&mut caller, ptr, len).unwrap_or_default();
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let g = caller.data_mut();
            let text = match &g.scrub {
                Some(f) => f.scrub(&g.space, &text),
                None => text,
            };
            let text = g.scrub_held(&text);
            g.push_log(level.clamp(0, 3) as u8, text);
        },
    )?;
    linker.func_wrap(
        "ordo",
        "result",
        |mut caller: Caller<'_, Guest>, ptr: i32, len: i32| {
            let limit = caller.data().limits_output;
            // The answer is `{"ok":...}` around the function's own JSON.
            if len as u32 as usize > limit + 16 {
                caller.data_mut().output_over = true;
                return;
            }
            let bytes = guest_bytes(&mut caller, ptr, len);
            caller.data_mut().result = bytes;
        },
    )?;
    linker.func_wrap("ordo", "now_ms", || -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as f64)
            .unwrap_or(0.0)
    })?;
    linker.func_wrap(
        "ordo",
        "random",
        |mut caller: Caller<'_, Guest>, ptr: i32, len: i32| -> wasmtime::Result<()> {
            let mut buf = vec![0u8; len as u32 as usize];
            fill_random(&mut buf);
            let mem = match caller.get_export("memory") {
                Some(Extern::Memory(m)) => m,
                _ => wasmtime::bail!("no memory"),
            };
            mem.write(&mut caller, ptr as u32 as usize, &buf)?;
            Ok(())
        },
    )?;
    Ok(())
}

/// Bytes for `Math.random`, from the operating system, fresh per instance.
fn fill_random(buf: &mut [u8]) {
    if getrandom::getrandom(buf).is_err() {
        buf.fill(0);
    }
}

/// The wire shape of a guest request, as the prelude writes it.
#[derive(serde::Deserialize)]
struct WireRequest {
    method: String,
    url: String,
    #[serde(default)]
    headers: Vec<(String, WireHeader)>,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum WireHeader {
    Plain {
        plain: String,
    },
    Secret {
        secret: String,
        template: String,
    },
    /// `ctx.sealed(handle)`: the number of a value an op answered.
    Held {
        held: usize,
        template: String,
    },
}

/// One `fetch` from the guest: checked against the declaration, then handed
/// to the egress seam. The reply is the JSON the prelude reads.
/// A fetch the host refused, or the kernel's refusal as the guest sees it.
struct Refused {
    code: String,
    message: String,
}

impl Refused {
    fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Refused {
            code: code.into(),
            message: message.into(),
        }
    }
}

async fn guest_fetch(g: &mut Guest, raw: &[u8], body: Vec<u8>) -> Result<Vec<u8>, Refused> {
    let req: WireRequest = serde_json::from_slice(raw)
        .map_err(|e| Refused::new("bad_request", format!("a malformed request: {e}")))?;
    if g.fetches >= g.max_fetches {
        return Err(Refused::new(
            "fetch_limit",
            format!("more than {} outbound calls in one call", g.max_fetches),
        ));
    }
    let host = https_host(&req.url).ok_or_else(|| {
        Refused::new(
            "bad_url",
            "only https://host/... URLs may be fetched".to_owned(),
        )
    })?;
    if !g.allow.permits(&host) {
        note_blocked(g, &req.url, &host, "host_not_allowed");
        return Err(Refused::new(
            "host_not_allowed",
            format!("{host} is not in this function's egress list"),
        ));
    }
    let mut headers = Vec::with_capacity(req.headers.len());
    for (name, v) in req.headers {
        let v = match v {
            WireHeader::Plain { plain } => HeaderValue::Plain(plain),
            WireHeader::Secret { secret, template } => {
                if !g.secrets.contains(&secret) {
                    return Err(Refused::new(
                        "secret_not_listed",
                        format!("{secret} is not in this function's secrets list"),
                    ));
                }
                HeaderValue::Secret {
                    name: secret,
                    template,
                }
            }
            WireHeader::Held { held, template } => {
                let value = g.held.get(held).cloned().ok_or_else(|| {
                    Refused::new(
                        "bad_request",
                        "ctx.sealed takes a sealed field from this call's ctx.op answer",
                    )
                })?;
                HeaderValue::Held {
                    value: HeldValue::new(value),
                    template,
                }
            }
        };
        headers.push((name, v));
    }
    let fetch = g
        .fetch
        .clone()
        .ok_or_else(|| Refused::new("host_not_allowed", "no egress while booting"))?;
    g.fetches += 1;
    if !g.hosts.contains(&host) {
        g.hosts.push(host.clone());
    }
    g.bytes_out += body.len() as u64;
    let space = g.space.clone();
    let url = req.url.clone();
    let resp = match fetch
        .fetch(
            &space,
            FnFetchRequest {
                method: req.method,
                url: req.url,
                headers,
                body,
                egress: g.egress.clone(),
                secrets: g.secrets.clone(),
            },
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            // The kernel's own refusals for where a call goes: the
            // deployment's list, the deny list, a secret's hosts.
            if e.is_blocked() {
                note_blocked(g, &url, &host, e.kind());
            }
            return Err(Refused::new(e.kind(), e.to_string()));
        }
    };
    g.bytes_in += resp.body.len() as u64;
    Ok(serde_json::json!({
        "status": resp.status,
        "headers": resp.headers,
        "body": String::from_utf8_lossy(&resp.body),
    })
    .to_string()
    .into_bytes())
}

/// Keep one blocked attempt on the run's record: the host, the port when
/// it is not 443, and the reason. Repeats at the same host for the same
/// reason fold into one entry with a count and the first and last time.
/// Never the path, the query, a header or the body.
fn note_blocked(g: &mut Guest, url: &str, host: &str, reason: &str) {
    let dest = match ordo_egress::HttpsUrl::parse(url) {
        Ok(u) if u.port() != ordo_egress::dest::HTTPS_PORT => {
            if u.host().contains(':') {
                format!("[{}]:{}", u.host(), u.port())
            } else {
                format!("{}:{}", u.host(), u.port())
            }
        }
        _ => host.to_owned(),
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    if let Some(b) = g
        .blocked
        .iter_mut()
        .find(|b| b.host == dest && b.reason == reason)
    {
        b.count += 1;
        b.last_ms = now;
        return;
    }
    // One entry per host and reason, at most the call's outbound-call
    // limit of them; past it the attempts are only counted.
    if g.blocked.len() >= g.max_fetches as usize {
        g.blocked_more += 1;
        return;
    }
    g.blocked.push(BlockedCall {
        host: dest,
        reason: reason.to_owned(),
        count: 1,
        first_ms: now,
        last_ms: now,
    });
}

/// The wire shape of a guest `ctx.blob` request, as the prelude writes it.
#[derive(serde::Deserialize)]
struct WireBlob {
    handle: String,
}

/// One `ctx.blob` from the guest: the handle checked against the call's
/// `blob` arguments, the cap against what the call has read so far, then
/// the read through the seam, as the person calling. The reply is a 4-byte
/// little-endian length, that many bytes of `{"type":...}`, then the file.
async fn guest_blob(g: &mut Guest, raw: &[u8]) -> Result<Vec<u8>, BlobError> {
    let req: WireBlob = serde_json::from_slice(raw).map_err(|_| BlobError::NotArgument)?;
    let handle = req.handle.trim().to_ascii_lowercase();
    if !g.blob_args.contains(&handle) {
        return Err(BlobError::NotArgument);
    }
    let blobs = g.blobs.clone().ok_or(BlobError::NoStore)?;
    let left = g.blob_limit.saturating_sub(g.blob_bytes);
    let limit = g.blob_limit;
    let file = blobs.read(&handle, left).await.map_err(|e| match e {
        // The seam knows what was left, not the call's whole cap.
        BlobError::TooLarge { size, left, .. } => BlobError::TooLarge { size, left, limit },
        other => other,
    })?;
    // The seam refuses a file over `left` before reading it. Held again
    // here, so a seam that read it anyway still cannot pass the cap.
    let size = file.bytes.len() as u64;
    if size > left {
        return Err(BlobError::TooLarge {
            size,
            left,
            limit: g.blob_limit,
        });
    }
    g.blob_reads += 1;
    g.blob_bytes += size;
    let head = serde_json::json!({ "type": file.mime }).to_string();
    let mut out = Vec::with_capacity(4 + head.len() + file.bytes.len());
    out.extend_from_slice(&(head.len() as u32).to_le_bytes());
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(&file.bytes);
    Ok(out)
}

/// The wire shape of a guest `ctx.op` request, as the prelude writes it.
#[derive(serde::Deserialize)]
struct WireOp {
    op: String,
    #[serde(default)]
    args: serde_json::Map<String, Value>,
}

/// One `ctx.op` from the guest: the name checked against `uses`, the count
/// against the call's limit, then the call through the seam, as the person
/// calling. The reply is `{"rows": [...], "sealed": [...]}`, with each
/// sealed field's value held here and replaced by `{"$sealed": n}`.
async fn guest_op(g: &mut Guest, raw: &[u8]) -> Result<Vec<u8>, OpError> {
    let req: WireOp =
        serde_json::from_slice(raw).map_err(|_| OpError::NotUsed { op: String::new() })?;
    g.op_calls += 1;
    if !g.uses.contains(&req.op) {
        return Err(OpError::NotUsed { op: req.op });
    }
    if g.op_calls > g.max_ops {
        return Err(OpError::TooMany { limit: g.max_ops });
    }
    let ops = g.ops.clone().ok_or(OpError::Ended)?;
    let mut answer = ops.call(&req.op, req.args).await?;
    for row in &mut answer.rows {
        let Value::Object(fields) = row else {
            continue;
        };
        for name in &answer.sealed {
            let Some(v) = fields.get_mut(name) else {
                continue;
            };
            let bytes = match &*v {
                Value::Null => continue,
                Value::String(s) => s.as_bytes().to_vec(),
                other => other.to_string().into_bytes(),
            };
            let n = g.held.len();
            g.held.push(bytes);
            *v = serde_json::json!({ "$sealed": n });
        }
    }
    Ok(
        serde_json::json!({ "rows": answer.rows, "sealed": answer.sealed })
            .to_string()
            .into_bytes(),
    )
}

/// The wire shape of a guest HMAC request, as the prelude writes it. The
/// data crosses beside it as raw bytes.
#[derive(serde::Deserialize)]
struct WireMac {
    secret: String,
    hash: String,
    /// Lowercase hex. Absent signs; present verifies.
    #[serde(default)]
    signature: Option<String>,
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// One HMAC from the guest, keyed by a secret: checked against the
/// declaration, then handed to the seam. The reply is the MAC's bytes, or
/// one byte, 1 or 0, for a verify.
async fn guest_mac(g: &mut Guest, raw: &[u8], data: Vec<u8>) -> Result<Vec<u8>, Refused> {
    let req: WireMac = serde_json::from_slice(raw)
        .map_err(|e| Refused::new("bad_request", format!("a malformed HMAC request: {e}")))?;
    let hash = MacHash::named(&req.hash).ok_or_else(|| {
        Refused::new(
            "bad_request",
            format!(
                "unsupported hash {}; SHA-1, SHA-256, SHA-384 and SHA-512 are supported",
                req.hash
            ),
        )
    })?;
    if !g.secrets.contains(&req.secret) {
        let e = FetchError::SecretNotListed { name: req.secret };
        return Err(Refused::new(e.kind(), e.to_string()));
    }
    let signature = match req.signature {
        None => None,
        Some(hex) => {
            Some(unhex(&hex).ok_or_else(|| Refused::new("bad_request", "a malformed signature"))?)
        }
    };
    let fetch = g
        .fetch
        .clone()
        .ok_or_else(|| Refused::new("secret_not_listed", "no secret while booting"))?;
    let space = g.space.clone();
    let answer = fetch
        .mac(
            &space,
            FnMacRequest {
                secret: req.secret,
                hash,
                data,
                signature,
                secrets: g.secrets.clone(),
            },
        )
        .await
        .map_err(|e| Refused::new(e.kind(), e.to_string()))?;
    Ok(match answer {
        FnMacAnswer::Mac(m) => m,
        FnMacAnswer::Verified(ok) => vec![u8::from(ok)],
    })
}

/// The lowercased host of an `https://` URL, or `None`. A URL with user
/// information (`user@host`) is refused: it is how a host gets disguised.
pub fn https_host(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://").or_else(|| {
        url.get(..8)
            .filter(|p| p.eq_ignore_ascii_case("https://"))
            .map(|_| &url[8..])
    })?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.contains('@') || authority.is_empty() {
        return None;
    }
    let host = match authority.rsplit_once(':') {
        Some((h, port)) if !h.contains(']') && port.chars().all(|c| c.is_ascii_digit()) => h,
        _ => authority,
    };
    if host.is_empty() {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::https_host;

    #[test]
    fn a_url_yields_its_host() {
        assert_eq!(
            https_host("https://API.example.com/v1/x?y").as_deref(),
            Some("api.example.com")
        );
        assert_eq!(
            https_host("https://api.example.com:443/").as_deref(),
            Some("api.example.com")
        );
        assert_eq!(https_host("http://api.example.com/"), None);
        assert_eq!(https_host("https://evil.com@api.example.com/"), None);
        assert_eq!(https_host("https:///x"), None);
    }
}
