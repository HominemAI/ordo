//! What an op looks like at the door, derived from a compiled program.
//!
//! The specs the door serves, the catalog manifest a consent page renders,
//! and the pin a grant carries are all read off one fixture's compiler
//! output. Nothing here touches a host module, so it lives with evolution.

use ordo_api::{
    FieldSpec, NotSyncable, OpCost, OpKind, OpSpec, ParamSpec, ParamTy, RefineTier, Syncability,
};
use ordo_syntax::{OpBody, ScalarTy, WriteStmt};
use ordo_write::Fixture;
use sha2::{Digest, Sha256};

/// Derive the full spec set from the fixture's registered ops. Every field
/// of every spec is compiler output: kind from the op body, params from
/// the declarations, output shape from binding the pipeline, the version
/// hash from the registered source's stable debug form.
pub fn build_specs(f: &Fixture) -> Vec<OpSpec> {
    let mut names: Vec<&String> = f.registry.names().collect();
    names.sort();
    let mut specs = Vec::new();
    for name in names {
        let Some(op) = f.registry.get(name) else {
            continue;
        };
        let params: Vec<ParamSpec> = op
            .params
            .iter()
            .map(|p| ParamSpec {
                name: p.name.name.clone(),
                // Not a fallback. `ordo_sema` refuses a parameter whose
                // type has no wire form before an op can be registered, so
                // a `None` here means that refusal regressed and an op is
                // one line away from binding bytes as a string.
                ty: param_ty(op, p).unwrap_or_else(|| {
                    panic!(
                        "op `{name}` declares `${}: {}`, which is not a parameter type — \
                         `ordo_sema` refuses it at compile time, so reaching the door \
                         means that refusal is gone",
                        p.name.name,
                        p.ty.as_str()
                    )
                }),
                required: p.default.is_none(),
                bounds: param_bounds(op, p, &p.name.name),
            })
            .collect();
        // Whether this read reaches an external entity, decided from the one
        // bind below rather than a second one (review findings 2 and 8).
        let mut reaches_external = false;
        // Only what the bound query read, never a guess: this one reaches the
        // public cache's clock, where `reaches_external` only means "not live".
        let mut reads_external = false;
        let (kind, mode_label, output_fields, aggregate_only, cost, sync, refinable) =
            match &op.body {
                OpBody::Write(stmts) => {
                    let all_del = stmts.iter().all(|s| matches!(s, WriteStmt::Del { .. }));
                    // §6 rule 1: the wire reports the op-level UNION of the
                    // per-statement labels; the artifact and the catalog carry
                    // the list. Both come from `ordo_plan::writes` — rule 8's
                    // own classifier — because a second reading of the braces
                    // here is how the label and the behaviour drift apart, and
                    // it had: this crate answered `converges` for every
                    // conditioned `set`, so a bulk write over a range and an
                    // addressed write over one row printed the same word.
                    let kind = if all_del {
                        OpKind::Delete
                    } else {
                        OpKind::Write
                    };
                    (
                        kind,
                        Some(ordo_plan::writes::op_label(&f.schema, stmts)),
                        Vec::new(),
                        false,
                        // The cost gate classifies READ plans; a write op has no
                        // read plan, and no refinement is legal on one either
                        // (the door refuses `$refine` on a write outright), so
                        // this is the never-consulted default rather than an
                        // invented "write" class.
                        OpCost::default(),
                        Syncability::NotSyncable(NotSyncable::NotARead),
                        // A write has no rows to refine, and the door refuses
                        // `$refine` on a non-read before the tier is read.
                        RefineTier::None,
                    )
                }
                OpBody::Read(pl) => {
                    // The output shape AND the cost facts come from actually
                    // binding the op — the same authority every read request
                    // goes through, and the same authority the artifact and the
                    // catalog print.
                    let (fields, cost, sync, refinable) = match ordo_sema::bind_op_generic(
                        &f.schema,
                        &f.registry,
                        name,
                        ordo_sema::Clock::CORPUS,
                    ) {
                        Ok(mut q) => {
                            reaches_external = !ordo_plan::externals_read(&q).is_empty();
                            reads_external = reaches_external;
                            // The fifth site that plans or describes a read, and the
                            // one the shape gate caught missing (C4e). `build_specs`
                            // feeds one bound query to BOTH `manifest_fields` and
                            // `syncability`, so attaching here keeps the door's field
                            // list and its sync key agreeing with the descriptor the
                            // artifact emits. Without it the descriptor claimed `$id`
                            // and the door's spec did not, which is the silent
                            // disagreement `ui-gen.md` §1 says can never happen.
                            let _ = ordo_plan::artifact::project_row_key(&mut q);
                            let mut fields = manifest_fields(f, &q);
                            if let Some(list) = count_pair(f, name) {
                                fields = count_fields(f, &q, &list, fields);
                            }
                            (
                                fields,
                                registered_cost(f, &q, op.flags.unbounded),
                                syncability(&q),
                                // Every compiled read is refinable, with no off
                                // switch (owner, 2026-10-05: "this should be a
                                // standard feature"). The manifest is the op's
                                // own outputs, so a refinement only narrows.
                                //
                                // A public read is `None`: declared parameters
                                // only, because each refinement would be a cache
                                // key (`design-public-path.md`, ruled ask 1).
                                if op.flags.public {
                                    RefineTier::None
                                } else {
                                    RefineTier::Basic
                                },
                            )
                        }
                        // An op that will not bind has no manifest and no proven
                        // anything; `OpCost::default()` is the conservative
                        // reading of that (see its docs), not a cheap guess.
                        // It has no anchor either, for the same reason.
                        // And no manifest means nothing a field could be
                        // validated against, so it is not refinable.
                        Err(_) => {
                            // A read the generic bind cannot settle (one that
                            // reads `$caller` as a value, say) may still reach
                            // an external, so where the program declares one
                            // it is not live: unknown is not live.
                            reaches_external = !f.schema.externals.is_empty();
                            (
                                Vec::new(),
                                OpCost::default(),
                                Syncability::NotSyncable(NotSyncable::NoAnchor),
                                RefineTier::None,
                            )
                        }
                    };
                    // Keyless-group tail = the op reduces rows to a measure.
                    let agg = pl
                        .steps
                        .iter()
                        .any(|s| matches!(s, ordo_syntax::Step::Reduce { .. }));
                    (OpKind::Read, None, fields, agg, cost, sync, refinable)
                }
            };
        specs.push(OpSpec {
            name: name.clone(),
            version_hash: op_version(f, name, op),
            kind,
            params,
            output_fields,
            // Liveness is not a property an op declares (DL §5, Live
            // queries): "named ⇒ callable ⇒ sourceable ⇒ subscribable;
            // there is no definition flag." So the only question a spec
            // can answer is whether the op is a *query* at all — a `set`
            // is an effect, not a result to hold a subscription over, and
            // the router has already pinned `GET` (and therefore `?live`)
            // to reads. Everything else about liveness is a call-time
            // choice the caller makes with `?live=1`.
            //
            // What this flag does NOT decide is whether the subscription
            // can actually see other nodes' writes: that is the bus's
            // job. A deployment wiring `MemoryBus` makes every read here
            // live-capable *and* blind to its siblings — which is why
            // `crate::invalidation::PgInvalidationBus` exists and why
            // it, not this line, is the honest gate on `?live`.
            //
            // One exception, ruled 2026-11-15 (`external-entities`): a read
            // that reaches an external entity is never live. Another system
            // writes that table, no change reaches Ordo's log, and a
            // subscription would never refresh, so `?live=1` answers
            // `not_live` rather than a stream that is silently stale.
            live_capable: matches!(kind, OpKind::Read) && !reaches_external,
            reads_external,
            refinable,
            aggregate_only,
            mode_label,
            cost,
            sync,
            // **Never for a compiled op.** `bootstrap.md` §2 item 44 makes
            // the header mandatory on exactly one op, and the reason is that
            // its effect lands outside the database it writes to — a KMS key
            // and a whole database. A compiled op's effect is rows in one
            // transaction, where the row's own key, a `rev` CAS or a
            // `converge` mode already bounds what a retry can do. Demanding
            // the header of every authored write would be a breaking change
            // to every client for a risk those mechanisms already cover.
            requires_idempotency_key: false,
            // `op … public` (`design-public-path.md` §1, §5). A public write
            // is a create-only write the compiler checked
            // (`ordo_plan::public`). A public delete is never one: the
            // compiler refuses `del`, and the kind is checked again here
            // because the door trusts this field.
            public: match (op.flags.public, kind) {
                (true, OpKind::Read) => ordo_api::PublicMode::Read,
                (true, OpKind::Write) => match &op.body {
                    OpBody::Write(stmts)
                        if ordo_plan::public::has_keyed_create(&f.schema, stmts) =>
                    {
                        ordo_api::PublicMode::WriteKeyed
                    }
                    _ => ordo_api::PublicMode::Write,
                },
                _ => ordo_api::PublicMode::None,
            },
        });
    }
    specs
}

/// Whether a device can keep the op in sync, named for the door.
///
/// `ordo_plan::artifact::syncability` decides; `ordo_api` re-declares its
/// refusals because it depends on no sibling crate, the same arrangement as
/// [`cost_class`]. This is the only crossing, and `tests/cost_class.rs`
/// checks both spellings over every rule.
pub fn syncability(q: &ordo_sema::ir::Query) -> Syncability {
    use ordo_plan::artifact::SyncRule;
    match ordo_plan::artifact::syncability(q) {
        Ok(s) => Syncability::Syncable {
            entity: s.entity,
            id_output: s.id_output,
        },
        Err(rule) => Syncability::NotSyncable(match rule {
            SyncRule::NoAnchor => NotSyncable::NoAnchor,
            SyncRule::Grouped => NotSyncable::Grouped,
            SyncRule::Measure => NotSyncable::Measure,
            SyncRule::Distinct => NotSyncable::Distinct,
            SyncRule::ManySideJoin => NotSyncable::ManySideJoin,
        }),
    }
}

/// The planner's cost class, named for the door.
///
/// The four classes are `ordo_plan::cost::CostClass`'s; `ordo_api` re-declares
/// them because it depends on no sibling crate. This function is the ONLY
/// crossing, and `tests/cost_class.rs` walks both inventories and both joins
/// over the whole cross product so the two spellings cannot drift into two
/// cost models.
pub fn cost_class(class: ordo_plan::cost::CostClass) -> ordo_api::CostClass {
    match class {
        ordo_plan::cost::CostClass::Sql => ordo_api::CostClass::Sql,
        ordo_plan::cost::CostClass::BlindIndex => ordo_api::CostClass::BlindIndex,
        ordo_plan::cost::CostClass::BoundedHost => ordo_api::CostClass::BoundedHost,
        ordo_plan::cost::CostClass::UnboundedHost => ordo_api::CostClass::UnboundedHost,
    }
}

/// The op's registered cost facts, for the door's per-request gate
/// (`api-engine-design.md` §7.1). Every one of them is read off the bound
/// plan by `ordo_plan::cost` — the same functions the registration gates
/// use, so the class the catalog prints, the class the venue gate enforced,
/// and the class the door joins against are one class.
fn registered_cost(f: &Fixture, q: &ordo_sema::ir::Query, unbounded_ack: bool) -> OpCost {
    OpCost {
        class: cost_class(ordo_plan::cost::classify_with(q, Some(&f.schema))),
        unbounded_ack,
        refine_candidate_bounded: matches!(
            ordo_plan::cost::refine_candidate_bound(q, &f.schema),
            ordo_plan::cost::RowBound::AtMost(_)
        ),
    }
}

/// The op's output manifest, with the per-field facts the sealed-refinement
/// rules need (`std-library.md` §2.1 rules 1–2 and rule 4).
///
/// **Sealed is not a guess**: it is membership in the query's `host_open`
/// obligation list — the compiler saying "this column leaves the database as
/// ciphertext and is opened here" — which is the same evidence the artifact's
/// `outputs[].sealed` carries. `host_open` also names the entity and field
/// the envelope is bound to, and that is what makes the declaration
/// readable: `refinable` is the author's `sealed indexed refinable` opt-in,
/// and `indexed` is whether an equality on it can ride the blind index at
/// all.
///
/// Before this, every output field was `FieldSpec::new` — open and refinable
/// — which made `refine::validate`'s sealed rules unenforceable against any
/// spec this crate produced, and left a landmine under the op-level tier: the
/// day reads became `basic` (2026-10-05, every program read, no op-level
/// word), every sealed field in a manifest would have been refinable with
/// the full operator set.
fn manifest_fields(f: &Fixture, q: &ordo_sema::ir::Query) -> Vec<FieldSpec> {
    let candidate = ordo_plan::cost::refine_candidate_bound(q, &f.schema);
    q.outputs
        .iter()
        .map(|o| {
            let ty = field_ty(o.expr.ty());
            // Every output takes a condition, the attached anchor id
            // included (C4e, 2026-09-17: "`$id` is the attached name, and it
            // is refinable"). The op's body cannot name `$id`, so the
            // executor applies its conditions to the bound query rather than
            // to the call (`ordo_plan::artifact::filter_row_key`).
            let filter = true;
            let Some((_, entity, field)) = q.host_open.iter().find(|(name, _, _)| *name == o.name)
            else {
                // A `json` output takes no condition (28b); the door's refusal
                // names why, and the flag says so before anyone asks.
                let refinable = ty != ordo_api::FieldTy::Json;
                let mut open = FieldSpec::new(o.name.clone()).with_ty(ty);
                open.filter = filter;
                open.refinable = refinable;
                return open;
            };
            let declared = f.schema.entity(entity).and_then(|e| e.field(field));
            let indexed = declared.is_some_and(|d| d.indexed);
            // A sealed field is refinable only where its declaration says
            // so. An unknown field (a projection the schema cannot name)
            // gets the sealed default, which is "no".
            let refinable = declared.is_some_and(|d| d.refinable);
            FieldSpec {
                name: o.name.clone(),
                sealed: true,
                refinable,
                // Equality is the only operator a sealed condition may use
                // (§2.1 rule 2, enforced at the door), so this is the class
                // of the condition the door will actually let through.
                refine_class: cost_class(ordo_plan::cost::refine_field_class(
                    true, indexed, true, candidate,
                )),
                ty,
                filter,
                output: true,
            }
        })
        .collect()
}

/// `std.E.list` when `name` is `std.E.count` and the list exists: the op
/// whose manifest a count's conditions validate against (`std-library.md`
/// §2.1).
pub fn count_pair(f: &Fixture, name: &str) -> Option<String> {
    let entity = name.strip_prefix("std.")?.strip_suffix(".count")?;
    let list = format!("std.{entity}.list");
    f.registry.get(&list).map(|_| list)
}

/// `std.E.count`'s door manifest, with §2.1's pairing built (ruled
/// 2026-10-05, `refinement-default` ask 5: this round).
///
/// - Its own `n` stays the output a `pick` names, and no condition names
///   it.
/// - `std.E.list`'s fields are what a condition names. Their sealed flags
///   are the list's; their **cost** is the count's, because the condition
///   applies before the count's reduce, over everything the reduce
///   examines, which is the count's candidate set and not a page.
///
/// The spec stays `aggregate_only`, so rule 3 refuses any sealed condition
/// before cost is priced: if you may not read the rows, you may not
/// measure them.
fn count_fields(
    f: &Fixture,
    count: &ordo_sema::ir::Query,
    list: &str,
    own: Vec<FieldSpec>,
) -> Vec<FieldSpec> {
    let Ok(list_q) =
        ordo_sema::bind_op_generic(&f.schema, &f.registry, list, ordo_sema::Clock::CORPUS)
    else {
        return own;
    };
    let candidate = ordo_plan::cost::refine_candidate_bound(count, &f.schema);
    let mut fields: Vec<FieldSpec> = own
        .into_iter()
        .map(|mut fld| {
            fld.filter = false;
            fld
        })
        .collect();
    for mut fld in manifest_fields(f, &list_q) {
        if fld.sealed {
            let indexed = list_q
                .host_open
                .iter()
                .find(|(n, _, _)| *n == fld.name)
                .and_then(|(_, e, d)| f.schema.entity(e).and_then(|x| x.field(d)))
                .is_some_and(|d| d.indexed);
            fld.refine_class = cost_class(ordo_plan::cost::refine_field_class(
                true, indexed, true, candidate,
            ));
        }
        fld.output = false;
        fields.push(fld);
    }
    fields
}

/// An op's **contract** version: the digest of its own plan artifact.
///
/// One notion of version for the wire header, the page cursor and the
/// catalog manifest, because the manifest is now a projection of the same
/// artifact — two derivations would print two numbers for one op, and a
/// caller comparing the header against the catalog would see drift that
/// was not there. It also moves for the right reason: the artifact's digest
/// changes when the contract changes, where a digest of the declaration's
/// debug form moved every downstream pin when an op moved down a file.
///
/// The fallback is that older digest, for an op whose artifact cannot be
/// produced at all (a planner error). It is stable and it is a version; it
/// is simply not the contract's.
fn op_version(f: &Fixture, name: &str, op: &impl std::fmt::Debug) -> String {
    ordo_plan::artifact::op_artifact(&f.schema, &f.registry, name)
        .ok()
        .and_then(|a| a["version"].as_str().map(String::from))
        .unwrap_or_else(|| hex(&Sha256::digest(format!("{op:?}").as_bytes())[..8]))
}

/// A parameter's door-enforced bounds, from its declaration.
///
/// DL §2 Parameters: *"Bounds are enforced at the door, before planning."*
/// This is the one place the declared bound becomes an enforceable one —
/// it was `None` here, so `ParamSpec::bounds` had no producer at all and
/// every `$n: int <= 5` in the docs was a promise the compiler could not
/// make. The canonical strings are the ones `ordo_api::bind` compares
/// against: exact decimal digits for `int`/`money`, `YYYY-MM-DD` for
/// `date`.
///
/// # The implicit floor on a take count
///
/// A parameter used as `take $n` also gets `min = "0"`, and that is a
/// ruling rather than a transcription, so it is stated here. The language
/// has no `>=` bound to write it with (X-077 proposes one; it is not
/// settled), and `take -1` is already unspellable — the count is lexed as
/// an integer literal and `-` is a separate token — so a negative literal
/// count does not parse. A parameter count must not be able to say what a
/// literal count cannot: without the floor, `take $n` with `$n = -1`
/// reaches Postgres as `LIMIT -1`, which is an error, and `$n = -1` under
/// `take[keys]` is a silently empty page. The floor is derived from the
/// construct, not from the declaration, so it costs the author nothing and
/// cannot be forgotten.
///
/// The derivation itself is now [`ordo_plan::artifact::floored_param`]
/// rather than a walk of this crate's own, and moving it closed a hole: the
/// floor lived only here, so the artifact and the interface descriptor
/// carried a `max` and said nothing about a bound the door was already
/// enforcing. One producer, two readers — the rule the field-scope manifest
/// follows, applied to the other half of a bound.
///
/// `key` is the name the body uses for it: `n`, or `shares.weight`. A weight
/// `allocate` splits by has the same floor (DL §3, Allocation), which the
/// door answers `invalid_param`.
fn param_bounds(
    op: &ordo_syntax::OpDecl,
    p: &ordo_syntax::ParamDecl,
    key: &str,
) -> Option<ordo_api::Bounds> {
    let max = declared_max(p);
    let min = ordo_plan::artifact::floored_param(op, key).then(|| "0".to_string());
    if max.is_none() && min.is_none() {
        return None;
    }
    Some(ordo_api::Bounds { min, max })
}

/// A declared `<=` bound as the canonical string the door compares.
fn declared_max(p: &ordo_syntax::ParamDecl) -> Option<String> {
    p.max.as_ref().map(|e| match e {
        ordo_syntax::Expr::IntLit { value, .. } => value.to_string(),
        ordo_syntax::Expr::DecimalLit { digits, .. } => digits.clone(),
        ordo_syntax::Expr::DateLit { y, m, d, .. } => format!("{y:04}-{m:02}-{d:02}"),
        // `param_bound` in the parser admits no other literal shape.
        other => unreachable!("a parameter bound is an int, decimal or date literal: {other:?}"),
    })
}

/// The declared type of a parameter, as the door's inventory spells it.
///
/// # This was the most dangerous arm in the tree, and it is now a match
///
/// It read `_ => ParamTy::Text { max_len: None }`. That wildcard was not a
/// shorthand for the remaining types; it was a decision made by accident
/// for every type nobody had got to yet, and it had already been made
/// wrongly: `$t: datetime` parses, has a test in `declparse.rs`, and bound
/// at the door as **unbounded text with no ISO-8601 validation**. Nobody
/// noticed because nothing broke — which is precisely what a wildcard buys
/// and precisely why it costs.
///
/// It is also the one place a new `ScalarTy` slips through silently rather
/// than breaking the build, and it is the *door* — the place where "it
/// bound as text" becomes a caller-supplied string reaching a plan. So it
/// is exhaustive now, and `None` is a real answer rather than a fallback.
///
/// `None` means **this type is not a parameter type**:
///
/// - `decimal` has no declaration form at all (DL §2), so there is no
///   parameter to type.
/// - `blob` is bytes, and bytes are not a JSON wire value. The compiler
///   refuses `$f: blob` with class `blob_parameter`, so reaching `None`
///   here would mean that refusal regressed — which the caller treats as
///   the invariant violation it is rather than defaulting to text.
pub fn param_ty_of(p: &ordo_syntax::ParamDecl) -> Option<ParamTy> {
    scalar_ty(p)
}

fn param_ty(op: &ordo_syntax::OpDecl, p: &ordo_syntax::ParamDecl) -> Option<ParamTy> {
    if let Some(list) = &p.list {
        return Some(ParamTy::List {
            fields: list
                .fields
                .iter()
                .map(|f| {
                    Some(ParamSpec {
                        name: f.name.name.clone(),
                        ty: scalar_ty(f)?,
                        required: f.default.is_none(),
                        bounds: param_bounds(
                            op,
                            f,
                            &ordo_syntax::element_param(&p.name.name, &f.name.name),
                        ),
                    })
                })
                .collect::<Option<_>>()?,
            max: list.max,
        });
    }
    scalar_ty(p)
}

fn scalar_ty(p: &ordo_syntax::ParamDecl) -> Option<ParamTy> {
    Some(match &p.ty {
        // `$payee: text(64)` — the declared length bound rides to the
        // door, which counts characters and answers `bound_violation`
        // (`api-engine-design.md` §5). Before this the slot existed and
        // nothing authored ever filled it.
        ScalarTy::Text => ParamTy::Text {
            max_len: p.text_max,
        },
        ScalarTy::Int => ParamTy::Int,
        ScalarTy::Money(places) => ParamTy::Money { places: *places },
        ScalarTy::Decimal(places) => ParamTy::Decimal { places: *places },
        ScalarTy::Date => ParamTy::Date,
        ScalarTy::Datetime => ParamTy::Datetime,
        ScalarTy::Bool => ParamTy::Bool,
        ScalarTy::Id => ParamTy::Id,
        ScalarTy::Duration(_) => ParamTy::Duration,
        ScalarTy::Uri => ParamTy::Uri,
        ScalarTy::Json => ParamTy::Json,
        ScalarTy::Blob => return None,
    })
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Everything the platform knows about an op, as data — **a projection of
/// [`ordo_plan::artifact::op_artifact`]**, not a second assembly of the
/// same facts.
///
/// This closes the reduction 9m left owed. The manifest and the plan
/// artifact answered the same questions (what does this op touch, what
/// guards it, what does it cost, what mode does it write in) from two
/// walks over the same compiler output, and two walks are two answers
/// waiting to differ — which they already did: the artifact grew the
/// field-scope manifest and the per-statement mode list, and the manifest
/// would not have. There is now exactly one producer, at the crate that
/// produces every field of it, and this function selects and renders.
///
/// Three deliberate differences from the artifact, all of them subtraction
/// or presentation:
///
/// - **The planned SQL is withheld.** The catalog is published to every
///   caller who may invoke the op; the statement is the deployment's
///   internals, and no consent question is answered by it. The artifact —
///   a deploy-time document read by operators — keeps it.
/// - **`cost.rows` is prose** (`<= 3`, `unbounded (pageable)`), because the
///   catalog's two renderings are read by a human and by a model. The
///   artifact carries the number, so a reworded string is never a deploy
///   diff.
/// - **`flags` is flattened** to the two disclosures a consent page states
///   (`unguarded`, `unbounded`) with `bypassed_guards` beside them (R-G8:
///   the flag never travels alone).
///
/// The guard set carries **provenance** — own, inherited (naming the
/// entity it came from), or acl-derived — because an inlined guard that
/// does not disclose is half-built (engine-plan §Track P): the consent
/// page renders exactly this. And `scope` states WHICH FIELDS (9l), which
/// is the question an entity list could not answer.
pub fn manifest(f: &Fixture, name: &str) -> Option<serde_json::Value> {
    let art = ordo_plan::artifact::op_artifact(&f.schema, &f.registry, name).ok()?;
    Some(ordo_plan::artifact::catalog_view(&art))
}

/// Every op's manifest, op-name sorted.
///
/// The catalog route renders this at boot and filters it per asker: it is
/// one bind and one plan per op, which is a deploy-time cost and not a
/// request-path one.
pub fn manifests(f: &Fixture) -> Vec<(String, serde_json::Value)> {
    let mut names: Vec<&String> = f.registry.names().collect();
    names.sort();
    names
        .into_iter()
        .filter_map(|n| Some((n.clone(), manifest(f, n)?)))
        .collect()
}

/// **The compiler-to-door conversion**: what one op means, as the access
/// engine's plain data.
///
/// This is the one place `ordo_plan`'s typed compiler output becomes
/// `ordo_identity`'s pin. It exists here because those two crates never meet:
/// `ordo-identity` is a leaf with no sibling dependency, so a door decision
/// can never drag a compiler in, and `ordo-plan` knows nothing about grants.
/// `ordo-host` is the wiring crate and this is wiring.
///
/// Read off the **typed** producers ([`ordo_plan::artifact::op_scope`],
/// [`ordo_plan::artifact::op_row_scope`]) rather than re-parsed out of the
/// manifest JSON: a second reading of the same facts is how the manifest and
/// the pin come to disagree, and the pin is the half that decides
/// authorization.
///
/// The hash is over the whole catalog manifest — everything a consent page
/// renders, which is a superset of what the pin compares structurally. That
/// asymmetry is deliberate: the structural halves decide *narrowing vs
/// expansion*, and the hash notices that something else moved at all.
pub fn op_pin(f: &Fixture, op: &str) -> Option<ordo_identity::OpPin> {
    use ordo_identity::principal::ManifestHash;
    use ordo_identity::{EntityPin, GuardPin, OpPin};
    use ordo_plan::artifact::{op_row_scope, op_scope, GuardShape};

    let manifest_hash = ManifestHash::of(manifest(f, op)?.to_string().as_bytes());
    let fields = op_scope(&f.schema, &f.registry, op);
    let rows = op_row_scope(&f.schema, &f.registry, op);
    let shape = |g: &GuardShape| match g {
        GuardShape::Every => GuardPin::Every,
        GuardShape::Walk { walk, .. } => GuardPin::Walk(walk.clone()),
    };
    // Both producers walk the same entity list in the same order, so this
    // zips rather than joins — and if that ever stopped being true, the
    // `expect` below is where it would be noticed rather than where a pin
    // would quietly lose an entity's row bound.
    let entities = fields
        .iter()
        .map(|s| {
            let r = rows
                .entities
                .iter()
                .find(|r| r.entity == s.entity)
                .expect("op_scope and op_row_scope list the same entities");
            // Sealing and release, for the sharing rule across versions
            // (`plan-versions.md` §1.7): the entity's fields stored sealed,
            // read by this op or not (a sealed field may drop out of a
            // plaintext read), and each field's `release member` effect.
            let sealed = f
                .schema
                .entity(&s.entity)
                .map(|e| {
                    e.fields
                        .iter()
                        .filter(|x| x.sealed || x.private)
                        .map(|x| x.name.clone())
                        .collect()
                })
                .unwrap_or_default();
            let release = f
                .schema
                .release
                .iter()
                .flat_map(|r| r.effects.iter())
                .filter_map(|e| {
                    let (entity, field) = match e {
                        ordo_syntax::ReleaseEffect::Remove { entity, field, .. }
                        | ordo_syntax::ReleaseEffect::Reassign { entity, field, .. } => {
                            (entity, field)
                        }
                    };
                    (entity.name == s.entity)
                        .then(|| (field.name.clone(), ordo_schema::render_release_effect(e)))
                })
                .collect();
            EntityPin {
                entity: s.entity.clone(),
                read: s.read.clone(),
                written: s.written.clone(),
                structure: s.structure,
                read_guard: shape(&r.read),
                write_guard: shape(&r.write),
                caller_restricted: r.caller_restricted,
                sealed,
                release,
            }
        })
        .collect();
    Some(OpPin {
        manifest_hash,
        version: None,
        unguarded: rows.unguarded,
        entities,
        contract: true,
    })
}

/// The per-op pins a capability grant over `ops` must carry — exactly what
/// `deployment_engine` deployed, so a grant minted from this is alive until a
/// manifest actually changes.
pub fn grant_pins(
    f: &Fixture,
    ops: &std::collections::BTreeSet<String>,
) -> Option<std::collections::BTreeMap<String, ordo_identity::OpPin>> {
    let mut out = std::collections::BTreeMap::new();
    for op in ops {
        out.insert(op.clone(), op_pin(f, op)?);
    }
    Some(out)
}

/// The language's spelling of a field's type, as the door sees it.
pub(crate) fn field_ty(ty: ordo_syntax::ScalarTy) -> ordo_api::FieldTy {
    use ordo_syntax::ScalarTy;
    match ty {
        ScalarTy::Text => ordo_api::FieldTy::Text,
        ScalarTy::Int => ordo_api::FieldTy::Int,
        ScalarTy::Money(places) => ordo_api::FieldTy::Money { places },
        ScalarTy::Decimal(places) => ordo_api::FieldTy::Decimal { places },
        ScalarTy::Bool => ordo_api::FieldTy::Bool,
        ScalarTy::Date => ordo_api::FieldTy::Date,
        ScalarTy::Datetime => ordo_api::FieldTy::Datetime,
        ScalarTy::Duration(unit) => ordo_api::FieldTy::Duration {
            unit: unit.as_str().to_string(),
        },
        ScalarTy::Id => ordo_api::FieldTy::Id,
        ScalarTy::Blob => ordo_api::FieldTy::Blob,
        ScalarTy::Uri => ordo_api::FieldTy::Uri,
        ScalarTy::Json => ordo_api::FieldTy::Json,
    }
}
