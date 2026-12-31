//! The executor: plans run over the pool, the command log, and the
//! services over the store (export, import, undo, peers, webhooks).
//!
//! The connection pool and the transaction seam are `ordo_pool`
//! (2026-12-04, `docs/plan-host-split.md` "The pool"). Everything it
//! exports is re-exported here at its old path, so `ordo_exec::Pool`,
//! `ordo_exec::dburl` and the rest still resolve.

pub mod attest_sink;
pub mod blob;
pub mod blobgc;
pub mod bucket;
pub mod cadence;
pub mod chain_agreement;
pub mod commandlog;
pub mod creators;
pub mod creds;
pub mod erase;
pub mod export;
pub mod import;
pub mod migrate;
pub mod orphans;
pub mod overlay;
pub mod peer;
pub mod peer_reads;
pub mod pick;
pub mod places_history;
pub mod prune;
pub mod registry;
pub mod replay_cache;
pub mod reseal;
pub mod route;
pub mod sealed;
pub mod secevent;
pub mod skips;
pub mod spacedb;
pub mod triggers;
pub mod turn;
pub mod undo;
pub mod webhook;
pub mod witness;

mod faulty;
pub use faulty::pool_refusal;

pub use ordo_pool::*;

pub use commandlog::CommandLogTx;
pub use overlay::PoolOverlay;
pub use secevent::SecurityLogTx;

use std::sync::Arc;

use turn::Alone;

// ── the read executor ────────────────────────────────────────────────────

/// Compile-and-run: the read half of F5. A call source (`openTasks`,
/// `customerByEmail($e: "…")`) binds against the schema with the caller in
/// the guard slot, plans to SQL, executes on a pooled connection, and
/// decodes to canonical JSON by the plan's declared output types.
///
/// The venue gate lives here, at the one place a plan becomes work. A plan
/// that returns a sealed value is served when its host work is bounded: the
/// rows are fetched as stored, one read release is taken for the page, and
/// the page's envelopes open here ([`Executor::venue`], `open_sealed`). A
/// plan whose host work grows with the data is refused, naming the sealed
/// fields. No caller path reaches the database around this gate.
pub struct Executor {
    pub pool: Pool,
    pub schema: ordo_schema::Schema,
    pub registry: ordo_sema::Registry,
    /// Key custody, injected. Nothing here constructs a provider: F0's
    /// done-when is that a provider returning plaintext cannot be selected
    /// outside unit tests, and the only way to mean that is for the
    /// executor to be handed one.
    pub keys: std::sync::Arc<dyn ordo_crypto::KeyProvider>,
    /// The space this executor serves. Keys are per space, so this is the
    /// isolation boundary rather than a label.
    pub space: ordo_crypto::SpaceId,
}

impl Executor {
    /// The space every statement this executor plans is confined to.
    ///
    /// It comes from the field the door set, never from the query and never
    /// re-derived: "a re-derived space is the cross-space read the check
    /// exists to prevent" (`engine-plan.md` F4). Folded to a literal because
    /// this executor runs planned SQL as written rather than binding
    /// parameters.
    pub fn plan_space(&self) -> ordo_plan::Space {
        ordo_plan::Space::Bound(self.space.0.clone())
    }

    /// The chain this executor's writes join: its own space's, from the
    /// field, never from an argument, for the reason [`Executor::plan_space`]
    /// reads the field.
    fn chain_space(&self) -> ordo_commandlog::SpaceId {
        ordo_commandlog::SpaceId(self.space.0.clone())
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum ExecFail {
    /// Compilation refused it — the message carries the closed error class.
    Compile(String),
    /// The plan's venue is not servable by this executor: an `unbounded-host`
    /// read, a whole read with no proven bound, or an anonymous sealed read.
    /// The message names the sealed field.
    Venue(String),
    Pool(PoolError),
    /// A peer read through its door was not answered (step G5): `code` is
    /// the door's class (`peer_unavailable`, `peer_refused`), the message
    /// names the peer and the fix.
    Peer {
        code: &'static str,
        message: String,
    },
    /// The chain already holds a group with this write's correlation, so
    /// the write was rolled back. The append's own error is kept. A caller
    /// whose correlation names its work ([`triggers::Run::correlation`])
    /// reads it as "already done".
    AlreadyLogged(ordo_commandlog::AppendError),
    /// Raised by the statements of one element of a list parameter
    /// (`ordo_fault::Fail::At`). `fail` says what.
    At {
        element: ordo_fault::Element,
        fail: Box<ExecFail>,
    },
}

impl ExecFail {
    /// The database's error, when that is what failed.
    pub fn pool_error(&self) -> Option<&PoolError> {
        match self {
            ExecFail::Pool(e) => Some(e),
            ExecFail::At { fail, .. } => fail.pool_error(),
            ExecFail::Compile(_)
            | ExecFail::Venue(_)
            | ExecFail::Peer { .. }
            | ExecFail::AlreadyLogged(_) => None,
        }
    }

    /// The write protocol's failure, as the executor's: a database failure
    /// is the pool's own error again, taken back by type from the fault's
    /// cause ([`pool_cause`]); a refusal keeps its `class: message`.
    pub fn of_write(e: &ordo_write::write::WriteFail) -> ExecFail {
        match e {
            ordo_write::write::WriteFail::Store(f) => ExecFail::Pool(pool_of(f)),
            ordo_write::write::WriteFail::Refused(m) => ExecFail::Compile(m.clone()),
            ordo_write::write::WriteFail::At { element, fail } => ExecFail::At {
                element: element.clone(),
                fail: Box::new(ExecFail::of_write(fail)),
            },
        }
    }

    /// Was the pool full? Read from [`PoolError::is_busy`], never the text.
    pub fn is_busy(&self) -> bool {
        self.pool_error().is_some_and(PoolError::is_busy)
    }
}

/// The write stopped at sealing a value because the keys here are too old to
/// seal with ([`PoolError::KeysTooOld`]): that is the provider's own typed
/// answer, kept as the cause.
///
/// That it stopped at a seal is still read from the protocol's `seal:` class,
/// because `ordo_write` makes a string of the provider's error. It goes when
/// that crate hands the error on (`WriteFail::Store`).
fn keys_too_old(
    e: &ordo_write::write::WriteFail,
    keys: &dyn ordo_crypto::KeyProvider,
) -> Option<PoolError> {
    if !refused_to_seal(e) {
        return None;
    }
    keys.sealing().err().and_then(busy_keys)
}

/// The provider's answer that the keys here are too old to seal with, as the
/// refusal every caller already tries again. `None` for any other.
fn busy_keys(why: ordo_crypto::KeyError) -> Option<PoolError> {
    why.is_busy()
        .then(|| PoolError::KeysTooOld(DbDetail::caused_by(why.to_string(), why)))
}

/// Did the write protocol stop at sealing a value (its `seal:` class).
fn refused_to_seal(e: &ordo_write::write::WriteFail) -> bool {
    match e {
        ordo_write::write::WriteFail::Refused(m) => m.starts_with("seal: "),
        ordo_write::write::WriteFail::At { fail, .. } => refused_to_seal(fail),
        ordo_write::write::WriteFail::Store(_) => false,
    }
}

/// [`keystore::key_stands`] for a write's own transaction.
fn key_stands(
    db: &BlockingTx,
    space: &ordo_crypto::SpaceId,
    epoch: ordo_crypto::Epoch,
) -> Result<(), ordo_write::write::WriteFail> {
    use ordo_write::write::WriteDb;
    let here = db.rows(keystore::STANDING_SQL)?;
    let mut held = Vec::new();
    for ask in keystore::standing_questions(&here, space, epoch) {
        let rows = db.rows(&ask);
        held.extend(rows.map_err(|f| match f {
            ordo_fault::Fail::Store(f) => store_fault(keystore::unread(pool_of(&f))).into(),
            other => other,
        })?);
    }
    keystore::stands(&held).map_err(|e| store_fault(e).into())
}

/// An append that failed, with what a caller can do about it kept.
fn append_failed(e: ordo_commandlog::AppendError) -> ExecFail {
    use ordo_commandlog::AppendError;
    match e {
        AppendError::Retryable(m) => ExecFail::Pool(PoolError::Serialization(m.into())),
        AppendError::TimedOut(m) => ExecFail::Pool(PoolError::StatementTimeout(m.into())),
        AppendError::DuplicateCorrelation(_) => ExecFail::AlreadyLogged(e),
        other => ExecFail::Compile(format!("log_append_failed: {other}")),
    }
}

impl std::error::Error for ExecFail {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ExecFail::AlreadyLogged(e) => Some(e),
            _ => self
                .pool_error()
                .map(|e| e as &(dyn std::error::Error + 'static)),
        }
    }
}

/// A pool error as a store fault: its class, its words for the owner's
/// log, and the error itself kept as the cause.
pub fn store_fault(e: PoolError) -> ordo_fault::StoreFault {
    e.into_fault()
}

/// [`store_fault`], with what was being done leading its words.
pub fn store_fault_in(context: &str, e: PoolError) -> ordo_fault::StoreFault {
    e.into_fault().within(context)
}

/// The pool error a store fault was made from ([`pool_cause`]), owned. A
/// fault no pool made is unclassed, its words and itself kept as the cause.
pub fn pool_of(f: &ordo_fault::StoreFault) -> PoolError {
    match pool_cause(f) {
        Some(p) => p.clone(),
        None => PoolError::Db(DbDetail::caused_by(f.reason(), f.clone())),
    }
}

/// The pool error a store fault was made from ([`store_fault`]), read by
/// type from its cause.
pub fn pool_cause(f: &ordo_fault::StoreFault) -> Option<&PoolError> {
    std::error::Error::source(f)?.downcast_ref::<PoolError>()
}

impl std::fmt::Display for ExecFail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExecFail::Compile(m) | ExecFail::Venue(m) => f.write_str(m),
            ExecFail::Peer { code, message } => write!(f, "{code}: {message}"),
            ExecFail::Pool(e) => write!(f, "{e}"),
            ExecFail::AlreadyLogged(e) => write!(f, "log_append_failed: {e}"),
            ExecFail::At { element, fail } => f.write_str(&element.leads(&fail.to_string())),
        }
    }
}

impl Executor {
    /// Run a read as a caller. `None` is anonymous — every guard false.
    ///
    /// This path has no client to other deployments' doors: a read of a
    /// peer is refused by name (`peer_refused`), never run without the
    /// granter's rows. [`Executor::read_page_served`] serves one.
    pub async fn read_as(
        &self,
        call: &str,
        caller: Option<&str>,
    ) -> Result<Vec<serde_json::Value>, ExecFail> {
        let pl = ordo_syntax::parse_pipeline(call)
            .map_err(|e| ExecFail::Compile(format!("parse: {} at {}", e.message, e.span)))?;
        let q = ordo_sema::bind_as(
            &self.schema,
            &self.registry,
            &pl,
            &[],
            caller,
            // The request's own execution instant. This path is what a
            // caller reaches, and it was pinned to the conformance corpus's
            // date — so `since 30d` was a window anchored to 2026-05-01 and
            // widening by a day every day, in the one feature whose whole
            // point is not being stale.
            ordo_sema::Clock::now(),
        )
        .map_err(|e| ExecFail::Compile(format!("bind: {e}")))?;
        // The venue gate, at the only point that matters. This path answers
        // the whole result at once, so only a bound proven from the plan
        // itself (`take n`, a unique address) bounds its host work.
        self.venue(&q, call, caller, Read::Whole)?;
        peer_reads::refuse_unserved(&q, &format!("`{call}`"))?;
        let mut q = q;
        ordo_plan::blind::resolve(&mut q, self.keys.as_ref(), &self.space, &[])
            .map_err(|e| ExecFail::Compile(e.to_string()))?;
        // The anchor's id rides every row (`ui-gen.md` §1, C4e). Attached as a
        // real projection BEFORE planning, so the paged path, this unpaged
        // path, the SQL and the manifest all see one set of outputs. A read
        // whose rows have no identity (grouped, a measure, `distinct`, a
        // many-side join) gets nothing, which is the same answer
        // `syncability` gives the door.
        let _ = ordo_plan::artifact::project_row_key(&mut q);
        let plan = ordo_plan::plan(&q, &self.plan_space())
            .map_err(|e| ExecFail::Compile(format!("plan: {e}")))?;
        let mut rows = self.pool.rows(&plan.sql).await.map_err(ExecFail::Pool)?;
        let correlation = ordo_secevent::correlation::mint();
        open_sealed(
            &mut rows,
            &plan,
            self.keys.as_ref(),
            &self.space,
            &correlation.0,
        )?;
        Ok(canonical(&rows, &plan.outputs))
    }

    /// The venue gate: which reads this executor serves.
    ///
    /// - `sql` and `blind-index` plans are served as they always were.
    /// - A `bounded-host` plan is served. Its rows are fetched by plain SQL,
    ///   with the guard deciding which, and the envelopes they carry open
    ///   here under one read release per page (`open_sealed`). Read
    ///   [`Read::Whole`], it is served only when the plan proves its own
    ///   bound; the credit a page gives does not hold for a whole read.
    /// - An `unbounded-host` plan is refused. The refusal names the sealed
    ///   fields and the fix.
    /// - An anonymous caller is refused any plan that would open a sealed
    ///   value. Every guard is false for them, so the rows they could reach
    ///   are unguarded ones, and an unguarded sealed field is still sealed.
    ///
    /// The class is the deploy-time one, with the schema, so the gate and
    /// the catalog agree on what a read costs.
    fn venue(
        &self,
        q: &ordo_sema::ir::Query,
        call: &str,
        caller: Option<&str>,
        read: Read,
    ) -> Result<(), ExecFail> {
        use ordo_plan::cost::{classify_with, row_bound, CostClass, RowBound};
        let class = classify_with(q, Some(&self.schema));
        if matches!(class, CostClass::Sql | CostClass::BlindIndex) {
            return Ok(());
        }
        let fields = sealed_fields(q);
        if caller.is_none() {
            return Err(ExecFail::Venue(format!(
                "sealed_unsupported: `{call}` returns sealed {fields}, and an anonymous \
                 caller never opens a sealed value; call it as a signed-in member"
            )));
        }
        let proven = matches!(row_bound(q, &self.schema), RowBound::AtMost(_));
        match (class, read) {
            (CostClass::BoundedHost, Read::Paged) => Ok(()),
            (CostClass::BoundedHost, Read::Whole) if proven => Ok(()),
            (CostClass::BoundedHost, Read::Whole) => Err(ExecFail::Venue(format!(
                "sealed_unsupported: `{call}` returns sealed {fields}, and only a page bounds \
                 how many it opens; read it a page at a time, or bound it with `take n`"
            ))),
            _ => Err(ExecFail::Venue(format!(
                "sealed_unsupported: `{call}` returns sealed {fields} and plans as {}: the \
                 payloads it opens grow with the data; bound it with `take n`, or make each \
                 opened row a row of the page (no group, distinct or many-side join over it)",
                class.as_str()
            ))),
        }
    }
}

/// How a read is answered, which decides what bounds its host work.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Read {
    /// One page of a total order: the page bounds the payloads it opens.
    Paged,
    /// The whole result at once.
    Whole,
}

/// The sealed fields a plan returns, as `` `entity.field` ``, for a refusal
/// to name. Every level of the plan is read, so a sealed value carried up
/// through a sub-select or a join is named too.
fn sealed_fields(q: &ordo_sema::ir::Query) -> String {
    let out = sealed_field_list(q);
    match out.len() {
        0 => "a field".to_string(),
        1 => format!("field {}", out[0]),
        _ => format!("fields {}", out.join(", ")),
    }
}

/// Every `` `entity.field` `` any level of the plan hands to the host.
fn sealed_field_list(q: &ordo_sema::ir::Query) -> Vec<String> {
    use ordo_sema::ir::From;
    fn walk(q: &ordo_sema::ir::Query, out: &mut Vec<String>) {
        for (_, entity, field) in &q.host_open {
            let name = format!("`{entity}.{field}`");
            if !out.contains(&name) {
                out.push(name);
            }
        }
        for c in &q.ctes {
            walk(&c.query, out);
        }
        match &q.from {
            From::Sub { query, .. } => walk(query, out),
            From::Union { arms, .. } => arms.iter().for_each(|a| walk(a, out)),
            _ => {}
        }
        for j in &q.source_joins {
            if let From::Sub { query, .. } = &j.from {
                walk(query, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(q, &mut out);
    out
}

/// Open every sealed envelope the plan marked, in place.
///
/// This is the host half of a host-class plan: the database handed over
/// ciphertext, and the plaintext exists only here, for as long as the
/// response takes to build. Each envelope opens under the entity and field
/// it was sealed with, so a payload that somehow arrived from another
/// column refuses rather than decrypting into the wrong name — and a
/// refusal is a hard error, never a null, because a silently empty sealed
/// value reads as "no data" when it means "we could not open your data".
///
/// **One release per call, and none when nothing opens.** The caller hands
/// over one page of rows, so a page costs one `Purpose::Read` release for
/// this space under the request's correlation, and a metered provider
/// records it as one `KeyReleased` event. The release is taken at the first
/// envelope that actually has to open: a page the guard emptied, or whose
/// sealed cells are all null or empty, releases nothing. So a caller who may
/// read no row never causes a key to be released for them.
fn open_sealed(
    rows: &mut [TextRow],
    plan: &ordo_plan::Plan,
    keys: &dyn ordo_crypto::KeyProvider,
    space: &ordo_crypto::SpaceId,
    correlation: &str,
) -> Result<(), ExecFail> {
    if plan.host_open.is_empty() {
        return Ok(());
    }
    // Opening is a key release, and a READ one: the narrow lease that can
    // open a payload and cannot seal one. Always this executor's own space,
    // so no other tenant's key is ever asked for.
    let mut lease: Option<ordo_crypto::KeyLease> = None;
    for (name, entity, field) in &plan.host_open {
        let Some(i) = plan.outputs.iter().position(|(o, _)| o == name) else {
            continue;
        };
        for row in rows.iter_mut() {
            let Some(cell) = row.get_mut(i) else { continue };
            let Some(hex) = cell.as_deref() else { continue };
            // Postgres renders bytea as `\x…` in text mode.
            let hex = hex.strip_prefix("\\x").unwrap_or(hex);
            let bytes: Vec<u8> = (0..hex.len())
                .step_by(2)
                .filter_map(|k| u8::from_str_radix(hex.get(k..k + 2)?, 16).ok())
                .collect();
            // The planner packs the id of the row the envelope was read
            // from beside it, and the envelope opens only at that row.
            let Some((id, envelope)) = ordo_plan::split_anchored(&bytes) else {
                return Err(ExecFail::Compile(format!(
                    "sealed_open_failed: `{entity}.{field}` arrived without the row it was read from"
                )));
            };
            // An empty payload is an empty value, not a failed open: the
            // seed's `''::bytea` memo is a real, empty memo.
            if envelope.is_empty() {
                *cell = Some(String::new());
                continue;
            }
            if lease.is_none() {
                lease = Some(
                    keys.release(space, ordo_crypto::Purpose::Read, correlation)
                        .map_err(|e| ExecFail::Compile(format!("key release: {e}")))?,
                );
            }
            let lease = lease.as_ref().expect("taken just above");
            let plain = keys
                .open_at(lease, entity, field, ordo_crypto::Anchor::Row(id), envelope)
                .map_err(|e| {
                    if e.is_unreadable() {
                        // The key is present and the envelope will not
                        // open: unreadable, possibly tampered, and not
                        // retryable. Names the field, never the value.
                        ExecFail::Compile(format!(
                            "sealed_unreadable: `{entity}.{field}` is unreadable, possibly \
                             tampered: its key is present and the stored value did not open"
                        ))
                    } else {
                        ExecFail::Compile(format!(
                            "sealed_open_failed: `{entity}.{field}` did not open — its key \
                             is not available to this read"
                        ))
                    }
                })?;
            *cell = Some(String::from_utf8_lossy(&plain).into_owned());
        }
    }
    Ok(())
}

/// Decode text rows against the plan's declared output types: the wire
/// shape (`api-engine-design.md` §5).
///
/// - `int` and `duration` are JSON integers.
/// - `money(p)` is an exact decimal **string in major units** with exactly
///   `p` places: the column's `2999` is `"29.99"` at places 2 and `"2999"`
///   at places 0 (27ak). It used to be the JSON integer of minor units,
///   which disagreed with §5 and with the generated SDK, which has always
///   typed money as a string.
/// - `decimal` is Postgres's own spelling of the `numeric`, which carries
///   the column's scale.
/// - `bool` is a real boolean.
/// - `json` is the document itself, never a string holding it (28b).
/// - Everything else is its text.
///
/// The conformance harness keeps its own decoder over stored units
/// (`ordo_conformance::canonical`), because its cases assert what the
/// database holds.
pub fn canonical(
    rows: &[TextRow],
    outputs: &[(String, ordo_syntax::ScalarTy)],
) -> Vec<serde_json::Value> {
    use ordo_syntax::ScalarTy;
    rows.iter()
        .map(|r| {
            let mut obj = serde_json::Map::new();
            for (i, (name, ty)) in outputs.iter().enumerate() {
                let cell = r.get(i).and_then(|c| c.clone());
                let v = match (cell, ty) {
                    (None, _) => serde_json::Value::Null,
                    (Some(s), ScalarTy::Money(p)) => match s.parse::<i128>() {
                        Ok(minor) => {
                            serde_json::json!(ordo_syntax::numeric::major_spelling(minor, *p))
                        }
                        Err(_) => serde_json::json!(s),
                    },
                    (Some(s), ScalarTy::Int | ScalarTy::Duration(_)) => match s.parse::<i64>() {
                        Ok(n) => serde_json::json!(n),
                        Err(_) => serde_json::json!(s),
                    },
                    (Some(s), ScalarTy::Bool) => serde_json::json!(s == "t" || s == "true"),
                    // The stored document, as JSON (28b): Postgres's print
                    // of the `jsonb`, or a sealed field's opened text. An
                    // empty sealed payload is no document.
                    (Some(s), ScalarTy::Json) if s.is_empty() => serde_json::Value::Null,
                    (Some(s), ScalarTy::Json) => {
                        serde_json::from_str(&s).unwrap_or(serde_json::Value::String(s))
                    }
                    (
                        Some(s),
                        ScalarTy::Text
                        | ScalarTy::Decimal(_)
                        | ScalarTy::Date
                        | ScalarTy::Datetime
                        | ScalarTy::Id
                        | ScalarTy::Blob
                        | ScalarTy::Uri,
                    ) => serde_json::json!(s),
                };
                obj.insert(name.clone(), v);
            }
            serde_json::Value::Object(obj)
        })
        .collect()
}

// ── the transactional write seam (AA-004's closure) ──────────────────────

/// An open transaction presented to the **synchronous** write protocol.
///
/// The protocol is a sequence of decisions interleaved with queries —
/// lock the row, evaluate its guards, image it, mutate it — and it is
/// only sound when all of that shares one snapshot. That shape is
/// inherently sequential, so rather than colouring the whole protocol
/// async, the executor runs it on a blocking thread and bridges each
/// query back onto the runtime through a [`tokio::runtime::Handle`].
///
/// `block_on` is legal here and nowhere else: this type is only ever
/// constructed inside [`tokio::task::spawn_blocking`], whose threads are
/// not runtime workers. Constructing one on a worker thread and calling
/// it would deadlock the runtime, which is why [`Executor::write_as`] is
/// the only way to get one.
pub struct BlockingTx {
    tx: TxConn,
    handle: tokio::runtime::Handle,
    /// Set when a statement failed with `40001`/`40P01`.
    ///
    /// The protocol's error channel is `Result<_, String>`, so a
    /// serialization failure reaches the caller as prose and is
    /// indistinguishable from "your guard refused you" — which would make
    /// the retry loop either sniff error text or never fire. The flag is
    /// how the *class* survives the string boundary: the protocol still
    /// aborts the way it aborts for any failure, and the layer that decides
    /// whether to retry reads a bool rather than a message.
    conflict: Arc<std::sync::atomic::AtomicBool>,
    /// Set when a statement was refused by a foreign key or a unique
    /// constraint (`PoolError::is_foreign_key_violation`,
    /// `is_unique_violation`), for the same reason as `conflict`: a release
    /// rule reads it to tell "rows still stand in the way" from an outage.
    constraint: std::sync::atomic::AtomicBool,
    /// While a seal runs: what this write's own statements returned for
    /// the seal overlay (`overlay::RowCapture`).
    row_capture: std::sync::Mutex<overlay::RowCapture>,
    /// The client that serves a guard's peer read through its door, and
    /// the pool it reads the caller's sign-in link from (step G5b).
    peers: Option<(peer_reads::PeerWrite, Pool)>,
    /// The space this write runs in: the executor's own field, sent with
    /// every peer read a guard makes as the calling space
    /// ([`peer_reads::Fetch::from_space`]). Never from the request.
    calling_space: String,
    /// Closed when the write this runs for was dropped or is over its time
    /// ([`Stop`]): the next statement is refused, and a call to a peer is
    /// left, so the thread ends and its transaction rolls back.
    stopped: tokio::sync::watch::Receiver<()>,
}

/// Held by the async side of a write while its body runs on a blocking
/// thread. Dropping the write (a caller that left, a routine run whose claim
/// was lost) cannot stop that thread. It could never commit, since the commit
/// is the async side's, but it would keep its row locks and its connection to
/// the end of the body. This stops it at its next statement, and in a call to
/// a peer at once. The statement it is in still ends by itself, or at the
/// statement timeout, unless it is cancelled ([`Running::give_way`]).
type Stop = tokio::sync::watch::Sender<()>;

/// A write's calls to peers, left when the write is stopped. Around each call
/// and not around the whole read: that has statements of the write's own
/// transaction in it, and one that is dropped goes on in the database.
struct UntilStopped<'a> {
    fetch: &'a dyn peer_reads::PeerFetch,
    stopped: &'a tokio::sync::watch::Receiver<()>,
}

#[async_trait::async_trait]
impl peer_reads::PeerFetch for UntilStopped<'_> {
    async fn fetch(
        &self,
        pool: &Pool,
        caller: Option<&str>,
        chain: &[String],
        fetch: &peer_reads::Fetch,
    ) -> Result<Vec<serde_json::Map<String, serde_json::Value>>, peer_reads::PeerReadFail> {
        let mut stopped = self.stopped.clone();
        tokio::select! {
            biased;
            // Nothing is ever sent: this ends when the sender is gone.
            _ = stopped.changed() => Err(peer_reads::PeerReadFail::refused(STOPPED)),
            got = self.fetch.fetch(pool, caller, chain, fetch) => got,
        }
    }

    fn batch_keys(&self) -> usize {
        self.fetch.batch_keys()
    }
}

const STOPPED: &str = "the write was stopped before it ended";

/// How long a cancelled body gets to end before it is cancelled again.
const CANCEL_AGAIN: std::time::Duration = std::time::Duration::from_millis(250);

/// A write's body on its blocking thread, and what ends it.
struct Body<T: Send + 'static> {
    /// `None` once it has ended.
    running: Option<Running<T>>,
    /// Whether it holds up its tenant's other writes. If so it is made to
    /// give way when the write is dropped: a caller that left, a lost lease,
    /// a shutdown.
    alone: bool,
}

struct Running<T> {
    stop: Option<Stop>,
    cancel: Canceller,
    task: tokio::task::JoinHandle<T>,
}

impl<T> Running<T> {
    /// End the body, and with it its transaction. The cancel is sent until
    /// the body has ended: one can arrive between 2 statements, or not at
    /// all. The connection goes with the body and is not used again, because
    /// a late cancel would end someone else's statement.
    async fn give_way(&mut self) {
        self.stop = None;
        loop {
            if let Err(e) = self.cancel.cancel().await {
                eprintln!(
                    "a write that was stopped still holds up its tenant's others: it could \
                     not be cancelled, trying again: {e}"
                );
            }
            if tokio::time::timeout(CANCEL_AGAIN, &mut self.task)
                .await
                .is_ok()
            {
                return;
            }
        }
    }
}

impl<T: Send + 'static> Body<T> {
    /// What the body answered, or `None` when it was over `most` and has
    /// given way.
    async fn within(
        &mut self,
        most: std::time::Duration,
    ) -> Option<Result<T, tokio::task::JoinError>> {
        let running = self.running.as_mut()?;
        let ended = match tokio::time::timeout(most, &mut running.task).await {
            Ok(ended) => Some(ended),
            Err(_) => {
                running.give_way().await;
                None
            }
        };
        self.running = None;
        ended
    }

    /// What the body answered, however long it takes.
    async fn ended(&mut self) -> Option<Result<T, tokio::task::JoinError>> {
        let ended = (&mut self.running.as_mut()?.task).await;
        self.running = None;
        Some(ended)
    }
}

/// How many dropped writes are being made to give way ([`gave_way`]).
static GIVING_WAY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl<T: Send + 'static> Drop for Body<T> {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::SeqCst;
        let Some(mut running) = self.running.take() else {
            return;
        };
        // Also when nothing can be sent any more.
        running.stop = None;
        if !self.alone {
            return;
        }
        if let Ok(on) = tokio::runtime::Handle::try_current() {
            GIVING_WAY.fetch_add(1, SeqCst);
            on.spawn(async move {
                running.give_way().await;
                GIVING_WAY.fetch_sub(1, SeqCst);
            });
        }
    }
}

/// A write's transaction once its body has ended: the overlays, the lease,
/// the log and the commit. Dropped before the commit it gives way as a
/// [`Body`] does, or the statement it is in, such as the wait for the
/// tenant's log, would go on in the database.
struct Closing {
    /// `None` once it is being committed or rolled back.
    tx: Option<TxConn>,
    /// As [`Body::alone`].
    alone: bool,
}

impl Closing {
    async fn commit(mut self) -> Result<(), PoolError> {
        if self.alone {
            // The checks put off to the commit can wait for a row too. Made
            // here, a drop still ends them.
            self.rows("SET CONSTRAINTS ALL IMMEDIATE").await?;
        }
        self.tx.take().expect("live until consumed").commit().await
    }

    async fn rollback(mut self) -> Result<(), PoolError> {
        let tx = self.tx.take().expect("live until consumed");
        tx.rollback().await
    }
}

impl std::ops::Deref for Closing {
    type Target = TxConn;
    fn deref(&self) -> &TxConn {
        self.tx.as_ref().expect("live until consumed")
    }
}

impl Drop for Closing {
    fn drop(&mut self) {
        let (Some(tx), true) = (self.tx.take(), self.alone) else {
            return;
        };
        if let Ok(on) = tokio::runtime::Handle::try_current() {
            // The rollback comes after the statement in flight, so it ends
            // when that has. Dropping the body cancels until then.
            drop(Body {
                running: Some(Running {
                    stop: None,
                    cancel: tx.canceller(),
                    task: on.spawn(async move { tx.rows("ROLLBACK").await.map(drop) }),
                }),
                alone: true,
            });
        }
    }
}

/// Wait until every dropped write that held up its tenant has given way, for
/// at most `wait`. For a process about to end: its cancels end with it, and
/// the database would go on with the statements.
pub async fn gave_way(wait: std::time::Duration) {
    let all = async {
        while GIVING_WAY.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    let _ = tokio::time::timeout(wait, all).await;
}

impl ordo_write::write::WriteDb for BlockingTx {
    fn rows(&self, sql: &str) -> Result<Vec<Vec<Option<String>>>, ordo_write::write::WriteFail> {
        let rewritten = self.row_capture.lock().expect("seal capture").rewrite(sql);
        if let Some((entity, with_returning)) = rewritten {
            // The statement answered no rows before its `RETURNING`; the
            // rows returned are the overlay's, and the caller sees none.
            let rows = self.run(&with_returning)?;
            self.row_capture
                .lock()
                .expect("seal capture")
                .record(&entity, &rows);
            return Ok(Vec::new());
        }
        self.run(sql)
    }

    fn refused_by_constraint(&self) -> bool {
        self.constraint.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A guard's read of a peer through its door (step G5b): the granter is
    /// asked as a read of it is ([`peer_reads::serve`]), its refs from a
    /// probe run in this transaction, and the guard runs here over the
    /// granter's answer. The calls are made while the write runs and are
    /// not part of its transaction: there is none across deployments.
    fn serve_peers(
        &self,
        q: &mut ordo_sema::ir::Query,
        space: &ordo_plan::Space,
    ) -> Result<(), ordo_write::write::WriteFail> {
        self.serve_peers_at(q, space, &[]).map(|_| ())
    }

    /// [`Self::serve_peers`], with each row's reads of a peer in `at` made
    /// in the tenant the row names there (`each -> peer <name> at
    /// <field>`, owner 2026-12-22, ask 9). Answers the tenants that
    /// refused ([`peer_reads::serve`]).
    fn serve_peers_at(
        &self,
        q: &mut ordo_sema::ir::Query,
        space: &ordo_plan::Space,
        at: &[peer_reads::RowSpace],
    ) -> Result<Vec<peer_reads::RefusedTenant>, ordo_write::write::WriteFail> {
        if !peer_reads::reads_a_door(q) {
            return Ok(Vec::new());
        }
        let Some((peers, pool)) = &self.peers else {
            return Err(format!(
                "{}: this write's guard reads a peer through its door, and this write path \
                 serves no door reads. Fix: run the write through the deployment's door",
                peer_reads::PeerReadFail::REFUSED
            )
            .into());
        };
        let space = space.clone();
        let tx = &self.tx;
        let conflict = &self.conflict;
        let fetch = UntilStopped {
            fetch: &*peers.fetch,
            stopped: &self.stopped,
        };
        let served = self.handle.block_on(peer_reads::serve(
            q,
            peer_reads::Peers {
                fetch: &fetch,
                chain: &peers.chain,
                spaces: &peers.spaces,
                routine: peers.routine,
                at,
            },
            pool,
            peers.caller.as_deref(),
            &self.calling_space,
            None,
            |probe, _whole| async move {
                let sql = ordo_plan::plan(&probe, &space)
                    .map_err(|e| ExecFail::Compile(format!("plan: {e}")))?
                    .sql;
                tx.rows(&sql).await.map_err(|e| {
                    if e.is_retryable() {
                        conflict.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    ExecFail::Pool(e)
                })
            },
        ));
        // A database failure keeps its class and cause; a peer's refusal
        // is its `class: message`.
        served.map_err(|e| match e {
            ExecFail::Pool(p) => store_fault(p).into(),
            other => other.to_string().into(),
        })
    }
}

impl BlockingTx {
    /// One statement in the write's transaction. A failure is the pool's
    /// typed error, kept whole as the fault's cause ([`store_fault`]).
    fn run(&self, sql: &str) -> Result<Vec<Vec<Option<String>>>, ordo_write::write::WriteFail> {
        if self.stopped.has_changed().is_err() {
            return Err(STOPPED.to_string().into());
        }
        self.handle.block_on(self.tx.rows(sql)).map_err(|e| {
            if e.is_retryable() || turn::made_again(&e) {
                self.conflict
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if e.is_foreign_key_violation() || e.is_unique_violation() {
                self.constraint
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            store_fault(e).into()
        })
    }
}

impl Executor {
    /// Run a write op as a caller, with the ENTIRE protocol —
    /// preconditions, `FOR UPDATE` locks, mutations — inside one
    /// transaction that commits on success and aborts on any refusal.
    pub async fn write_as(
        &self,
        fixture: std::sync::Arc<ordo_write::Fixture>,
        log: std::sync::Arc<std::sync::Mutex<ordo_write::WriteLog>>,
        call: String,
        caller: String,
    ) -> Result<serde_json::Value, ExecFail> {
        self.write_leased(fixture, log, call, caller, None)
            .await
            .map(|o| match o {
                Some(v) => v,
                // Unreachable without a lease.
                None => serde_json::Value::Array(Vec::new()),
            })
    }

    /// The write with its replay lease. `Ok(None)` means the lease's effect
    /// had already committed — the work is done, and re-running it is
    /// exactly what the key exists to prevent.
    ///
    /// Runs at SERIALIZABLE, retried on `40001`. See
    /// [`Executor::write_attempt`] for what one attempt is and
    /// [`Pool::retrying`] for why the whole group is the retry boundary.
    pub async fn write_leased(
        &self,
        fixture: std::sync::Arc<ordo_write::Fixture>,
        log: std::sync::Arc<std::sync::Mutex<ordo_write::WriteLog>>,
        call: String,
        caller: String,
        lease: Option<(String, String)>,
    ) -> Result<Option<serde_json::Value>, ExecFail> {
        self.write_retrying(fixture, log, call, caller, None, lease, None, None)
            .await
    }

    /// [`Executor::write_leased`], with the command group appended to this
    /// executor's own space's durable chain inside the write's transaction.
    ///
    /// What a deployment calls. The effect and its link commit together or
    /// not at all, so a write that committed is a write the chain holds.
    /// [`LoggedExecutor`] does the same for a caller holding one, with the
    /// chain's space as a separate field; this takes it from the executor,
    /// so the space the rows were written in and the chain they are recorded
    /// in cannot be two different values.
    pub async fn write_chained(
        &self,
        fixture: std::sync::Arc<ordo_write::Fixture>,
        log: std::sync::Arc<std::sync::Mutex<ordo_write::WriteLog>>,
        call: String,
        caller: String,
        lease: Option<(String, String)>,
    ) -> Result<Option<serde_json::Value>, ExecFail> {
        self.write_chained_as(fixture, log, call, caller, None, lease)
            .await
    }

    /// [`Executor::write_chained`] for a call made by `agent` on behalf of
    /// `caller` under a delegation. `caller` is still the guard input; the
    /// command group names both (`agent:<agent> on behalf of
    /// user:<caller>`). `agent: None` is exactly `write_chained`.
    pub async fn write_chained_as(
        &self,
        fixture: std::sync::Arc<ordo_write::Fixture>,
        log: std::sync::Arc<std::sync::Mutex<ordo_write::WriteLog>>,
        call: String,
        caller: String,
        agent: Option<String>,
        lease: Option<(String, String)>,
    ) -> Result<Option<serde_json::Value>, ExecFail> {
        self.write_chained_served(fixture, log, call, caller, agent, lease, None)
            .await
    }

    /// [`Executor::write_chained_as`], with the client that serves the
    /// peer reads its guards make through their doors (step G5b,
    /// [`peer_reads::PeerWrite`]). Each is a door call made while the
    /// write runs, outside its transaction; the guard is decided on the
    /// granter's answer. `None` serves none: a guard that reads a peer
    /// through its door is refused by name.
    #[allow(clippy::too_many_arguments)]
    pub async fn write_chained_served(
        &self,
        fixture: std::sync::Arc<ordo_write::Fixture>,
        log: std::sync::Arc<std::sync::Mutex<ordo_write::WriteLog>>,
        call: String,
        caller: String,
        agent: Option<String>,
        lease: Option<(String, String)>,
        peers: Option<peer_reads::PeerWrite>,
    ) -> Result<Option<serde_json::Value>, ExecFail> {
        self.write_retrying(
            fixture,
            log,
            call,
            caller,
            agent,
            lease,
            Some(self.chain_space()),
            peers,
        )
        .await
    }

    /// **One import batch**: N rows, one transaction, one command group,
    /// one chain append.
    ///
    /// The whole of [`Executor::attempt`]'s machinery applies unchanged —
    /// SERIALIZABLE, the in-transaction lease, the invalidation enqueue,
    /// the append held until the last statement before commit. What is
    /// different is `work`: instead of one op call it runs N, against one
    /// `WriteLog` with a **batch open**, so every call extends the pending
    /// group rather than replacing it and the chain gets one entry for the
    /// batch (`ordo_write::WriteLog::open_batch`,
    /// `docs/plan-import.md` §3).
    ///
    /// `work` is `Fn + Clone` rather than `FnOnce` because the retry
    /// boundary is the whole group, re-executed from scratch: an attempt
    /// that hit `40001` built its group against a snapshot that no longer
    /// exists, and the next attempt has to build a new one rather than
    /// re-use it. Two spaces writing at the same instant share
    /// `$commandlog` and raise `40001` between them
    /// (`tests/spaces.rs::two_spaces_append_at_once`), so a batch that
    /// could not retry would refuse a good import because a different
    /// tenant wrote.
    pub async fn import_batch<W>(
        &self,
        log: std::sync::Arc<std::sync::Mutex<ordo_write::WriteLog>>,
        lease: Option<(String, String)>,
        correlation: String,
        work: W,
    ) -> Result<Option<serde_json::Value>, ExecFail>
    where
        W: Fn(
                &BlockingTx,
                &mut ordo_write::WriteLog,
            ) -> Result<serde_json::Value, ordo_write::write::WriteFail>
            + Clone
            + Send
            + 'static,
    {
        log.lock()
            .expect("write log")
            .open_batch(correlation.clone());
        let out = self
            .racing(Alone::for_request, |alone| {
                let w = work.clone();
                self.attempt(
                    log.clone(),
                    lease.clone(),
                    Some(self.chain_space()),
                    alone,
                    None,
                    move |db, wlog| w(db, wlog),
                )
            })
            .await;
        log.lock().expect("write log").close_batch();
        out
    }

    /// The one retry loop: `attempt`, again from scratch each time it loses
    /// a race with another write, up to `ORDO_WRITE_RETRIES` more times. It
    /// is told which other writes to hold up until it commits, by `alone`
    /// from the number of the try and how many there are.
    async fn racing<F, Fut, T>(
        &self,
        alone: fn(u32, u32) -> Alone,
        mut attempt: F,
    ) -> Result<T, ExecFail>
    where
        F: FnMut(Alone) -> Fut,
        Fut: std::future::Future<Output = Result<T, ExecFail>>,
    {
        let attempts = self.pool.write_attempts();
        let mut last = None;
        for n in 1..=attempts {
            let mut made = attempt(alone(n, attempts)).await;
            if matches!(&made, Err(ExecFail::Pool(e)) if turn::made_again(e)) {
                // It was in the way of others while it waited for a run's row,
                // or was slow. Out of their way it may take as long as it does.
                made = attempt(Alone::GivesWay).await;
            }
            match made {
                Err(ExecFail::Pool(e)) if e.is_retryable() => {
                    last = Some(e);
                    self.pool.lost_race(&self.space.0, n, attempts).await;
                }
                other => return other,
            }
        }
        Err(ExecFail::Pool(PoolError::exhausted(attempts, last)))
    }

    /// The retries around [`Executor::write_attempt`].
    ///
    /// `implementation.md` pins the boundary: "the retry boundary is the
    /// **whole command group**, re-executed from scratch". Not a statement,
    /// not the transaction with its work preserved — the group is rebuilt,
    /// because it was built *inside* the transaction that just failed and
    /// its `before` images describe a snapshot that no longer exists.
    /// Re-appending a group computed against a vanished snapshot would put
    /// a false before/after pair into the audit spine, which is a worse
    /// outcome than the conflict.
    ///
    /// Each attempt therefore drops its pending group, re-claims its lease
    /// inside its own fresh transaction, and re-runs the protocol.
    // The agent rides beside the caller (delegation, increment 2).
    #[allow(clippy::too_many_arguments)]
    async fn write_retrying(
        &self,
        fixture: std::sync::Arc<ordo_write::Fixture>,
        log: std::sync::Arc<std::sync::Mutex<ordo_write::WriteLog>>,
        call: String,
        caller: String,
        agent: Option<String>,
        lease: Option<(String, String)>,
        append_to: Option<ordo_commandlog::SpaceId>,
        peers: Option<peer_reads::PeerWrite>,
    ) -> Result<Option<serde_json::Value>, ExecFail> {
        self.racing(Alone::for_request, |alone| {
            self.write_attempt(
                fixture.clone(),
                log.clone(),
                call.clone(),
                caller.clone(),
                agent.clone(),
                lease.clone(),
                append_to.clone(),
                alone,
                peers.clone(),
            )
        })
        .await
    }

    /// One attempt: one transaction, from `BEGIN` to `COMMIT` or nothing.
    ///
    /// `append_to`, when present, is the space whose chain this write's
    /// command group joins — **inside this transaction**, before the
    /// commit. That is the difference between 8f's ordering guarantee and
    /// the real one: an aborted attempt leaves no link because the `INSERT`
    /// rolled back with it, not because a later step remembered to drop it.
    // The agent rides beside the caller (delegation, increment 2).
    #[allow(clippy::too_many_arguments)]
    async fn write_attempt(
        &self,
        fixture: std::sync::Arc<ordo_write::Fixture>,
        log: std::sync::Arc<std::sync::Mutex<ordo_write::WriteLog>>,
        call: String,
        caller: String,
        agent: Option<String>,
        lease: Option<(String, String)>,
        append_to: Option<ordo_commandlog::SpaceId>,
        alone: Alone,
        peers: Option<peer_reads::PeerWrite>,
    ) -> Result<Option<serde_json::Value>, ExecFail> {
        self.attempt(log, lease, append_to, alone, peers, move |db, log| {
            log.act_for(agent);
            fixture.run_write_on(db, log, &call, Some(&caller))
        })
        .await
    }

    /// **The pin fence** ([`PIN_FENCE_DDL`]), inside the write's own
    /// transaction. A handle charged to no space checks nothing. A handle
    /// with no epoch belongs to a node that has read no pin of the space: it
    /// writes while the space has no fence, which is a deployment that never
    /// evolved, and is refused once one is there.
    ///
    /// Read without a lock. Under SERIALIZABLE a write that read the old
    /// epoch while a newer writer raised it is ordered before that writer,
    /// which is a write made before the pin moved; a write that starts
    /// after a newer writer committed reads its epoch and is refused.
    async fn check_pin_fence(&self, tx: &TxConn) -> Result<(), PoolError> {
        let Some(space) = self.pool.charged_space() else {
            return Ok(());
        };
        let held = self.pool.pin_epoch();
        let rows = tx
            .rows(&format!(
                "SELECT \"epoch\" FROM \"$pin_fence\" WHERE \"space\" = {}",
                sql_lit(space)
            ))
            .await?;
        let fence: Option<i64> = rows
            .first()
            .and_then(|r| r.first().cloned().flatten())
            .and_then(|e| e.parse().ok());
        match (fence, held) {
            // `None` is below every epoch.
            (Some(f), _) if held < Some(f) => Err(PoolError::PinMoved {
                space: space.to_string(),
                held,
                fence: f,
            }),
            (_, None) => Ok(()),
            (Some(f), Some(held)) if f == held => Ok(()),
            // None, or older: this node is the first to write under its
            // epoch, and raises the fence for every node after it.
            (_, Some(held)) => tx
                .rows(&format!(
                    "INSERT INTO \"$pin_fence\" (\"space\", \"epoch\") VALUES ({}, {held}) \
                     ON CONFLICT (\"space\") DO UPDATE \
                     SET \"epoch\" = GREATEST(\"$pin_fence\".\"epoch\", EXCLUDED.\"epoch\")",
                    sql_lit(space)
                ))
                .await
                .map(|_| ()),
        }
    }

    /// One attempt at whatever the write protocol was asked to do.
    ///
    /// The body used to be inlined in [`Executor::write_attempt`] and is
    /// parameterised over `work` because there are now two protocol entry
    /// points that need every one of these guarantees: an op call
    /// (`run_write_on`) and a blob upload
    /// (`run_platform_converge`). Copying the lease claim, the conflict
    /// re-typing, the invalidation enqueue and the in-transaction append
    /// into a second function would be two implementations of "a write is
    /// one transaction", and the second would be the one that drifts.
    async fn attempt<W>(
        &self,
        log: std::sync::Arc<std::sync::Mutex<ordo_write::WriteLog>>,
        lease: Option<(String, String)>,
        append_to: Option<ordo_commandlog::SpaceId>,
        alone: Alone,
        peers: Option<peer_reads::PeerWrite>,
        work: W,
    ) -> Result<Option<serde_json::Value>, ExecFail>
    where
        W: FnOnce(
                &BlockingTx,
                &mut ordo_write::WriteLog,
            ) -> Result<serde_json::Value, ordo_write::write::WriteFail>
            + Send
            + 'static,
    {
        // This attempt's own log: it mints from the shared sequence and holds
        // its own pending group, so the shared log is never held across the
        // protocol's database I/O (17f-dl). Two writers to one row used to
        // take the shared mutex and the row lock in opposite orders, and a
        // blocked `lock()` on the async side stalled the runtime with them.
        let mut scratch = log.lock().expect("write log").attempt();
        // SERIALIZABLE: the write protocol is preconditions, then locks,
        // then mutations — a command group with more than one statement,
        // which is the row `implementation.md`'s isolation table pins at
        // SERIALIZABLE, and the mixed read-then-write shape it names as
        // exactly the anomaly READ COMMITTED admits.
        //
        // **The renames first** (increment 11a), as this transaction's first
        // statement: its share lock is taken before its snapshot, so a
        // rename that commits while this write waits is read here, and one
        // that has not started waits for this write to commit. A write
        // can therefore never land between a rename's new column and its
        // dual writes, whatever this node has read.
        //
        // Then the tenant's gate, before any row: a write that already lost
        // to others holds them up there (`turn::open`).
        let turn::Opened {
            tx,
            read,
            in_the_way,
            alone: gate,
        } = turn::open(&self.pool, alone, append_to.as_ref())
            .await
            .map_err(ExecFail::Pool)?;
        let renames = match read {
            Ok(()) => overlay::renames_in(&tx).await,
            Err(e) => Err(e),
        };
        let renames = match renames {
            Ok(r) => r,
            Err(e) if e.is_missing_table() => {
                // A database no dial of this build reached yet: make the
                // table and run the write again.
                let _ = tx.rollback().await;
                self.pool
                    .rows(overlay::RENAMES_DDL)
                    .await
                    .map_err(ExecFail::Pool)?;
                return Err(ExecFail::Pool(PoolError::Serialization(
                    "the renames table was just made; the write runs again"
                        .to_string()
                        .into(),
                )));
            }
            Err(e) => {
                let _ = tx.rollback().await;
                return Err(ExecFail::Pool(e));
            }
        };
        // The sealed backfills in progress (increment 13), under the same
        // lock: a seal's expand records itself under `"$renames"` too.
        let seals = match overlay::seals_in(&tx).await {
            Ok(s) => s,
            Err(e) if e.is_missing_table() => {
                let _ = tx.rollback().await;
                self.pool
                    .rows(overlay::SEALS_DDL)
                    .await
                    .map_err(ExecFail::Pool)?;
                return Err(ExecFail::Pool(PoolError::Serialization(
                    "the seals table was just made; the write runs again"
                        .to_string()
                        .into(),
                )));
            }
            Err(e) => {
                let _ = tx.rollback().await;
                return Err(ExecFail::Pool(e));
            }
        };
        // The fills a shared database is in the middle of (increment 11b
        // part 4), under the same lock: a fill records itself under
        // `"$renames"` too.
        let fills = match overlay::fills_in(&tx).await {
            Ok(f) => f,
            Err(e) if e.is_missing_table() => {
                let _ = tx.rollback().await;
                self.pool
                    .rows(overlay::FILLS_DDL)
                    .await
                    .map_err(ExecFail::Pool)?;
                return Err(ExecFail::Pool(PoolError::Serialization(
                    "the fills table was just made; the write runs again"
                        .to_string()
                        .into(),
                )));
            }
            Err(e) => {
                let _ = tx.rollback().await;
                return Err(ExecFail::Pool(e));
            }
        };
        // The checks a move holds every space here to (increment 11b),
        // under the same lock.
        let held = match overlay::held_in(&tx).await {
            Ok(h) => h,
            Err(e) if e.is_missing_table() => {
                let _ = tx.rollback().await;
                self.pool
                    .rows(overlay::HELD_DDL)
                    .await
                    .map_err(ExecFail::Pool)?;
                return Err(ExecFail::Pool(PoolError::Serialization(
                    "the held checks table was just made; the write runs again"
                        .to_string()
                        .into(),
                )));
            }
            Err(e) => {
                let _ = tx.rollback().await;
                return Err(ExecFail::Pool(e));
            }
        };
        // The pin fence next: a node whose pin of this tenant is older
        // than one another node already wrote under writes nothing.
        if let Err(e) = self.check_pin_fence(&tx).await {
            let _ = tx.rollback().await;
            if e.is_missing_table() {
                self.pool
                    .ensure_ddl(PIN_FENCE_DDL)
                    .await
                    .map_err(ExecFail::Pool)?;
                return Err(ExecFail::Pool(PoolError::Serialization(
                    "the pin fence table was just made; the write runs again"
                        .to_string()
                        .into(),
                )));
            }
            return Err(ExecFail::Pool(e));
        }
        // Read the journal INSIDE the transaction that will write the
        // effect: checking outside it would reintroduce the very window
        // the lease exists to close.
        let mut generation = 0i64;
        if let Some((key, fp)) = &lease {
            let (state, g) = tx.claim_lease(key, fp).await.map_err(ExecFail::Pool)?;
            generation = g;
            match state {
                LeaseState::Fresh => {}
                LeaseState::Applied => {
                    let _ = tx.rollback().await;
                    return Ok(None);
                }
                LeaseState::Mismatch => {
                    let _ = tx.rollback().await;
                    return Err(ExecFail::Compile(
                        "idempotency_mismatch: this key was used for a different request".into(),
                    ));
                }
            }
        }
        let handle = tokio::runtime::Handle::current();
        // The guards' peer reads read who the caller is at the identity
        // service through the pool, outside this transaction.
        let peer_pool = self.pool.clone();
        // And they are made from this executor's own space, never one the
        // request names (`plan-federation-service-spaces.md` I1).
        let calling_space = self.space.0.clone();
        // The shared log, for the post-commit append.
        let log_after = log;
        let conflict = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let conflict_seen = conflict.clone();
        // The move overlay this write runs (increment 11a): the stored
        // step's, or outside a move the renames and fills this database is
        // in the middle of, as this version reads them. Worked out before
        // the write, so its own statements return what the overlays need.
        let by_renames = match self.pool.overlay() {
            Some(_) => None,
            None => overlay::MoveOverlay::for_database(&self.schema, &renames, &fills, &held),
        };
        let pool_overlay = self.pool.overlay();
        let run = pool_overlay.or(by_renames.as_ref());
        let capture = overlay::RowCapture::for_seals(&overlay::seals_for(&self.schema, &seals))
            .with_move(run);
        // An entity rename's dual writes (below), worked out here too.
        let mirrors = overlay::entity_mirrors(&self.schema, &renames);
        let splits = overlay::split_mirrors(&self.schema, &renames);
        let picks = pick::pick_mirrors(&self.schema, &renames);
        let capture = capture
            .with_mirrors(&mirrors)
            .with_splits(&splits)
            .with_picks(&picks);
        let (stop, stopped): (Stop, _) = tokio::sync::watch::channel(());
        let cancel = tx.canceller();
        let task = tokio::task::spawn_blocking(move || {
            let db = BlockingTx {
                tx,
                handle,
                conflict,
                constraint: std::sync::atomic::AtomicBool::new(false),
                row_capture: std::sync::Mutex::new(capture),
                peers: peers.map(|p| (p, peer_pool)),
                calling_space,
                stopped,
            };
            let out = work(&db, &mut scratch);
            let capture = db.row_capture.into_inner().expect("seal capture");
            (out, db.tx, scratch, capture)
        });
        let mut body = Body {
            running: Some(Running {
                stop: Some(stop),
                cancel,
                task,
            }),
            alone: gate.is_some(),
        };
        // A body may take any time: a run's, a guard's reads of a peer, an
        // import's batch. The limit is on being in the way of the tenant's
        // writes and not on the body: a try that gives way may take longer.
        let most = self.pool.limits().write_alone_max;
        let ended = match in_the_way {
            true => body.within(most).await,
            false => body.ended().await,
        };
        let Some(ended) = ended else {
            if alone != Alone::InTenant {
                return Err(ExecFail::Pool(turn::held_too_long(most)));
            }
            return Err(ExecFail::Pool(PoolError::Serialization(
                format!(
                    "it held up its tenant's other writes for {} s, the most \
                     {WRITE_ALONE_MAX_ENV} allows, and gave way",
                    most.as_secs()
                )
                .into(),
            )));
        };
        let (result, tx, mut scratch, mut capture) =
            ended.map_err(|e| ExecFail::Compile(format!("write task: {e}")))?;
        let tx = Closing {
            tx: Some(tx),
            alone: gate.is_some(),
        };
        // A refusal that was really a serialization failure is re-typed
        // here, before it reaches the caller as a compile-shaped message.
        // Recovering the class at this seam rather than at the door is the
        // difference between a retryable conflict and a caller being told
        // their perfectly good write is malformed.
        if let Err(e) = &result {
            if let Some(e) = keys_too_old(e, self.keys.as_ref()) {
                let _ = tx.rollback().await;
                return Err(ExecFail::Pool(e));
            }
            if conflict_seen.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = tx.rollback().await;
                // The conflict itself, when it reached here whole; else a
                // step turned it into a refusal of its own, and it is
                // typed again from the flag.
                return Err(match e {
                    ordo_write::write::WriteFail::Store(f)
                        if pool_cause(f)
                            .is_some_and(|e| e.is_retryable() || turn::made_again(e)) =>
                    {
                        ExecFail::of_write(e)
                    }
                    other => ExecFail::Pool(PoolError::Serialization(other.to_string().into())),
                });
            }
        }
        match result {
            Ok(v) => {
                // The overlays below never scan a table
                // (`overlay::scans_off`): a scan under SERIALIZABLE reads
                // every other writer's rows.
                let scans = if capture.is_empty() {
                    None
                } else {
                    match overlay::scans_off(&tx).await {
                        Ok(prev) => Some(prev),
                        Err(e) => {
                            let _ = tx.rollback().await;
                            return Err(ExecFail::Pool(e));
                        }
                    }
                };
                // **The move overlay** (increment 11a): the other version's
                // columns and guards on every row this write touched, in
                // this transaction, before the chain append. A row it
                // refuses refuses the whole write.
                if let (Some(overlay), Some(group)) = (run, scratch.pending()) {
                    let written: Vec<(String, String)> = group
                        .commands
                        .iter()
                        .filter(|c| c.kind != ordo_commandlog::CommandKind::Delete)
                        .map(|c| (c.entity.clone(), c.row_id.clone()))
                        .collect();
                    if let Err(e) = overlay
                        .apply(&tx, &self.space.0, &written, &mut capture)
                        .await
                    {
                        let _ = tx.rollback().await;
                        return Err(match e {
                            overlay::OverlayError::Refused(r) => ExecFail::Compile(r.to_string()),
                            overlay::OverlayError::Duplicate(d) => ExecFail::Compile(d.to_string()),
                            overlay::OverlayError::Pool(p) => ExecFail::Pool(p),
                        });
                    }
                }
                // **An entity rename's dual writes**: every row this
                // version wrote to a renamed entity is copied whole into
                // the other name's table, and every row it deleted is
                // deleted there, in this transaction. Read from `$renames`
                // whether or not the tenant is in a move: both tables stay
                // current until the rename lands.
                if let (false, Some(group)) = (mirrors.is_empty(), scratch.pending()) {
                    let (deleted, written): (Vec<_>, Vec<_>) = group
                        .commands
                        .iter()
                        .partition(|c| c.kind == ordo_commandlog::CommandKind::Delete);
                    let pairs = |cs: Vec<&ordo_commandlog::Command>| -> Vec<(String, String)> {
                        cs.into_iter()
                            .map(|c| (c.entity.clone(), c.row_id.clone()))
                            .collect()
                    };
                    if let Err(e) = overlay::apply_mirrors(
                        &tx,
                        &self.space.0,
                        &mirrors,
                        &pairs(written.clone()),
                        &pairs(deleted),
                        &pairs(
                            written
                                .into_iter()
                                .filter(|c| c.kind == ordo_commandlog::CommandKind::Create)
                                .collect(),
                        ),
                        &capture,
                    )
                    .await
                    {
                        let _ = tx.rollback().await;
                        return Err(match e {
                            overlay::OverlayError::Refused(r) => ExecFail::Compile(r.to_string()),
                            overlay::OverlayError::Duplicate(d) => ExecFail::Compile(d.to_string()),
                            overlay::OverlayError::Pool(p) => ExecFail::Pool(p),
                        });
                    }
                }
                // **An entity split's dual writes**: the part kept current
                // from the whole by the version before, the whole's moved
                // columns from the part by the version after, in this
                // transaction, until the split's soak closes. The grants
                // the mirror copied go on the log after this write's group.
                let mut mirrored_grants = Vec::new();
                if let (false, Some(group)) = (splits.is_empty(), scratch.pending()) {
                    let at = group
                        .commands
                        .first()
                        .map_or(ordo_commandlog::Timestamp(0), |c| c.at);
                    let (deleted, written): (Vec<_>, Vec<_>) = group
                        .commands
                        .iter()
                        .partition(|c| c.kind == ordo_commandlog::CommandKind::Delete);
                    let pairs = |cs: &[&ordo_commandlog::Command]| -> Vec<(String, String)> {
                        cs.iter()
                            .map(|c| (c.entity.clone(), c.row_id.clone()))
                            .collect()
                    };
                    // Each deleted part row's link, from its before image.
                    let links: Vec<(String, String)> = deleted
                        .iter()
                        .filter_map(|c| {
                            let m = splits.iter().find(|m| m.reverse && m.part == c.entity)?;
                            match c.before.as_ref()?.get(&m.link)? {
                                ordo_commandlog::Value::Id(s) | ordo_commandlog::Value::Text(s) => {
                                    Some((c.entity.clone(), s.clone()))
                                }
                                _ => None,
                            }
                        })
                        .collect();
                    match overlay::apply_splits(
                        &tx,
                        &self.space.0,
                        &splits,
                        &pairs(&written),
                        &pairs(&deleted),
                        &links,
                        &capture,
                        at,
                    )
                    .await
                    {
                        Ok(groups) => mirrored_grants = groups,
                        Err(e) => {
                            let _ = tx.rollback().await;
                            return Err(match e {
                                overlay::OverlayError::Refused(r) => {
                                    ExecFail::Compile(r.to_string())
                                }
                                overlay::OverlayError::Duplicate(d) => {
                                    ExecFail::Compile(d.to_string())
                                }
                                overlay::OverlayError::Pool(p) => ExecFail::Pool(p),
                            });
                        }
                    }
                }
                // **A move through a link that is not unique**: each group
                // of rows the version before wrote takes what its rule
                // gives, in this transaction, until the soak closes.
                if let (false, Some(group)) = (picks.is_empty(), scratch.pending()) {
                    let written: Vec<(String, String)> = group
                        .commands
                        .iter()
                        .filter(|c| c.kind != ordo_commandlog::CommandKind::Delete)
                        .map(|c| (c.entity.clone(), c.row_id.clone()))
                        .collect();
                    // The link each row of `many` held before this write.
                    let before: Vec<(String, String)> = group
                        .commands
                        .iter()
                        .filter_map(|c| {
                            let p = picks.iter().find(|p| p.many == c.entity)?;
                            match c.before.as_ref()?.get(&p.link)? {
                                ordo_commandlog::Value::Id(s) | ordo_commandlog::Value::Text(s) => {
                                    Some((c.entity.clone(), s.clone()))
                                }
                                _ => None,
                            }
                        })
                        .collect();
                    if let Err(e) =
                        pick::apply_picks(&tx, &self.space.0, &picks, &written, &before, &capture)
                            .await
                    {
                        let _ = tx.rollback().await;
                        return Err(ExecFail::Pool(e));
                    }
                }
                // **The seal overlay** (increment 13): a field this version
                // writes as plaintext while a stored step seals it, or as
                // sealed while one indexes it, gets the column the worker
                // fills, on every row written, in this transaction.
                let sealing = overlay::seals_for(&self.schema, &seals);
                if let (false, Some(group)) = (sealing.is_empty(), scratch.pending()) {
                    let written: Vec<(String, String)> = group
                        .commands
                        .iter()
                        .filter(|c| c.kind != ordo_commandlog::CommandKind::Delete)
                        .map(|c| (c.entity.clone(), c.row_id.clone()))
                        .collect();
                    if let Err(e) = overlay::apply_seals(
                        &tx,
                        &self.schema,
                        self.keys.as_ref(),
                        &self.space.0,
                        &sealing,
                        &written,
                        &mut capture,
                    )
                    .await
                    {
                        let _ = tx.rollback().await;
                        return Err(match e {
                            overlay::SealOverlayError::Pool(p) => ExecFail::Pool(p),
                            k @ overlay::SealOverlayError::Keys(_) => {
                                ExecFail::Compile(k.to_string())
                            }
                        });
                    }
                }
                if let Some(prev) = scans {
                    if let Err(e) = overlay::scans_back(&tx, &prev).await {
                        let _ = tx.rollback().await;
                        return Err(ExecFail::Pool(e));
                    }
                }
                // The completion record joins the effect in this
                // transaction. Commit publishes both or neither.
                // Invalidation rides the SAME transaction as the effect,
                // which is the whole of "fires only on commit": a rollback
                // below discards it, and a commit publishes signal and
                // effect in one instant. The signal names the entity, never
                // the rows: subscribers refetch through their own guarded
                // read.
                // The summary names what an op wrote. A routine's run answers
                // a summary of its own (`{rows, more}`), so the command group
                // the write built is read too: without it a routine's writes
                // reached no live reader (notes v2's reminders, 2026-10-22).
                // Only when the summary named nothing: an op's own summary
                // already names its entities, and the group also holds rows
                // an op never answers for, such as an acl create's access
                // row, which no reader subscribes to.
                let mut entities = touched(&v);
                if entities.is_empty() {
                    if let Some(group) = scratch.pending() {
                        for c in &group.commands {
                            if !entities.contains(&c.entity) {
                                entities.push(c.entity.clone());
                            }
                        }
                    }
                }
                for entity in entities {
                    tx.notify("ordo.invalidate", &entity)
                        .await
                        .map_err(ExecFail::Pool)?;
                }
                if let Some((key, _)) = &lease {
                    if !tx
                        .complete_lease(key, generation)
                        .await
                        .map_err(ExecFail::Pool)?
                    {
                        // Fenced: another holder took this lease over while
                        // we worked. Our effect must not commit — it would
                        // be work nobody can attribute, under a key someone
                        // else now owns.
                        let _ = tx.rollback().await;
                        return Err(ExecFail::Compile(format!(
                            "lease_fenced: `{key}` was taken over by a newer holder; \
                             this attempt's work was rolled back"
                        )));
                    }
                }
                // The durable append, INSIDE the transaction that produced
                // the effect and under the per-space chain lock. This is
                // the last statement before commit — the lock is held for
                // the hash and the insert and nothing else, which is
                // `implementation.md`'s "taken as late as possible".
                // No pending group means the protocol built no command: a
                // bulk `set`/`del` whose condition described zero rows. That
                // is "the ordinary vacuous no-op" (`definition-language.md`
                // G11), and a no-op changes nothing, so it records nothing:
                // `CommandGroup::validate` refuses an empty group, and a
                // group in the chain asserts that a write happened.
                let pending = scratch.pending().cloned();
                if let (Some(space), Some(group)) = (&append_to, pending) {
                    // The executor serves one space; a group whose commands
                    // name a different one must not join this chain. The
                    // group already refuses to be mixed-space
                    // (`validate`), so this is the other half: single-space
                    // AND the space we are entitled to write.
                    let group_space = group
                        .validate()
                        .map_err(|e| ExecFail::Compile(format!("log_append_failed: {e}")))?;
                    if group_space != space {
                        let _ = tx.rollback().await;
                        return Err(ExecFail::Compile(format!(
                            "log_append_failed: this executor logs to `{space}`, the group is \
                             for `{group_space}`"
                        )));
                    }
                    if let Err(e) = tx.append_group(&group).await {
                        // A chain that will not take the group means the
                        // effect must not land either: an unrecorded write
                        // is exactly the hole the log exists to close.
                        let _ = tx.rollback().await;
                        // A serialization conflict here is retryable and
                        // must surface as one. Two spaces take different
                        // append locks and write disjoint rows, and they
                        // still share `$commandlog`, so SSI raises `40001`
                        // between them. Reported as `Compile` it reaches
                        // the caller as a permanent failure and
                        // `write_retrying` never sees it, which refuses one
                        // tenant's good write because a different tenant
                        // wrote at the same instant. Found by
                        // `ordo-exec/tests/spaces.rs::two_spaces_append_at_once`.
                        return Err(append_failed(e));
                    }
                    // The grants a split's mirror copied, changed or
                    // revoked, each on the log as a grant is, the actor
                    // naming the step (owner, 2026-11-29).
                    for g in &mirrored_grants {
                        if let Err(e) = tx.append_group(g).await {
                            let _ = tx.rollback().await;
                            return Err(match append_failed(e) {
                                // Its correlation is not the write's.
                                ExecFail::AlreadyLogged(e) => {
                                    ExecFail::Compile(format!("log_append_failed: {e}"))
                                }
                                other => other,
                            });
                        }
                    }
                }
                tx.commit().await.map_err(ExecFail::Pool)?;
                // Committed — only NOW does the group enter the process's
                // in-memory mirror. The durable link above landed with the
                // commit itself; this one still rides the ordering, which
                // is all an in-memory store can offer (8f).
                log_after
                    .lock()
                    .expect("write log")
                    .commit_attempt(&mut scratch)
                    .map_err(ExecFail::Compile)?;
                Ok(Some(v))
            }
            // Every refusal aborts the whole group — a create whose acl
            // bootstrap fails leaves no orphan root behind, and no
            // completion is recorded for a key whose work did not happen.
            Err(e) => {
                let _ = tx.rollback().await;
                Err(ExecFail::of_write(&e))
            }
        }
    }

    /// A blob upload, run as the converge it is.
    ///
    /// The whole of [`Executor::attempt`]'s machinery applies: SERIALIZABLE,
    /// the invalidation enqueue, the group held back until the transaction
    /// commits. What the door hands in is a token it minted from bytes the
    /// pipeline already sealed and stored, and the token is consumed here,
    /// which is why the signature takes it by value and is generic: a
    /// private type may implement a public trait as long as it is never
    /// named in a public signature.
    ///
    /// **One attempt, not the retry loop**, and the reason is the move. The
    /// retry boundary for an op call is the whole command group,
    /// re-executed from scratch, and re-executing means calling the
    /// protocol a second time. A platform value cannot be handed over
    /// twice: `run_platform_converge` consumes it, and the only way to
    /// produce another is another upload of the same bytes. Keeping a
    /// re-usable copy inside this crate to feed a second attempt would put
    /// "one upload, two converges" back inside the boundary that exists to
    /// forbid it. So a `40001` here surfaces as a retryable
    /// [`PoolError::Serialization`] and the caller decides; nothing is
    /// committed and nothing is appended.
    ///
    /// `under` is the epoch the bytes were sealed at, which was fixed when the
    /// upload began and may be long ago. The transaction holds that epoch's
    /// key ([`keystore::destroy_epoch_when`]), or finds it destroyed and
    /// refuses as a conflict: the same file sent again seals under the
    /// current one.
    pub async fn attach_write<V>(
        &self,
        fixture: std::sync::Arc<ordo_write::Fixture>,
        log: std::sync::Arc<std::sync::Mutex<ordo_write::WriteLog>>,
        value: V,
        under: ordo_crypto::Epoch,
        caller: String,
        agent: Option<String>,
    ) -> Result<serde_json::Value, ExecFail>
    where
        V: ordo_write::write::PlatformValue + Send + 'static,
    {
        // Appended to this executor's own chain, always. Its one caller is
        // the blob door, and an upload is revertible only because the revert
        // applier finds its group in the durable chain.
        let space = self.space.clone();
        self.attempt(
            log,
            None,
            Some(self.chain_space()),
            Alone::GivesWay,
            None,
            move |db, log| {
                key_stands(db, &space, under)?;
                log.act_for(agent);
                fixture.run_platform_converge(db, log, value, &caller)
            },
        )
        .await
        .map(|o| o.unwrap_or_else(|| serde_json::Value::Array(Vec::new())))
    }

    /// A platform command that **decides and writes in one transaction**:
    /// a member leaving a tenant (checklist 27aq) locks the seat, evaluates
    /// the program's release rule, and then writes through
    /// `Fixture::run_release_on`, all against the one [`BlockingTx`].
    ///
    /// The whole of [`Executor::attempt`]'s machinery applies: SERIALIZABLE,
    /// the invalidation enqueue for every entity the summary names, the
    /// group appended to this executor's own chain inside the transaction,
    /// and the in-memory mirror only after commit. `work` that returns an
    /// error rolls everything back and appends nothing; `work` that returns
    /// `Ok` must have staged a group, or the append refuses it, because an
    /// effect with no record is what the chain exists to rule out.
    ///
    /// `work` reads through the transaction as it likes. It writes entity
    /// rows only through the protocol's entry points, which is what
    /// `only_the_write_protocol_updates_entity_rows` holds every source file
    /// to. One attempt, no retry: a `40001` surfaces as a retryable
    /// [`PoolError::Serialization`] and the caller decides, as
    /// [`Executor::attach_write`] does.
    pub async fn platform_write<W>(
        &self,
        log: std::sync::Arc<std::sync::Mutex<ordo_write::WriteLog>>,
        work: W,
    ) -> Result<serde_json::Value, ExecFail>
    where
        W: FnOnce(
                &dyn ordo_write::write::WriteDb,
                &mut ordo_write::WriteLog,
            ) -> Result<serde_json::Value, ordo_write::write::WriteFail>
            + Send
            + 'static,
    {
        self.attempt(
            log,
            None,
            Some(self.chain_space()),
            Alone::GivesWay,
            None,
            move |db, log| work(db, log),
        )
        .await
        .map(|o| o.unwrap_or_else(|| serde_json::Value::Array(Vec::new())))
    }

    /// [`Executor::platform_write`] for a routine's run: the peer reads
    /// `work` makes are served through their doors with `peers`, as
    /// [`Executor::write_chained_served`] serves an op's, and a try that
    /// lost a race with another write is made again, as an op's is. A lost
    /// race is ordinary for a run and not its failure. Unlike an op's, no try
    /// takes the database for itself: a run's body may be slow, and every
    /// tenant's writes would wait for it. The last try holds up the writes of
    /// its own tenant ([`Alone::for_run`]), or a slow run beside steady writes
    /// would never commit.
    ///
    /// `turn` is the tenant's turn to write ([`turn::write_turn`]), taken
    /// before this. It is kept until the commit, over every try. `None` for
    /// work that did not come from a queue.
    pub async fn platform_write_served<W>(
        &self,
        log: std::sync::Arc<std::sync::Mutex<ordo_write::WriteLog>>,
        peers: Option<peer_reads::PeerWrite>,
        turn: Option<turn::WriteTurn>,
        work: W,
    ) -> Result<serde_json::Value, ExecFail>
    where
        W: Fn(
                &dyn ordo_write::write::WriteDb,
                &mut ordo_write::WriteLog,
            ) -> Result<serde_json::Value, ordo_write::write::WriteFail>
            + Clone
            + Send
            + 'static,
    {
        let out = self
            .racing(Alone::for_run, |alone| {
                let w = work.clone();
                self.attempt(
                    log.clone(),
                    None,
                    Some(self.chain_space()),
                    alone,
                    peers.clone(),
                    move |db, log| w(db, log),
                )
            })
            .await;
        drop(turn);
        out.map(|o| o.unwrap_or_else(|| serde_json::Value::Array(Vec::new())))
    }
}

/// An [`Executor`] whose writes also append to a **durable** chain, in the
/// transaction that produces them.
///
/// A wrapper rather than a field on `Executor`, deliberately: `Executor`'s
/// fields are constructed by literal in three crates, so growing one would
/// be a breaking change to callers who have not asked for a durable log —
/// and "durable audit log" is a deployment decision, not an executor
/// detail. Composition says the same thing without the churn: a deployment
/// that wants the chain wraps its executor, and one that does not keeps the
/// executor it has.
///
/// The reads are the executor's; only the write path differs.
pub struct LoggedExecutor {
    pub exec: Executor,
    /// The space whose chain these writes join. Command groups are
    /// single-space by construction and this is the one this executor is
    /// entitled to write — a group naming another space is refused rather
    /// than logged.
    pub space: ordo_commandlog::SpaceId,
}

impl LoggedExecutor {
    pub fn new(exec: Executor, space: impl Into<String>) -> LoggedExecutor {
        LoggedExecutor {
            exec,
            space: ordo_commandlog::SpaceId(space.into()),
        }
    }

    pub async fn write_as(
        &self,
        fixture: std::sync::Arc<ordo_write::Fixture>,
        log: std::sync::Arc<std::sync::Mutex<ordo_write::WriteLog>>,
        call: String,
        caller: String,
    ) -> Result<serde_json::Value, ExecFail> {
        self.write_leased(fixture, log, call, caller, None)
            .await
            .map(|o| o.unwrap_or_else(|| serde_json::Value::Array(Vec::new())))
    }

    pub async fn write_leased(
        &self,
        fixture: std::sync::Arc<ordo_write::Fixture>,
        log: std::sync::Arc<std::sync::Mutex<ordo_write::WriteLog>>,
        call: String,
        caller: String,
        lease: Option<(String, String)>,
    ) -> Result<Option<serde_json::Value>, ExecFail> {
        self.exec
            .write_retrying(
                fixture,
                log,
                call,
                caller,
                None,
                lease,
                Some(self.space.clone()),
                None,
            )
            .await
    }
}

// ── keyset pagination ────────────────────────────────────────────────────

/// One page: the decoded rows, and the key values that address the row
/// after the last one — `None` when the page was not full, which is the
/// only honest way to say "there is no next page" without a second query.
#[derive(Debug)]
pub struct Page {
    pub rows: Vec<serde_json::Value>,
    pub next: Option<Vec<Option<String>>>,
    /// The space's command-log position these rows were read at, taken in
    /// the same snapshot (`OpClass::SnapshotRead`). `None` when the position
    /// could not be read, which leaves the response pinned to the current
    /// head as before rather than failing a read that succeeded.
    pub position: Option<u64>,
}

impl Executor {
    /// Run one read statement, and read this space's command-log position in
    /// the same snapshot.
    ///
    /// Under READ COMMITTED each statement takes its own snapshot, so a
    /// position read after the rows is only an upper bound on their version:
    /// a write committing in between makes the answer claim a position its
    /// rows predate. One REPEATABLE READ, read-only transaction gives both
    /// statements one snapshot, and a read-only transaction at that level
    /// cannot fail to serialize.
    ///
    /// **The snapshot also says whether this version may read the rows.** A
    /// step that converts amounts raises the pin fence in the conversion's
    /// transaction. So a snapshot with the fence above this handle's epoch
    /// may hold amounts at other places than this version declares, and one
    /// that does is refused ([`PoolError::PinMoved`]) and never answered
    /// 10^n off. A node a pin behind whose amounts did not move still
    /// answers.
    async fn rows_at_position(&self, sql: &str) -> Result<(Vec<TextRow>, Option<u64>), ExecFail> {
        match self.rows_in_snapshot(sql).await {
            // A database made before the fence: made now, as a write does.
            Err(ExecFail::Pool(e)) if e.is_missing_table() => {
                self.pool
                    .ensure_ddl(PIN_FENCE_DDL)
                    .await
                    .map_err(ExecFail::Pool)?;
                self.rows_in_snapshot(sql).await
            }
            read => read,
        }
    }

    async fn rows_in_snapshot(&self, sql: &str) -> Result<(Vec<TextRow>, Option<u64>), ExecFail> {
        let tx = self
            .pool
            .begin_for(OpClass::SnapshotRead)
            .await
            .map_err(ExecFail::Pool)?;
        match self.read_in(&tx, sql).await {
            Ok(read) => {
                tx.commit().await.map_err(ExecFail::Pool)?;
                Ok(read)
            }
            Err(e) => {
                let _ = tx.rollback().await;
                Err(ExecFail::Pool(e))
            }
        }
    }

    async fn read_in(
        &self,
        tx: &TxConn,
        sql: &str,
    ) -> Result<(Vec<TextRow>, Option<u64>), PoolError> {
        let rows = tx.rows(sql).await?;
        let fence = match self.pool.charged_space() {
            Some(space) => format!(
                "(SELECT \"epoch\" FROM \"$pin_fence\" WHERE \"space\" = {})",
                sql_lit(space)
            ),
            None => "NULL".into(),
        };
        let head = tx
            .rows(&format!(
                "SELECT COALESCE(max(\"idx\") + 1, 0), {fence} FROM \"$commandlog\" \
                 WHERE \"space\" = {}",
                sql_lit(&self.space.0)
            ))
            .await;
        let cell =
            |r: &[TextRow], i: usize| r.first().and_then(|row| row.get(i).cloned().flatten());
        let head = match head {
            Ok(head) => head,
            // With no fence to read, the position alone could not be read.
            Err(_) if self.pool.charged_space().is_none() => return Ok((rows, None)),
            Err(e) => return Err(e),
        };
        let position = cell(&head, 0).and_then(|s| s.parse().ok());
        let fence: Option<i64> = cell(&head, 1).and_then(|s| s.parse().ok());
        if let (Some(space), Some(fence)) = (self.pool.charged_space(), fence) {
            let held = self.pool.pin_epoch();
            if held < Some(fence)
                && !places_history::places_moved(
                    &self.schema,
                    &places_history::held_places_at(tx).await?,
                )
                .is_empty()
            {
                return Err(PoolError::PinMoved {
                    space: space.to_string(),
                    held,
                    fence,
                });
            }
        }
        Ok((rows, position))
    }
}

impl Executor {
    /// Read one page of a total order. `after` is the previous page's
    /// cursor keys (the API layer authenticates and transports them; their
    /// meaning is the executor's, exactly as `page.rs` says).
    ///
    /// A page that opens sealed values releases under a correlation minted
    /// here. The door's path, [`Executor::read_page_pipeline`], is handed the
    /// request's own.
    pub async fn read_page_as(
        &self,
        call: &str,
        caller: Option<&str>,
        page_size: i64,
        after: Option<&[Option<String>]>,
    ) -> Result<Page, ExecFail> {
        let pl = ordo_syntax::parse_pipeline(call)
            .map_err(|e| ExecFail::Compile(format!("parse: {} at {}", e.message, e.span)))?;
        let correlation = ordo_secevent::correlation::mint();
        self.read_page_pipeline(&pl, &[], call, caller, page_size, after, &correlation.0)
            .await
    }

    /// [`Executor::read_page_as`] over a pipeline that is already built.
    ///
    /// The door's refinement arrives this way (`plan-refinement.md` section
    /// 4): the host builds the call, its conditions and its pick as an AST
    /// and hands it here, so no caller's value is ever spelled as source and
    /// re-parsed. `label` names the call in a refusal.
    ///
    /// `row_key` is the refinement's conditions on `$id`, the attached
    /// anchor id. The call cannot carry them, since the op's body cannot
    /// name an id that is attached after binding, so they are applied to
    /// the bound query here ([`ordo_plan::artifact::filter_row_key`]).
    ///
    /// A page that returns sealed values opens them under one
    /// `Purpose::Read` release, taken for this space under `correlation`,
    /// the request's own. A page that opens nothing releases nothing.
    #[allow(clippy::too_many_arguments)]
    pub async fn read_page_pipeline(
        &self,
        pl: &ordo_syntax::Pipeline,
        row_key: &[ordo_plan::artifact::RowKeyCond],
        label: &str,
        caller: Option<&str>,
        page_size: i64,
        after: Option<&[Option<String>]>,
        correlation: &str,
    ) -> Result<Page, ExecFail> {
        self.read_page_served(
            pl,
            row_key,
            label,
            caller,
            page_size,
            after,
            correlation,
            None,
        )
        .await
    }

    /// [`Executor::read_page_pipeline`], with the client that serves a
    /// peer read through its door (step G5, [`peer_reads`]). `None` reads
    /// no peer through a door: a statement that needs one names why it
    /// cannot run.
    #[allow(clippy::too_many_arguments)]
    pub async fn read_page_served(
        &self,
        pl: &ordo_syntax::Pipeline,
        row_key: &[ordo_plan::artifact::RowKeyCond],
        label: &str,
        caller: Option<&str>,
        page_size: i64,
        after: Option<&[Option<String>]>,
        correlation: &str,
        peers: Option<peer_reads::Peers<'_>>,
    ) -> Result<Page, ExecFail> {
        let call = label;
        let q = ordo_sema::bind_as(
            &self.schema,
            &self.registry,
            pl,
            &[],
            caller,
            // The request's own execution instant. This path is what a
            // caller reaches, and it was pinned to the conformance corpus's
            // date — so `since 30d` was a window anchored to 2026-05-01 and
            // widening by a day every day, in the one feature whose whole
            // point is not being stale.
            ordo_sema::Clock::now(),
        )
        .map_err(|e| ExecFail::Compile(format!("bind: {e}")))?;
        // The venue gate. A page bounds the payloads a projection opens, so a
        // `bounded-host` read is served here one page at a time.
        self.venue(&q, call, caller, Read::Paged)?;
        // A plan with no ordering at all is provably one row (a keyless
        // `reduce`) — the one legitimately empty tiebreak. It has no
        // cursor to seek by and needs none, so it answers whole rather
        // than failing at the door. A cursor presented against one is a
        // client error, not a shrug.
        // Same resolution the unpaged read does, and for the same reason:
        // the digest is computed here, after the door, behind a release.
        let mut q = q;
        let key_places = ordo_plan::order_key_places(&q);
        let after = match after {
            Some(keys) => Some(cursor_at_places(keys, &key_places)?),
            None => None,
        };
        let after = after.as_deref();
        ordo_plan::artifact::filter_row_key(&mut q, row_key)
            .map_err(|e| ExecFail::Compile(format!("bind: {e}")))?;
        ordo_plan::blind::resolve(&mut q, self.keys.as_ref(), &self.space, &[])
            .map_err(|e| ExecFail::Compile(e.to_string()))?;
        // The anchor's id rides every row (`ui-gen.md` §1, C4e). Attached as a
        // real projection BEFORE planning, so the paged path, this unpaged
        // path, the SQL and the manifest all see one set of outputs. A read
        // whose rows have no identity (grouped, a measure, `distinct`, a
        // many-side join) gets nothing, which is the same answer
        // `syncability` gives the door.
        let _ = ordo_plan::artifact::project_row_key(&mut q);
        // A peer read through its door: the granter's rows for this call,
        // asked before the plan and served to it (step G5). With no client,
        // refused by name.
        if peers.is_none() {
            peer_reads::refuse_unserved(&q, &format!("`{call}`"))?;
        }
        if let Some(peers) = peers {
            let space = self.plan_space();
            peer_reads::serve(
                &mut q,
                peers,
                &self.pool,
                caller,
                // The calling space: this executor's own, the one every
                // statement here is confined to.
                &self.space.0,
                Some(peer_reads::Paging { page_size, after }),
                |probe, whole| async move {
                    let sql = if whole {
                        ordo_plan::plan(&probe, &space)
                            .map_err(|e| ExecFail::Compile(format!("plan: {e}")))?
                            .sql
                    } else {
                        match ordo_plan::plan_paged(&probe, &space, page_size, after) {
                            Ok(p) => p.sql,
                            Err(e) if e.code == "unpageable" => {
                                ordo_plan::plan(&probe, &space)
                                    .map_err(|e| ExecFail::Compile(format!("plan: {e}")))?
                                    .sql
                            }
                            Err(e) => return Err(ExecFail::Compile(format!("plan: {e}"))),
                        }
                    };
                    self.pool.rows(&sql).await.map_err(ExecFail::Pool)
                },
            )
            .await?;
        }
        let paged = match ordo_plan::plan_paged(&q, &self.plan_space(), page_size, after) {
            Ok(p) => p,
            Err(e) if e.code == "unpageable" => {
                if after.is_some() {
                    return Err(ExecFail::Compile(format!("invalid_cursor: {e}")));
                }
                // No page window here: the whole result is answered at once,
                // so host work needs a bound the plan itself proves.
                if !sealed_field_list(&q).is_empty() {
                    self.venue(&q, call, caller, Read::Whole)?;
                }
                let plan = ordo_plan::plan(&q, &self.plan_space())
                    .map_err(|e| ExecFail::Compile(format!("plan: {e}")))?;
                let (mut rows, position) = self.rows_at_position(&plan.sql).await?;
                open_sealed(
                    &mut rows,
                    &plan,
                    self.keys.as_ref(),
                    &self.space,
                    correlation,
                )?;
                return Ok(Page {
                    rows: canonical(&rows, &plan.outputs),
                    next: None,
                    position,
                });
            }
            Err(e) => return Err(ExecFail::Compile(format!("plan: {e}"))),
        };
        let (raw, position) = self.rows_at_position(&paged.sql).await?;
        // A full page means "there may be more" — except when the plan's own
        // `take n` already bounded the whole result and this page covered it.
        // Without that, `top3Orders` at page size 3 costs a second, empty
        // request to discover it is finished.
        // The count, not the ceiling: by the time a plan executes, `take
        // $n`'s parameter has folded to the literal the caller supplied
        // (`Binder::take_limit`), so an unfolded slot here means nothing
        // bound it and "this page covered the whole result" is not
        // something we may claim.
        let bounded_out = matches!(
            &q.limit,
            Some(ordo_sema::ir::Limit::Lit(n)) if raw.len() as i64 >= *n
        );
        let full = raw.len() as i64 == page_size && !bounded_out;

        // The cursor is minted from the LAST row's order keys — the ones
        // already projected, addressed by output position, plus any hidden
        // trailing columns for keys the projection never carried (W047).
        let next = if full {
            raw.last().map(|r| {
                let outs = paged.outputs.len();
                let hidden: Vec<Option<String>> = r[outs..].to_vec();
                let mut keys = Vec::new();
                let mut h = hidden.into_iter();
                for (i, name) in cursor_key_names(&q, &paged).into_iter().enumerate() {
                    match name {
                        Some(n) => keys.push(
                            paged
                                .outputs
                                .iter()
                                .position(|(o, _)| o == &n)
                                .and_then(|p| r.get(p).cloned())
                                .flatten(),
                        ),
                        None => keys.push(h.next().flatten()),
                    }
                    // An amount's place in the list holds at its places.
                    if let (Some(Some(p)), Some(Some(k))) = (key_places.get(i), keys.last_mut()) {
                        k.push_str(&format!("@{p}"));
                    }
                }
                keys
            })
        } else {
            None
        };
        // Hidden key columns are stripped before decoding: they are the
        // platform's bookkeeping, never part of the op's output shape.
        let mut trimmed: Vec<TextRow> = raw
            .into_iter()
            .map(|mut r| {
                r.truncate(paged.outputs.len());
                r
            })
            .collect();
        // The cursor was minted from the raw row above, so opening here
        // cannot disturb it — and a sealed value is never an order key,
        // because the database cannot sort what it cannot read.
        open_sealed(
            &mut trimmed,
            &ordo_plan::Plan {
                sql: String::new(),
                params: Vec::new(),
                outputs: paged.outputs.clone(),
                host_open: q.host_open.clone(),
            },
            self.keys.as_ref(),
            &self.space,
            correlation,
        )?;
        Ok(Page {
            rows: canonical(&trimmed, &paged.outputs),
            next,
            position,
        })
    }
}

/// A cursor's keys as the seek compares them. A money key was minted as
/// `minor units@places`: at other places than the program declares now, it
/// names another place in the list, so the list starts again
/// (`version_skew`). A key with no places was minted before they were kept.
fn cursor_at_places(
    keys: &[Option<String>],
    places: &[Option<u8>],
) -> Result<Vec<Option<String>>, ExecFail> {
    keys.iter()
        .enumerate()
        .map(|(i, key)| {
            let (Some(now), Some(text)) = (places.get(i).copied().flatten(), key) else {
                return Ok(key.clone());
            };
            match text.split_once('@') {
                Some((units, at)) if at == now.to_string() => Ok(Some(units.to_string())),
                None => Ok(key.clone()),
                Some(_) => Err(ExecFail::Compile(
                    "version_skew: $page token was minted while this list's amounts had another \
                     number of places. Restart from page one"
                        .into(),
                )),
            }
        })
        .collect()
}

/// For each order key, the output name carrying it, or `None` when it
/// rides as a hidden column. Mirrors `plan_paged`'s own decision.
fn cursor_key_names(q: &ordo_sema::ir::Query, paged: &ordo_plan::PagedPlan) -> Vec<Option<String>> {
    let _ = paged;
    ordo_plan::order_key_outputs(q)
}
/// The entities a write summary touched, de-duplicated. Derived from the
/// command group rather than guessed from the op's name, so a multi-row
/// group (a create and its acl bootstrap) invalidates both.
fn touched(summary: &serde_json::Value) -> Vec<String> {
    let mut out: Vec<String> = summary
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|s| s.get("entity").and_then(|e| e.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out.dedup();
    out
}
