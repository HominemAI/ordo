//! `ordo triggers` — see the listener cursors a space holds, retire one, look
//! a run up by its key, and replay the runs that gave up.
//!
//! ```text
//! ordo triggers ls          --space <spc> --host <h> --home <s>
//! ordo triggers deregister  --space <spc> --listener <name> [--force] --host <h> --home <s>
//! ordo triggers show        --space <spc> --run <key> --host <h> --home <s>
//! ordo triggers replay      --space <spc> (--run <key> | --routine <name>) --host <h> --home <s>
//! ```
//!
//! All four go through the door, to `ordo_host::command_log_ops`: the
//! server finds the space's database and knows what it serves. `--space`
//! names the tenant and `--home` (or `ORDO_SPACE`) the deployment's own
//! space.
//!
//! # Why a person runs this
//!
//! Every trigger listener has a cursor row in `$logconsumers`. The cursor
//! pins the command log's pruning floor and is never evicted, because that
//! is what at-least-once delivery means. A deploy that renames or deletes a
//! listener leaves its cursor behind, and the log stops shrinking.
//!
//! The supervisor reports these on `/health/deep` under `orphaned_listeners`
//! and never removes them. During a rolling deploy a replica on the old
//! version may still serve the listener, and a replica on the new version
//! removing its cursor would reset the guarantee for it. So retiring a
//! cursor is a deliberate act by the deployment owner, after the rollout is
//! finished. This command is that act.
//!
//! One case retires itself (audit 2026-10-08 finding 7): a routine kept
//! under its name whose trigger changed. The drain of the version that
//! declares the new trigger starts the new cursor where the old one
//! stopped, and retires the old one through the same path as this command
//! once the new one has passed it. A renamed or deleted routine still
//! needs this command.
//!
//! # What "orphaned" means
//!
//! A registered cursor of kind `listener` that the version serving the space
//! does not declare. `unknown` means the replica that answered has not
//! loaded that version, and `deregister` then refuses unless `--force` is
//! given, as it does for a listener that is still served.
//!
//! # The record
//!
//! One `CustodyAction` in the space's security-event stream, written in the
//! same transaction as the delete, so there is no retirement without a record
//! and no record without a retirement. The action string is
//! `listener_deregistered position=<n> forced=<bool> listener=<name>`. The
//! subject is the person signed in at the door.

use ordo_exec::triggers::DEREGISTERED_ACTION;
use ordo_host::command_log_ops::{
    LOG_CONSUMERS, REPLAY_ACT, REPLAY_DEAD_LETTERS, RETIRE_LISTENER, ROUTINE_RUN,
};
use serde_json::{json, Value};

use crate::deployment::{tenant_door, Flags, Outcome};
use crate::signin::utc;

const USAGE: &str = "ordo triggers ls --space <spc> --host <h> --home <s>\n\
                     ordo triggers deregister --space <spc> --listener <name> [--force] \
                     --host <h> --home <s>\n\
                     ordo triggers show --space <spc> --run <key> --host <h> --home <s>\n\
                     ordo triggers replay --space <spc> (--run <key> | --routine <name>) \
                     --host <h> --home <s>\n";

/// `ordo triggers <ls | deregister | show | replay>`. The subcommand is `flags.positional[0]`.
pub async fn run(flags: Flags) -> Outcome {
    let Some(sub) = flags.positional.first().cloned() else {
        return Outcome::usage(USAGE.into());
    };
    let mut flags = flags;
    flags.positional.remove(0);
    let done = match sub.as_str() {
        "ls" => ls(flags).await,
        "deregister" => deregister(flags).await,
        "show" => show(flags).await,
        "replay" => replay(flags).await,
        other => Err(Outcome::usage(format!(
            "unknown `ordo triggers` subcommand `{other}`\n{USAGE}"
        ))),
    };
    done.unwrap_or_else(|refused| refused)
}

/// The rows of one of the four ops, for the tenant `--space` names, whose
/// name goes in beside `params`.
async fn ask(
    flags: &Flags,
    op: &str,
    mut params: Value,
    write: bool,
) -> Result<Vec<Value>, Outcome> {
    params["tenant"] = json!(flags.require("--space").map_err(Outcome::usage)?);
    let (host, home) = tenant_door(flags)?;
    crate::wire::door_rows_in(&host, flags, &home, op, params, write).await
}

fn only(flags: &Flags, own: &[&str]) -> Result<(), Outcome> {
    let mut allowed = vec!["--space", "--host", "--token", "--home"];
    allowed.extend(own);
    flags.only(&allowed).map_err(Outcome::usage)
}

fn number(v: &Value) -> u64 {
    v.as_u64().unwrap_or(0)
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or("?")
}

/// Where an entry is, as `show` prints it.
fn written(e: &Value) -> String {
    match e["actor"].as_str() {
        Some(actor) => format!(
            "at index {}, {}, by {actor}",
            number(&e["index"]),
            e["at"].as_u64().map_or("no time".into(), utc)
        ),
        None => format!(
            "at index {}. A newer Ordo wrote the entry, so its time and actor are not read here",
            number(&e["index"])
        ),
    }
}

/// `ordo triggers show`: did this run commit? Exit 0 when it did, 1 when it
/// did not, 5 when that cannot be told, so a script can ask.
async fn show(flags: Flags) -> Result<Outcome, Outcome> {
    only(&flags, &["--run"])?;
    let run = flags.require("--run").map_err(Outcome::usage)?;
    let rows = ask(&flags, ROUTINE_RUN, json!({ "run": run }), false)
        .await
        .map_err(|o| match o.code {
            2 => o,
            // Nothing was read, so nothing is known of the run.
            _ => Outcome::cannot_tell(format!("CANNOT TELL  {}\n", o.report.trim_end())),
        })?;
    let row = rows.first().cloned().unwrap_or_default();
    let head = format!(
        "space   {}\nrun     {run}\ngroup   {}\n",
        text(&row["tenant"]),
        row["group"].as_str().unwrap_or("none")
    );
    Ok(match text(&row["standing"]) {
        "committed" => {
            let mut out = format!("{head}COMMITTED  {}\n", written(&row["entry"]));
            if !row["reverted"].is_null() {
                out.push_str(&format!(
                    "REVERTED   {}. The run committed, and its writes were taken back\n",
                    written(&row["reverted"])
                ));
            }
            Outcome::ok(out)
        }
        "queued" => {
            let mut out = format!(
                "{head}QUEUED  it has not committed. Attempts begun: {}\n",
                row["attempts"].as_i64().unwrap_or(0)
            );
            let rounds = row["rounds"].as_i64().unwrap_or(0);
            if rounds > 0 {
                out.push_str(&format!(
                    "ROUNDS LOST  {rounds}. Each time, other writes of the space won on every \
                     try, it was over {}, or Postgres had no room for it (53200). After {} of them (0: never) \
                     it is dead-lettered\n",
                    ordo_exec::WRITE_ALONE_MAX_ENV,
                    ordo_exec::triggers::MAX_ROUNDS_ENV,
                ));
            }
            Outcome::failed(out)
        }
        "dead-lettered" => Outcome::failed(format!(
            "{head}DEAD-LETTERED  it did not commit. It gave up after attempt {}, {}: {}\n",
            row["attempts"].as_i64().unwrap_or(0),
            utc(number(&row["at"])),
            text(&row["reason"])
        )),
        "function-ran" => {
            let ran = &row["functionRun"];
            Outcome::cannot_tell(format!(
                "{head}FUNCTION RAN  {}@{}, outcome {}. Each op it called has its own entry, and \
                 none carries the run's key, so what it wrote is not told here. \
                 std.deployment.functionRun($seq: {}) has its log.\n",
                text(&ran["function"]),
                text(&ran["version"]),
                text(&ran["outcome"]),
                number(&ran["seq"])
            ))
        }
        "not-found" if number(&row["logFrom"]) == 0 => Outcome::failed(format!(
            "{head}NOT FOUND  no entry of the command log carries this run, and it is not queued \
             or dead-lettered.\n\
             A run that changed nothing or was skipped has no entry. Runs before this version \
             carry no key, so their entries are not found by it.\n\
             Check the key and the space.\n"
        )),
        "not-found" => Outcome::cannot_tell(format!(
            "{head}CANNOT TELL  no entry carries this run, and the entries before index \
             {} were pruned. Its entry may have been one of them.\n",
            number(&row["logFrom"])
        )),
        "key-may-be-shared" => Outcome::cannot_tell(format!(
            "{head}CANNOT TELL  a version before this one could give this key to 2 runs, so no \
             entry carries it. A key that can be looked up starts with `clock-`, or its batch \
             ends in a uuid.\n"
        )),
        other => Outcome::cannot_tell(format!(
            "{head}CANNOT TELL  the deployment answered `{other}`, which this `ordo` does not \
             know. Use the `ordo` of the deployment's version.\n"
        )),
    })
}

/// `ordo triggers replay`: queue dead-lettered runs again. Exit 0 when they
/// are queued, and when the routine has none.
async fn replay(flags: Flags) -> Result<Outcome, Outcome> {
    only(&flags, &["--run", "--routine"])?;
    let (run, routine) = (flags.named_value("--run"), flags.named_value("--routine"));
    let params = match (run, routine) {
        (Some(run), None) => json!({ "run": run }),
        (None, Some(routine)) => json!({ "routine": routine }),
        _ => {
            return Err(Outcome::usage(format!(
                "give `--run <key>` for one run, or `--routine <name>` for every dead letter of \
                 a routine, and not both\n{USAGE}"
            )))
        }
    };
    let rows = ask(&flags, REPLAY_DEAD_LETTERS, params, true).await?;
    Ok(Outcome::ok(replayed(
        &rows.first().cloned().unwrap_or_default(),
    )))
}

/// What `ordo triggers replay` prints for the op's answer.
fn replayed(row: &Value) -> String {
    let letters = row["replayed"].as_array().cloned().unwrap_or_default();
    let mut out = format!("space     {}\n", text(&row["tenant"]));
    if letters.is_empty() {
        out.push_str("replayed  none: the routine has no dead letters\n");
    }
    for d in &letters {
        out.push_str(&format!(
            "REPLAYED  {}. It gave up after {} attempt(s), {}: {}\n",
            text(&d["run"]),
            number(&d["attempts"]),
            utc(number(&d["at"])),
            text(&d["reason"])
        ));
    }
    if number(&row["left"]) > 0 {
        out.push_str(&format!(
            "LEFT      {} more. One call replays at most {} (set on the deployment). Run this \
             again\n",
            number(&row["left"]),
            ordo_host::settings_declared::TRIGGERS_REPLAY_ROWS.name,
        ));
    }
    if number(&row["otherTrigger"]) > 0 {
        out.push_str(&format!(
            "NOT RUN   {} of a trigger the routine had before. The version the space is served \
             does not declare it, so they stay dead letters\n",
            number(&row["otherTrigger"])
        ));
    }
    if !letters.is_empty() {
        out.push_str(&format!(
            "as        {}\naudit     recorded in the security streams of the space and of the \
             deployment as `{REPLAY_ACT}`\n\
             Each run is queued and has all its attempts again. `ordo triggers show` says \
             whether it committed\n",
            text(&row["by"])
        ));
    }
    out
}

async fn ls(flags: Flags) -> Result<Outcome, Outcome> {
    only(&flags, &[])?;
    let all = ask(&flags, LOG_CONSUMERS, json!({}), false).await?;
    let space = flags.require("--space").map_err(Outcome::usage)?;
    let mut out = format!("space   {space}\n");
    if all.is_empty() {
        out.push_str("no consumers are registered\n");
        return Ok(Outcome::ok(out));
    }
    out.push_str("consumer  kind  position  idle  standing\n");
    for c in &all {
        out.push_str(&format!(
            "{}  {}  {}  {}s  {}\n",
            text(&c["consumer"]),
            text(&c["kind"]),
            number(&c["position"]),
            number(&c["idleSecs"]),
            c["standing"].as_str().unwrap_or("-"),
        ));
    }
    if all.iter().any(|c| c["standing"] == "unknown") {
        out.push_str(
            "standing is unknown: the replica that answered has not loaded the space's version\n",
        );
    }
    Ok(Outcome::ok(out))
}

async fn deregister(flags: Flags) -> Result<Outcome, Outcome> {
    if flags.named_value("--as").is_some() {
        return Err(Outcome::usage(
            "`--as` does not apply: the record names the person signed in at the door. Drop it\n"
                .into(),
        ));
    }
    only(&flags, &["--listener", "--force"])?;
    let name = flags.require("--listener").map_err(Outcome::usage)?;
    let params = json!({ "listener": name, "force": flags.has("--force") });
    let rows = ask(&flags, RETIRE_LISTENER, params, true).await?;
    let row = rows.first().cloned().unwrap_or_default();
    Ok(Outcome::ok(format!(
        "space     {}\nlistener  {name}\nreleased  position {}, which no longer holds \
         the log floor\nstanding  {}{}\nas        {}\naudit     recorded in the space's \
         security stream as `{DEREGISTERED_ACTION}`\n",
        text(&row["tenant"]),
        number(&row["position"]),
        text(&row["standing"]),
        if row["forced"] == true {
            " (forced)"
        } else {
            ""
        },
        text(&row["by"]),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replay_names_each_run_and_what_is_left() {
        let out = replayed(&json!({
            "tenant": "acme", "left": 3, "otherTrigger": 1, "by": "usr_ada",
            "replayed": [{
                "run": "clock-3:tally@v1", "attempts": 5, "at": 1_800_000_000,
                "reason": "division by zero",
            }],
        }));
        for part in [
            "space     acme",
            "REPLAYED  clock-3:tally@v1. It gave up after 5 attempt(s), 2027-01-15 08:00:00Z: \
             division by zero",
            "LEFT      3 more",
            "ORDO_TRIGGERS_REPLAY_ROWS",
            "NOT RUN   1 of a trigger the routine had before",
            "as        usr_ada",
            REPLAY_ACT,
        ] {
            assert!(out.contains(part), "{part}: {out}");
        }
        let none = json!({ "tenant": "acme", "left": 0, "otherTrigger": 0, "replayed": [] });
        assert_eq!(
            replayed(&none),
            "space     acme\nreplayed  none: the routine has no dead letters\n"
        );
    }
}
