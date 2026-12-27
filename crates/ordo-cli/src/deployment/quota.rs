//! `ordo quota`.

use super::door::door_only;
use super::flags::Flags;
use super::outcome::Outcome;

// ── quota ────────────────────────────────────────────────────────────────

/// `ordo quota set` / `ordo quota show` — 17n M2's deployment surface over
/// `$quotas`. Dispatches on the first positional argument the way `ordo
/// keys` does, because the two subcommands take disjoint flags and a flat
/// flag set would let `set --space s` silently succeed with `show`'s typo.
pub(super) async fn quota(flags: Flags) -> Outcome {
    let Some(sub) = flags.positional.first().cloned() else {
        return Outcome::usage(
            "ordo quota <set --space <s> --quantity <requests|rows_returned> --limit <n> \
             --grace <n> --period-secs <n> | show --space <s>>\n"
                .into(),
        );
    };
    let mut flags = flags;
    flags.positional.remove(0);
    match sub.as_str() {
        "set" => quota_set(flags).await,
        "show" => quota_show(flags).await,
        other => Outcome::usage(format!(
            "unknown `ordo quota` subcommand `{other}` — `set` or `show`"
        )),
    }
}

/// `ordo quota set --space <s> --quantity <requests|rows_returned> --limit <n> --grace <n> \
/// --period-secs <n>` — an upsert: re-running with a new number is how a
/// limit changes, not a two-step remove-then-add. Refuses a quantity
/// outside v1's set (`ordo_host::quotas::QUANTITIES`) — `writes` is 18i's,
/// on the post-deployment roadmap, and a typo'd quantity that silently
/// never matched anything would look configured and gate nothing.
async fn quota_set(flags: Flags) -> Outcome {
    if let Err(e) = flags.only(&[
        "--space",
        "--quantity",
        "--limit",
        "--grace",
        "--period-secs",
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
    let quantity = match flags.require("--quantity") {
        Ok(s) => s.to_string(),
        Err(e) => return Outcome::usage(e),
    };
    let limit = match parse_u64(&flags, "--limit") {
        Ok(n) => n,
        Err(e) => return Outcome::usage(e),
    };
    let grace = match parse_u64(&flags, "--grace") {
        Ok(n) => n,
        Err(e) => return Outcome::usage(e),
    };
    let period_secs = match parse_u64(&flags, "--period-secs") {
        Ok(n) => n,
        Err(e) => return Outcome::usage(e),
    };
    let (host, home) = match quota_door(&flags) {
        Ok(v) => v,
        Err(o) => return o,
    };
    // The same engine and words as `ordo_host::quotas`; a refusal is the
    // door's, rendered as every `--host` command renders one.
    match crate::wire::door_op_in(
        &host,
        &flags,
        &home,
        ordo_host::quotas::SET_QUOTA,
        serde_json::json!({
            "space": space, "quantity": quantity, "limit": limit,
            "grace": grace, "periodSecs": period_secs,
        }),
        true,
    )
    .await
    {
        Ok(_) => Outcome::ok(format!(
            "space   {space}\nSET     {quantity} limit {limit} grace {grace} period {period_secs}s\n"
        )),
        Err(o) => o,
    }
}

/// The door and the deployment's own space for `ordo quota`, whose
/// `--space` names the tenant the quota is about. The deployment's space is
/// `--home`, or ORDO_SPACE.
fn quota_door(flags: &Flags) -> Result<(crate::wire::Host, String), Outcome> {
    let host = door_only(flags)?;
    let home = flags
        .named_value("--home")
        .map(str::to_string)
        .or_else(|| {
            std::env::var(crate::wire::SPACE_ENV)
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .ok_or_else(|| {
            Outcome::usage(
                "`--space` names the tenant. Name the deployment's own space with \
                 `--home <s>` (or ORDO_SPACE)\n"
                    .into(),
            )
        })?;
    Ok((host, home))
}

/// `ordo quota show --space <s>` — what is configured, and what the space
/// has used of it this period, through `std.deployment.quotas`.
async fn quota_show(flags: Flags) -> Outcome {
    if let Err(e) = flags.only(&["--space", "--host", "--token", "--home"]) {
        return Outcome::usage(e);
    }
    let space = match flags.require("--space") {
        Ok(s) => s.to_string(),
        Err(e) => return Outcome::usage(e),
    };
    let (host, home) = match quota_door(&flags) {
        Ok(v) => v,
        Err(o) => return o,
    };
    let rows = match crate::wire::door_rows_in(
        &host,
        &flags,
        &home,
        ordo_host::quotas::QUOTAS,
        serde_json::json!({ "space": space }),
        false,
    )
    .await
    {
        Ok(r) => r,
        Err(o) => return o,
    };
    if rows.is_empty() {
        return Outcome::ok(format!("space   {space}\n(no quotas configured)\n"));
    }
    let mut out = format!("space   {space}\n");
    for r in rows {
        out.push_str(&format!(
            "  {:<14} limit {:<8} grace {:<8} period {}s  used {}\n",
            r["quantity"].as_str().unwrap_or("?"),
            r["limit"].as_u64().unwrap_or(0),
            r["grace"].as_u64().unwrap_or(0),
            r["periodSecs"].as_u64().unwrap_or(0),
            r["used"].as_u64().unwrap_or(0),
        ));
    }
    Outcome::ok(out)
}

pub(super) fn parse_u64(flags: &Flags, name: &str) -> Result<u64, String> {
    flags.require(name).and_then(|v| {
        v.parse::<u64>()
            .map_err(|_| format!("`{name}` must be a whole number"))
    })
}
