//! `ordo revert`.

use super::door::tenant_door;
use super::flags::Flags;
use super::outcome::Outcome;
use ordo_host::command_log_ops::{PLAN_REVERT, REVERT_GROUP};
use serde_json::{json, Value};

// ── revert ───────────────────────────────────────────────────────────────

/// `ordo revert` — undo one command group of a tenant as new history, or
/// show what that would write, through `std.deployment.revertGroup` and
/// `std.deployment.planRevert`.
///
/// The deployment runs it on the version and keys it serves the tenant
/// with, so the command takes no program. The record names the person signed
/// in; `--as` names the member whose write access the tenant's guards are
/// asked about, and defaults to that person. The plan makes the revert's
/// own checks, asks the reauth it asks, and is recorded: it shows a
/// tenant's values.
pub(super) async fn revert(flags: Flags) -> Outcome {
    if let Err(e) = flags.only(&[
        "--space",
        "--group",
        "--as",
        "--dry-run",
        "--host",
        "--token",
        "--home",
    ]) {
        return Outcome::usage(e);
    }
    if let Some(program) = flags.positional.first() {
        return Outcome::usage(format!(
            "`ordo revert` takes no program: the deployment uses the version it serves the \
             tenant with. Drop `{program}`\n"
        ));
    }
    let (space, group) = match (flags.require("--space"), flags.require("--group")) {
        (Ok(s), Ok(g)) => (s, g),
        (Err(e), _) | (_, Err(e)) => return Outcome::usage(e),
    };
    let (host, home) = match tenant_door(&flags) {
        Ok(v) => v,
        Err(o) => return o,
    };
    let dry = flags.has("--dry-run");
    let mut params = json!({ "tenant": space, "group": group });
    if let Some(member) = flags.named_value("--as") {
        params["as"] = json!(member);
    }
    let op = if dry { PLAN_REVERT } else { REVERT_GROUP };
    let row = match crate::wire::door_op_in(&host, &flags, &home, op, params, true).await {
        Ok(r) => r,
        Err(o) => return o,
    };
    let head = format!("space   {space}\ngroup   {group}\n");
    let revert = text(&row["revert"]);
    if dry {
        return Outcome::ok(format!(
            "{head}PLAN    {revert} — every check of the revert passed; nothing applied\n{}",
            changes(&row)
        ));
    }
    Outcome::ok(format!(
        "{head}by      {}\nas      {}\nREVERTED as new history: group `{revert}` at chain index {} \
         = {}\n{}{}",
        text(&row["by"]),
        row["as"].as_str().unwrap_or("-"),
        row["entry"],
        text(&row["hash"]),
        changes(&row),
        unverified(&row),
    ))
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or("?")
}

fn rows(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

/// One line per command, with the fields that actually moved.
///
/// A revert's whole value to the person running it is being able to see
/// what it will touch before it happens and what it touched after — so the
/// rendering is a field-level diff, not a count.
fn changes(row: &Value) -> String {
    let mut out = String::new();
    for c in rows(&row["changes"]) {
        out.push_str(&format!(
            "  {} {}/{}\n",
            text(&c["kind"]),
            text(&c["entity"]),
            text(&c["row"])
        ));
        for f in rows(&c["fields"]) {
            let field = text(&f["field"]);
            out.push_str(&match (f["before"].as_str(), f["after"].as_str()) {
                (Some(b), Some(a)) => format!("    {field}: {b} -> {a}\n"),
                (Some(b), None) => format!("    {field}: {b} -> (gone)\n"),
                (None, a) => format!("    {field}: {}\n", a.unwrap_or("?")),
            });
        }
    }
    out
}

/// The files restored without a check of their bytes, and why.
fn unverified(row: &Value) -> String {
    rows(&row["unverified"])
        .map(|u| {
            format!(
                "UNVERIFIED  {}/{} {}: {}\n",
                text(&u["entity"]),
                text(&u["row"]),
                text(&u["field"]),
                text(&u["reason"])
            )
        })
        .collect()
}
