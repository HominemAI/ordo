//! `ordo versions`: its verbs, and the ones that read.

use super::door::{door_only, DOOR_FLAGS};
use super::flags::Flags;
use super::outcome::Outcome;
use super::version_changes::{
    tenant_version, versions_move, versions_pin, versions_remove, versions_revoke,
    versions_revoked, versions_target, versions_unrevoke,
};
use super::version_lines::numbered;
use super::version_settings::{versions_set, versions_settings};

// ── versions ─────────────────────────────────────────────────────────────

/// `ordo versions list|show`: the stored versions and the tenants pinned
/// to each (`plan-versions.md` §1.3, increment 2). Read through
/// `ordo_host::versions::Versions`, the one client for both.
pub(super) async fn versions_cmd(flags: Flags) -> Outcome {
    let Some(sub) = flags.positional.first().cloned() else {
        return Outcome::usage(format!("{VERSIONS_USAGE}\n"));
    };
    let mut flags = flags;
    flags.positional.remove(0);
    match sub.as_str() {
        "list" => versions_list(flags).await,
        "show" => versions_show(flags).await,
        "label" => versions_label(flags).await,
        "diff" => versions_diff(flags).await,
        "revoke" => versions_revoke(flags).await,
        "unrevoke" => versions_unrevoke(flags).await,
        "revoked" => versions_revoked(flags).await,
        "remove" => versions_remove(flags).await,
        "pin" => versions_pin(flags).await,
        "move" => versions_move(flags).await,
        "target" => versions_target(flags).await,
        "settings" => versions_settings(flags).await,
        "set" => versions_set(flags).await,
        other => Outcome::usage(format!(
            "unknown `ordo versions` subcommand `{other}`; there are `list`, `show`, \
             `label`, `diff`, `revoke`, `unrevoke`, `revoked`, `remove`, `pin`, `move`, \
             `target`, `settings` and `set`\n"
        )),
    }
}

pub(super) const VERSIONS_USAGE: &str = "ordo versions list [--tenant <id>]  --host <h> ...\n\
     ordo versions pin <tenant> <version>  --host <h> ...\n\
     ordo versions move <tenant>  --host <h> ...\n\
     ordo versions target <tenant> <version> | --clear  --host <h> ...\n\
     ordo versions show <version>  --host <h> ...\n\
     ordo versions label <version> \"<text>\" | --clear  --host <h> ...\n\
     ordo versions diff <a> <b> [--source | --schema]  --host <h> ...\n\
     ordo versions revoke <version> --reason \"<text>\" [--move-to <version>]  --host <h> ...\n\
     ordo versions unrevoke <version> --reason \"<text>\"  --host <h> ...\n\
     ordo versions revoked  --host <h> ...\n\
     ordo versions remove <version> --reason \"<text>\" [--move-to <version>]  --host <h> ...\n\
     ordo versions settings [--limit <n>]  --host <h> ...\n\
     ordo versions set <served|minimum|new-tenant|min-residency|idle-evict-after|restore-window|max-loaded|memory-budget|max-concurrent-loads|at-capacity|wake-wait> <value> | --clear  --reason \"<text>\"  \
     --host <h> ...\n\
     ordo versions set backfill.<chunk_rows|chunk_timeout|max_attempts|budget> <value> | --clear  --reason \"<text>\"  \
     --host <h> ...\n\
     ordo versions set windows.<list_months|max_tenants|max_times|max_times_per_window|max_message_chars|max_reason_chars|max_id_chars> <n> | --clear  --reason \"<text>\"  \
     --host <h> ...\n\
     ordo versions set soak.length <length> | --clear  --reason \"<text>\"  --host <h> ...\n\
     every `versions` command goes through the door (`--host <h>` or ORDO_HOST)\n\
     a version is its name or its order number, `#4`";

/// `ordo versions label <version> "<text>"`, or `--clear`: change a stored
/// version's label. Locally through the `Versions` client, or over the
/// door through `std.deployment.label`, deployment owner only.
async fn versions_label(flags: Flags) -> Outcome {
    let mut allowed = vec!["--clear"];
    allowed.extend(DOOR_FLAGS);
    if let Err(e) = flags.only(&allowed) {
        return Outcome::usage(e);
    }
    let (version, label) = match (flags.positional.as_slice(), flags.has("--clear")) {
        ([v, l], false) => (v.clone(), Some(l.clone())),
        ([v], true) => (v.clone(), None),
        _ => return Outcome::usage(format!("{VERSIONS_USAGE}\n")),
    };
    let host = match door_only(&flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    crate::wire::label_over_the_wire(&host, &flags, &version, label.as_deref()).await
}

/// `ordo versions diff <a> <b>`: the schema change and the source diff
/// between two stored versions, or one of them with `--schema` or
/// `--source`. One body (`ordo_host::versions_diff`) for both paths.
async fn versions_diff(flags: Flags) -> Outcome {
    let mut allowed = vec!["--source", "--schema"];
    allowed.extend(DOOR_FLAGS);
    if let Err(e) = flags.only(&allowed) {
        return Outcome::usage(e);
    }
    let [a, b] = flags.positional.as_slice() else {
        return Outcome::usage(format!("{VERSIONS_USAGE}\n"));
    };
    // Neither or both: both parts.
    let (schema, source) = match (flags.has("--schema"), flags.has("--source")) {
        (true, false) => (true, false),
        (false, true) => (false, true),
        _ => (true, true),
    };
    let host = match door_only(&flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    crate::wire::diff_over_the_wire(&host, &flags, a, b, schema, source).await
}

/// `ordo versions list`: each stored version, newest first, with its
/// declared version, how many tenants it serves, and which one is active.
/// With `--tenant <id>`, that one tenant's version and pin history.
async fn versions_list(flags: Flags) -> Outcome {
    let mut allowed = vec!["--tenant"];
    allowed.extend(DOOR_FLAGS);
    if let Err(e) = flags.only(&allowed) {
        return Outcome::usage(e);
    }
    if !flags.positional.is_empty() {
        return Outcome::usage("`ordo versions list` takes no version\n".into());
    }
    if let Some(tenant) = flags.named_value("--tenant") {
        return tenant_version(&flags, tenant).await;
    }
    let host = match door_only(&flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    let row = match history_row(&host, &flags, 1).await {
        Ok(r) => r,
        Err(o) => return o,
    };
    let stored = row["stored"].as_array().cloned().unwrap_or_default();
    let mut out = format!(
        "VERSIONS ({}, newest first, #n is the order each was first stored in)\n",
        stored.len()
    );
    // Newest by order number: two applies in one second share a time.
    let mut sorted: Vec<&serde_json::Value> = stored.iter().collect();
    sorted.sort_by_key(|v| std::cmp::Reverse(v["ordinal"].as_u64()));
    for v in sorted {
        out.push_str(&format!(
            "  {}  serving {} tenants{}{}{}\n",
            numbered(v["ordinal"].as_u64(), v["version"].as_str().unwrap_or("?")),
            v["tenants"].as_u64().unwrap_or(0),
            provenance_json(v),
            if v["serving"].as_bool() == Some(true) {
                "  <- active (new tenants)"
            } else {
                ""
            },
            v["revoked"]["reason"]
                .as_str()
                .map(|r| format!("  REVOKED \"{r}\""))
                .unwrap_or_default()
        ));
    }
    Outcome::ok(out)
}

/// `std.deployment.versions`: the program history, with `limit` activations.
pub(super) async fn history_row(
    host: &crate::wire::Host,
    flags: &Flags,
    limit: u64,
) -> Result<serde_json::Value, Outcome> {
    crate::wire::door_op(
        host,
        flags,
        ordo_host::deploy_ops::VERSIONS,
        serde_json::json!({ "limit": limit }),
        false,
    )
    .await
}

/// A version's label and commit on one line, after its name, as `ordo
/// deploys` and `ordo versions list` print them: `  commit abc1234  "label"`,
/// from a `versions` row.
pub(super) fn provenance_json(v: &serde_json::Value) -> String {
    let mut out = String::new();
    if let Some(c) = v["gitCommit"].as_str() {
        out.push_str(&format!(
            "  commit {}",
            ordo_host::versions::short_commit(c)
        ));
    }
    if let Some(l) = v["label"].as_str() {
        out.push_str(&format!("  \"{l}\""));
    }
    out
}

/// `ordo versions show <version>`: one version in full, from
/// `std.deployment.versions`. A version is its name or its order number.
async fn versions_show(flags: Flags) -> Outcome {
    let mut allowed = vec![];
    allowed.extend(DOOR_FLAGS);
    if let Err(e) = flags.only(&allowed) {
        return Outcome::usage(e);
    }
    let [wanted] = flags.positional.as_slice() else {
        return Outcome::usage(format!("{VERSIONS_USAGE}\n"));
    };
    let host = match door_only(&flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    let row = match history_row(&host, &flags, 200).await {
        Ok(r) => r,
        Err(o) => return o,
    };
    let stored = row["stored"].as_array().cloned().unwrap_or_default();
    let found = stored.iter().find(|v| {
        v["version"].as_str() == Some(wanted.as_str())
            || wanted
                .strip_prefix('#')
                .and_then(|n| n.parse::<u64>().ok())
                .is_some_and(|n| v["ordinal"].as_u64() == Some(n))
    });
    let Some(v) = found else {
        return Outcome::failed(format!(
            "REFUSED no version is stored under `{wanted}`; `ordo versions list` names them\n"
        ));
    };
    let name = v["version"].as_str().unwrap_or("?");
    let mut out = format!(
        "version    {}{}\n",
        numbered(v["ordinal"].as_u64(), name),
        if v["serving"].as_bool() == Some(true) {
            "  <- active (new tenants)"
        } else {
            ""
        }
    );
    out.push_str(&format!(
        "applied    {} by {}\n",
        ordo_host::versions::utc_minute(v["appliedAt"].as_u64().unwrap_or(0)),
        v["actor"].as_str().unwrap_or("?")
    ));
    if let Some(l) = v["label"].as_str() {
        out.push_str(&format!("label      {l}\n"));
    }
    if let Some(c) = v["gitCommit"].as_str() {
        out.push_str(&format!("commit     {c}\n"));
    }
    out.push_str(&format!(
        "tenants    {} pinned\n",
        v["tenants"].as_u64().unwrap_or(0)
    ));
    if let Some(r) = v["revoked"]["reason"].as_str() {
        out.push_str(&format!("revoked    yes, \"{r}\"\n"));
    }
    let activations: Vec<&serde_json::Value> = row["activations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| a["version"].as_str() == Some(name))
        .collect();
    out.push_str(&format!(
        "\nACTIVATIONS ({}, newest first)\n",
        activations.len()
    ));
    for a in activations {
        out.push_str(&format!(
            "  {}.  at {} by {}\n",
            a["seq"].as_u64().unwrap_or(0),
            ordo_host::versions::utc_minute(a["at"].as_u64().unwrap_or(0)),
            a["actor"].as_str().unwrap_or("?")
        ));
    }
    Outcome::ok(out)
}
