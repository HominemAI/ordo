//! `ordo fleet` and `ordo touches`.

use super::door::{door_only, DOOR_FLAGS};
use super::flags::Flags;
use super::outcome::Outcome;
use super::version_lines::numbered;

// ── fleet ────────────────────────────────────────────────────────────────

/// `ordo fleet` — 18d R-O6: what a deployment owner sees about the fleet, in one
/// place, assembled from what the **control database alone** can say.
///
/// # Three of the six facts are not here, on purpose
///
/// R-O6 names six facts a deployment owner must see in one place. This command
/// opens a database connection, not a socket into a running replica, and
/// three of the six are the state of a *process*, not of the database:
/// the quarantine register (`Spaces::quarantined`, a `Mutex` that dies with
/// the replica that holds it), the connection budget a particular node
/// computed from its own `PoolLimits`, and which credential labels a
/// particular node has installed. Printing a snapshot of durable state as
/// if it answered for those would be a report that looks complete and
/// is not; they belong on `/health/ready` (T5's register is already read
/// there — see `runtime.rs`) and a future extension of it, which is a live
/// surface for exactly this reason.
///
/// # What durable state can answer, and does
///
/// Each target's schema version and when it was last confirmed
/// ([`ordo_exec::fleet`], R-S2's cache — itself a cache and never asked to
/// decide anything here either), which tenants are on it (`$spacedb`,
/// joined against `$spaces` for the name — every id prints with its
/// tenant's name beside it, the 2026-09-21 ruling this whole increment is
/// named for), and each target's custody (`$spacedb.custody`, R-O3's
/// question, answered before a restore is planned rather than during one).
const TOUCHES_USAGE: &str = "ordo touches [--limit <n>]  --host <h> ...\n\
     ordo touches expose <situation> <none|raise|lower|both> --reason \"<text>\"  --host <h> ...\n\
     a situation is one of export-import, membership, tenant-storage, approving-delegation, \
     account-security";

/// `ordo touches`: which passkey touches the app developer lets tenants
/// choose, and which way (`std.deployment.tenantTouches`), and `ordo touches
/// expose`: change one (`std.deployment.exposeTouch`). Through the door only
/// (owner, 2026-11-05: a tenant chooses its touches within what the
/// developer exposes; nothing is exposed by default).
pub(super) async fn touches_cmd(flags: Flags) -> Outcome {
    let mut flags = flags;
    let sub = if flags.positional.first().map(String::as_str) == Some("expose") {
        flags.positional.remove(0);
        true
    } else {
        false
    };
    let mut allowed = if sub {
        vec!["--reason"]
    } else {
        vec!["--limit"]
    };
    allowed.extend(DOOR_FLAGS);
    if let Err(e) = flags.only(&allowed) {
        return Outcome::usage(e);
    }
    let (op, params, write) = if sub {
        let [situation, exposed] = flags.positional.as_slice() else {
            return Outcome::usage(format!("{TOUCHES_USAGE}\n"));
        };
        if let Err(e) = ordo_host::tenant_touches::choosable(situation) {
            return Outcome::usage(format!("{}\n", e.to_exec_error().message));
        }
        if let Err(e) = ordo_host::tenant_touches::Direction::parse(exposed) {
            return Outcome::usage(format!("{e}\n"));
        }
        let Some(reason) = flags.named_value("--reason") else {
            return Outcome::usage(
                "`--reason \"<text>\"` says why, and is kept with the change\n".into(),
            );
        };
        (
            ordo_host::tenant_touches::EXPOSE,
            serde_json::json!({ "situation": situation, "exposed": exposed, "reason": reason }),
            true,
        )
    } else {
        if !flags.positional.is_empty() {
            return Outcome::usage(format!("{TOUCHES_USAGE}\n"));
        }
        let limit = match flags.named_value("--limit").map(str::parse::<u64>) {
            None => None,
            Some(Ok(n)) if n >= 1 => Some(n),
            Some(_) => return Outcome::usage("`--limit` is a whole number from 1\n".into()),
        };
        (
            ordo_host::tenant_touches::TOUCHES,
            serde_json::json!({ "limit": limit }),
            false,
        )
    };
    let host = match door_only(&flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    let row = match crate::wire::door_op(&host, &flags, op, params, write).await {
        Ok(r) => r,
        Err(o) => return o,
    };
    let mut out = String::new();
    if sub {
        let s = row["situation"].as_str().unwrap_or("?");
        let e = row["exposed"].as_str().unwrap_or("?");
        out.push_str(&if row["changed"].as_bool() == Some(true) {
            format!("set        {s} exposed {e}\n")
        } else {
            format!("unchanged  {s} is already exposed {e}\n")
        });
    }
    out.push_str(&touches_lines(&row));
    Outcome::ok(out)
}

/// What `ordo touches` prints: each situation, what the level asks, and
/// what tenants may change; then the history.
fn touches_lines(row: &serde_json::Value) -> String {
    let mut out = format!(
        "TENANT TOUCHES (ORDO_SECURITY_LEVEL={})\n",
        row["level"].as_str().unwrap_or("?")
    );
    for s in row["situations"].as_array().cloned().unwrap_or_default() {
        let asks = if s["levelAsks"].as_bool() == Some(true) {
            "asks"
        } else {
            "no touch"
        };
        let exposed = if s["choosable"].as_bool() == Some(true) {
            format!("tenants: {}", s["exposed"].as_str().unwrap_or("none"))
        } else {
            "never a tenant's".to_string()
        };
        out.push_str(&format!(
            "  {:<22} {:<9} {exposed}\n",
            s["situation"].as_str().unwrap_or("?"),
            asks
        ));
    }
    let history = row["history"].as_array().cloned().unwrap_or_default();
    out.push_str(&format!("CHANGES ({})\n", history.len()));
    if history.is_empty() {
        out.push_str("  none: nothing is exposed to tenants\n");
    }
    for c in &history {
        out.push_str(&format!(
            "  {}  {} exposed {}  by {}  \"{}\"\n",
            ordo_host::versions::utc_minute(c["at"].as_u64().unwrap_or(0)),
            c["situation"].as_str().unwrap_or("?"),
            c["exposed"].as_str().unwrap_or("?"),
            c["actor"].as_str().unwrap_or("?"),
            c["reason"].as_str().unwrap_or("")
        ));
    }
    out
}

pub(super) async fn fleet_cmd(flags: Flags) -> Outcome {
    if let Err(e) = flags.only(&["--host", "--token", "--space"]) {
        return Outcome::usage(e);
    }
    let host = match door_only(&flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    let home = match flags
        .named_value("--space")
        .map(str::to_string)
        .or_else(|| std::env::var(crate::wire::SPACE_ENV).ok())
        .filter(|v| !v.trim().is_empty())
    {
        Some(s) => s,
        None => {
            return Outcome::usage(
                "name the deployment's own space with `--space <s>` (or ORDO_SPACE)\n".into(),
            )
        }
    };
    let rows = match crate::wire::door_rows_in(
        &host,
        &flags,
        &home,
        ordo_host::fleet::TENANTS,
        serde_json::json!({}),
        false,
    )
    .await
    {
        Ok(r) => r,
        Err(o) => return o,
    };
    Outcome::ok(render_fleet_rows(&rows))
}

/// `std.deployment.tenants` rows grouped by target, `default` first, each
/// with its custody and its tenants, every tenant printed as its id **and**
/// its name (R-O6).
fn render_fleet_rows(rows: &[serde_json::Value]) -> String {
    let mut targets: Vec<(String, String, Vec<&serde_json::Value>)> = Vec::new();
    for r in rows {
        let label = r["target"].as_str().unwrap_or("default").to_string();
        let custody = r["custody"].as_str().unwrap_or("platform").to_string();
        match targets.iter_mut().find(|t| t.0 == label) {
            Some(t) => t.2.push(r),
            None => targets.push((label, custody, vec![r])),
        }
    }
    targets.sort_by_key(|t| t.0 != "default");
    if targets.is_empty() {
        targets.push(("default".into(), "platform".into(), Vec::new()));
    }
    let mut out = String::new();
    for (label, custody, tenants) in targets {
        out.push_str(&format!("target  {label}\n  custody   {custody}\n"));
        if tenants.is_empty() {
            out.push_str("  tenants   (none)\n");
        }
        for t in tenants {
            // The state, when it is not `active`: a deleted, paused or
            // failed tenant never reads as one that serves.
            let state = t["status"]
                .as_str()
                .filter(|s| *s != "active")
                .map(|s| format!("  ({s})"))
                .unwrap_or_default();
            out.push_str(&format!(
                "  tenant    {}  {}{}{state}\n",
                t["id"].as_str().unwrap_or("?"),
                t["name"].as_str().unwrap_or("?"),
                t["version"]
                    .as_str()
                    .map(|v| format!("  on {}", numbered(t["ordinal"].as_u64(), v)))
                    .unwrap_or_default(),
            ));
        }
    }
    out
}
