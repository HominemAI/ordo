//! The `ordo versions` verbs that revoke, pin, move and remove.

use super::door::{door_only, DOOR_FLAGS};
use super::flags::Flags;
use super::outcome::Outcome;
use super::version_lines::{numbered, revoked_list};
use super::versions::VERSIONS_USAGE;

/// Who a revoke made on the database is recorded as, when `--as` is not
/// given.
pub(crate) const UNATTRIBUTED_OWNER: &str = "deployment-owner:unattributed";

/// `ordo versions revoke <version> --reason "..." [--move-to <w>]`: mark a
/// stored version revoked (`plan-versions.md` §1.11). Locally through
/// `ordo_host::apply_op::revoke`, or over the door through
/// `std.deployment.revoke`, deployment owner only.
pub(super) async fn versions_revoke(flags: Flags) -> Outcome {
    let mut allowed = vec!["--as", "--reason", "--move-to"];
    allowed.extend(DOOR_FLAGS);
    if let Err(e) = flags.only(&allowed) {
        return Outcome::usage(e);
    }
    let [version] = flags.positional.as_slice() else {
        return Outcome::usage(format!("{VERSIONS_USAGE}\n"));
    };
    let reason = match flags.require("--reason") {
        Ok(r) => r.to_string(),
        Err(e) => return Outcome::usage(format!("{e}: a revoke says why, and stays on record\n")),
    };
    let move_to = flags.named_value("--move-to").map(str::to_string);
    let host = match door_only(&flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    if flags.named_value("--as").is_some() {
        return Outcome::usage(
            "`--as` names who acted on the database; over the door it is the token's \
             principal\n"
                .into(),
        );
    }
    let row = match crate::wire::door_op(
        &host,
        &flags,
        ordo_host::deploy_ops::REVOKE,
        serde_json::json!({ "version": version, "reason": reason, "moveTo": move_to }),
        true,
    )
    .await
    {
        Ok(r) => r,
        Err(o) => return o,
    };
    Outcome::ok(revoked_report(
        row["ordinal"].as_u64(),
        row["version"].as_str().unwrap_or(version),
        row["revoked"]["reason"].as_str().unwrap_or(&reason),
        row["moved"].as_str(),
    ))
}

/// What `ordo versions revoke` prints, on both paths.
pub(crate) fn revoked_report(
    ordinal: Option<u64>,
    version: &str,
    reason: &str,
    moved: Option<&str>,
) -> String {
    let mut out = String::new();
    if let Some(to) = moved {
        out.push_str(&format!(
            "activated  {to}, and every tenant pinned to it\nnodes      nudged on `{}`\n",
            ordo_host::versions::DEPLOY_CHANNEL
        ));
    }
    out.push_str(&format!(
        "revoked    {}  \"{reason}\"\n",
        numbered(ordinal, version)
    ));
    out
}

/// `ordo versions unrevoke <version> --reason "..."`: lift the mark (ask
/// 20). Both acts stay on record.
pub(super) async fn versions_unrevoke(flags: Flags) -> Outcome {
    let mut allowed = vec!["--as", "--reason"];
    allowed.extend(DOOR_FLAGS);
    if let Err(e) = flags.only(&allowed) {
        return Outcome::usage(e);
    }
    let [version] = flags.positional.as_slice() else {
        return Outcome::usage(format!("{VERSIONS_USAGE}\n"));
    };
    let reason = match flags.require("--reason") {
        Ok(r) => r.to_string(),
        Err(e) => {
            return Outcome::usage(format!("{e}: an unrevoke says why, and stays on record\n"))
        }
    };
    let host = match door_only(&flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    if flags.named_value("--as").is_some() {
        return Outcome::usage(
            "`--as` names who acted on the database; over the door it is the token's \
             principal\n"
                .into(),
        );
    }
    let row = match crate::wire::door_op(
        &host,
        &flags,
        ordo_host::deploy_ops::UNREVOKE,
        serde_json::json!({ "version": version, "reason": reason }),
        true,
    )
    .await
    {
        Ok(r) => r,
        Err(o) => return o,
    };
    Outcome::ok(format!(
        "unrevoked  {}\n",
        numbered(
            row["ordinal"].as_u64(),
            row["version"].as_str().unwrap_or(version)
        )
    ))
}

/// `ordo versions pin <tenant> <version>`: move one tenant to a stored
/// version, now (`plan-versions.md` §1.3, increment 3). Locally through
/// `Versions::pin`, or over the door through `std.deployment.pin`,
/// deployment owner only.
pub(super) async fn versions_pin(flags: Flags) -> Outcome {
    let mut allowed = vec!["--as"];
    allowed.extend(DOOR_FLAGS);
    if let Err(e) = flags.only(&allowed) {
        return Outcome::usage(e);
    }
    let [tenant, version] = flags.positional.as_slice() else {
        return Outcome::usage(format!("{VERSIONS_USAGE}\n"));
    };
    let report = |from: Option<&str>, to: &str, ordinal: Option<u64>, epoch: i64, ended: &str| {
        format!(
            "pinned     {tenant} to {} (was {}, epoch {epoch})\n{ended}\
             nodes      read it from the pin stream; a node that misses the nudge reads it \
             within {} ({})\n",
            numbered(ordinal, to),
            from.unwrap_or("none"),
            ordo_host::versions::PINS_RECONCILE_SETTING,
            ordo_host::versions::PINS_RECONCILE_ENV,
        )
    };
    let host = match door_only(&flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    if flags.named_value("--as").is_some() {
        return Outcome::usage(
            "`--as` names who acted on the database; over the door it is the token's \
             principal\n"
                .into(),
        );
    }
    let row = match crate::wire::door_op(
        &host,
        &flags,
        ordo_host::deploy_ops::PIN,
        serde_json::json!({ "tenant": tenant, "version": version }),
        true,
    )
    .await
    {
        Ok(r) => r,
        Err(o) => return o,
    };
    Outcome::ok(report(
        row["from"].as_str(),
        row["to"].as_str().unwrap_or(version),
        row["ordinal"].as_u64(),
        row["epoch"].as_i64().unwrap_or(0),
        &ended_move(&row["droppedMove"]),
    ))
}

/// The line that says which open move a pin ended, or nothing when the
/// tenant had none.
fn ended_move(m: &serde_json::Value) -> String {
    let (Some(from), Some(to), Some(phase)) =
        (m["from"].as_str(), m["to"].as_str(), m["phase"].as_str())
    else {
        return String::new();
    };
    format!("dropped    its open move from {from} to {to} (phase {phase})\n")
}

/// `ordo versions list --tenant <id>`: one tenant's version, its epoch,
/// and every pin change, through `std.deployment.tenantVersion`.
pub(super) async fn tenant_version(flags: &Flags, tenant: &str) -> Outcome {
    let host = match door_only(flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    let row = match crate::wire::door_op(
        &host,
        flags,
        ordo_host::deploy_ops::TENANT_VERSION,
        serde_json::json!({ "tenant": tenant }),
        false,
    )
    .await
    {
        Ok(r) => r,
        Err(o) => return o,
    };
    let mut out = format!(
        "tenant     {tenant}\nversion    {}\nepoch      {}\n\nPIN CHANGES (oldest first)\n",
        match row["version"].as_str() {
            Some(v) => numbered(row["ordinal"].as_u64(), v),
            None => "none: no version was ever pinned".into(),
        },
        row["epoch"].as_i64().unwrap_or(0),
    );
    for c in row["history"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "  {}. {} -> {}  {} by {} at {}\n",
            c["epoch"].as_i64().unwrap_or(0),
            c["from"].as_str().unwrap_or("none"),
            c["to"].as_str().unwrap_or("?"),
            c["cause"].as_str().unwrap_or("?"),
            c["actor"].as_str().unwrap_or("?"),
            ordo_host::versions::utc_minute(c["at"].as_u64().unwrap_or(0)),
        ));
    }
    Outcome::ok(out)
}

/// `ordo versions revoked`: each revoked version, its reason, and the
/// tenants pinned to it (D8's report).
pub(super) async fn versions_revoked(flags: Flags) -> Outcome {
    let mut allowed = vec![];
    allowed.extend(DOOR_FLAGS);
    if let Err(e) = flags.only(&allowed) {
        return Outcome::usage(e);
    }
    if !flags.positional.is_empty() {
        return Outcome::usage("`ordo versions revoked` takes no version\n".into());
    }
    let host = match door_only(&flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    let row = match crate::wire::door_op(
        &host,
        &flags,
        ordo_host::deploy_ops::REVOKED,
        serde_json::json!({}),
        false,
    )
    .await
    {
        Ok(r) => r,
        Err(o) => return o,
    };
    let list: Option<Vec<_>> = row["versions"].as_array().map(|a| {
        a.iter()
            .filter_map(ordo_host::deploy_ops::revoked_from_json)
            .collect()
    });
    match list {
        Some(l) => Outcome::ok(revoked_list(&l)),
        None => Outcome::failed("REFUSED  the door's answer has no `versions`\n".into()),
    }
}

/// `ordo versions remove <version> --reason "..." [--move-to <w>]`: remove
/// a stored version, moving its tenants to `<w>` first
/// (`plan-versions.md` §1.6), through `std.deployment.removeVersion`,
/// deployment owner only. Refused by name when it is active, a tenant build
/// serves it, a restore may still need it, or a tenant cannot move.
pub(super) async fn versions_remove(flags: Flags) -> Outcome {
    let mut allowed = vec!["--reason", "--move-to"];
    allowed.extend(DOOR_FLAGS);
    if let Err(e) = flags.only(&allowed) {
        return Outcome::usage(e);
    }
    let [version] = flags.positional.as_slice() else {
        return Outcome::usage(format!("{VERSIONS_USAGE}\n"));
    };
    let reason = match flags.require("--reason") {
        Ok(r) => r.to_string(),
        Err(e) => return Outcome::usage(format!("{e}: a removal says why, and stays on record\n")),
    };
    let move_to = flags.named_value("--move-to").map(str::to_string);
    let host = match door_only(&flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    let row = match crate::wire::door_op(
        &host,
        &flags,
        ordo_host::deploy_ops::REMOVE_VERSION,
        serde_json::json!({ "version": version, "reason": reason, "moveTo": move_to }),
        true,
    )
    .await
    {
        Ok(r) => r,
        Err(o) => return o,
    };
    let moved: Vec<&str> = row["moved"]
        .as_array()
        .map(|a| a.iter().filter_map(|t| t.as_str()).collect())
        .unwrap_or_default();
    let mut out = String::new();
    if let Some(to) = row["movedTo"].as_str() {
        out.push_str(&format!(
            "moved      {} tenant{} to {to}: {}\n",
            moved.len(),
            if moved.len() == 1 { "" } else { "s" },
            moved.join(", ")
        ));
    }
    out.push_str(&format!(
        "removed    {}  \"{reason}\"\n",
        numbered(
            row["ordinal"].as_u64(),
            row["version"].as_str().unwrap_or(version)
        )
    ));
    Outcome::ok(out)
}

/// `ordo versions move <tenant>`: move one tenant off the revoked version
/// it is on, now, to the target the app developer chose (ruled
/// 2026-11-05). Locally through `Versions::move_off_revoked`, or over the
/// door through `std.deployment.moveOffRevoked`, deployment owner only.
pub(super) async fn versions_move(flags: Flags) -> Outcome {
    let mut allowed = vec!["--as"];
    allowed.extend(DOOR_FLAGS);
    if let Err(e) = flags.only(&allowed) {
        return Outcome::usage(e);
    }
    let [tenant] = flags.positional.as_slice() else {
        return Outcome::usage(format!("{VERSIONS_USAGE}\n"));
    };
    let report = |from: Option<&str>, to: &str, ordinal: Option<u64>, chosen: &str| {
        format!(
            "moved      {tenant} off revoked {} to {} (target: {chosen})\n",
            from.unwrap_or("none"),
            numbered(ordinal, to),
        )
    };
    let host = match door_only(&flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    if flags.named_value("--as").is_some() {
        return Outcome::usage(
            "`--as` names who acted on the database; over the door it is the token's \
             principal\n"
                .into(),
        );
    }
    let row = match crate::wire::door_op(
        &host,
        &flags,
        ordo_host::deploy_ops::MOVE_OFF_REVOKED,
        serde_json::json!({ "tenant": tenant }),
        true,
    )
    .await
    {
        Ok(r) => r,
        Err(o) => return o,
    };
    Outcome::ok(report(
        row["from"].as_str(),
        row["to"].as_str().unwrap_or("?"),
        row["ordinal"].as_u64(),
        row["chosenBy"].as_str().unwrap_or("?"),
    ))
}

/// `ordo versions target <tenant> <version>`, or `--clear`: where one
/// tenant goes when it moves off a revoked version. Locally or through
/// `std.deployment.setMoveTarget`, deployment owner only.
pub(super) async fn versions_target(flags: Flags) -> Outcome {
    let mut allowed = vec!["--as", "--clear"];
    allowed.extend(DOOR_FLAGS);
    if let Err(e) = flags.only(&allowed) {
        return Outcome::usage(e);
    }
    let (tenant, version) = match (flags.positional.as_slice(), flags.has("--clear")) {
        ([t, v], false) => (t.clone(), Some(v.clone())),
        ([t], true) => (t.clone(), None),
        _ => return Outcome::usage(format!("{VERSIONS_USAGE}\n")),
    };
    let report = |set: Option<&str>, ordinal: Option<u64>| match set {
        Some(v) => format!(
            "target     {tenant} moves off a revoked version to {}\n",
            numbered(ordinal, v)
        ),
        None => format!(
            "target     {tenant} cleared: it moves to the revoke's --move-to, or else the \
             active version\n"
        ),
    };
    let host = match door_only(&flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    if flags.named_value("--as").is_some() {
        return Outcome::usage(
            "`--as` names who acted on the database; over the door it is the token's \
             principal\n"
                .into(),
        );
    }
    let row = match crate::wire::door_op(
        &host,
        &flags,
        ordo_host::deploy_ops::SET_MOVE_TARGET,
        serde_json::json!({ "tenant": tenant, "version": version }),
        true,
    )
    .await
    {
        Ok(r) => r,
        Err(o) => return o,
    };
    Outcome::ok(report(row["target"].as_str(), row["ordinal"].as_u64()))
}

#[cfg(test)]
mod tests {
    use super::ended_move;

    #[test]
    fn a_pin_says_which_open_move_it_ended() {
        assert_eq!(
            ended_move(&serde_json::json!({"from": "0.2.0", "to": "0.3.0", "phase": "waiting"})),
            "dropped    its open move from 0.2.0 to 0.3.0 (phase waiting)\n"
        );
        assert_eq!(ended_move(&serde_json::Value::Null), "");
    }
}
