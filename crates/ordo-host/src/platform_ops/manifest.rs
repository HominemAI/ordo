//! The consent-page manifest of a platform op, from its `OpSpec`.

use ordo_api::{OpKind, OpSpec, ParamTy};
use serde_json::json;

use super::specs::specs;

/// A platform op's catalog manifest.
///
/// Hand-built, because `crate::manifest` reads an `ordo_plan` artifact and
/// there is no plan. Every field a compiled manifest carries is present —
/// the key set is asserted against a real one in `tests/callers_of.rs`, so
/// a catalog consumer never meets a manifest missing a key it reads — and
/// the ones that have no meaning here say so rather than being omitted:
///
/// - `entities` and `scope` are **empty**, and `platform` is true beside
///   them. An empty scope with no stated reason reads as *"touches
///   nothing"*, which for this op would be the opposite of the truth.
/// - `guards` is empty and `unguarded` is **false**. `unguarded` is a
///   disclosure meaning *"a declared guard was bypassed"*; there is no
///   guard here to bypass, and marking it would put a bypass warning on a
///   consent page for a bypass that did not happen.
/// - `release` is empty: it reads no sealed field, so it needs no key.
pub fn manifest(spec: &OpSpec) -> serde_json::Value {
    json!({
        "op": spec.name,
        "version": spec.version_hash,
        "kind": match spec.kind {
            OpKind::Read => "read",
            OpKind::Write => "write",
            OpKind::Delete => "delete",
        },
        "mode": serde_json::Value::Null,
        "statements": [],
        "cost": { "class": "sql", "rows": "bounded by the space's membership" },
        "params": spec.params.iter().map(|p| json!({
            "name": p.name,
            // Named rather than wildcarded, so a platform op that takes a
            // type nobody has spelled here is a compile error rather than a
            // manifest that calls an int a text.
            "type": match p.ty {
                ParamTy::Text { .. } => "text",
                ParamTy::Int => "int",
                ParamTy::Money { .. } => "money",
                ParamTy::Decimal { .. } => "decimal",
                ParamTy::Date => "date",
                ParamTy::Bool => "bool",
                ParamTy::Id => "id",
                ParamTy::Duration => "duration",
                ParamTy::Datetime => "datetime",
                ParamTy::Uri => "uri",
                ParamTy::Json => "json",
                ParamTy::Blob => "blob",
                ParamTy::List { .. } => "list",
            },
            "required": p.required,
            // The one bound a platform op has, and the document used to say
            // `null` here regardless.
            //
            // A platform op declares no `<=` value bound (`ParamSpec::bounds`
            // is `None` on all three). But `ParamTy::Text { max_len }` is a
            // LENGTH bound, `ordo_api::bind` refuses a longer value with
            // `bound_violation`, and two of these ops carry one — so `null`
            // was a descriptor claiming unbounded about a parameter the door
            // measures. It is the same key an authored `text(n)` would fill
            // if the grammar lexed one (it does not: `ScalarTy::Text` carries
            // no length, which is recorded as owed), and it is unambiguous
            // because `param_bound` refuses `<=` on `text` — so a `max` on a
            // `text` parameter can only ever be a character count.
            "max": match p.ty {
                ParamTy::Text { max_len: Some(n) } => serde_json::Value::from(n.to_string()),
                _ => serde_json::Value::Null,
            },
            // No `take $n` — a platform op has no compiled pipeline at all —
            // so no derived floor.
            "min": serde_json::Value::Null,
            // A platform op's `id` parameters are principal and space ids —
            // not an entity's typed id — so there is no entity for action
            // discovery to point a row action at, and no declared field for a
            // form to read a value set off. Both are `null` rather than
            // absent, so the key set a catalog consumer reads is one key set.
            "id_entity": serde_json::Value::Null,
            "field_ref": serde_json::Value::Null,
        })).collect::<Vec<_>>(),
        "outputs": spec.output_fields.iter().map(|f| json!({
            "name": f.name, "sealed": f.sealed, "refinable": f.refinable,
            // **`null`, and it is a real gap rather than a shrug.**
            // `ordo_api::FieldSpec` — the wire's output manifest — carries
            // no type at all, so a platform op is the one kind of op whose
            // result columns nothing in the tree can name a type for. A
            // compiled op's types come off the bound query, which is why
            // this is only ever null here. A descriptor consumer must treat
            // an untyped column as opaque text; giving platform specs
            // declared output types is owed work, recorded rather than
            // papered over with a guess.
            "type": serde_json::Value::Null,
            "id_entity": serde_json::Value::Null,
        })).collect::<Vec<_>>(),
        // No plan, so no anchor table, no grouping and no proof of a single
        // row — the all-negative form a write op and a failed bind also
        // take, which is what keeps one key set across every kind.
        //
        // `shape` is `rows` for ALL THREE, write and delete included, and
        // that is not the compiled default: a platform op does not go
        // through `run_write_body`, so `std.space.export` and
        // `std.space.delete` answer with a real row over their declared
        // `output_fields` rather than with a write summary. It is exactly
        // why the shape is a producer's fact and not something the
        // descriptor derives from `kind`.
        "result": {
            "anchor": serde_json::Value::Null,
            "grouped": false,
            "single_row": false,
            "shape": "rows",
        },
        "entities": [],
        "scope": [],
        // The pinning work added `row_scope` to every compiled manifest.
        // A platform op reads runtime state, not entity rows, so its row
        // scope is honestly empty — same shape as `scope`, present so a
        // consent page renders one schema for both kinds of op.
        "row_scope": [],
        "release": [],
        "guards": [],
        "unguarded": false,
        "unbounded": false,
        "bypassed_guards": [],
        "error": serde_json::Value::Null,
        // The one key a compiled manifest does not have. A reader that
        // renders a catalog must be able to tell "the compiler proved this"
        // from "the platform asserts this", because the evidence behind the
        // two is not the same kind of evidence.
        "platform": true,
    })
}

/// Every platform op's manifest, op-name sorted — what
/// [`crate::deploy::Deployment::manifests`] appends to the program's.
pub fn manifests() -> Vec<(String, serde_json::Value)> {
    let mut out: Vec<(String, serde_json::Value)> = specs()
        .iter()
        .map(|s| (s.name.clone(), manifest(s)))
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}
