//! The `ordo versions` verbs for a version's settings.

use super::door::{door_only, DOOR_FLAGS};
use super::flags::Flags;
use super::outcome::Outcome;
use super::versions::VERSIONS_USAGE;

/// The version settings as `ordo versions settings` and `set` print them.
fn settings_lines(row: &serde_json::Value) -> String {
    let show = |k: &str, unset: &str| row[k].as_str().unwrap_or(unset).to_string();
    format!(
        "  served      {}\n  minimum     {}\n  new tenants {}\n  restore window {}\n  \
         min residency {}\n  idle evict after {}\n  max loaded {}\n  memory budget {}\n  \
         max concurrent loads {}\n  at capacity {}\n  wake wait {}\n",
        show("served", "in-use"),
        show("minimum", "none"),
        show("newTenant", "the active version"),
        show(
            "restoreWindow",
            "unset: 30d, or your backup retention when known"
        ),
        show("minResidency", "10m"),
        show("idleEvictAfter", "30m"),
        show("maxLoaded", "8"),
        show("memoryBudget", "512MB"),
        show("maxConcurrentLoads", "1"),
        show("atCapacity", "evict-idle"),
        show("wakeWait", "5s"),
    ) + &row["soakSecs"]
        .as_u64()
        .map(|s| {
            format!(
                "  soak length {}\n",
                ordo_host::windows::format_length(s as i64)
            )
        })
        .unwrap_or_default()
        + &windows_lines(&row["windows"])
        + &row["waiting"]["line"]
            .as_str()
            .map(|l| format!("  WAITING     {l}\n"))
            .unwrap_or_default()
}

/// `ordo versions settings`: `versions.served`, `versions.minimum` and
/// `versions.new_tenant` as stored, and who changed them, when and why
/// (`std.deployment.versionSettings`).
pub(super) async fn versions_settings(flags: Flags) -> Outcome {
    let mut allowed = vec!["--limit"];
    allowed.extend(DOOR_FLAGS);
    if let Err(e) = flags.only(&allowed) {
        return Outcome::usage(e);
    }
    if !flags.positional.is_empty() {
        return Outcome::usage(format!("{VERSIONS_USAGE}\n"));
    }
    let host = match door_only(&flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    let limit = match flags.named_value("--limit").map(str::parse::<u64>) {
        None => None,
        Some(Ok(n)) if n >= 1 => Some(n),
        Some(_) => return Outcome::usage("`--limit` is a whole number from 1\n".into()),
    };
    let row = match crate::wire::door_op(
        &host,
        &flags,
        ordo_host::deploy_ops::VERSION_SETTINGS,
        serde_json::json!({ "limit": limit }),
        false,
    )
    .await
    {
        Ok(r) => r,
        Err(o) => return o,
    };
    let mut out = format!(
        "VERSION SETTINGS\n{}{}",
        settings_lines(&row),
        backfill_lines(&row["backfill"])
    );
    let history = row["history"].as_array().cloned().unwrap_or_default();
    out.push_str(&format!("CHANGES ({})\n", history.len()));
    if history.is_empty() {
        out.push_str("  none: every setting is at its default\n");
    }
    for c in &history {
        out.push_str(&format!(
            "  {}  {} = {}  by {}  \"{}\"\n",
            ordo_host::versions::utc_minute(c["at"].as_u64().unwrap_or(0)),
            c["setting"].as_str().unwrap_or("?"),
            c["value"].as_str().unwrap_or("(cleared)"),
            c["actor"].as_str().unwrap_or("?"),
            c["reason"].as_str().unwrap_or("")
        ));
    }
    Outcome::ok(out)
}

/// `ordo versions set <setting> <value> | --clear --reason "..."`, the
/// setting one of `served`, `minimum`, `new-tenant`, `min-residency` and
/// `idle-evict-after`: change one version setting through the door
/// (`std.deployment.setVersionSetting`). The deployment owner, or a machine
/// key with the `deployment` grant.
pub(super) async fn versions_set(flags: Flags) -> Outcome {
    let mut allowed = vec!["--clear", "--reason"];
    allowed.extend(DOOR_FLAGS);
    if let Err(e) = flags.only(&allowed) {
        return Outcome::usage(e);
    }
    let (name, value) = match (flags.positional.as_slice(), flags.has("--clear")) {
        ([s, v], false) => (s.clone(), Some(v.clone())),
        ([s], true) => (s.clone(), None),
        _ => return Outcome::usage(format!("{VERSIONS_USAGE}\n")),
    };
    let Some(reason) = flags.named_value("--reason") else {
        return Outcome::usage(
            "`--reason \"<text>\"` says why, and is kept with the change\n".into(),
        );
    };
    // The backfill settings are stored beside these and set the same way
    // (Q15): `ordo versions set backfill.chunk_rows 500 --reason "..."`.
    if name.trim().starts_with("backfill.") {
        let Some(setting) = ordo_host::backfill::setting_name(&name) else {
            return Outcome::usage(format!(
                "`{name}` is not a backfill setting; there are {}\n",
                ordo_host::backfill::SETTINGS.join(", ")
            ));
        };
        return backfill_set(&flags, setting, value, reason).await;
    }
    // The window caps and `soak.length` too (owner, 2026-11-25: no number
    // is hard coded).
    if name.trim().starts_with("windows.") {
        let Some(setting) = ordo_host::windows::setting_name(&name) else {
            return Outcome::usage(format!(
                "`{name}` is not a window setting; there are {}\n",
                ordo_host::windows::SETTINGS.map(|(n, ..)| n).join(", ")
            ));
        };
        return named_set(&flags, setting, value, reason).await;
    }
    // The input caps (owner, 2026-11-25).
    if name.trim().starts_with("limits.") {
        let Some(setting) = ordo_host::input_caps::setting_name(&name) else {
            return Outcome::usage(format!(
                "`{name}` is not an input cap; there are {}\n",
                ordo_host::input_caps::SETTINGS.map(|(n, ..)| n).join(", ")
            ));
        };
        return named_set(&flags, setting, value, reason).await;
    }
    // The evolution machinery's numbers (owner, 2026-11-25).
    if name.trim().starts_with("evolve.") {
        let Some(setting) = ordo_host::evolve_settings::setting_name(&name) else {
            return Outcome::usage(format!(
                "`{name}` is not an evolution setting; there are {}\n",
                ordo_host::evolve_settings::SETTINGS
                    .map(|(n, ..)| n)
                    .join(", ")
            ));
        };
        return named_set(&flags, setting, value, reason).await;
    }
    if name.trim() == ordo_host::dual_writes::SOAK_SETTING {
        return named_set(&flags, ordo_host::dual_writes::SOAK_SETTING, value, reason).await;
    }
    let Some(setting) = ordo_host::versions::VersionSetting::parse(&name) else {
        return Outcome::usage(format!(
            "`{name}` is not a version setting; there are {}, `soak.length`, the backfill \
             settings {}, the window settings {}, the input caps {} and the evolution \
             settings {}\n",
            ordo_host::versions::VersionSetting::ALL
                .map(|s| format!("`{}`", s.command().trim_start_matches("ordo versions set ")))
                .join(", "),
            ordo_host::backfill::SETTINGS.join(", "),
            ordo_host::windows::SETTINGS.map(|(n, ..)| n).join(", "),
            ordo_host::input_caps::SETTINGS.map(|(n, ..)| n).join(", "),
            ordo_host::evolve_settings::SETTINGS
                .map(|(n, ..)| n)
                .join(", ")
        ));
    };
    let host = match door_only(&flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    let row = match crate::wire::door_op(
        &host,
        &flags,
        ordo_host::deploy_ops::SET_VERSION_SETTING,
        serde_json::json!({ "setting": setting.name(), "value": value, "reason": reason }),
        true,
    )
    .await
    {
        Ok(r) => r,
        Err(o) => return o,
    };
    let now = row["value"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| setting.unset_reads().to_string());
    let head = if row["changed"].as_bool() == Some(true) {
        format!("set        {} = {now}\n", setting.name())
    } else {
        format!("unchanged  {} is already {now}\n", setting.name())
    };
    Outcome::ok(format!("{head}{}", settings_lines(&row)))
}

/// `ordo versions set backfill.<name> <value> | --clear --reason "..."`:
/// one backfill setting through the same door op.
async fn backfill_set(
    flags: &Flags,
    setting: &'static str,
    value: Option<String>,
    reason: &str,
) -> Outcome {
    let host = match door_only(flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    let row = match crate::wire::door_op(
        &host,
        flags,
        ordo_host::deploy_ops::SET_VERSION_SETTING,
        serde_json::json!({ "setting": setting, "value": value, "reason": reason }),
        true,
    )
    .await
    {
        Ok(r) => r,
        Err(o) => return o,
    };
    let now = match &row["value"] {
        serde_json::Value::Null => "none".to_string(),
        v => v.to_string(),
    };
    let head = if row["changed"].as_bool() == Some(true) {
        format!("set        {setting} = {now}\n")
    } else {
        format!("unchanged  {setting} is already {now}\n")
    };
    Outcome::ok(format!("{head}{}", backfill_lines(&row["backfill"])))
}

/// The window caps as the settings op answers them.
fn windows_lines(w: &serde_json::Value) -> String {
    if w.is_null() {
        return String::new();
    }
    let n = |k: &str| {
        w[k].as_u64()
            .map(|n| n.to_string())
            .unwrap_or_else(|| "?".into())
    };
    format!(
        "WINDOWS\n  list months {}  max times {}  per window {}\n  max tenants {}  \
         message {} chars  reason {} chars  id {} chars\n",
        n("listMonths"),
        n("maxTimes"),
        n("maxTimesPerWindow"),
        n("maxTenants"),
        n("maxMessageChars"),
        n("maxReasonChars"),
        n("maxIdChars"),
    )
}

/// `ordo versions set windows.<name> <n>` and `soak.length <length>`: one
/// setting stored beside the version settings, through the same door op.
async fn named_set(flags: &Flags, setting: &str, value: Option<String>, reason: &str) -> Outcome {
    let host = match door_only(flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    let row = match crate::wire::door_op(
        &host,
        flags,
        ordo_host::deploy_ops::SET_VERSION_SETTING,
        serde_json::json!({ "setting": setting, "value": value, "reason": reason }),
        true,
    )
    .await
    {
        Ok(r) => r,
        Err(o) => return o,
    };
    let now = match &row["value"] {
        serde_json::Value::Null => "the default".to_string(),
        serde_json::Value::String(s) => s.clone(),
        v => v.to_string(),
    };
    let head = if row["changed"].as_bool() == Some(true) {
        format!("set        {setting} = {now}\n")
    } else {
        format!("unchanged  {setting} is already {now}\n")
    };
    Outcome::ok(format!("{head}{}", settings_lines(&row)))
}

/// The backfill settings as the settings op answers them.
fn backfill_lines(b: &serde_json::Value) -> String {
    if b.is_null() {
        return String::new();
    }
    let n = |k: &str| b[k].as_u64().map(|n| n.to_string());
    format!(
        "BACKFILL\n  chunk rows    {}\n  chunk timeout {}s\n  max attempts  {}\n  budget        {}\n  \
         concurrency   {}\n  per database  {}\n  max failed rows   {}\n  function retries  {}\n  \
         function backoff  {}s\n  switch hold max   {}s\n",
        n("chunkRows").unwrap_or_else(|| "?".into()),
        n("chunkTimeout").unwrap_or_else(|| "?".into()),
        n("maxAttempts").unwrap_or_else(|| "?".into()),
        n("budget").map(|b| format!("{b} chunks")).unwrap_or_else(|| "none".into()),
        n("concurrency").map(|b| format!("{b} moves")).unwrap_or_else(|| "?".into()),
        n("perDatabase").map(|b| format!("{b} moves")).unwrap_or_else(|| "?".into()),
        n("maxFailedRows").unwrap_or_else(|| "?".into()),
        n("functionRetries").unwrap_or_else(|| "?".into()),
        n("functionBackoff").unwrap_or_else(|| "?".into()),
        n("switchHoldMax").unwrap_or_else(|| "?".into()),
    )
}
