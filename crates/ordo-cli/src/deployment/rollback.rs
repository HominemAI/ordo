//! `ordo rollback` and `ordo deploys`.

use super::connect::connect;
use super::door::{door_only, door_unless_direct, DOOR_FLAGS};
use super::flags::Flags;
use super::outcome::Outcome;
use super::version_changes::UNATTRIBUTED_OWNER;
use super::version_lines::numbered;
use super::versions::{history_row, provenance_json};
use ordo_host::environments::{ActsOn, Environments};
use serde_json::Value;

/// `ordo rollback` — re-point the registry at a version it already holds.
///
/// It is deliberately the *same mechanism* as `apply`'s activation rather
/// than a special path: `implementation.md` says rollback is re-pointing at
/// the prior version hash, and a rollback that had its own code could
/// behave differently from the deploy it is undoing. What it appends is one
/// more activation row, so the history reads forwards.
pub(super) async fn rollback(flags: Flags) -> Outcome {
    if let Err(e) = flags.only(&[
        "--db",
        "--as",
        "--version",
        "--host",
        "--token",
        "--space",
        "--dry-run",
        "--confirm-deployment",
    ]) {
        return Outcome::usage(e);
    }
    let version = match flags.require("--version") {
        Ok(v) => v.to_string(),
        Err(e) => return Outcome::usage(e),
    };
    if flags.has("--dry-run") && flags.direct {
        return Outcome::usage(
            "`--dry-run` asks the deployment through the door: drop `--direct` and name \
             `--host <h>`\n"
                .into(),
        );
    }
    if let Some(host) = door_unless_direct(&flags) {
        let host = match host {
            Ok(h) => h,
            Err(e) => return Outcome::usage(e),
        };
        if !flags.has("--dry-run") && flags.named_value("--as").is_some() {
            return Outcome::usage(
                "`--as` names who acted on the database; over the door it is the token's \
                 principal. Drop `--as`, or use `--direct`\n"
                    .into(),
            );
        }
        // Which deployment this is, from the deployment, before anything
        // is changed on it.
        let on = match door_acts_on(&host, &flags).await {
            Ok(on) => on,
            Err(o) => return o,
        };
        if flags.has("--dry-run") {
            let mut out = rollback_dry_run(&host, &flags, &version).await;
            out.report = deployment_line(&on) + &out.report;
            return out;
        }
        if let Some(refused) = unconfirmed(&on, &flags) {
            return refused;
        }
        let row = match crate::wire::door_op(
            &host,
            &flags,
            ordo_host::deploy_ops::ACTIVATE,
            serde_json::json!({ "version": version }),
            true,
        )
        .await
        {
            Ok(r) => r,
            Err(o) => return o,
        };
        let to = row["version"].as_str().unwrap_or(&version);
        let list = |k: &str| -> Vec<String> {
            row[k]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t.as_str().map(String::from))
                .collect()
        };
        let rollback = row["rollback"]["rollout"].as_i64().map(|id| {
            let tenants = row["rollback"]["tenants"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t.as_str().map(String::from))
                .collect();
            (id, tenants)
        });
        let reverted = ordo_host::apply_op::Reverted {
            soaks: list("reverted"),
            pins: list("movedBack"),
            rollback,
        };
        let mut out = match row["state"].as_str() {
            Some("alreadyActive") => format!("UNCHANGED  {to} is already active\n"),
            _ => format!(
                "rolled back to {to}  (was {})\nnodes      nudged on `{}`\n",
                row["from"].as_str().unwrap_or("nothing"),
                ordo_host::versions::DEPLOY_CHANNEL,
            ),
        };
        out.push_str(&reverted_lines(to, &reverted));
        return Outcome::ok(deployment_line(&on) + &out);
    }
    let actor = flags
        .named
        .get("--as")
        .cloned()
        .unwrap_or_else(|| UNATTRIBUTED_OWNER.to_string());
    let pool = match connect(&flags).await {
        Ok(p) => p,
        Err(o) => return o,
    };
    // A database with no named version serving is called by its own name.
    let unnamed = flags.named_value("--db").unwrap_or("default");
    let on = match Environments::on(&pool).acts_on(unnamed).await {
        Ok(on) => on,
        Err(e) => return Outcome::failed(format!("database: {e}\n")),
    };
    if let Some(refused) = unconfirmed(&on, &flags) {
        return refused;
    }
    // Names work as they do for `ordo versions`: `#3`, or a version name.
    let version = match ordo_host::versions::Versions::on(&pool)
        .resolve(&version)
        .await
    {
        Ok(v) => v,
        Err(e @ ordo_host::versions::VersionRefusal::NotStored { .. }) => {
            return Outcome::failed(format!("REFUSED  {e}\n"))
        }
        Err(e) => return Outcome::failed(format!("database: {e}\n")),
    };
    // The one body, which `std.deployment.activate` calls too: the same
    // lock as an apply, and the same refusal for a version whose tables
    // this database does not hold.
    use ordo_host::apply_op::Activation;
    let mut out =
        match ordo_host::apply_op::activate_reverting(&pool, None, None, None, &version, &actor)
            .await
        {
            Ok((Activation::Switched { from, to }, reverted)) => Outcome::ok(format!(
                "rolled back to {to}  (was {})\nnodes      nudged on `{}`\n{}",
                from.as_deref().unwrap_or("nothing"),
                ordo_host::versions::DEPLOY_CHANNEL,
                reverted_lines(&to, &reverted),
            )),
            Ok((Activation::AlreadyActive { version }, reverted)) => Outcome::ok(format!(
                "UNCHANGED  {version} is already active\n{}",
                reverted_lines(&version, &reverted)
            )),
            Ok((Activation::Staged, _)) | Ok((Activation::RolloutStarted { .. }, _)) => {
                Outcome::failed("REFUSED an activation answered staged\n".into())
            }
            Err(e) => Outcome::failed(format!("REFUSED {e}\n")),
        };
    out.report = deployment_line(&on) + &out.report;
    out
}

/// The deployment at `host`, as it names itself (`std.deployment.versions`).
async fn door_acts_on(host: &crate::wire::Host, flags: &Flags) -> Result<ActsOn, Outcome> {
    let row = crate::wire::door_op(
        host,
        flags,
        ordo_host::deploy_ops::VERSIONS,
        serde_json::json!({ "limit": 1 }),
        false,
    )
    .await?;
    match (row["deployment"].as_str(), row["environment"].as_str()) {
        (Some(deployment), Some(environment)) => Ok(ActsOn {
            deployment: deployment.to_string(),
            environment: environment.to_string(),
        }),
        _ => Err(Outcome::failed(
            "REFUSED  nothing was rolled back: the host does not say which deployment it is. \
             Upgrade the host to this CLI's release, or use `--direct`\n"
                .into(),
        )),
    }
}

fn deployment_line(on: &ActsOn) -> String {
    format!("deployment {} ({})\n", on.deployment, on.environment)
}

/// The refusal for a production rollback whose deployment was not named.
fn unconfirmed(on: &ActsOn, flags: &Flags) -> Option<Outcome> {
    if on.confirmed(flags.named_value("--confirm-deployment")) {
        return None;
    }
    Some(Outcome::failed(format!(
        "{}REFUSED  nothing was rolled back: this is production. Type the deployment's name \
         too: `--confirm-deployment {}`\n",
        deployment_line(on),
        on.deployment
    )))
}

/// One line per tenant a rollback put back in its soak (increment 11b),
/// and per tenant an aborted rollout pinned with no soak (ruled
/// 2026-11-25).
fn reverted_lines(to: &str, reverted: &ordo_host::apply_op::Reverted) -> String {
    let mut out: String = reverted
        .soaks
        .iter()
        .map(|t| format!("reverted   {t} back on {to} in its soak; every write kept\n"))
        .collect();
    for t in &reverted.pins {
        out.push_str(&format!(
            "moved back {t} on {to}: the aborted rollout pinned it with no soak; every write \
             kept\n"
        ));
    }
    if let Some((id, tenants)) = &reverted.rollback {
        out.push_str(&format!(
            "rollback   rollout {id} reverts {} tenant(s) whose step has a reverse function, \
             `backfill.concurrency` at once; `ordo rollout status` shows how many are done, \
             how many are left and which failed\n",
            tenants.len()
        ));
    }
    out
}

/// `ordo deploys` — what is stored, what is serving, and every re-point.
///
/// The activation log is printed rather than only the pointer, because the
/// question a deployment owner actually has during an incident is *what was
/// serving at the time*, and a pointer cannot answer it.
///
/// Read from `std.deployment.versions`, as `ordo versions list` is.
pub(super) async fn deploys(flags: Flags) -> Outcome {
    let mut allowed = vec!["--limit"];
    allowed.extend(DOOR_FLAGS);
    if let Err(e) = flags.only(&allowed) {
        return Outcome::usage(e);
    }
    // The op's own bounds, checked here so a limit out of them is not cut
    // short in silence.
    let most = ordo_host::deploy_ops::MAX_LIMIT as u64;
    let limit = match flags.named_value("--limit").map(str::parse::<u64>) {
        None => 20,
        Some(Ok(n)) if (1..=most).contains(&n) => n,
        Some(_) => return Outcome::usage(format!("`--limit` must be a number from 1 to {most}\n")),
    };
    let host = match door_only(&flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    let row = match history_row(&host, &flags, limit).await {
        Ok(r) => r,
        Err(o) => return o,
    };
    let list = |k: &str| row[k].as_array().cloned().unwrap_or_default();
    let (stored, log) = (list("stored"), list("activations"));
    let named = |v: &Value| numbered(v["ordinal"].as_u64(), v["version"].as_str().unwrap_or("?"));
    let active = match row["active"].as_str() {
        None => "nothing has ever been activated".to_string(),
        Some(v) => stored
            .iter()
            .chain(&log)
            .find(|s| s["version"] == v)
            .map_or_else(|| v.to_string(), named),
    };
    let mut out = format!(
        "active     {active}\n\nSTORED ({}, #n is the order each was first stored in)\n",
        stored.len()
    );
    for v in &stored {
        out.push_str(&format!(
            "  {}  applied {} by {}{}{}\n",
            named(v),
            v["appliedAt"].as_u64().unwrap_or(0),
            v["actor"].as_str().unwrap_or("?"),
            provenance_json(v),
            if v["serving"] == true {
                "  <- active"
            } else {
                ""
            }
        ));
    }
    out.push_str(&format!(
        "\nACTIVATIONS (newest first, {} shown)\n",
        log.len()
    ));
    for a in &log {
        out.push_str(&format!(
            "  {}.  {}  at {} by {}\n",
            a["seq"].as_u64().unwrap_or(0),
            named(a),
            a["at"].as_u64().unwrap_or(0),
            a["actor"].as_str().unwrap_or("?")
        ));
    }
    let linked = row["linked"]["lines"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if !linked.is_empty() {
        out.push_str(
            "\nLINKED DEPLOYMENTS (each granter as last heard, each grant of the active version)\n",
        );
        for line in &linked {
            out.push_str(line.as_str().unwrap_or("?"));
            out.push('\n');
        }
    }
    Outcome::ok(out)
}

/// `ordo rollback --version <v> --dry-run`: what returning to `v` would
/// find, without returning (`std.deployment.rollbackCheck`). Today: each
/// external or peer table `v` can no longer read here
/// (`plan-evolution-federation.md` F4). Exit 1 when there is one.
async fn rollback_dry_run(host: &crate::wire::Host, flags: &Flags, version: &str) -> Outcome {
    let row = match crate::wire::door_op(
        host,
        flags,
        ordo_host::deploy_ops::ROLLBACK_CHECK,
        serde_json::json!({ "version": version }),
        false,
    )
    .await
    {
        Ok(r) => r,
        Err(o) => return o,
    };
    let to = row["version"].as_str().unwrap_or(version);
    let mut out = format!(
        "dry run    rollback to {to} (active: {}); nothing changed\n",
        row["active"].as_str().unwrap_or("none")
    );
    for n in row["notes"].as_array().into_iter().flatten() {
        out.push_str(&format!("note       {}\n", n.as_str().unwrap_or("")));
    }
    // Each tenant the rollback moves, and whether every write is kept
    // (plan-versions.md §2.5, increment 11b).
    for t in row["tenants"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "{}  {} on {}: {}\n",
            if t["kept"].as_bool() == Some(true) {
                "tenant    "
            } else {
                "LOSES     "
            },
            t["tenant"].as_str().unwrap_or("?"),
            t["on"].as_str().unwrap_or("?"),
            t["note"].as_str().unwrap_or(""),
        ));
    }
    let refusals = row["refusals"].as_array().cloned().unwrap_or_default();
    if refusals.is_empty() {
        out.push_str("externals  every external and peer table it reads checks out\n");
        return Outcome::ok(out);
    }
    for r in &refusals {
        out.push_str(&format!("REFUSED    {}\n", r.as_str().unwrap_or("")));
    }
    out.push_str(&format!(
        "           {to} can no longer read the tables above; a rollback to it would hold \
         the entities that read them\n"
    ));
    Outcome::failed(out)
}
