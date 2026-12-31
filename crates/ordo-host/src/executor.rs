//! The door's executor: reads bind-and-plan in the space the door bound,
//! writes run the Stage-5 protocol, and failures become the wire's classes.

use std::sync::Arc;

use futures::future::BoxFuture;
use ordo_api::{
    BoundParams, ErrorCode, ExecError, ExecOutcome, ExecResult, OpExecutor, OpKind, OpSpec,
    ParamTy, ReplayLease,
};
use ordo_conformance::Pg;
use ordo_fault::Words;

#[cfg(doc)]
use crate::deploy;
use crate::{count_pair, refine_call, spaces};

/// A space that could not be resolved, in the executor's vocabulary.
///
/// Four refusals with three very different remedies, which is the whole
/// reason this is a function rather than one `internal` for all of them
/// (18d R-F2).
///
/// - [`spaces::SpaceRefusal::Unroutable`] is a **dependency that is
///   down**: the tenant's database could not be reached. `503`, and the
///   identical call lands when it comes back. The reason is **not**
///   carried to the caller, per §9.1 R-C4.4: a dial error names a host, a
///   port and often a user, which is deployment topology a space owner
///   has no business reading, and for a tenant on their own cluster it is
///   their own infrastructure described back to them by a third party.
///   The deployment owner reads it in `/health/ready` and in the log.
///   **One exception**: a resolve that reached the database and found
///   this deployment's pool full is `server_busy` (25z). Nothing is down.
/// - [`spaces::SpaceRefusal::SchemaBehind`] is **the app changing under the
///   tenant** (25i): the tenant's data is being brought to the current
///   version of the app, and the same request will land when that is done.
///   `503` like the unreachable case, and told apart from it, because the
///   remedy differs: nothing is down. The caller is not told which
///   databases or versions are involved, for the same reason as above. The
///   deployment owner reads them in `/health/ready` and in the log.
/// - [`spaces::SpaceRefusal::Rewound`] is the **deployment disagreeing
///   with itself** and needs a human to record a restore. No amount of
///   retrying fixes it, so it keeps `internal`. Telling a client to retry
///   would be telling it to retry forever.
/// - [`spaces::SpaceRefusal::NoCustody`] is the same shape: a space the
///   door authorized and the platform cannot serve, which is a repair
///   rather than a wait.
pub(crate) fn space_refusal(e: spaces::SpaceRefusal) -> ExecError {
    match e {
        // The database answered and this deployment's pool for it was full
        // (25z). Reachable, so not `space_unavailable`.
        e if e.is_busy() => ExecError::server_busy(),
        spaces::SpaceRefusal::Unroutable { space, .. } => ExecError::new(
            ErrorCode::SpaceUnavailable,
            format!(
                "space `{space}` is served from a database this deployment cannot reach just \
                 now. Nothing was written and the same request will land when it is back; if \
                 it persists, the deployment owner has the reason"
            ),
        ),
        spaces::SpaceRefusal::SchemaBehind { space, .. } => ExecError::new(
            ErrorCode::SpaceUnavailable,
            format!(
                "space `{space}` is closed for a moment while its data is brought to the \
                 current version of the app. Nothing was written and the same request will \
                 land when that is done; if it persists, the deployment owner has the reason"
            ),
        ),
        // The tenant's version is loading on this node, or its database is
        // not that version's shape. The caller learns neither version: the
        // deployment owner's `/health/ready` has the reason (V-49).
        spaces::SpaceRefusal::Unserved { space, .. } => ExecError::new(
            ErrorCode::SpaceUnavailable,
            format!(
                "space `{space}` is closed for a moment while this server gets its version of \
                 the app ready. Nothing was written and the same request will land shortly"
            ),
        ),
        spaces::SpaceRefusal::Unfit { space, .. } => ExecError::new(
            ErrorCode::SpaceUnavailable,
            format!(
                "space `{space}` is closed while its data is brought to its version of the \
                 app. Nothing was written; the deployment owner has the reason"
            ),
        ),
        other => ExecError::internal(other.to_string()),
    }
}

/// A JSON value as the source string literal that carries it (28b).
///
/// `serde_json`'s compact form escapes every control character as `\n`,
/// `\u0001` and so on, so the text holds no raw control character; what is
/// left to escape for the lexer's closed set is `"` and `\`. The lexer
/// undoes exactly that, so the binder sees the compact text unchanged.
pub fn json_source_literal(v: &serde_json::Value) -> String {
    let text = serde_json::to_string(v).unwrap_or_else(|_| "null".into());
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// A caller's text as the string literal a call carries it in: the
/// language's closed escape set (`\"`, `\\`, `\n`, `\t`), so the value the
/// lexer reads back is the value the door bound. Every other character
/// rides raw, which the lexer takes; a NUL was refused at the door.
pub fn text_source_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The executor: reads bind-and-plan through `ordo-sema`/`ordo-plan` with
/// the caller in the guard slot; writes run the Stage-5 protocol and land
/// in the command chain of the space the door bound.
///
/// **The program is read per call, not held.** It used to own an
/// `Arc<Fixture>` and an `ordo_exec::Executor` built over that fixture's
/// schema and registry, which meant a hot swap of the door's registry left
/// this executor planning the previous program — a half-swap where each
/// half is individually valid and the pair is wrong. Both now come out of
/// [`deploy::Deployment`], which is also what the door dispatches through,
/// so there is one version and one place it changes.
pub struct FixtureExecutor {
    /// The live program, and the space binding resolved against it.
    ///
    /// One read per call gives the version (cloned, so an in-flight request
    /// finishes on the version it started with) *and* the executor, fixture
    /// and chain for the space the door bound. It used to be the deployment
    /// plus one shared `WriteLog`, which was a single-space deployment
    /// spelled out in two fields; see [`spaces`].
    pub spaces: Arc<spaces::Spaces>,
    pub pg: Pg,
    /// Rows per page. A deployment-wide bound, not a caller's choice: page
    /// size is a cost decision, and the cost gate is the platform's.
    pub page_size: i64,
}

/// The page size of the serving binary's door.
pub const PAGE_ROWS: i64 = 50;

impl FixtureExecutor {
    /// `$caller` arrives in the bound params (router-inserted from the
    /// access decision — a reserved key no op parameter can shadow).
    fn caller_of(bound: &BoundParams) -> Result<String, ExecError> {
        bound
            .0
            .get("$caller")
            .and_then(|v| v.as_str())
            .map(String::from)
            .ok_or_else(|| ExecError::internal("no principal reached the executor"))
    }

    /// The agent acting for `$caller` under a delegation, when the door
    /// admitted one ([`ordo_api::AGENT_PARAM`]). Read for the command
    /// group's actor only; it never reaches a guard.
    fn agent_of(bound: &BoundParams) -> Option<String> {
        bound
            .0
            .get(ordo_api::AGENT_PARAM)
            .and_then(|v| v.as_str())
            .map(String::from)
    }

    /// Another deployment's chain, when the door admitted one
    /// ([`ordo_api::CHAIN_PARAM`]): passed on by every peer call the op
    /// makes (step G5b). Never a guard input.
    fn chain_of(bound: &BoundParams) -> Vec<String> {
        bound
            .0
            .get(ordo_api::CHAIN_PARAM)
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|d| d.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The space at each peer the call named ([`ordo_api::PEER_SPACE_PARAM`]),
    /// checked for shape at the door. Passed to every peer read the op
    /// makes; never a guard input, and the granter decides what it opens.
    fn peer_spaces_of(bound: &BoundParams) -> ordo_exec::peer_reads::PeerSpaces {
        bound
            .0
            .get(ordo_api::PEER_SPACE_PARAM)
            .and_then(|v| v.as_object())
            .map(|m| {
                m.iter()
                    .filter_map(|(p, s)| s.as_str().map(|s| (p.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Every peer a call names a space at must be one the serving program
    /// declares (a `peer` block or an external from it). A misspelt name
    /// would otherwise read that peer's default space as if the space had
    /// been honoured. The refusal lists the peers it does declare.
    fn declared_peers(
        schema: &ordo_schema::Schema,
        spaces: &ordo_exec::peer_reads::PeerSpaces,
    ) -> Result<(), ExecError> {
        if spaces.is_empty() {
            return Ok(());
        }
        let declared: Vec<String> = crate::peer_ops::calls_of(schema)
            .into_iter()
            .map(|u| u.name)
            .collect();
        let unknown: Vec<&String> = spaces.keys().filter(|p| !declared.contains(p)).collect();
        if unknown.is_empty() {
            return Ok(());
        }
        let names = |v: Vec<&String>| {
            v.iter()
                .map(|n| format!("`{n}`"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let known = if declared.is_empty() {
            "it declares none".to_string()
        } else {
            format!("it declares {}", names(declared.iter().collect()))
        };
        Err(ExecError::new(
            ordo_api::ErrorCode::InvalidParam,
            format!(
                "`$peerSpace` names a space at {}, and this program reads no such peer: {known}. \
                 Fix: name a peer the program declares, or drop that pair",
                names(unknown)
            ),
        ))
    }

    pub(crate) fn call_source(op: &OpSpec, bound: &BoundParams) -> Result<String, ExecError> {
        let mut args = Vec::new();
        for p in &op.params {
            let Some(v) = bound.0.get(&p.name) else {
                continue;
            };
            let lit = match (&p.ty, v) {
                // A derived `put`'s "given, empty" (`bind_params`).
                (_, serde_json::Value::Null) => "null".to_string(),
                // Money arrives as a decimal string in major units and is
                // rendered as the literal the source would write; the
                // binder converts it at the parameter's places (27ak).
                (ParamTy::Int | ParamTy::Money { .. } | ParamTy::Decimal { .. }, v) => {
                    v.to_string().trim_matches('"').to_string()
                }
                (ParamTy::Bool, serde_json::Value::Bool(b)) => b.to_string(),
                // A document rides the call as its compact JSON text in a
                // string literal, escaped for the language's closed set
                // (28b). Compact JSON escapes every control character
                // itself, so only `"` and `\` need escaping here; the
                // quote-stripping arm below would change the document.
                // So does a list, its elements checked by the door.
                (ParamTy::Json | ParamTy::List { .. }, v) => json_source_literal(v),
                (ParamTy::Date, serde_json::Value::String(s)) => s.clone(),
                // Text, an id, a datetime and an address ride in a string
                // literal escaped for the language's closed set, as the
                // import door spells them. This arm used to strip every
                // `"` from the value and leave `\` raw, so `He said "hi"`
                // was stored as `He said hi` and a value holding a
                // backslash failed to parse (audit 2026-10-08).
                (_, serde_json::Value::String(s)) => text_source_literal(s),
                (_, other) => other.to_string(),
            };
            args.push(format!("${}: {}", p.name, lit));
        }
        Ok(if args.is_empty() {
            op.name.clone()
        } else {
            format!("{}({})", op.name, args.join(", "))
        })
    }
}

/// The write protocol's refusals, and the compile and venue failures of a
/// read, are class-prefixed strings (`"tree_cycle: …"`); the wire inventory
/// is a closed enum. This is the one place the two meet.
///
/// A **database** failure never comes here. It reaches the door as the
/// pool's typed error, whether a read or a write met it
/// (`ordo_write::write::WriteFail::Store` carries it through the
/// protocol), and [`exec_failure`] answers it by its variant through
/// `ordo_exec::pool_refusal` (AGENTS.md rule 9; owner 2026-12-05,
/// `rule-9-the-database-error-loses`).
///
/// A prefix that names no class — `parse:`, `bind:`, `plan:`, and every
/// unprefixed message — is `internal` (500) and should be: a *registered*
/// op that fails to parse, bind, or plan at request time is a server bug,
/// not something a caller can act on. But a prefix that names a class the
/// inventory has and this function does not falls through the same hole,
/// and *that* turns a rule the platform built into a 500 the caller cannot
/// distinguish from a crash. That was 9g: seventeen typed refusals, seven
/// of them classified.
///
/// # The hazard this seam still carries
///
/// It is a **string** seam. `ordo-write`'s write protocol returns
/// `Result<_, String>` and encodes its class in a prefix by convention;
/// nothing in the type system requires a new refusal to carry one, or to
/// spell it the way the inventory spells it. A typo (`tree_cyle:`) or a
/// missing prefix is a silent demotion to 500, and no compiler will say so.
///
/// The protocol's error type is `WriteFail` now, so a store error can no
/// longer be mistaken for a refusal; a refusal's class is still its prefix.
/// Typing each refusal's class too needs the wire inventory below
/// `ordo-api`, where the protocol (`ordo-write`, the language layer)
/// can name it. Two things stand in for it meanwhile:
///
/// 1. this function no longer enumerates classes by hand — it asks the
///    inventory ([`ordo_api::ErrorCode::from_class`]), so adding a code is
///    the only step, and
/// 2. `tests/http.rs::every_raised_class_prefix_is_a_wire_class` reads the
///    write path's and the executor's own source and fails if any prefix
///    they raise is not a class this function will recognise.
///
/// (2) is a static tripwire, not a type. It catches the misspelling and the
/// forgotten inventory entry; it does not catch a refusal that never had a
/// prefix at all.
pub fn classify(e: String) -> ExecError {
    let Some((class, rest)) = e.split_once(':') else {
        return ExecError::internal(e);
    };
    // A class the executor may not say (`access_denied` above all) is a bug
    // in whatever said it, so it is `internal` too — never a 403 the door
    // did not issue.
    match ordo_api::ErrorCode::from_class(class).filter(|c| c.executor_raisable()) {
        Some(code) => ExecError::new(code, rest.trim()),
        None => ExecError::internal(e),
    }
}

impl FixtureExecutor {
    /// The space again, once its pin was read again.
    ///
    /// The door looked the op up, bound its params and checked access
    /// against `first`. Answered only when the version now named declares
    /// the op the same way; otherwise the caller's retry passes the door
    /// again under the new pin.
    async fn resolve_again(
        &self,
        space: &str,
        first: &spaces::Bound,
        op: &OpSpec,
    ) -> Result<spaces::Bound, ExecError> {
        let again = self.spaces.resolve(space).await.map_err(space_refusal)?;
        if again.live.version != first.live.version
            && !declares_alike(again.live.specs.get(&op.name).as_ref(), op)
        {
            return Err(ExecError::server_busy());
        }
        Ok(again)
    }
}

/// Does another version declare this op as the door checked it? The plan
/// may differ (`version_hash`); the name, kind, params, gates and costs the
/// door read may not.
fn declares_alike(other: Option<&OpSpec>, checked: &OpSpec) -> bool {
    other.is_some_and(|o| {
        let mut o = o.clone();
        o.version_hash.clone_from(&checked.version_hash);
        o == *checked
    })
}

/// The executor's failure, in the executor's vocabulary. A database
/// failure is answered by its type (`ordo_exec::pool_refusal`, owner ruling
/// 2026-10-23: one typed error per service): busy and a moved pin are
/// `server_busy`. A peer's refusal by its code. What remains is the write
/// protocol's `class: message` refusal, read by [`classify`].
pub fn exec_failure(e: ordo_exec::ExecFail) -> ExecError {
    if let ordo_exec::ExecFail::Pool(p) = &e {
        return ordo_exec::pool_refusal(p);
    }
    match e {
        // The same refusal, of the caller's own element.
        ordo_exec::ExecFail::At { element, fail } => {
            let mut e = exec_failure(*fail);
            // A server fault stays as it is: the element did not cause it.
            if e.code.status().is_client_error() {
                e.message = element.leads(&e.message);
                e.param = Some(element.param());
            }
            e
        }
        ordo_exec::ExecFail::Peer { code, message } => {
            match ordo_api::ErrorCode::from_class(code).filter(|c| c.executor_raisable()) {
                Some(c) => ExecError::new(c, message.trim()).with_words(Words::Own),
                None => ExecError::internal(format!("{code}: {message}")),
            }
        }
        other => {
            let e = classify(other.to_string());
            // Not a database failure, by its type, and a refusal the caller
            // acts on: its words are Ordo's and the app's. A server fault
            // stays unmarked, because its text may quote a tier below.
            if e.code.status().is_client_error() {
                e.with_words(Words::Own)
            } else {
                e
            }
        }
    }
}

/// A bind failure of a read that carried a `$refine` with conditions is the
/// caller's refusal, not a server fault (25av, 2026-10-09).
///
/// The binder's message arrives as `bind: [code] text at span` (or
/// `bind: text` from the `$id` filter). The door has already checked the
/// refinement against the manifest, so a failure here is a condition the
/// binder cannot place. It answers its class and names the field:
/// `sealed_unsupported` stays that class, every other bind code is
/// `invalid_refinement`. A bind failure with no condition to blame, or any
/// other message, is `None` and falls to [`classify`] (500).
pub fn refine_bind_refusal(text: &str, refine: Option<&ordo_api::Refinement>) -> Option<ExecError> {
    let r = refine.filter(|r| !r.where_.is_empty())?;
    let rest = text.strip_prefix("bind: ")?;
    let (code, body) = match rest.strip_prefix('[').and_then(|t| t.split_once("] ")) {
        Some((code, body)) => (Some(code), body),
        None => (None, rest),
    };
    let body = body.rsplit_once(" at ").map_or(body, |(b, _)| b);
    let named: Vec<String> = r
        .where_
        .iter()
        .map(|c| c.field.as_str())
        .filter(|f| body.contains(&format!("`{f}`")))
        .map(|f| format!("`{f}`"))
        .collect();
    let fields = if named.is_empty() {
        let mut all: Vec<String> = r.where_.iter().map(|c| format!("`{}`", c.field)).collect();
        all.dedup();
        all.join(", ")
    } else {
        named.join(", ")
    };
    let class = match code {
        Some("sealed_unsupported") => ordo_api::ErrorCode::SealedUnsupported,
        _ => ordo_api::ErrorCode::InvalidRefinement,
    };
    Some(ExecError::new(
        class,
        format!(
            "this refinement cannot be applied to this op (condition on {fields}): {body}. \
             Drop or change the condition."
        ),
    ))
}

impl OpExecutor for FixtureExecutor {
    fn execute<'a>(
        &'a self,
        op: &'a OpSpec,
        space: &'a str,
        bound: BoundParams,
        refine: Option<ordo_api::Refinement>,
        page: Option<ordo_api::PageCursor>,
        lease: Option<ReplayLease>,
    ) -> BoxFuture<'a, Result<ExecOutcome, ExecError>> {
        self.execute_sized(op, space, bound, refine, page, lease, None)
    }

    fn execute_sized<'a>(
        &'a self,
        op: &'a OpSpec,
        space: &'a str,
        bound: BoundParams,
        refine: Option<ordo_api::Refinement>,
        _page: Option<ordo_api::PageCursor>,
        lease: Option<ReplayLease>,
        page_rows: Option<usize>,
    ) -> BoxFuture<'a, Result<ExecOutcome, ExecError>> {
        Box::pin(async move {
            let caller = Self::caller_of(&bound)?;
            let agent = Self::agent_of(&bound);
            let chain = Self::chain_of(&bound);
            let peer_spaces = Self::peer_spaces_of(&bound);
            let call = Self::call_source(op, &bound)?;
            // One read of the live program AND of the space binding, held
            // for the whole call: a swap landing mid-request must not move
            // the schema out from under a write that has already planned
            // against it.
            //
            // This used to assert `space == SPACE` and answer `internal`
            // otherwise, which was the honest refusal of a host that held
            // one executor. It holds one per space now, so the assertion
            // has nothing left to protect: the space is not compared
            // against a constant, it selects the executor, and the
            // executor's own `space` field is what every statement below is
            // confined to. `Gate::approved_space` has already checked that
            // this string is the space the door *authorized*, which is the
            // check the assertion was standing next to and is the one that
            // matters.
            // A version unloaded for idleness is loaded again for a
            // signed-in caller, who waits for it; never for an anonymous
            // one (V-29), whose calls reach only the deployment's own
            // space, on the active version, which is never evicted.
            let bound_space = if caller != ordo_api::ANONYMOUS {
                self.spaces.resolve_waking(space).await
            } else {
                self.spaces.resolve(space).await
            }
            .map_err(space_refusal)?;
            let view = &bound_space.view;
            Self::declared_peers(&view.fixture.schema, &peer_spaces)?;
            match op.kind {
                OpKind::Read => {
                    // The cursor's keys are text on the way out and back;
                    // JSON strings are their wire form, and `null` is a
                    // NULL key (nulls sort last, so they page like any
                    // other value).
                    let after: Option<Vec<Option<String>>> = _page.map(|c| {
                        c.keys
                            .iter()
                            .map(|v| match v {
                                serde_json::Value::Null => None,
                                serde_json::Value::String(s) => Some(s.clone()),
                                other => Some(other.to_string()),
                            })
                            .collect()
                    });
                    // The call is built as a pipeline, with the refinement's
                    // conditions and pick compiled into it (ruled
                    // 2026-10-05, `refinement-default` ask 1). It used to
                    // take `_refine` and drop it, which served the op's
                    // unfiltered rows to a caller who had asked for fewer.
                    //
                    // One correlation for this request. A page that returns
                    // sealed values takes one read release under it, and the
                    // metered provider records that release with it.
                    let correlation = ordo_secevent::correlation::mint();
                    // **The pin moved under this node** and the stored values
                    // with it: nothing was answered. Read once more under
                    // the version the pin names now, as a write is made.
                    let mut again: Option<spaces::Bound> = None;
                    let (built, mut page) = loop {
                        let view = &again.as_ref().unwrap_or(&bound_space).view;
                        let count_of = refine
                            .as_ref()
                            .filter(|r| !r.where_.is_empty())
                            .and_then(|_| count_pair(&view.fixture, &op.name));
                        let built =
                            refine_call::build(op, &bound, refine.as_ref(), count_of.as_deref())?;
                        let read = view
                            .exec
                            .read_page_served(
                                &built.pipeline,
                                &built.row_key,
                                &call,
                                Some(&caller),
                                page_rows.map_or(self.page_size, |n| n as i64),
                                after.as_deref(),
                                &correlation.0,
                                self.spaces.deployment().peer_reads().map(|f| {
                                    ordo_exec::peer_reads::Peers {
                                        fetch: &**f,
                                        chain: &chain,
                                        spaces: &peer_spaces,
                                        routine: false,
                                        at: &[],
                                    }
                                }),
                            )
                            .await;
                        let e = match read {
                            Ok(page) => break (built, page),
                            Err(e) => e,
                        };
                        if again.is_none()
                            && self.spaces.hears_pin_moved(space, e.pool_error()).await
                        {
                            let named = self.resolve_again(space, &bound_space, op).await?;
                            // A cursor is a place in the version before. The
                            // caller asks again, and the door reads it
                            // against the version named now.
                            if after.is_some() && named.live.version != bound_space.live.version {
                                return Err(ExecError::server_busy());
                            }
                            again = Some(named);
                            continue;
                        }
                        if let Some(p) = e.pool_error() {
                            return Err(ordo_exec::pool_refusal(p));
                        }
                        let text = e.to_string();
                        return Err(refine_bind_refusal(&text, refine.as_ref())
                            .unwrap_or_else(|| classify(text)));
                    };
                    if let Some(keep) = &built.keep_only {
                        for row in &mut page.rows {
                            if let serde_json::Value::Object(obj) = row {
                                obj.retain(|k, _| keep.contains(k));
                            }
                        }
                    }
                    Ok(ExecOutcome::Ran(ExecResult {
                        position: page.position,
                        rows: page.rows,
                        next_cursor: page.next.map(|keys| ordo_api::PageCursor {
                            keys: keys
                                .into_iter()
                                .map(|k| match k {
                                    None => serde_json::Value::Null,
                                    Some(s) => serde_json::Value::String(s),
                                })
                                .collect(),
                        }),
                    }))
                }
                OpKind::Write | OpKind::Delete => {
                    // Chained: the group joins this space's durable chain in
                    // the write's own transaction. Before this the host
                    // built groups in memory only, so a restart lost every
                    // space's history (checklist 11-28).
                    // Under a delegation `caller` is the delegator and
                    // `agent` the token's holder: the guards see the first,
                    // and the chain names both.
                    let lease = lease.map(|l| (l.key, l.fingerprint));
                    // A guard that reads a peer through its door asks the
                    // granter while the write runs (step G5b).
                    let peers = self.spaces.deployment().peer_reads().map(|f| {
                        ordo_exec::peer_reads::PeerWrite {
                            fetch: f.clone(),
                            caller: Some(caller.clone()),
                            chain: chain.clone(),
                            spaces: peer_spaces.clone(),
                            routine: false,
                        }
                    });
                    let first = view
                        .exec
                        .write_chained_served(
                            view.fixture.clone(),
                            bound_space.log.clone(),
                            call.clone(),
                            caller.clone(),
                            agent.clone(),
                            lease.clone(),
                            peers.clone(),
                        )
                        .await;
                    // **The pin moved under this node** (§1.3): another
                    // node already wrote this tenant under a newer pin.
                    // Nothing was written. The pin is read again and the
                    // write made once more, under the version it names, so
                    // the caller sees nothing of it.
                    let summary = match first {
                        Err(e) if self.spaces.hears_pin_moved(space, e.pool_error()).await => {
                            let again = self.resolve_again(space, &bound_space, op).await?;
                            let view = &again.view;
                            view.exec
                                .write_chained_served(
                                    view.fixture.clone(),
                                    again.log.clone(),
                                    call,
                                    caller,
                                    agent,
                                    lease,
                                    peers,
                                )
                                .await
                        }
                        other => other,
                    }
                    .map_err(exec_failure)?;
                    Ok(match summary {
                        Some(v) => ExecOutcome::Ran(ExecResult {
                            position: None,
                            rows: v.as_array().cloned().unwrap_or_default(),
                            next_cursor: None,
                        }),
                        None => ExecOutcome::AlreadyApplied,
                    })
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reported fix 25z. The pool's words and the door's are one string, held
    /// in two crates that cannot name each other; this is what keeps them
    /// equal. And the classifier every read and write goes through reads
    /// them as `server_busy`, not `internal`.
    #[test]
    fn a_saturated_pool_classifies_as_server_busy() {
        assert_eq!(ordo_exec::SATURATED_MESSAGE, ordo_api::SERVER_BUSY_MESSAGE);
        let e = classify(ordo_exec::PoolError::Saturated.to_string());
        assert_eq!(e.code, ErrorCode::ServerBusy);
        let e = classify(ordo_exec::ExecFail::Pool(ordo_exec::PoolError::Saturated).to_string());
        assert_eq!(e.code, ErrorCode::ServerBusy);
        // The typed path gives the same answer, word for word.
        let typed = exec_failure(ordo_exec::ExecFail::Pool(ordo_exec::PoolError::Saturated));
        assert_eq!((typed.code, &typed.message), (e.code, &e.message));
        let text = classify(ordo_exec::SATURATED_MESSAGE.to_string());
        assert_eq!(typed.message, text.message);
    }

    /// What a caller reads for a failure, through the edge's one door.
    fn answered(e: ExecError) -> String {
        let e = ordo_api::ApiError::new(e.code, e.message).with_words(e.words);
        e.envelope()["error"]["message"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// The type decides what a caller reads, not the text: a refusal that
    /// quotes `ERROR: ` is shown, and a database error that reads like
    /// nothing in particular is not.
    #[test]
    fn a_refusal_is_shown_and_a_database_error_is_not_whatever_they_say() {
        use ordo_exec::{ExecFail, PoolError};
        let own = "`line` is one of `ERROR: `, `INFO: `";
        let refused = ExecFail::Compile(format!("invalid_param: {own}"));
        assert_eq!(answered(exec_failure(refused)), own);
        let odd = "could not extend file base/16384: no space left on device";
        let driver = std::io::Error::other("the driver's");
        let lock = PoolError::LockTimeout(ordo_exec::DbDetail::caused_by(odd, driver));
        for e in [PoolError::db(odd), lock] {
            let got = answered(exec_failure(ExecFail::Pool(e)));
            assert_eq!(got, ordo_api::error::DATABASE_WORDS_HIDDEN);
        }
        let threw = ordo_fn::FnError::Threw {
            message: "ERROR: no such city".into(),
            stack: String::new(),
        };
        let got = answered(crate::functions::exec_error(threw));
        assert!(got.contains("ERROR: no such city"), "{got}");
    }

    /// A tenant held closed while its data is brought to the current version
    /// of the app gets its own sentence (25i). It says what is happening and
    /// that the same request will land, and it names no database and no
    /// version, for §9.1 R-C4.4's reason: those are the deployment's
    /// topology, and they are in `/health/ready` and the log.
    #[test]
    fn a_tenant_being_brought_forward_is_told_so_without_topology() {
        let reason = "schema behind: this space's database is at `988b3664fe8b84b9` and this \
                      deployment serves `17a352d6a1c401c8`. It is held closed until it is \
                      brought to that version";
        let e = space_refusal(spaces::SpaceRefusal::SchemaBehind {
            space: "spc_x".into(),
            reason: reason.into(),
        });
        assert_eq!(e.code, ErrorCode::SpaceUnavailable);
        assert!(
            e.message
                .contains("brought to the current version of the app"),
            "{}",
            e.message
        );
        assert!(
            !e.message.contains("cannot reach"),
            "nothing is unreachable: {}",
            e.message
        );
        for leak in ["988b3664", "17a352d6", "database", "schema", "operator"] {
            assert!(!e.message.contains(leak), "`{leak}` in: {}", e.message);
        }

        // An unreachable database keeps its own sentence, names no address,
        // and no longer calls the deployment owner an operator.
        let e = space_refusal(spaces::SpaceRefusal::Unroutable {
            space: "spc_x".into(),
            reason: "connection refused at 10.0.0.7:5432".into(),
            class: ordo_exec::FaultClass::Broken,
        });
        assert!(e.message.contains("cannot reach"), "{}", e.message);
        assert!(!e.message.contains("10.0.0.7"), "{}", e.message);
        assert!(!e.message.contains("operator"), "{}", e.message);
    }
}
