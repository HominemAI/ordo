//! `ordo prune`.

use super::door::tenant_door;
use super::flags::Flags;
use super::outcome::Outcome;
use ordo_host::command_log_ops::{PRUNE_FLOOR, PRUNE_LOG};
use serde_json::{json, Value};

// ── prune ────────────────────────────────────────────────────────────────

/// `ordo prune` — cut a space's chain back to its floor, or show where the
/// floor is and what is holding it, through `std.deployment.pruneLog` and
/// `std.deployment.pruneFloor`. The server finds the space's database.
///
/// # `--dry-run` is not a courtesy, it is the normal reading
///
/// This is the only command in the tool that **destroys audit evidence**, so
/// the useful mode is the one that answers "where would you cut, and who is
/// stopping you". The report names the holder — a deployment owner told only
/// that the log is not shrinking cannot act, and the report that names
/// `routine:digest` at position 4,102 is the one that gets fixed.
///
/// # The verifying key
///
/// A prune verifies the checkpoint it is cutting to and the prefix it is
/// about to remove. Both need the key: the deployment's own
/// (`ORDO_CHECKPOINT_KEY_ID` and `ORDO_CHECKPOINT_PUBKEY` on it), or the one
/// `--key-id` and `--public-key` give. With neither the deployment refuses.
/// `--dry-run` needs no key.
///
/// # The policy is `LogPolicy::DEFAULT`, but for the undo horizon
///
/// `policy commandlog { … }` is a declaration form and parsing it out of
/// `.ordo` source is not built. The undo horizon is the deployment setting
/// `ORDO_LOG_UNDO_HORIZON_SECS`; the rest are the specification's defaults.
/// The report prints what produced the floor.
pub(super) async fn prune(flags: Flags) -> Outcome {
    if let Err(e) = flags.only(&[
        "--space",
        "--key-id",
        "--public-key",
        "--dry-run",
        "--host",
        "--token",
        "--home",
    ]) {
        return Outcome::usage(e);
    }
    let space = match flags.require("--space") {
        Ok(s) => s.to_string(),
        Err(e) => return Outcome::usage(e),
    };
    let (host, home) = match tenant_door(&flags) {
        Ok(v) => v,
        Err(o) => return o,
    };
    let dry = flags.has("--dry-run");
    let mut params = json!({ "tenant": space });
    if !dry {
        for (flag, name) in [("--key-id", "keyId"), ("--public-key", "publicKey")] {
            if let Some(v) = flags.named_value(flag) {
                params[name] = json!(v);
            }
        }
    }
    let op = if dry { PRUNE_FLOOR } else { PRUNE_LOG };
    let row = match crate::wire::door_op_in(&host, &flags, &home, op, params, !dry).await {
        Ok(r) => r,
        Err(o) => return o,
    };
    let mut out = floor_report(&row);
    if dry {
        return Outcome::ok(out);
    }
    if row["pruned"].as_bool() == Some(true) {
        let (entries, payloads) = (number(&row["entries"]), number(&row["payloads"]));
        out.push_str(&format!(
            "PRUNED  {entries} entr{} and {payloads} sealed payload{} below position {}\n\
             clients recomputation now starts at {} (served as `x-ordo-verifiable-from`)\n",
            if entries == 1 { "y" } else { "ies" },
            if payloads == 1 { "" } else { "s" },
            number(&row["floor"]["position"]),
            number(&row["verifiableFrom"]),
        ));
    } else {
        out.push_str(&format!("UNCHANGED  {}\n", text(&row["reason"])));
    }
    Outcome::ok(out)
}

fn number(v: &Value) -> u64 {
    v.as_u64().unwrap_or(0)
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or("?")
}

/// The horizon in days when it is whole days, else in seconds.
fn horizon_text(secs: u64) -> String {
    if secs.is_multiple_of(86_400) {
        format!("{}d", secs / 86_400)
    } else {
        format!("{secs}s")
    }
}

/// The floor, its holder, and every mirror that stopped holding it.
///
/// Evictions are printed whether or not anything was pruned, because an
/// eviction is a deployment owner alert in its own right: a mirror that stalled
/// past `consumerStall` stopped protecting its own cursor, and the deployment owner
/// finds that out here or not at all.
fn floor_report(f: &Value) -> String {
    let mut out = format!(
        "space   {}\npolicy  undoHorizon {} · consumerStall {}d (`policy commandlog` is not yet \
         parsed from source)\nretained from {}\nhorizon at position {}\n\
         bound   {} — held by {}\n",
        text(&f["tenant"]),
        horizon_text(number(&f["undoHorizonSecs"])),
        number(&f["consumerStallSecs"]) / 86_400,
        number(&f["retainedFrom"]),
        number(&f["horizonPosition"]),
        number(&f["bound"]),
        text(&f["heldBy"]),
    );
    if f["floor"].is_null() {
        out.push_str(
            "floor   none — no checkpoint sits at or below the bound, and a checkpoint is the \
             only legal cut point\n",
        );
    } else {
        out.push_str(&format!(
            "floor   {} — the checkpoint at or below the bound, signed by {}\n",
            number(&f["floor"]["position"]),
            text(&f["floor"]["keyId"])
        ));
    }
    for e in f["evicted"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "EVICTED mirror `{}` at position {} — idle {}s, past consumerStall. It no longer \
             holds the floor; re-registering it will not recover what is pruned.\n",
            text(&e["name"]),
            number(&e["position"]),
            number(&e["idleSecs"])
        ));
    }
    out
}
