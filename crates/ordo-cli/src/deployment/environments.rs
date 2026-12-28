//! `ordo environments` and `ordo promote`.

use super::door::{door_only, DOOR_FLAGS};
use super::flags::Flags;
use super::outcome::Outcome;

// ── environments ─────────────────────────────────────────────────────────

const ENVIRONMENTS_USAGE: &str = "ordo environments list [<name>]  --host <h> ...\n\
     ordo environments register <name> [--position <n>] --reason \"<text>\"  --host <h> ...\n\
     ordo environments door <name> <address> <its space> [--handle <h>] --reason \"<text>\"  \
     --host <h> ...\n\
     ordo environments door <name> --clear --reason \"<text>\"  --host <h> ...\n\
     ordo environments set skip-staging on|off --reason \"<text>\"  --host <h> ...\n\
     ordo environments set release-mismatch refuse|warn --reason \"<text>\"  --host <h> ...\n\
     ordo environments set attestation-max-age <n>d --reason \"<text>\"  --host <h> ...\n\
     ordo environments set-own <name> --reason \"<text>\"  --host <h> ...\n\
     ordo environments remove <name> --reason \"<text>\"  --host <h> ...\n\
     ordo environments rename <name> <new-name> --reason \"<text>\"  --host <h> ...\n\
     each goes through the door (`--host <h>` or ORDO_HOST)";

/// `ordo environments list|register|set-own|remove|rename`: the chain of
/// environments this deployment declares (`plan-versions.md` §3.1,
/// increment 4a), through the door (`std.deployment.environments` and its
/// siblings).
pub(super) async fn environments_cmd(flags: Flags) -> Outcome {
    let Some(sub) = flags.positional.first().cloned() else {
        return Outcome::usage(format!("{ENVIRONMENTS_USAGE}\n"));
    };
    let mut flags = flags;
    flags.positional.remove(0);
    let own: &[&str] = match sub.as_str() {
        "list" => &[],
        "register" => &["--position", "--reason"],
        "door" => &["--handle", "--clear", "--reason"],
        "set-own" | "remove" | "rename" | "set" => &["--reason"],
        other => {
            return Outcome::usage(format!(
                "unknown `ordo environments` subcommand `{other}`; there are `list`, \
                 `register`, `door`, `set-own`, `remove`, `rename` and `set`\n\
                 {ENVIRONMENTS_USAGE}\n"
            ))
        }
    };
    let mut allowed = own.to_vec();
    allowed.extend(DOOR_FLAGS);
    if let Err(e) = flags.only(&allowed) {
        return Outcome::usage(e);
    }
    let host = match door_only(&flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    let reason = flags.named_value("--reason").map(str::to_string);
    let need_reason =
        || Outcome::usage("`--reason \"<text>\"` says why, and is kept with the change\n".into());
    let door = ordo_host::deploy_ops::ENVIRONMENTS;
    let row = match (sub.as_str(), flags.positional.as_slice()) {
        ("list", []) => {
            crate::wire::door_op(&host, &flags, door, serde_json::json!({}), false).await
        }
        ("list", [name]) => {
            crate::wire::door_op(
                &host,
                &flags,
                door,
                serde_json::json!({ "name": name }),
                false,
            )
            .await
        }
        ("register", [name]) => {
            let Some(reason) = reason else {
                return need_reason();
            };
            let position = match flags.named_value("--position").map(str::parse::<u32>) {
                None => None,
                Some(Ok(n)) if n >= 1 => Some(n),
                Some(_) => return Outcome::usage("`--position` is a whole number from 1\n".into()),
            };
            crate::wire::door_op(
                &host,
                &flags,
                ordo_host::deploy_ops::REGISTER_ENVIRONMENT,
                serde_json::json!({ "name": name, "position": position, "reason": reason }),
                true,
            )
            .await
        }
        ("door", [name, address, door_space]) => {
            let Some(reason) = reason else {
                return need_reason();
            };
            crate::wire::door_op(
                &host,
                &flags,
                ordo_host::deploy_ops::SET_ENVIRONMENT_DOOR,
                serde_json::json!({
                    "name": name, "address": address, "space": door_space,
                    "handle": flags.named_value("--handle"), "reason": reason,
                }),
                true,
            )
            .await
        }
        ("door", [name]) if flags.has("--clear") => {
            let Some(reason) = reason else {
                return need_reason();
            };
            crate::wire::door_op(
                &host,
                &flags,
                ordo_host::deploy_ops::SET_ENVIRONMENT_DOOR,
                serde_json::json!({ "name": name, "reason": reason }),
                true,
            )
            .await
        }
        ("set", [setting, value]) => {
            let Some(reason) = reason else {
                return need_reason();
            };
            crate::wire::door_op(
                &host,
                &flags,
                ordo_host::deploy_ops::SET_PROMOTION_SETTING,
                serde_json::json!({ "setting": setting, "value": value, "reason": reason }),
                true,
            )
            .await
        }
        ("set-own", [name]) => {
            let Some(reason) = reason else {
                return need_reason();
            };
            crate::wire::door_op(
                &host,
                &flags,
                ordo_host::deploy_ops::SET_OWN_ENVIRONMENT,
                serde_json::json!({ "name": name, "reason": reason }),
                true,
            )
            .await
        }
        ("remove", [name]) => {
            let Some(reason) = reason else {
                return need_reason();
            };
            crate::wire::door_op(
                &host,
                &flags,
                ordo_host::deploy_ops::REMOVE_ENVIRONMENT,
                serde_json::json!({ "name": name, "reason": reason }),
                true,
            )
            .await
        }
        ("rename", [name, to]) => {
            let Some(reason) = reason else {
                return need_reason();
            };
            crate::wire::door_op(
                &host,
                &flags,
                ordo_host::deploy_ops::RENAME_ENVIRONMENT,
                serde_json::json!({ "name": name, "to": to, "reason": reason }),
                true,
            )
            .await
        }
        _ => return Outcome::usage(format!("{ENVIRONMENTS_USAGE}\n")),
    };
    let row = match row {
        Ok(r) => r,
        Err(o) => return o,
    };
    let head = match (
        row["registered"].as_str(),
        row["removed"].as_str(),
        row["renamed"].as_str(),
    ) {
        (Some(n), _, _) => format!("registered  {n}\n"),
        _ if sub == "door" => match row["door"]["address"].as_str() {
            Some(a) => format!(
                "door        {} at {a}, space {}\n",
                row["name"].as_str().unwrap_or("?"),
                row["door"]["space"].as_str().unwrap_or("?")
            ),
            None => format!(
                "door        {} cleared\n",
                row["name"].as_str().unwrap_or("?")
            ),
        },
        _ if sub == "set" => {
            return Outcome::ok(format!(
                "{}  {} {}\n",
                if row["changed"].as_bool() == Some(true) {
                    "set      "
                } else {
                    "unchanged"
                },
                row["setting"].as_str().unwrap_or("?"),
                row["value"].as_str().unwrap_or("?")
            ))
        }
        (_, Some(n), _) => format!("removed     {n}\n"),
        (_, _, Some(n)) => format!("renamed     {n} -> {}\n", row["to"].as_str().unwrap_or("?")),
        _ if sub == "set-own" => match row["changed"].as_bool() {
            Some(true) => format!("set         this deployment is {}\n", sub_name(&row)),
            _ => format!(
                "unchanged   this deployment is already {}\n",
                sub_name(&row)
            ),
        },
        _ => String::new(),
    };
    let mut out = format!("{head}CHAIN\n");
    for e in row["chain"].as_array().cloned().unwrap_or_default() {
        out.push_str(&format!(
            "  {}.  {}{}  by {}  \"{}\"\n",
            e["position"].as_u64().unwrap_or(0),
            e["name"].as_str().unwrap_or("?"),
            if e["own"].as_bool() == Some(true) {
                "  (this deployment)"
            } else {
                ""
            },
            e["actor"].as_str().unwrap_or("?"),
            e["reason"].as_str().unwrap_or("")
        ));
        if let Some(a) = e["door"]["address"].as_str() {
            out.push_str(&format!(
                "      door {a}, space {}{}\n",
                e["door"]["space"].as_str().unwrap_or("?"),
                e["door"]["handle"]
                    .as_str()
                    .map(|h| format!(", handle {h}"))
                    .unwrap_or_default()
            ));
        }
    }
    if row["skipStaging"].as_bool() == Some(true) {
        out.push_str(&format!("{} on\n", ordo_host::environments::SKIP_STAGING));
    }
    Outcome::ok(out)
}

fn sub_name(row: &serde_json::Value) -> String {
    row["own"].as_str().unwrap_or("?").to_string()
}

const PROMOTE_USAGE: &str = "ordo promote <version> --reason \"<text>\" [--from-token <t>] \
     [--no-activate]  --host <h> ...\n\
     --host is the deployment promoted into. It reads the version from the step before it, \
     as you: with a token for that deployment from your sign-in (`ordo login`), or \
     --from-token. Never from this machine's files";

/// `ordo promote <version> --reason "..."`: the promotion gate
/// (`std.deployment.promote`). The target reads the version from the step
/// before itself ([`ordo_host::promotion`]); this command hands it the
/// person's own token for that step, so the step before reads them (owner
/// ruling 2026-11-24, Q11). The token comes from `--from-token`, else from
/// the sign-in `ordo login` stored, for the handle the target records for
/// the step before.
pub(super) async fn promote_cmd(flags: Flags) -> Outcome {
    let mut allowed = vec!["--from-token", "--reason", "--no-activate"];
    allowed.extend(DOOR_FLAGS);
    if let Err(e) = flags.only(&allowed) {
        return Outcome::usage(e);
    }
    let ([version], Some(reason)) = (
        flags.positional.as_slice(),
        flags.named_value("--reason").map(str::to_string),
    ) else {
        return Outcome::usage(format!("{PROMOTE_USAGE}\n"));
    };
    let host = match door_only(&flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    // Where the target takes the version from: its own rules, over its
    // own chain.
    let envs = match crate::wire::door_op(
        &host,
        &flags,
        ordo_host::deploy_ops::ENVIRONMENTS,
        serde_json::json!({}),
        false,
    )
    .await
    {
        Ok(r) => r,
        Err(o) => return o,
    };
    let chain = ordo_host::deploy_ops::chain_from_json(&envs);
    let Some(own) = chain.iter().find(|e| e.own).cloned() else {
        return Outcome::failed("REFUSED  the deployment named no environment of its own\n".into());
    };
    let settings = ordo_host::environments::PromotionSettings {
        skip_staging: envs["skipStaging"].as_bool().unwrap_or(false),
    };
    let Some(before) = ordo_host::environments::promotion_source(&chain, &own, settings).cloned()
    else {
        return Outcome::failed(format!(
            "REFUSED  {}\n",
            ordo_host::promotion::PromotionRefusal::NoStepBefore { own: own.name }
        ));
    };
    let from_token = match flags.named_value("--from-token") {
        Some(t) => t.to_string(),
        None => {
            let Some(handle) = before.door.as_ref().and_then(|d| d.handle.clone()) else {
                return Outcome::failed(format!(
                    "REFUSED  the version is read from `{0}` as you, and this deployment \
                     records no identity handle for `{0}`, so no token for it can be asked \
                     of your sign-in. Record it: `{1}`. Or pass your token for `{0}`: \
                     `--from-token <t>`\n",
                    before.name,
                    ordo_host::environments::door_command(&before.name)
                ));
            };
            let ctx = flags.sign_in_ctx();
            match crate::signin::token_for_deployment(&ctx, &handle).await {
                Ok(t) => t,
                Err(e) => {
                    return Outcome::failed(format!(
                        "REFUSED  no token for `{}` (handle `{handle}`) from your sign-in: \
                         {}\nOr pass one: `--from-token <t>`\n",
                        before.name,
                        e.render()
                    ))
                }
            }
        }
    };
    let row = match crate::wire::door_op(
        &host,
        &flags,
        ordo_host::deploy_ops::PROMOTE,
        serde_json::json!({
            "version": version,
            "fromToken": from_token,
            "activate": !flags.has("--no-activate"),
            "reason": reason,
        }),
        true,
    )
    .await
    {
        Ok(r) => r,
        Err(o) => return o,
    };
    Outcome::ok(format!(
        "promoted    {} from {} to {}\nsource      {}\n",
        row["promoted"].as_str().unwrap_or("?"),
        row["from"].as_str().unwrap_or("?"),
        row["to"].as_str().unwrap_or("?"),
        row["sourceId"].as_str().unwrap_or("?"),
    ))
}
