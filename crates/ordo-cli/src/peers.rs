//! `ordo peers key|rotate-key`: this deployment's grantee key, the one it
//! signs with when it calls another deployment's door
//! (`plan-federation-grants.md` G9).
//!
//! `ordo apply` registers the key by itself at the identity service, the
//! first time a file has a `peer` block ([`ensure_registered`]). The owner's
//! token the command already holds does it, so no step is left for a
//! person. A later apply, and every plan, only asks whether it is
//! registered.
//!
//! `ordo peers rotate-key [--overlap-secs <n>]` moves to the next key
//! version and registers it with a statement the server signs with the key
//! registered now: no token is sent, so a stolen one cannot replace the
//! key, and CI needs nobody to sign in. The key it replaces stays accepted
//! at the identity service for the overlap
//! (`ORDO_IDENTITY_GRANTEE_KEY_OVERLAP_SECS`, 3600 by default;
//! `--overlap-secs` asks for less), so no node of this deployment is cut
//! off while it takes the new key up.
//!
//! A token registers the first key only. Rotating the blind-index key
//! rotates the grantee key too, so the command that does it holds both
//! index keys and signs the new grantee key in with the old one
//! (`PeerClient::follow_index_key`). A deployment whose index key changed
//! some other way is refused by `ordo apply` and `ordo peers register-key`
//! ([`reregister`]), naming the home reset.
//!
//! Each goes over the door (`--host`), as the owner. `ordo peers key
//! --direct` is the one exception: it prints the key from the custody
//! `ordo apply --direct` opens (`crate::deployment::direct_peer_client`),
//! for a deployment with no program and no admin yet. Its first apply is
//! `--direct`, which checks the `peer` block and does not register the
//! key, so the identity service's admin registers what this prints
//! (`ordo-identity-service deployment grantee-key <handle> <key>`).

use ordo_host::peer_ops;
use serde_json::{json, Value};

use crate::deployment::{Flags, Outcome};
use crate::wire;

const USAGE: &str = "ordo peers key\n\
     ordo peers register-key\n\
     ordo peers rotate-key [--overlap-secs <n>]\n\
     each takes --host <h> [--token <t> --space <s>]\n\
     ordo peers key --direct [--db <db>] reads this machine's settings instead";

pub async fn run(flags: Flags) -> Outcome {
    let mut flags = flags;
    let Some(sub) = flags.positional.first().cloned() else {
        return Outcome::usage(format!("{USAGE}\n"));
    };
    flags.positional.remove(0);
    if flags.direct {
        // Only `key` routes here (`crate::direct::policy`).
        if let Err(e) = flags.only(&["--db"]) {
            return Outcome::usage(format!("{e}\n{USAGE}\n"));
        }
        return direct_status(&flags).await;
    }
    if let Err(e) = flags.only(&["--host", "--token", "--space", "--overlap-secs"]) {
        return Outcome::usage(format!("{e}\n{USAGE}\n"));
    }
    match sub.as_str() {
        "key" => status(&flags).await,
        "register-key" => register(&flags).await,
        "rotate-key" => rotate(&flags).await,
        other => Outcome::usage(format!(
            "unknown `ordo peers` subcommand `{other}`; there are `key`, `register-key` and `rotate-key`\n\
             {USAGE}\n"
        )),
    }
}

fn host(flags: &Flags) -> Result<wire::Host, Outcome> {
    match wire::requested(flags) {
        Some(Ok(h)) => Ok(h),
        Some(Err(e)) => Err(Outcome::usage(e)),
        None => Err(Outcome::usage(format!(
            "`ordo peers` talks to the deployment's door: `--host <h>` or {} is required\n",
            wire::HOST_ENV
        ))),
    }
}

async fn status(flags: &Flags) -> Outcome {
    let host = match host(flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    match wire::door_op(&host, flags, peer_ops::KEY_STATUS, json!({}), false).await {
        Ok(row) => Outcome::ok(render("grantee key", &row)),
        Err(o) => o,
    }
}

/// The key as `ordo apply --direct` signs with it, from the same client,
/// and the identity service's admin command that registers it. Whether the
/// service holds it is not shown: only the service can say, and this
/// machine holds no token to ask it with.
async fn direct_status(flags: &Flags) -> Outcome {
    let pool = match crate::deployment::connect(flags).await {
        Ok(p) => p,
        Err(o) => return o,
    };
    let client = match crate::deployment::direct_peer_client(flags, &pool).await {
        Ok(c) => c,
        Err(o) => return o,
    };
    let Some(handle) = client.handle() else {
        return Outcome::failed(
            "REFUSED  the identity service settings are not complete, so this deployment has \
             no handle there. Fix: set ORDO_IDENTITY_URL and ORDO_IDENTITY_DEPLOYMENT as the \
             host has them\n"
                .into(),
        );
    };
    let key = client.public_key();
    Outcome::ok(format!(
        "grantee key\n  handle      {handle}\n  version     v{}\n  public key  {key}\n\
         register it at the identity service, as its admin:\n  \
         ordo-identity-service deployment grantee-key {handle} {key}\n",
        client.key_version()
    ))
}

/// Register the key this deployment derives now, whether or not a `peer`
/// block is in play. The first key only: one the service already holds is
/// replaced by `rotate-key`, or by the identity service's own admin.
async fn register(flags: &Flags) -> Outcome {
    let host = match host(flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    match reregister(&host, flags).await {
        Ok(Some(line)) => Outcome::ok(line),
        Ok(None) => Outcome::ok("peer key    already registered at the identity service\n".into()),
        Err(o) => o,
    }
}

async fn rotate(flags: &Flags) -> Outcome {
    let host = match host(flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    let overlap = match flags.named_value("--overlap-secs") {
        None => None,
        Some(v) => match v.parse::<u64>() {
            Ok(n) => Some(n),
            Err(_) => {
                return Outcome::usage(
                    "`--overlap-secs` is a whole number of seconds: how long the key this \
                     replaces stays accepted. Leave it out for the identity service's \
                     default\n"
                        .into(),
                )
            }
        },
    };
    // No identity token: the server signs the rotation with the key
    // registered now.
    let mut params = json!({});
    if let Some(o) = overlap {
        params["overlapSecs"] = json!(o);
    }
    match wire::door_op(&host, flags, peer_ops::ROTATE_KEY, params, true).await {
        Ok(row) => {
            let mut out = render("rotated", &row);
            out.push_str(&format!(
                "old key     {} stays accepted for the overlap, then is refused\n",
                short(
                    ordo_identity::peer_token::renamed_field(
                        &row,
                        ordo_identity::peer_token::FIELD_PREVIOUS_KEY,
                        ordo_identity::peer_token::OLD_FIELD_PREVIOUS_KEY,
                    )
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("?")
                )
            ));
            Outcome::ok(out)
        }
        Err(o) => o,
    }
}

fn short(key: &str) -> &str {
    &key[..key.len().min(8)]
}

fn render(what: &str, row: &Value) -> String {
    format!(
        "{what}\n  handle      {}\n  version     v{}\n  public key  {}\n  registered  {}\n",
        row["handle"].as_str().unwrap_or("?"),
        row["version"].as_u64().unwrap_or(0),
        key_of(row).unwrap_or("?"),
        if row["registered"].as_bool() == Some(true) {
            "yes"
        } else {
            "no"
        }
    )
}

/// Register the grantee key at the identity service when the file has a
/// `peer` block and the key is not registered, with the token this command
/// already holds. Returns the line to print, or the refusal. Nothing
/// happens when it is registered, so a second apply does nothing.
pub(crate) async fn ensure_registered(
    host: &wire::Host,
    flags: &Flags,
) -> Result<Option<String>, Outcome> {
    reregister(host, flags).await
}

/// Register the grantee key this deployment derives now, with the token
/// this command holds, when the service does not hold exactly it. When the
/// service holds another key (the index key changed without the old key
/// signing the new one), the door op refuses, naming the home reset.
pub(crate) async fn reregister(
    host: &wire::Host,
    flags: &Flags,
) -> Result<Option<String>, Outcome> {
    let status = wire::door_op(host, flags, peer_ops::KEY_STATUS, json!({}), false).await?;
    if status["registered"].as_bool() == Some(true) {
        return Ok(None);
    }
    let token = wire::token(flags).await.map_err(Outcome::usage)?;
    let row = wire::door_op(
        host,
        flags,
        peer_ops::REGISTER_KEY,
        json!({ "token": token }),
        true,
    )
    .await?;
    let version = row["version"].as_u64().unwrap_or(0);
    let key = short(key_of(&row).unwrap_or("?"));
    Ok(Some(format!(
        "peer key    registered grantee key v{version} ({key}) at the identity service\n"
    )))
}

/// The grantee key an answer names: `granteeKey`, or `consumerKey`, its
/// name before "consumer" became "grantee" (owner, 2026-12-12), from a
/// deployment on the release before.
fn key_of(row: &serde_json::Value) -> Option<&str> {
    ordo_identity::peer_token::renamed_field(
        row,
        ordo_identity::peer_token::CLAIM_NEW_KEY,
        ordo_identity::peer_token::OLD_CLAIM_NEW_KEY,
    )
    .and_then(serde_json::Value::as_str)
}
