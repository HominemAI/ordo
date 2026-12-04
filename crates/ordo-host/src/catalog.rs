//! The catalogue: the manifests a caller may see, in JSON, as an interface
//! descriptor and as prose, and the entities an op reaches.

use ordo_api::{AccessChecker, AccessDecision};
use ordo_conformance::Fixture;
use ordo_syntax::{OpBody, WriteStmt};

use crate::manifests;

// ── Stage 8: ops truth — the manifest a catalog and a consent page render ─

/// The projection itself: artifact in, catalog manifest out.
///
/// **Moved down to the producer** ([`ordo_plan::artifact::catalog_view`]).
/// Every field it selects is compiler output, and this crate is the wiring
/// crate — `artifact.rs`'s own layering argument, applied to the rendering
/// as well as to the assembly. It moved because the interface descriptor
/// (`ordo_plan::interface`) is a second projection of the same manifest and
/// is built by a CLI that must not depend on a `Fixture`, a pool or an HTTP
/// stack to describe a program that has never met a database.
///
/// What stays here is what this crate actually owns: **who may see which
/// op** ([`catalog_for`]).
pub(crate) fn collect_entities(
    f: &Fixture,
    name: &str,
    out: &mut Vec<String>,
    seen: &mut Vec<String>,
) {
    if seen.contains(&name.to_string()) {
        return;
    }
    seen.push(name.to_string());
    let Some(op) = f.registry.get(name) else {
        return;
    };
    let mut srcs: Vec<String> = Vec::new();
    match &op.body {
        OpBody::Read(pl) => pipeline_sources(pl, &mut srcs),
        OpBody::Write(stmts) => {
            for s in stmts {
                srcs.push(match s {
                    WriteStmt::Set { entity, .. } | WriteStmt::Del { entity, .. } => {
                        entity.name.clone()
                    }
                });
            }
        }
    }
    for s in srcs {
        if f.schema.entity(&s).is_some() {
            out.push(s);
        } else {
            collect_entities(f, &s, out, seen);
        }
    }
}

fn pipeline_sources(pl: &ordo_syntax::Pipeline, out: &mut Vec<String>) {
    for l in &pl.lets {
        pipeline_sources(&l.pipeline, out);
    }
    for s in &pl.sources {
        out.push(s.name.name.clone());
    }
    for st in &pl.steps {
        match st {
            ordo_syntax::Step::Match {
                kind: ordo_syntax::decl::MatchKind::Any(s) | ordo_syntax::decl::MatchKind::None(s),
                ..
            }
            | ordo_syntax::Step::Append { source: s, .. } => out.push(s.name.name.clone()),
            _ => {}
        }
    }
}

/// The catalog **scoped to the asker** (F6, settled): a token sees exactly
/// the ops it may call, because an agent's catalog IS its consent page in
/// machine form.
///
/// Scoping is not decoration. An unscoped catalog is an enumeration of the
/// deployment's whole surface handed to anyone who asks — op names, the
/// entities they touch, the guards that protect them — which is the same
/// disclosure the door refuses one request at a time. So the catalog runs
/// the same check the door runs, per op, and omits rather than marks: a
/// listed-but-forbidden op still tells the asker it exists.
pub fn catalog_for(
    f: &Fixture,
    access: &dyn AccessChecker,
    token: &str,
    space: &str,
) -> serde_json::Value {
    serde_json::Value::Array(
        manifests(f)
            .into_iter()
            .filter(|(n, _)| matches!(access.check(token, space, n), AccessDecision::Allow { .. }))
            .map(|(_, m)| m)
            .collect(),
    )
}

/// The **Interface Descriptor scoped to the asker** — B1's document served
/// beside the catalog, per `ui-gen.md` §1's *descriptors are themselves
/// catalog-scoped*.
///
/// It is [`catalog_for`] with a second projection on the end, and the order
/// is the whole of the guarantee: the manifests are filtered by the same
/// check the door runs, and only then does
/// [`ordo_plan::interface::interface_document`] describe them. So the
/// descriptor a caller receives contains **exactly** the ops their catalog
/// shows — not by a rule stated twice, but by there being one filter.
///
/// Three consequences worth naming, because each is a leak that did not
/// happen:
///
/// - **Entities follow ops.** The entity half describes only entities a
///   visible op reaches, so a viewer with three read ops does not receive
///   the shape of every table in the deployment.
/// - **Action discovery follows ops.** The typed-id index is built from the
///   filtered list, so a viewer cannot learn that a manager-only
///   `archiveProject` exists by noticing that `proj_` ids have actions.
/// - **Refusal metadata answers about the op it is on.** It is derived from
///   that op's own declaration and never from a lookup keyed on a name the
///   asker may not see — the rule `std.space.callersOf` follows when it is
///   asked about an op outside the asker's catalog.
///
/// The digest differs per asker, and that is correct: two callers holding
/// different surfaces hold different contracts, and a shared digest would
/// tell each of them their document was the whole one.
pub fn interface_for(
    f: &Fixture,
    access: &dyn AccessChecker,
    token: &str,
    space: &str,
) -> serde_json::Value {
    let ops: Vec<serde_json::Value> = manifests(f)
        .into_iter()
        .filter(|(n, _)| matches!(access.check(token, space, n), AccessDecision::Allow { .. }))
        .map(|(_, m)| m)
        .collect();
    let limits = ordo_api::RefineLimits::from_env();
    ordo_plan::interface::interface_document_with(
        &serde_json::json!(f.schema.domain),
        &ordo_plan::artifact::entity_artifacts(&f.schema),
        &ops,
        // The limits the door enforces, so a client's check before the wire
        // and the door's refusal are one number.
        ordo_plan::interface::RefineLimits {
            conditions: limits.max_conditions,
            in_values: limits.max_in_values,
        },
        // The program's sign-in facts: the same for every asker, and the
        // file's values, which the deployment's ceilings may narrow.
        ordo_plan::artifact::auth_artifact(&f.schema).as_ref(),
    )
}

/// The catalog as an **LLM-ready document**: compact prose and signatures,
/// the same content as the JSON rendering. Two renderings, one source —
/// so an agent's context can carry the callable surface without a second
/// artifact to keep in sync.
pub fn catalog_prose(catalog: &serde_json::Value) -> String {
    let mut out = String::from(
        "# Callable operations\n\nEvery op below is one you may call. Each names the \
         exact FIELDS it reads and writes, what it costs, the guards that decide \
         which rows you see, and any key release it needs. A line marked `read by a \
         guard, not by the op` is data the platform examines on your behalf to \
         decide what you may see — you never receive it, and it is still \
         disclosure.\n",
    );
    for m in catalog.as_array().unwrap_or(&Vec::new()) {
        let name = m["op"].as_str().unwrap_or("?");
        let kind = m["kind"].as_str().unwrap_or("read");
        let params: Vec<String> = m["params"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|p| {
                        format!(
                            "${}{}",
                            p["name"].as_str().unwrap_or("?"),
                            if p["required"].as_bool().unwrap_or(false) {
                                ""
                            } else {
                                "?"
                            }
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.push_str(&format!(
            "\n## {name}({})\n{kind}",
            params.join(", "),
            kind = kind
        ));
        if let Some(mode) = m["mode"].as_str() {
            out.push_str(&format!(" · {mode}"));
        }
        if let Some(class) = m["cost"]["class"].as_str() {
            out.push_str(&format!(
                " · cost {class} · rows {}",
                m["cost"]["rows"].as_str().unwrap_or("?")
            ));
        }
        out.push('\n');
        if let Some(e) = m["error"]["code"].as_str() {
            out.push_str(&format!(
                "DOES NOT COMPILE ({e}): {}\n",
                m["error"]["message"].as_str().unwrap_or("")
            ));
        }
        // §6 rule 1: the union is on the heading line above; a
        // multi-statement op also gets its statements, in order, because a
        // union alone cannot say which entity got which treatment.
        let stmts = m["statements"].as_array().cloned().unwrap_or_default();
        if stmts.len() > 1 {
            out.push_str(&format!(
                "statements: {}\n",
                stmts
                    .iter()
                    .map(|s| format!(
                        "{} {} — {}",
                        s["verb"].as_str().unwrap_or("?"),
                        s["entity"].as_str().unwrap_or("?"),
                        s["label"].as_str().unwrap_or("?")
                    ))
                    .collect::<Vec<_>>()
                    .join("; ")
            ));
        }
        let outs: Vec<&str> = m["outputs"]
            .as_array()
            .map(|a| a.iter().filter_map(|o| o["name"].as_str()).collect())
            .unwrap_or_default();
        if !outs.is_empty() {
            out.push_str(&format!("returns: {}\n", outs.join(", ")));
        }
        // The field-scope manifest (9l). This replaces the old entity list
        // outright rather than sitting beside it: `touches: tasks` and
        // `reads: tasks.{status, title, project}` answer the same question
        // at two grains, and the coarse one is the one that let a caller
        // consent to a whole entity for an op that reads three columns.
        for s in m["scope"].as_array().unwrap_or(&Vec::new()) {
            out.push_str(&format!(
                "reaches: {}\n",
                ordo_plan::artifact::render_scope_json(s)
            ));
        }
        if let Some(purpose) = m["release"]["purpose"].as_str() {
            let keys: Vec<String> = m["release"]["keys"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|k| {
                            format!(
                                "{}.{} ({} key, {} stage)",
                                k["entity"].as_str().unwrap_or("?"),
                                k["field"].as_str().unwrap_or("?"),
                                k["key"].as_str().unwrap_or("?"),
                                k["stage"].as_str().unwrap_or("?"),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            out.push_str(&format!("key release ({purpose}): {}\n", keys.join(", ")));
        }
        for g in m["guards"].as_array().unwrap_or(&Vec::new()) {
            out.push_str(&format!(
                "guard on {} ({}): {}\n",
                g["entity"].as_str().unwrap_or("?"),
                g["source"].as_str().unwrap_or("?"),
                g["read"].as_str().unwrap_or("?")
            ));
        }
        if m["unguarded"].as_bool().unwrap_or(false) {
            out.push_str(
                "WARNING: this op bypasses row guards — results are the same for \
                          every caller.\n",
            );
        }
    }
    out
}

/// The whole catalog, op-name sorted — what a deployment publishes.
pub fn catalog(f: &Fixture) -> serde_json::Value {
    serde_json::Value::Array(manifests(f).into_iter().map(|(_, m)| m).collect())
}
