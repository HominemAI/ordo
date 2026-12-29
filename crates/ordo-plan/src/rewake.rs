//! A routine or triggered function that wakes itself (owner, 2026-12-26).
//!
//! A change trigger matches domain, entity and kind, and no one looks at who
//! wrote the change (`ordo_exec::triggers`). So a listener whose own write
//! lands on its entity, with a kind it listens to, is woken by that write.
//! `ordo check` warns about it and never refuses it: some of these loops end
//! on their own.
//!
//! # What a run's own write raises
//!
//! | Write | Kinds |
//! |---|---|
//! | `set` that creates | `created`, `written` |
//! | `set` on a row that exists, even with the same values | `converged`, `written` |
//! | `set` addressed by a unique key | both rows above |
//! | `del` | `deleted`, `written`, on the entity and on everything it owns |
//!
//! `ingested`, `fed` and `reverted` need a source or a revert, so a run never
//! raises them.
//!
//! # What is not warned about
//!
//! - A `set` whose condition its own values make false, when no other write
//!   of the same listener can make it true again. For an `each` body the
//!   condition is the pipeline's filter.
//! - A `del` in a run bounded to the changed rows, when the listener is on
//!   `deleted`: those rows are gone.
//! - A `del` whose cascade reaches the entity only from rows the bound keeps
//!   out of reach (more than one ref away).
//!
//! Anything not proved is warned about: a condition on another field, on a
//! ref's field, or on a value that is not a literal. Two listeners that wake
//! each other are not looked for.

use ordo_schema::{FieldTy, Schema};
use ordo_sema::Registry;
use ordo_syntax::ast::{Condition, Expr, Ident};
use ordo_syntax::decl::{
    OpBody, ParamDecl, Pipeline, ProjItem, RoutineTrigger, SourceArg, Step, WriteStmt,
};
use ordo_syntax::trigger::{EventKind, KindPos, Pos};
use ordo_syntax::{CmpOp, Span};

use crate::writes::{set_mode, SetMode};

/// One listener that can wake itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rewake {
    /// The trigger clause.
    pub span: Span,
    pub message: String,
}

/// Every routine and triggered function that can wake itself, in source
/// order.
pub fn self_waking(schema: &Schema, registry: &Registry) -> Vec<Rewake> {
    let mut out = Vec::new();
    for r in &schema.routines {
        out.extend(listener(
            schema,
            registry,
            &format!("routine `{}`", r.name.name),
            &r.trigger,
            r.trigger_span,
            !r.flags.unguarded,
            &[Body {
                op: None,
                params: &r.params,
                each: r.each.as_ref(),
                writes: &r.body,
            }],
        ));
    }
    for f in &schema.functions {
        let Some((trigger, span)) = &f.trigger else {
            continue;
        };
        let bodies: Vec<Body<'_>> = f
            .uses
            .iter()
            .filter_map(|u| registry.get(&u.name).map(|op| (u, op)))
            .filter_map(|(u, op)| match &op.body {
                OpBody::Write(writes) => Some(Body {
                    op: Some(&u.name),
                    params: &op.params,
                    each: None,
                    writes,
                }),
                OpBody::Read(_) => None,
            })
            .collect();
        out.extend(listener(
            schema,
            registry,
            &format!("function `{}`", f.name.name),
            trigger,
            *span,
            ordo_schema::function::bounded(f),
            &bodies,
        ));
    }
    out.sort_by_key(|w| w.span.start);
    out
}

/// What one listener writes with: a routine's body, or an op in `uses`.
struct Body<'a> {
    op: Option<&'a str>,
    params: &'a [ParamDecl],
    each: Option<&'a Pipeline>,
    writes: &'a [WriteStmt],
}

/// One `set` on the entity listened to.
struct SetOn<'a> {
    creates: bool,
    converges: bool,
    fields: &'a [(Ident, Expr)],
    params: &'a [ParamDecl],
    /// The row must meet all of these to be written.
    conds: Vec<&'a Condition>,
}

fn listener(
    schema: &Schema,
    registry: &Registry,
    what: &str,
    trigger: &RoutineTrigger,
    span: Span,
    bounded: bool,
    bodies: &[Body<'_>],
) -> Option<Rewake> {
    let RoutineTrigger::Change { pattern, .. } = trigger else {
        return None;
    };
    let Pos::Named(entity) = &pattern.entity else {
        return None;
    };
    let hears = |k: EventKind| match pattern.kind {
        KindPos::Any | KindPos::Kind(EventKind::Written) => true,
        KindPos::Kind(want) => want == k,
    };
    let sets: Vec<Vec<SetOn<'_>>> = bodies
        .iter()
        .map(|b| sets_on(schema, registry, entity, b))
        .collect();

    // Each body, and the kinds it raises that the listener hears.
    let mut found: Vec<(Option<&str>, Vec<EventKind>)> = Vec::new();
    for (b, own) in bodies.iter().zip(&sets) {
        let mut kinds = Vec::new();
        if hears(EventKind::Created) && own.iter().any(|s| s.creates) {
            kinds.push(EventKind::Created);
        }
        if hears(EventKind::Converged)
            && own
                .iter()
                .any(|s| s.converges && !turns_false(schema, entity, s, sets.iter().flatten()))
        {
            kinds.push(EventKind::Converged);
        }
        // A bounded run on `deleted` reaches only rows that are gone.
        let only_deleted = pattern.kind == KindPos::Kind(EventKind::Deleted);
        if hears(EventKind::Deleted)
            && !(bounded && only_deleted)
            && b.writes.iter().any(|w| {
                matches!(w, WriteStmt::Del { entity: from, .. }
                    if takes(schema, &from.name, entity)
                        && (!bounded || one_ref_apart(schema, &from.name, entity)))
            })
        {
            kinds.push(EventKind::Deleted);
        }
        if !kinds.is_empty() {
            found.push((b.op, kinds));
        }
    }
    if found.is_empty() {
        return None;
    }

    let writers = found
        .iter()
        .map(|(op, kinds)| {
            let verbs: Vec<String> = kinds
                .iter()
                .map(|k| {
                    match k {
                        EventKind::Created => "creates",
                        EventKind::Deleted => "deletes",
                        _ => "converges",
                    }
                    .to_string()
                })
                .collect();
            let who = match op {
                Some(op) => format!("its op `{op}`"),
                None => "its body".to_string(),
            };
            format!("{who} {} `{entity}`", listed(&verbs, "and"))
        })
        .collect::<Vec<_>>();
    let raised = |k: &EventKind| found.iter().any(|(_, kinds)| kinds.contains(k));
    let quiet: Vec<String> = [EventKind::Created, EventKind::Converged, EventKind::Deleted]
        .iter()
        .filter(|k| !raised(k) && hears(**k))
        .map(|k| format!("`{k}`"))
        .collect();
    let first = if raised(&EventKind::Converged) {
        "Give the write a condition that is false once it has run"
    } else {
        "Make sure the runs come to an end"
    };
    let narrower = if quiet.is_empty() {
        String::new()
    } else {
        format!(", or listen to a narrower change: {}", listed(&quiet, "or"))
    };
    Some(Rewake {
        span,
        message: format!(
            "{what} is woken by `{}`, and {}: a run can wake it again. {first}{narrower}.",
            pattern.render(),
            listed(&writers, "and"),
        ),
    })
}

fn listed(items: &[String], last: &str) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., end] => format!("{} {last} {end}", rest.join(", ")),
    }
}

fn sets_on<'a>(schema: &Schema, registry: &Registry, on: &str, body: &Body<'a>) -> Vec<SetOn<'a>> {
    let mut out = Vec::new();
    for w in body.writes {
        let WriteStmt::Set {
            entity,
            cond,
            fields,
            ..
        } = w
        else {
            continue;
        };
        if entity.name != on {
            continue;
        }
        let mut conds: Vec<&Condition> = cond.iter().collect();
        let (creates, converges) = match (cond, set_mode(schema, on, fields)) {
            (Some(_), _) => (false, true),
            (None, SetMode::Addressed) => {
                let by_row_id = fields
                    .iter()
                    .any(|(f, v)| f.name == "id" && path(v) == Some("id"));
                if let (true, Some(pl)) = (by_row_id, body.each) {
                    conds = row_filters(registry, pl, on);
                }
                (false, true)
            }
            (None, SetMode::Create) => (true, false),
            (None, SetMode::Keyed { create_once, .. }) => (true, !create_once),
            // Refused at registration.
            (None, SetMode::Ambiguous(_)) => (true, true),
        };
        out.push(SetOn {
            creates,
            converges,
            fields,
            params: body.params,
            conds,
        });
    }
    out
}

/// The conditions a row of `on` met to come out of an `each` pipeline, when
/// the pipeline's row is plainly a row of `on`: one source, its own field
/// names, and no step that regroups. Otherwise none.
fn row_filters<'a>(registry: &Registry, pl: &'a Pipeline, on: &str) -> Vec<&'a Condition> {
    let [source] = pl.sources.as_slice() else {
        return Vec::new();
    };
    let renames = source.projection.iter().flatten().any(|p| match p {
        ProjItem::Named { .. } => true,
        ProjItem::Field { path, .. } => path.len() > 1,
        ProjItem::Star { .. } | ProjItem::Exclude { .. } => false,
    });
    if !pl.lets.is_empty() || source.name.name != on || registry.get(on).is_some() || renames {
        return Vec::new();
    }
    let mut out: Vec<&Condition> = source
        .args
        .iter()
        .filter_map(|a| match a {
            SourceArg::Cond(c) => Some(c),
            SourceArg::Named { .. } => None,
        })
        .collect();
    for s in &pl.steps {
        match s {
            Step::Filter { cond, .. } => out.push(cond),
            Step::Sort { .. } | Step::Take { .. } | Step::Distinct { .. } => {}
            _ => return Vec::new(),
        }
    }
    out
}

/// Does `s` put a value in one field that makes its own condition false, with
/// no write among `all` able to undo it? Every set that creates a row, or
/// writes that field, must leave the condition false too.
fn turns_false<'a>(
    schema: &Schema,
    entity: &str,
    s: &SetOn<'_>,
    all: impl Iterator<Item = &'a SetOn<'a>> + Clone,
) -> bool {
    // A `normalize`d field does not hold the value as written.
    let as_written = |field: &str| {
        schema
            .entity(entity)
            .and_then(|e| e.field(field))
            .is_some_and(|f| f.normalize.is_none())
    };
    let leaves_false = |t: &SetOn<'_>, field: &str| {
        t.fields.iter().any(|(f, v)| {
            f.name == field
                && !may_be_null(v, t.params)
                && s.conds.iter().any(|c| holds(c, field, v) == Some(false))
        })
    };
    s.fields.iter().any(|(f, _)| {
        as_written(&f.name)
            && leaves_false(s, &f.name)
            && all
                .clone()
                .filter(|t| t.creates || t.fields.iter().any(|(g, _)| g.name == f.name))
                .all(|t| leaves_false(t, &f.name))
    })
}

/// Whether `c` holds for a row whose `field` was just set to `value`. `None`
/// when that alone does not say.
fn holds(c: &Condition, field: &str, value: &Expr) -> Option<bool> {
    let is_field = |e: &Expr| path(e) == Some(field);
    match c {
        Condition::And { items, .. } => {
            let each: Vec<_> = items.iter().map(|i| holds(i, field, value)).collect();
            if each.contains(&Some(false)) {
                Some(false)
            } else {
                each.iter().all(|h| *h == Some(true)).then_some(true)
            }
        }
        Condition::Or { items, .. } => {
            let each: Vec<_> = items.iter().map(|i| holds(i, field, value)).collect();
            if each.contains(&Some(true)) {
                Some(true)
            } else {
                each.iter().all(|h| *h == Some(false)).then_some(false)
            }
        }
        Condition::Not { inner, .. } => holds(inner, field, value).map(|h| !h),
        Condition::BareBool(e) if is_field(e) => match value {
            Expr::BoolLit { value, .. } => Some(*value),
            _ => None,
        },
        Condition::IsNull { expr, negated, .. } if is_field(expr) => {
            is_null(value).map(|n| n != *negated)
        }
        Condition::Compare { op, lhs, rhs, .. } => {
            let other = match (is_field(lhs), is_field(rhs)) {
                (true, false) => rhs,
                (false, true) => lhs,
                _ => return None,
            };
            let equal = same(value, other)?;
            match op {
                CmpOp::Eq => Some(equal),
                CmpOp::Ne => Some(!equal),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Are two written values equal? `None` unless both are literals of one kind,
/// or one is `null`.
fn same(a: &Expr, b: &Expr) -> Option<bool> {
    match (a, b) {
        (Expr::BoolLit { value: x, .. }, Expr::BoolLit { value: y, .. }) => Some(x == y),
        (Expr::IntLit { value: x, .. }, Expr::IntLit { value: y, .. }) => Some(x == y),
        (Expr::StrLit { value: x, .. }, Expr::StrLit { value: y, .. }) => Some(x == y),
        (Expr::NullLit { .. }, other) | (other, Expr::NullLit { .. }) => is_null(other),
        _ => None,
    }
}

/// Is `e` a parameter that defaults to `null`? No other parameter can be
/// null: the door reads `null` as absent, and refuses an absent one.
fn may_be_null(e: &Expr, params: &[ParamDecl]) -> bool {
    matches!(e, Expr::Param { name, .. } if ordo_syntax::declared_param(params, name)
        .is_some_and(|p| matches!(p.default, Some(Expr::NullLit { .. }))))
}

/// A parameter here is one that [`may_be_null`] has let through.
fn is_null(e: &Expr) -> Option<bool> {
    match e {
        Expr::NullLit { .. } => Some(true),
        Expr::Param { .. }
        | Expr::BoolLit { .. }
        | Expr::IntLit { .. }
        | Expr::DecimalLit { .. }
        | Expr::StrLit { .. }
        | Expr::DateLit { .. }
        | Expr::DatetimeLit { .. }
        | Expr::DurationLit { .. } => Some(false),
        _ => None,
    }
}

fn path(e: &Expr) -> Option<&str> {
    match e {
        Expr::Path { segments, .. } => match segments.as_slice() {
            [one] => Some(&one.name),
            _ => None,
        },
        _ => None,
    }
}

/// Does deleting a row of `from` delete rows of `entity`: itself, or down the
/// `owned` refs the executor's cascade follows?
fn takes(schema: &Schema, from: &str, entity: &str) -> bool {
    let mut reached = vec![from];
    let mut next = 0;
    while let Some(owner) = reached.get(next).copied() {
        if owner == entity {
            return true;
        }
        for e in &schema.entities {
            let owned = e.fields.iter().any(
                |f| matches!(&f.ty, FieldTy::Ref { target, owned: true, .. } if target == owner),
            );
            if owned && !reached.contains(&e.name.as_str()) {
                reached.push(&e.name);
            }
        }
        next += 1;
    }
    false
}

/// May a run bounded to changed rows of `entity` reach a row of `other`: the
/// same entity, or one ref away in either direction?
fn one_ref_apart(schema: &Schema, other: &str, entity: &str) -> bool {
    let points = |a: &str, b: &str| {
        schema.entity(a).is_some_and(|e| {
            e.fields
                .iter()
                .any(|f| matches!(&f.ty, FieldTy::Ref { target, .. } if target == b))
        })
    };
    other == entity || points(other, entity) || points(entity, other)
}
