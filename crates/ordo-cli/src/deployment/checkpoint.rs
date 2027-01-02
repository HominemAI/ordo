//! `ordo checkpoint`.

use super::checkpoint_keys::now;
use super::connect::{connect, witness_for};
use super::door::tenant_door;
use super::flags::Flags;
use super::outcome::Outcome;
use crate::wire::door_rows_in;
use ordo_commandlog::{Ed25519Signer, SpaceId};
use ordo_exec::secevent::StreamCheckpointed;
use ordo_exec::undo;
use ordo_exec::undo::Checkpointed;
use ordo_host::command_log_ops::CHECKPOINT_KEYS;

// ── checkpoint ───────────────────────────────────────────────────────────

pub(super) async fn checkpoint(flags: Flags) -> Outcome {
    // **`--security` selects the artifact; it does not add one.** `verify`
    // walks both chains in one invocation because reading is free and a
    // merged verdict is the only thing that would be wrong there. Signing is
    // an act under a specific key, and the two keys are deliberately held by
    // different people for different reasons (`ordo_secevent::store`'s three
    // arguments). A deployment owner whose environment holds only the security key
    // must be able to sign only the security stream, and one signing the
    // command chain must not silently produce a second signature under a key
    // they may not even have meant to have in scope.
    if flags.has("--keys") {
        return checkpoint_keys(flags).await;
    }
    if flags.has("--security") {
        return security_checkpoint(flags).await;
    }
    if let Err(e) = flags.only(&["--space", "--db", "--control-db"]) {
        return Outcome::usage(e);
    }
    let space = match flags.require("--space") {
        Ok(s) => SpaceId(s.to_string()),
        Err(e) => return Outcome::usage(e),
    };
    let at = match now() {
        Ok(at) => at,
        Err(e) => return Outcome::failed(e),
    };
    // The signing key comes from the deployment, and unset is a refusal
    // rather than a default — a default checkpoint key means every
    // deployment can sign every other's history.
    let signer = match Ed25519Signer::from_env() {
        Ok(s) => s,
        Err(e) => return Outcome::failed(e.to_string()),
    };
    let pool = match connect(&flags).await {
        Ok(p) => p,
        Err(o) => return o,
    };
    let witness = match witness_for(&flags, &pool).await {
        Ok(w) => w,
        Err(o) => return o,
    };
    match undo::sign_checkpoint(&pool, &space, &signer, at, &witness).await {
        Ok(Checkpointed::Signed(cp)) => Outcome::ok(format!(
            "space   {space}\nSIGNED  checkpoint upto {} · head {} · at {}\nkey     {}\n\
             verify  publish this to receivers: {}\n",
            cp.upto,
            cp.head,
            cp.at.0,
            cp.key_id,
            signer.verifier().public_hex(),
        )),
        Ok(Checkpointed::AlreadyAt(upto)) => Outcome::ok(format!(
            "space   {space}\nUNCHANGED  the head is already checkpointed at {upto}\n"
        )),
        Err(e) => Outcome::failed(format!("space   {space}\nREFUSED {e}\n")),
    }
}

/// `ordo checkpoint --keys`: the logs, across the deployment, that still need
/// an earlier signing key to be signed or pruned on, through
/// `std.deployment.checkpointKeys`. Exit 0 is the answer that lets every
/// earlier key leave the server's settings; 1 is not yet. Checking what an
/// earlier key signed takes its public key for good.
///
/// The server answers with what it found when it last looked. `--fresh` has it
/// look now, at one space.
async fn checkpoint_keys(flags: Flags) -> Outcome {
    if let Err(e) = flags.only(&[
        "--keys", "--fresh", "--space", "--host", "--token", "--home",
    ]) {
        return Outcome::usage(e);
    }
    let (host, home) = match tenant_door(&flags) {
        Ok(v) => v,
        Err(o) => return o,
    };
    let mut params = serde_json::json!({});
    if let Some(space) = flags.named_value("--space") {
        params["tenant"] = space.into();
    }
    if flags.has("--fresh") {
        if params["tenant"].is_null() {
            return Outcome::usage(
                "`--fresh` looks at one space now: name it with `--space`".to_string(),
            );
        }
        params["fresh"] = true.into();
    }
    // Page after page, until one has no finding with a place in the order.
    let mut rows: Vec<serde_json::Value> = Vec::new();
    loop {
        let asked = params.clone();
        let page = match door_rows_in(&host, &flags, &home, CHECKPOINT_KEYS, asked, false).await {
            Ok(page) => page,
            Err(o) => return o,
        };
        let last = page.iter().rev().find_map(|row| row["after"].as_str());
        let last = last.map(String::from);
        // The first page says how each log stands, and a later one only where
        // that changed: the last word stands.
        rows.retain(|row| {
            let same = |p: &serde_json::Value| p["state"].is_string() && p["log"] == row["log"];
            row["state"].is_null() || !page.iter().any(same)
        });
        rows.extend(page);
        match last {
            Some(after) => params["after"] = after.into(),
            None => break,
        }
    }
    key_report(&rows)
}

/// What `checkpoint --keys` prints of the op's rows.
fn key_report(rows: &[serde_json::Value]) -> Outcome {
    let text = |v: &serde_json::Value| v.as_str().unwrap_or("?").to_string();
    let (states, found): (Vec<_>, Vec<_>) = rows.iter().partition(|r| r["state"].is_string());
    let mut out = String::new();
    let mut known = !states.is_empty();
    let all_unlisted = known && states.iter().all(|row| row["state"] == "nothingListed");
    for row in states {
        let (log, setting) = (text(&row["log"]), text(&row["setting"]));
        let when = || {
            let at = row["lookedAt"].as_u64().unwrap_or_default();
            crate::signin::utc(at)
        };
        out.push_str(&match row["state"].as_str() {
            Some("fresh") => format!("LOOKED  {log} log: now\n"),
            Some("complete") => format!(
                "LOOKED  {log} logs: every database since the keys changed, none longer ago than \
                 {}\n",
                when()
            ),
            Some("underway") => {
                known = false;
                format!(
                    "WAITING {log} logs: the server has {} database(s) still to look at. What it \
                     found so far is below. Ask again later\n",
                    row["left"]
                )
            }
            Some("stopped") => {
                known = false;
                format!(
                    "STOPPED {log} logs: {} database(s) were not looked at, and {setting} lists \
                     no earlier key, so none is. List the earlier key there again, or look at \
                     one space with `--space <id> --fresh`\n",
                    row["left"]
                )
            }
            Some("nothingListed") => format!(
                "NOTHING {log} logs: no earlier key is listed, so there is nothing to do. If the \
                 signing key was changed, list the one before it in {setting}\n"
            ),
            _ => {
                known = false;
                format!(
                    "UNKNOWN {log} logs: the server has not looked with its present keys. It \
                     looks while {setting} lists an earlier key and the settings name the \
                     current one, and starts within a minute. To look at one space now, add \
                     `--space <id> --fresh`\n"
                )
            }
        });
    }
    for row in &found {
        let log = text(&row["log"]);
        let space = text(&row["space"]);
        let said = (row["unread"].as_str(), row["refused"].as_str());
        out.push_str(&match said {
            (Some(why), _) => format!("UNREAD  {log} log of {space}: {why}\n"),
            (_, Some(why)) => format!("REFUSED {log} log of {space}: {why}\n"),
            _ => format!(
                "NEEDS   key `{}` · {log} log of {space} · checkpoint at {}{}\n",
                text(&row["keyId"]),
                row["position"],
                match row["failed"].as_str() {
                    Some(why) => format!(" · not signed: {why}"),
                    None => String::new(),
                },
            ),
        });
    }
    if found.iter().any(|row| row["keyId"].is_string()) {
        out.push_str(
            "Keep each key named here in ORDO_CHECKPOINT_EARLIER_PUBKEYS (command) or \
         ORDO_SECURITY_CHECKPOINT_EARLIER_PUBKEYS (security). The server signs these logs with \
         the current key by itself when it holds it; `ordo checkpoint --direct` signs one by \
         hand. A key listed here under the current key's own id is another key that had that \
         id: give the current key a new id, then list the other one\n",
        );
    }
    if !known || !found.is_empty() {
        return Outcome::failed(out);
    }
    if all_unlisted {
        return Outcome::ok(out);
    }
    out.push_str(
        "CLEAN   the server needs no earlier key to sign on: it can leave the settings. Keep its \
         public key: nothing it signed is signed again, so `ordo verify` and `ordo prune` still \
         take it for old checkpoints\n",
    );
    Outcome::ok(out)
}

/// `ordo checkpoint --security [--space <spc> | --deployment]` — sign a
/// marker at the head of a **security stream**.
///
/// # What this command is for, given that a worker does it on cadence
///
/// The same thing `ordo checkpoint` is for, given that
/// `commandlog.checkpoint` exists: a deployment whose supervisor is not
/// running, a deployment owner who wants a marker *now* because they are about to
/// take a backup or hand a stream to an auditor, and — the one that matters
/// most here — a deployment that has not set
/// `ORDO_SECURITY_CHECKPOINT_KEY` in its server environment and holds the
/// key somewhere a deployment owner reaches instead. That last case is not
/// hypothetical: the argument for the second key is that it is held by
/// *whoever answers for the deployment*, and a key held only by the process
/// it is meant to keep honest is a weaker version of the guarantee.
///
/// # It refuses far more than it signs, and that is the design
///
/// Everything this prints beyond `SIGNED` comes from
/// `ordo_exec::secevent::checkpoint_scope`, which verifies the stream before
/// it signs and names every state in which a signature would make matters
/// worse. The most important of those is an **already truncated** stream:
/// countersigning a shortened history is the one thing a deployment owner could do
/// here that a verifier could not later undo.
async fn security_checkpoint(flags: Flags) -> Outcome {
    if let Err(e) = flags.only(&[
        "--space",
        "--db",
        "--control-db",
        "--security",
        "--deployment",
    ]) {
        return Outcome::usage(e);
    }
    // The scope, on `verify --deployment`'s rules and with its wording: the
    // deployment's stream belongs to no space, so `--space` does not name it
    // and passing both is a usage error rather than a quiet choice between
    // two different streams.
    let scope = match (flags.has("--deployment"), flags.named_value("--space")) {
        (true, Some(_)) => {
            return Outcome::usage(
                "`--deployment` signs the deployment's own security stream, which belongs to \
                 no space, so `--space` does not apply to it"
                    .to_string(),
            )
        }
        (true, None) => ordo_secevent::Scope::Deployment,
        (false, Some(s)) => ordo_secevent::Scope::Space(SpaceId(s.to_string())),
        (false, None) => {
            return Outcome::usage(
                "`ordo checkpoint --security` needs `--space <spc>` or `--deployment`".to_string(),
            )
        }
    };
    // **A signer that cannot reach its key is an error, never a skip.** The
    // ruling is `Ed25519Signer::from_env`'s and it is restated here because
    // the two halves of this command reach the same conclusion by different
    // routes. For `ordo checkpoint`, unset is a refusal because "a default
    // checkpoint key means every deployment can sign every other's history".
    // For a deployment owner invocation it is also simply what was asked: this
    // command's entire purpose is to sign, so a run that signed nothing and
    // exited 0 would report success for the one thing it was told to do. The
    // scheduled half makes the opposite call for the opposite reason — see
    // `SecurityDrain::start_routed`, where a missing key disables the pass
    // and says so on `/health/deep`, because a background loop that failed
    // every tick forever would be an alert nobody could clear.
    let at = match now() {
        Ok(at) => at,
        Err(e) => return Outcome::failed(e),
    };
    let signer = match ordo_secevent::security_signer_from_env() {
        Ok(s) => s,
        Err(e) => return Outcome::failed(format!("{e}\n")),
    };
    let pool = match connect(&flags).await {
        Ok(p) => p,
        Err(o) => return o,
    };
    let store =
        ordo_exec::secevent::PgSecurityStore::new(pool.clone(), tokio::runtime::Handle::current());
    let key = scope.key().0.clone();
    match ordo_exec::secevent::checkpoint_scope(&store, &scope, &signer, at).await {
        Ok(StreamCheckpointed::Signed(cp)) => Outcome::ok(format!(
            "security  {key}\nSIGNED    checkpoint upto {} · head {} · at {}\nkey       {}\n\
             verify    give this to whoever verifies: {}\n",
            cp.upto,
            cp.head,
            cp.at.0,
            cp.key_id,
            signer.verifier().public_hex(),
        )),
        Ok(StreamCheckpointed::AlreadyAt(upto)) => Outcome::ok(format!(
            "security  {key}\nUNCHANGED the head is already checkpointed at {upto}\n"
        )),
        // Exit 0. An empty stream is not a fault and it is not a refusal:
        // `ordo_secevent::checkpoint` returns `None` for one because a
        // checkpoint over nothing anchors nothing, and a scope that has
        // recorded no decisions is the ordinary state of a healthy space.
        Ok(StreamCheckpointed::EmptyStream) => Outcome::ok(format!(
            "security  {key}\nUNCHANGED this scope has recorded nothing, and a checkpoint over \
             nothing anchors nothing\n"
        )),
        // Exit 3, the verification-failed code, and not 1. Every refusal
        // `checkpoint_scope` returns is a statement that this stream is in a
        // state `ordo verify` would also fail it for — a tamper, a truncation,
        // an unanchored tail, a marker nothing published signed. The deployment owner
        // who typed a signing command has just been handed a verification
        // finding, and the exit code has to be the one their scripts already
        // watch for that.
        Ok(StreamCheckpointed::Refused(why)) => {
            Outcome::tampered(format!("security  {key}\nREFUSED   {why}\n"))
        }
        Err(e) => Outcome::failed(format!("security  {key}\nFAILED    {e}\n")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_report_says_which_log_is_refused_and_why() {
        let state = |state: &str| {
            serde_json::json!({
                "log": "command", "state": state, "lookedAt": 1_800_000_000_u64,
                "setting": "ORDO_CHECKPOINT_EARLIER_PUBKEYS",
            })
        };
        let refused = serde_json::json!({
            "log": "command", "space": "spc_ada", "refused": "refusing to sign: a forged entry",
        });
        let said = key_report(&[state("complete"), refused.clone()]);
        assert_eq!(said.code, 1);
        assert!(said
            .report
            .contains("REFUSED command log of spc_ada: refusing to sign: a forged entry"));
        assert!(!said.report.contains("Keep each key"), "it names no key");

        let needs = serde_json::json!({
            "log": "command", "space": "spc_bea", "keyId": "chk-old", "position": 4,
            "failed": "no witness",
        });
        let said = key_report(&[state("complete"), refused, needs]).report;
        assert!(said.contains("NEEDS   key `chk-old`"), "{said}");
        assert!(said.contains("not signed: no witness"), "{said}");
        assert!(said.contains("Keep each key"), "{said}");

        // Nothing found is clean only when every database was looked at.
        for (rows, code) in [
            (vec![state("complete"), state("fresh")], 0),
            (vec![state("complete"), state("underway")], 1),
            (vec![state("never")], 1),
            (vec![state("complete"), state("stopped")], 1),
            (vec![state("nothingListed"), state("complete")], 0),
            (vec![], 1),
        ] {
            let said = key_report(&rows);
            assert_eq!(said.code, code, "{}", said.report);
            assert_eq!(said.report.contains("CLEAN"), code == 0, "{}", said.report);
        }
        let said = key_report(&[state("nothingListed"), state("nothingListed")]);
        assert_eq!(said.code, 0, "{}", said.report);
        assert!(said.report.contains("no earlier key is listed"));
        assert!(!said.report.contains("CLEAN"), "{}", said.report);
    }
}
