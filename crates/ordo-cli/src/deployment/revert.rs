//! `ordo revert`.

use super::checkpoint_keys::now;
use super::connect::connect;
use super::flags::Flags;
use super::outcome::Outcome;
use ordo_commandlog::{CommandGroup, CommandKind, CorrelationId, Image, SpaceId, Value};
use ordo_exec::undo;

// ── revert ───────────────────────────────────────────────────────────────

pub(super) async fn revert(flags: Flags) -> Outcome {
    if let Err(e) = flags.only(&["--space", "--db", "--group", "--as", "--dry-run"]) {
        return Outcome::usage(e);
    }
    let Some(path) = flags.positional.first().cloned() else {
        return Outcome::usage(
            "revert needs the program (a `.ordo` file or a directory): the guards it must \
             satisfy and the entities it must write live in the schema, not in the log"
                .into(),
        );
    };
    let (space, correlation, principal) = match (
        flags.require("--space"),
        flags.require("--group"),
        flags.require("--as"),
    ) {
        (Ok(s), Ok(g), Ok(p)) => (
            SpaceId(s.to_string()),
            CorrelationId(g.to_string()),
            p.to_string(),
        ),
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => return Outcome::usage(e),
    };
    let src = match crate::Sources::read(std::path::Path::new(&path)) {
        Ok(s) => s,
        Err(e) => return Outcome::failed(e),
    };
    let (schema, _registry) = match crate::load_sources(&src) {
        Ok(pair) => pair,
        Err(e) => return Outcome::failed(e),
    };
    let pool = match connect(&flags).await {
        Ok(p) => p,
        Err(o) => return o,
    };

    let head = format!(
        "space   {space}\ngroup   {}\nas      user:{principal}\n",
        correlation.0
    );
    // **No key custody, stated rather than faked.** Resolving a sealed
    // image means opening a payload, and opening needs a `KeyProvider`.
    // This binary has none to give, and inventing custody here would be
    // worse than having none. So `ordo revert` still refuses an entity with
    // a sealed field. A server-side caller holding `Executor::keys` passes
    // `Some` and reverts sealed rows for real.
    //
    // The reason has moved twice now, and the second move is R2c's. It was
    // "nothing persists the payloads" until 8j; then "there is no
    // `WrappedKeyStore` over Postgres" until `keystore::PgKeyStore` landed.
    // What is missing today is the deployment owner tool's custody *selection* —
    // which master key, from where, with which refusal when it is absent —
    // and that is `plan-runtime.md` R2b's `ORDO_KEY_PROVIDER` plus the
    // `ordo keys` ceremony. Wiring it before that surface exists would mean
    // this command inventing its own answer to a question the deployment is
    // about to answer once, for every process.
    let keys: Option<&dyn undo::KeyProvider> = None;
    // **No object store either, for the same reason and one more.**
    // Verifying a restored handle against the object that exists needs a
    // resolved store and a key release, and this binary has neither. With
    // no pipeline the check is skipped whole and the absent case is not
    // reported, which is the honest answer: a caller that cannot reach an
    // object has learned nothing by not reaching it. `ordo verify
    // --objects` (C7) is where this tool grows the ability, and wiring a
    // store here before then would mean a revert that reports absence for
    // every object in a deployment it was never configured to see.
    let blobs: Option<&undo::BlobPipeline> = None;
    let events: Option<&undo::Recorder> = None;
    if flags.has("--dry-run") {
        return match undo::plan_revert(
            &pool,
            &schema,
            keys,
            &space,
            &correlation,
            &principal,
            now(),
        )
        .await
        {
            Ok(plan) => Outcome::ok(format!(
                "{head}PLAN    {} — nothing applied\n{}",
                plan.correlation.0,
                render_group(&plan)
            )),
            Err(e) => Outcome::failed(format!("{head}REFUSED {e}\n")),
        };
    }
    match undo::revert(
        &pool,
        &schema,
        keys,
        blobs,
        events,
        &space,
        &correlation,
        &principal,
        now(),
    )
    .await
    {
        Ok(r) => Outcome::ok(format!(
            "{head}REVERTED as new history: group `{}` at chain index {} = {}\n{}",
            r.group.correlation.0,
            r.index,
            r.hash,
            render_group(&r.group),
        )),
        Err(e) => Outcome::failed(format!("{head}REFUSED {e}\n")),
    }
}

/// One line per command, with the fields that actually moved.
///
/// A revert's whole value to the person running it is being able to see
/// what it will touch before it happens and what it touched after — so the
/// rendering is a field-level diff, not a count.
fn render_group(group: &CommandGroup) -> String {
    let mut out = String::new();
    for c in &group.commands {
        let verb = match c.kind {
            CommandKind::Create => "create",
            CommandKind::Converge => "converge",
            CommandKind::Delete => "delete",
        };
        out.push_str(&format!("  {verb} {}/{}\n", c.entity, c.row_id));
        for line in diff(c.before.as_ref(), c.after.as_ref()) {
            out.push_str(&format!("    {line}\n"));
        }
    }
    out
}

fn diff(before: Option<&Image>, after: Option<&Image>) -> Vec<String> {
    let empty = Image::new();
    let b = before.unwrap_or(&empty);
    let a = after.unwrap_or(&empty);
    let mut keys: Vec<&String> = b.keys().chain(a.keys()).collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .filter(|k| b.get(*k) != a.get(*k))
        .map(|k| match (b.get(k), a.get(k)) {
            (Some(x), Some(y)) => format!("{k}: {} -> {}", show(x), show(y)),
            (Some(x), None) => format!("{k}: {} -> (gone)", show(x)),
            (None, Some(y)) => format!("{k}: {}", show(y)),
            (None, None) => unreachable!("a key came from one of the two images"),
        })
        .collect()
}

pub(super) fn show(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Text(s) => format!("{s:?}"),
        Value::Id(s) => s.clone(),
        Value::Decimal(d) => d.to_string(),
        // Unreachable through a revert (the plan refuses one), but this is
        // a renderer: it prints what it is given, and it must never print
        // something that looks like a value for a handle that is not one.
        Value::SealedRef(_) => "(sealed)".into(),
    }
}
