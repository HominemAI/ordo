//! What one Ordo deployment uses of another's ops, and what each side
//! keeps about the other (`plan-federation-grants.md` 4, steps G4 and G10).
//!
//! The grantee's file lists the granter's ops it calls:
//!
//! ```text
//! peer notes {
//!   std.notes.list
//!   addComment
//! }
//! ```
//!
//! # The granter keeps nothing about a grantee
//!
//! Owner, 2026-11-30, `federation-build-5-choices-from-steps` ask 29: *"A
//! should send its changes, and B can do the logic of knowing if something
//! is broken."* Deployments evolve and roll back on their own, so the
//! granter records no use. What it has is its own grants:
//!
//! - [`GRANT`] answers the calling grantee its expanded grants for the
//!   serving version, each granted op's `op`, `kind` and `params`, the
//!   granter's version and its Ordo release. It is live-capable: a grantee
//!   follows it with `?live=1`, and the granter's activation of a version
//!   pushes a fresh answer (`peer_watch`).
//! - At the granter's plan and apply, [`losses`] names each op the new
//!   version removes or stops granting that the serving version granted to
//!   a grantee ("removes addEntry, granted to note_viewer"). A warning:
//!   the granter's own apply goes on (owner question, G4 report).
//!
//! # The grantee does the logic
//!
//! - At its apply ([`check_uses`]): for each `peer` block, read the
//!   granter's grant ([`GRANT`], as itself, through [`crate::peer_client`])
//!   and refuse, naming the peer and the op, each listed op the granter does
//!   not grant.
//! - Between applies (`crate::peer_watch`): one live subscription per peer
//!   a served version names. Each answer is compared with the peer ops of
//!   every version a tenant is served ([`breaks`]) and kept in
//!   [`GRANTERS_TABLE`] ([`keep_granter`]), where the apply, the console and
//!   the release check read it ([`granters`]).
//!
//! [`REGISTER_KEY`] is the grantee's: it registers this deployment's
//! grantee key at the identity service with a token for its own admin.
//! `ordo apply` calls it by itself before the first apply of a file with a
//! `peer` block, and not again once [`KEY_STATUS`] says the key is
//! registered. The token sets the first key only. [`ROTATE_KEY`] moves to
//! the next key version ([`crate::peer_key`]) with no token: the key
//! registered now signs the next one in, and stays accepted for an
//! overlap.
//!
//! The ops themselves, their specs and the state they run on, are
//! operations: they stay in the host (`peer_ops`), which re-exports this
//! module.
//!
//! An upgraded granter may still have the table `$peeruses` from the use
//! record this replaced. Nothing reads or writes it; it is left in place,
//! so no data is dropped by an upgrade.

use std::collections::{BTreeMap, BTreeSet};

use ordo_exec::{sql_lit, Pool, PoolError};

use crate::grantee_grants::{client_env, tied_client, Expanded};
use crate::peer_client::{GranterGrant, PeerClient};

/// The granter's grant for the calling grantee, and each granted op's
/// shape. A read, live-capable.
pub const GRANT: &str = "std.peer.grant";
/// Register this deployment's grantee key at the identity service, with a
/// token for this deployment's own admin. A write, the deployment owner's.
pub const REGISTER_KEY: &str = "std.peer.registerKey";

/// Rotate the grantee key: the next label version, registered at the
/// identity service with a statement signed by the key registered now, so
/// it takes no token; the old key stays accepted there for an overlap. A
/// write, the deployment owner's.
pub const ROTATE_KEY: &str = "std.peer.rotateKey";
/// Which grantee key this deployment signs with, and whether the identity
/// service was given it. A read, the deployment owner's.
pub const KEY_STATUS: &str = "std.peer.keyStatus";

/// The use record's op, from before G10: a grantee on Ordo 0.5.x calls it
/// at its apply and refuses the apply when it fails. Kept for one release
/// so such a grantee still applies against this granter: it is accepted,
/// stores nothing, and answers the shape it had. The release after the one
/// that removed the use record drops it.
pub const RECORD_USE: &str = "std.peer.recordUse";

/// The grantee's half of letting a calling space in: a signed-in owner of
/// a space here asks the granter to let this space in to a space there
/// (`plan-federation-service-spaces.md` I5). 1 call to the granter's
/// `std.space.setGrantee`; nothing is stored here. It runs in the space
/// the person is in, not the deployment's own, and is the owner's of it.
pub const SET_GRANTEE: &str = "std.peer.setGrantee";

ordo_api::op_enum! {
    /// This module's ops, in the order of the host's `peer_ops::specs`. The
    /// host matches on it with no catch-all, so an op with no spec or no arm
    /// does not compile.
    pub enum PeerOp {
        Grant => GRANT,
        RecordUse => RECORD_USE,
        RegisterKey => REGISTER_KEY,
        RotateKey => ROTATE_KEY,
        SetGrantee => SET_GRANTEE,
        KeyStatus => KEY_STATUS,
    }
}

/// Every op of this module.
pub const OPS: [&str; 6] = PeerOp::NAMES;
/// The ops another deployment calls, as itself.
pub const GRANTEE_OPS: [&str; 2] = [GRANT, RECORD_USE];

/// On the grantee: what each granter answered last, and what that breaks
/// here, one row per peer.
pub const GRANTERS_TABLE: &str = "$peergranters";

const GRANTERS_DDL: &str = r#"CREATE TABLE IF NOT EXISTS "$peergranters" (
  "peer"        text   PRIMARY KEY,
  "handle"      text   NOT NULL,
  "version"     text   NOT NULL,
  "release"     text   NOT NULL,
  "recorded_at" bigint NOT NULL
)"#;

/// The columns the live subscription added (G10): the ops granted, what
/// they break here, when a node last heard the granter, and what keeps it
/// from being heard.
const GRANTERS_COLUMNS: &str = r#"ALTER TABLE "$peergranters"
  ADD COLUMN IF NOT EXISTS "granted" text NOT NULL DEFAULT '[]',
  ADD COLUMN IF NOT EXISTS "breaks" text NOT NULL DEFAULT '[]',
  ADD COLUMN IF NOT EXISTS "checked_at" bigint NOT NULL DEFAULT 0,
  ADD COLUMN IF NOT EXISTS "refused" text,
  ADD COLUMN IF NOT EXISTS "trouble" text"#;

/// The name [`GRANTERS_TABLE`] had before the word "holder" was retired
/// (owner, 2026-12-10). A deployment on an older `bleeding` kept its rows
/// there.
pub const OLD_GRANTERS_TABLE: &str = "$peerholders";

/// Carry a table under [`OLD_GRANTERS_TABLE`] over to [`GRANTERS_TABLE`],
/// rows and all, when only the old one exists. Idempotent: with the new
/// table there, or no old one, it does nothing. Ruled 2026-12-10; dropped
/// once no deployment can hold the old name.
const GRANTERS_CARRY_OVER: &str = r#"DO $do$ BEGIN
  IF to_regclass('"$peerholders"') IS NOT NULL
     AND to_regclass('"$peergranters"') IS NULL THEN
    ALTER TABLE "$peerholders" RENAME TO "$peergranters";
  END IF;
END $do$"#;

/// Make [`GRANTERS_TABLE`] and its columns, carrying over a table under
/// its old name first. Run when a write finds either missing, so a steady
/// write runs no DDL.
pub async fn ensure_granters(pool: &Pool) -> Result<(), PoolError> {
    pool.rows(GRANTERS_CARRY_OVER).await?;
    pool.rows(GRANTERS_DDL).await?;
    pool.rows(GRANTERS_COLUMNS).await?;
    Ok(())
}

/// Run `sql`, making the table first when it is missing or older.
async fn write_granters(pool: &Pool, sql: &str) -> Result<(), PoolError> {
    match pool.rows(sql).await {
        Err(e) if e.is_missing_table() || e.is_missing_column() => {
            ensure_granters(pool).await?;
            pool.rows(sql).await.map(|_| ())
        }
        other => other.map(|_| ()),
    }
}

/// The apply's refusal class for a `peer` block the granter does not back.
pub const NOT_GRANTED: &str = "peer_op_not_granted";
/// The apply's refusal class for a granter that could not be asked.
pub const UNREACHABLE: &str = "peer_unreachable";

// ── what the grantee keeps about each granter ─────────────────────────────

/// One op a granter no longer grants that versions served here call.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Break {
    pub op: String,
    /// The served versions that call it, sorted.
    pub versions: Vec<String>,
}

/// What one granter answered last, and what it breaks here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GranterSeen {
    /// The `peer` block's nickname.
    pub peer: String,
    /// The granter's handle at the identity service.
    pub handle: String,
    /// The version the granter serves.
    pub version: String,
    /// The Ordo release the granter runs.
    pub release: String,
    /// Every op the granter grants this deployment, sorted.
    pub granted: Vec<String>,
    /// What that breaks in the versions served here, by op.
    pub breaks: Vec<Break>,
    /// When the answer last changed, unix seconds.
    pub recorded_at: u64,
    /// When a node of this deployment last heard the granter, unix seconds.
    pub checked_at: u64,
    /// The granter refused this deployment its grant, in its words: nothing
    /// is granted, so every op called breaks. Part of its answer.
    pub refused: Option<String>,
    /// What keeps this deployment from following the granter that waiting
    /// does not fix: a missing setting, a granter whose release cannot send
    /// its grant live. Kept by the live subscription alone
    /// ([`keep_trouble`]), and cleared when it hears the granter again.
    pub trouble: Option<String>,
}

impl GranterSeen {
    /// What a granter's answer says, compared with `served`: each served
    /// version and the peer ops it calls ([`calls_of`]). `heard_at` is when
    /// the answer came. The same answer and the same served set make the
    /// same value on every node. A refusal grants nothing, so every op
    /// called breaks, and says why.
    pub fn from_answer(
        peer: &str,
        handle: &str,
        answer: &GranterGrant,
        served: &[(String, Vec<ordo_schema::PeerUses>)],
        heard_at: u64,
    ) -> GranterSeen {
        let granted: BTreeSet<&str> = answer.granted();
        GranterSeen {
            peer: peer.to_string(),
            handle: handle.to_string(),
            version: answer.version.clone().unwrap_or_default(),
            release: answer.release.clone().unwrap_or_default(),
            granted: granted.iter().map(|s| s.to_string()).collect(),
            breaks: breaks(&granted, peer, served),
            recorded_at: heard_at,
            checked_at: heard_at,
            refused: answer.refused.clone(),
            trouble: None,
        }
    }

    /// The lines a plan, an apply and the log show: what it serves, each
    /// break, and what keeps it from being heard.
    pub fn notes(&self) -> Vec<String> {
        let mut out = vec![format!("peer        {}", self.serves_line())];
        for line in self.break_lines() {
            out.push(format!("warning     {line}"));
        }
        if let Some(why) = &self.refused {
            out.push(format!(
                "warning     peer {}: it grants this deployment nothing: {why}",
                self.peer
            ));
        }
        if let Some(t) = &self.trouble {
            out.push(format!("warning     peer {}: not followed: {t}", self.peer));
        }
        out
    }

    /// "notes serves 0.2.1 (Ordo 0.5.1)".
    pub fn serves_line(&self) -> String {
        let version = if self.version.is_empty() {
            "no version yet"
        } else {
            self.version.as_str()
        };
        if self.release.is_empty() {
            format!("{} serves {version}", self.peer)
        } else {
            format!("{} serves {version} (Ordo {})", self.peer, self.release)
        }
    }

    /// One line per break, for a person.
    pub fn break_lines(&self) -> Vec<String> {
        self.breaks
            .iter()
            .map(|b| {
                format!(
                    "peer {}: `{}` is no longer granted to this deployment, and version(s) {} \
                     served here call it, so their calls are refused. Fix: apply a version \
                     without `{}` and move those tenants to it, or ask that deployment's owner \
                     to grant it again",
                    self.peer,
                    b.op,
                    b.versions.join(", "),
                    b.op
                )
            })
            .collect()
    }
}

/// **What a granter's grants break here**: each op a served version calls on
/// `peer` that `granted` does not hold, with the versions that call it.
/// Sorted by op, then version, so every node computes the same list.
pub fn breaks(
    granted: &BTreeSet<&str>,
    peer: &str,
    served: &[(String, Vec<ordo_schema::PeerUses>)],
) -> Vec<Break> {
    let mut by_op: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (version, uses) in served {
        for u in uses.iter().filter(|u| u.name == peer) {
            for op in &u.ops {
                if !granted.contains(op.as_str()) {
                    by_op.entry(op).or_default().insert(version);
                }
            }
        }
    }
    by_op
        .into_iter()
        .map(|(op, versions)| Break {
            op: op.to_string(),
            versions: versions.into_iter().map(str::to_string).collect(),
        })
        .collect()
}

fn breaks_json(b: &[Break]) -> String {
    serde_json::Value::Array(
        b.iter()
            .map(|b| serde_json::json!({ "op": b.op, "versions": b.versions }))
            .collect(),
    )
    .to_string()
}

fn breaks_from(text: &str) -> Vec<Break> {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|b| {
            Some(Break {
                op: b["op"].as_str()?.to_string(),
                versions: b["versions"]
                    .as_array()?
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect(),
            })
        })
        .collect()
}

/// Keep what `seen` says, replacing the peer's row, unless the row holds
/// an answer heard later (`checked_at`): 2 nodes, or a node and an apply,
/// that heard the granter at different times leave the later answer
/// whichever writes last. The answer's time moves only when what it says
/// changed, so 2 nodes writing the same answer leave the same row.
pub async fn keep_granter(pool: &Pool, seen: &GranterSeen) -> Result<(), PoolError> {
    let granted = serde_json::to_string(&seen.granted).unwrap_or_else(|_| "[]".into());
    let refused = seen.refused.as_deref().map(sql_lit);
    write_granters(
        pool,
        &format!(
            r#"INSERT INTO "$peergranters" AS h ("peer", "handle", "version", "release",
             "granted", "breaks", "recorded_at", "checked_at", "refused")
           VALUES ({p}, {h}, {v}, {r}, {g}, {b}, {at}, {checked}, {t})
           ON CONFLICT ("peer") DO UPDATE SET "handle" = EXCLUDED."handle",
             "version" = EXCLUDED."version", "release" = EXCLUDED."release",
             "granted" = EXCLUDED."granted", "breaks" = EXCLUDED."breaks",
             "refused" = EXCLUDED."refused",
             "recorded_at" = CASE
               WHEN (h."handle", h."version", h."release", h."granted", h."breaks", h."refused")
                  IS DISTINCT FROM (EXCLUDED."handle", EXCLUDED."version", EXCLUDED."release",
                                    EXCLUDED."granted", EXCLUDED."breaks", EXCLUDED."refused")
               THEN EXCLUDED."recorded_at" ELSE h."recorded_at" END,
             "checked_at" = EXCLUDED."checked_at"
           WHERE EXCLUDED."checked_at" >= h."checked_at""#,
            p = sql_lit(&seen.peer),
            h = sql_lit(&seen.handle),
            v = sql_lit(&seen.version),
            r = sql_lit(&seen.release),
            g = sql_lit(&granted),
            b = sql_lit(&breaks_json(&seen.breaks)),
            at = seen.recorded_at,
            checked = seen.checked_at,
            t = refused.unwrap_or_else(|| "NULL".into()),
        ),
    )
    .await
}

/// Keep what keeps `peer` from being heard (a missing setting, a granter
/// whose release cannot send its grant live), or clear it with `None`.
/// The rest of its row stays as last heard; a peer never heard gets a row
/// with nothing known but this.
pub async fn keep_trouble(
    pool: &Pool,
    peer: &str,
    handle: &str,
    trouble: Option<&str>,
    at: u64,
) -> Result<(), PoolError> {
    let t = trouble.map(sql_lit).unwrap_or_else(|| "NULL".into());
    write_granters(
        pool,
        &format!(
            r#"INSERT INTO "$peergranters" AS h ("peer", "handle", "version", "release",
             "recorded_at", "trouble")
           VALUES ({p}, {h}, '', '', {at}, {t})
           ON CONFLICT ("peer") DO UPDATE SET "trouble" = EXCLUDED."trouble",
             "recorded_at" = CASE WHEN h."trouble" IS DISTINCT FROM EXCLUDED."trouble"
               THEN EXCLUDED."recorded_at" ELSE h."recorded_at" END"#,
            p = sql_lit(peer),
            h = sql_lit(handle),
        ),
    )
    .await
}

/// Forget every granter but `kept`: a peer no served version names any more
/// is no longer linked, and its row would show a stale break.
pub async fn forget_granters_but(pool: &Pool, kept: &BTreeSet<String>) -> Result<(), PoolError> {
    let sql = if kept.is_empty() {
        r#"DELETE FROM "$peergranters""#.to_string()
    } else {
        let list: Vec<String> = kept.iter().map(|p| sql_lit(p)).collect();
        format!(
            r#"DELETE FROM "$peergranters" WHERE "peer" NOT IN ({})"#,
            list.join(", ")
        )
    };
    match pool.rows(&sql).await {
        Err(e) if e.is_missing_table() => Ok(()),
        other => other.map(|_| ()),
    }
}

/// Every granter this grantee has heard, by peer. None before the first.
/// A table from before the live subscription reads with no grants and no
/// breaks.
pub async fn granters(pool: &Pool) -> Result<Vec<GranterSeen>, PoolError> {
    let read = |extra: &str| {
        format!(
            r#"SELECT "peer", "handle", "version", "release", "recorded_at"::text, {extra}
               FROM "$peergranters" ORDER BY "peer""#
        )
    };
    let rows = match pool
        .rows(&read(
            r#""granted", "breaks", "checked_at"::text, "refused", "trouble""#,
        ))
        .await
    {
        Ok(rows) => rows,
        Err(e) if e.is_missing_table() => return Ok(Vec::new()),
        Err(e) if e.is_missing_column() => pool.rows(&read("'[]', '[]', '0', NULL, NULL")).await?,
        Err(e) => return Err(e),
    };
    Ok(rows
        .into_iter()
        .filter_map(|r| {
            let mut it = r.into_iter();
            let peer = it.next()??;
            let handle = it.next()??;
            let version = it.next()??;
            let release = it.next()??;
            let recorded_at = it.next()??.parse().ok()?;
            let granted =
                serde_json::from_str(&it.next().flatten().unwrap_or_default()).unwrap_or_default();
            let breaks = breaks_from(&it.next().flatten().unwrap_or_default());
            let checked_at = it
                .next()
                .flatten()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let refused = it.next().flatten();
            let trouble = it.next().flatten();
            Some(GranterSeen {
                peer,
                handle,
                version,
                release,
                granted,
                breaks,
                recorded_at,
                checked_at,
                refused,
                trouble,
            })
        })
        .collect())
}

// ── the linked deployments, for a person ──────────────────────────────────

/// **The deployments linked to this one** (owner, 2026-11-30, ask 30):
/// each granter it calls, with the version it serves and what that breaks
/// here, and each grant the serving version gives, with the grantee tied
/// to it. A granter learns nothing of a grantee's version, so a grantee
/// is shown by its grant.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Linked {
    pub granters: Vec<GranterSeen>,
    /// Each grant of the serving version, and the grantee's handle when
    /// `ORDO_GRANTEE_<NAME>_CLIENT` ties one.
    pub grants: Vec<(Expanded, Option<String>)>,
}

impl Linked {
    /// Read both from the control database: the granters as last heard,
    /// the grants of the version `active` names.
    pub async fn read(
        pool: &Pool,
        active: Option<&str>,
        var: &(dyn Fn(&str) -> Option<String> + Sync),
    ) -> Result<Linked, PoolError> {
        let grants = match active {
            Some(v) => crate::grantee_grants::stored(pool, v).await?,
            None => Vec::new(),
        };
        Ok(Linked {
            granters: granters(pool).await?,
            grants: grants
                .into_iter()
                .map(|g| {
                    let tied = (!g.provider)
                        .then(|| tied_client(&g.name, var).ok().flatten())
                        .flatten();
                    (g, tied)
                })
                .collect(),
        })
    }

    /// The lines `ordo deploys` prints. Empty when nothing is linked.
    pub fn lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        for h in &self.granters {
            out.push(format!("  peer      {}", h.serves_line()));
            for b in &h.breaks {
                out.push(format!(
                    "            BREAKS {}: no longer granted, called by version(s) {}",
                    b.op,
                    b.versions.join(", ")
                ));
            }
            if let Some(why) = &h.refused {
                out.push(format!("            REFUSED: grants nothing here: {why}"));
            }
            if let Some(t) = &h.trouble {
                out.push(format!("            NOT FOLLOWED: {t}"));
            }
        }
        for (g, tied) in &self.grants {
            let to = match (g.provider, tied) {
                (true, _) => "every deployment it vouches for".to_string(),
                (false, Some(id)) => format!("grantee `{id}`"),
                (false, None) => format!("no grantee: {} is not set", client_env(&g.name)),
            };
            let with = g.comes_with_as_itself();
            let ops: Vec<String> = g
                .ops
                .iter()
                .map(|op| {
                    if with.contains(&op.as_str()) {
                        format!("{op} ({})", crate::grantee_grants::COMES_WITH_AS_ITSELF)
                    } else {
                        op.clone()
                    }
                })
                .collect();
            out.push(format!(
                "  grant     {} to {to}: {}",
                g.header(),
                ops.join(", ")
            ));
        }
        out
    }

    /// The field `std.deployment.versions` answers.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            // As `ordo deploys` prints them.
            "lines": self.lines(),
            "granters": self.granters.iter().map(|h| serde_json::json!({
                "peer": h.peer,
                "handle": h.handle,
                "version": h.version,
                "release": h.release,
                "granted": h.granted,
                "breaks": h.breaks.iter().map(|b| serde_json::json!({
                    "op": b.op,
                    "versions": b.versions,
                })).collect::<Vec<_>>(),
                "changedAt": h.recorded_at,
                "heardAt": h.checked_at,
                "refused": h.refused,
                "trouble": h.trouble,
            })).collect::<Vec<_>>(),
            "grants": self.grants.iter().map(|(g, tied)| serde_json::json!({
                "grant": g.name,
                "provider": g.provider,
                "asItself": g.as_itself,
                "grantee": tied,
                "ops": g.ops,
                "comesWithAsItself": g.comes_with_as_itself(),
            })).collect::<Vec<_>>(),
        })
    }
}

// ── the ops a version calls ───────────────────────────────────────────────

/// **The granters' ops a version calls**, by peer: each `peer` block's ops,
/// and for each external from a peer the op it reads (`std.<table>.list`,
/// or the op its `peer` block names like the table), as if the block
/// listed it. What the apply checks and what the live subscription
/// compares, so both hold a version to the same list.
pub fn calls_of(schema: &ordo_schema::Schema) -> Vec<ordo_schema::PeerUses> {
    let mut uses = schema.peer_uses.clone();
    for e in &schema.externals {
        let Some(src) = &e.external else { continue };
        let Some(p) = &src.peer else { continue };
        let op = p.op.clone();
        match uses.iter_mut().find(|u| u.name == p.name) {
            Some(u) if u.ops.contains(&op) => {}
            Some(u) => u.ops.push(op),
            None => uses.push(ordo_schema::PeerUses {
                name: p.name.clone(),
                ops: vec![op],
            }),
        }
    }
    uses
}

// ── the granter's own warnings ─────────────────────────────────────────────

/// Is the grant named `grant` tied to `grantee`, a handle at the identity
/// service, by `ORDO_GRANTEE_<NAME>_CLIENT`? The one reading of that
/// setting outside the door: the door decides by it too.
pub fn tied_to(grant: &str, grantee: &str, var: &dyn Fn(&str) -> Option<String>) -> bool {
    tied_client(grant, var)
        .ok()
        .flatten()
        .is_some_and(|id| id == grantee)
}

/// **What a granter's change takes from its grantees**, from its own
/// grants alone (owner, 2026-11-30, ask 32): each op a grant of the serving
/// version opens that the new version removes, or keeps and no longer
/// grants under that grant. Named with the grant and, when
/// `ORDO_GRANTEE_<NAME>_CLIENT` ties one, the grantee's handle. `new` and
/// `serving` are the expanded grants of the version being applied and the
/// one serving; `ops` are the new version's own ops. Warnings: the apply
/// goes on, and the grantee's calls are refused by name from the
/// activation.
pub fn losses(
    new: &[Expanded],
    serving: &[Expanded],
    ops: &[String],
    var: &dyn Fn(&str) -> Option<String>,
) -> Vec<String> {
    let mut out = Vec::new();
    for was in serving {
        let now = new
            .iter()
            .find(|g| g.provider == was.provider && g.name == was.name);
        let to = if was.provider {
            format!("every deployment `{}` vouches for", was.name)
        } else {
            match tied_client(&was.name, var).ok().flatten() {
                Some(id) => format!("{} (grantee `{id}`)", was.name),
                None => was.name.clone(),
            }
        };
        for op in &was.ops {
            if now.is_some_and(|g| g.ops.contains(op)) {
                continue;
            }
            let what = if ops.iter().any(|o| o == op) {
                format!("stops granting {op}")
            } else {
                format!("removes {op}")
            };
            let fix = match now {
                Some(g) => format!("keep `{op}` in `{}`", g.header()),
                None => format!("keep `{}`", was.header()),
            };
            out.push(format!(
                "warning     {what}, granted to {to} by the serving version. From this \
                 version's activation its calls to {op} are refused by name. This apply goes \
                 on. Tell that deployment's owner first, or {fix}"
            ));
        }
    }
    out
}

// ── at the grantee's apply ───────────────────────────────────────────────

/// What [`check_uses`] found.
#[derive(Debug, Clone, Default)]
pub struct UsesCheck {
    /// One line per refusal, leading with its class and ending with the
    /// fix.
    pub refusals: Vec<String>,
    /// What the plan shows: each granter's ops and how each is granted.
    pub notes: Vec<String>,
    /// What each granter answered, by peer, with its handle: the apply
    /// keeps it ([`keep_granter`]) and shows what it serves.
    pub answers: Vec<(String, String, GranterGrant)>,
}

/// Check each `peer` block of a program against its granter. With no
/// client, every block is refused, naming the settings.
pub async fn check_uses(client: Option<&PeerClient>, uses: &[ordo_schema::PeerUses]) -> UsesCheck {
    let mut out = UsesCheck::default();
    if uses.is_empty() {
        return out;
    }
    let Some(client) = client else {
        for u in uses {
            out.refusals.push(format!(
                "{UNREACHABLE} in `peer {}`: this deployment has no client for another \
                 deployment's door, so the granter's grant cannot be checked and the version \
                 is not stored. Fix: set ORDO_IDENTITY_URL and ORDO_IDENTITY_ORIGIN, so it \
                 can ask the identity service for a token, and restart",
                u.name
            ));
        }
        return out;
    };
    for u in uses {
        let grant = match client.grant(&u.name).await {
            Ok(g) => g,
            Err(e) => {
                out.refusals.push(format!(
                    "{UNREACHABLE} in `peer {}`: its grant could not be read. {e}",
                    u.name
                ));
                continue;
            }
        };
        let granted = grant.granted();
        let me = client.handle().unwrap_or("this deployment").to_string();
        let mut shown = Vec::new();
        for op in &u.ops {
            if !granted.contains(op.as_str()) {
                out.refusals.push(format!(
                    "{NOT_GRANTED} in `peer {}`: `{op}` is not granted to this deployment \
                     (`{me}`) by that deployment's file. Fix: its owner adds `{op}` to the \
                     grant tied to `{me}`, or remove the line `{op}` here",
                    u.name
                ));
                continue;
            }
            let how: Vec<String> = grant
                .grants_of(op)
                .iter()
                .map(|g| {
                    if crate::grantee_grants::GRANTABLE_PLATFORM_OPS.contains(&op.as_str()) {
                        // The granter answers it for a person only, whatever
                        // the grant says (`peer_door::decide`).
                        format!("{} (on behalf of a person)", g.header())
                    } else if g.as_itself {
                        format!("{} (as itself or on behalf)", g.header())
                    } else {
                        format!("{} (on behalf of a person)", g.header())
                    }
                })
                .collect();
            let kind = grant
                .shape(op)
                .and_then(|s| s["kind"].as_str())
                .unwrap_or("op");
            shown.push(format!("{op} ({kind}, {})", how.join(", ")));
        }
        if !shown.is_empty() {
            out.notes.push(format!(
                "peer        {}: {} op(s) granted: {}",
                u.name,
                shown.len(),
                shown.join("; ")
            ));
        }
        let handle = client
            .granter(&u.name)
            .map(|h| h.handle)
            .unwrap_or_else(|_| u.name.clone());
        out.answers.push((u.name.clone(), handle, grant));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(name: &str, provider: bool, ops: &[&str]) -> Expanded {
        Expanded {
            name: name.into(),
            provider,
            as_itself: false,
            ops: ops.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn uses(peer: &str, ops: &[&str]) -> ordo_schema::PeerUses {
        ordo_schema::PeerUses {
            name: peer.into(),
            ops: ops.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// The setting's name before "consumer" became "grantee" (owner,
    /// 2026-12-12) ties a grant when the new one is unset; 2 different ids
    /// tie nothing (the plan and the apply refuse them by name).
    #[test]
    fn the_setting_s_earlier_name_still_ties_a_grant() {
        let old_name = crate::grantee_grants::old_client_env("note_viewer");
        let old = |k: &str| (k == old_name).then(|| "viewer".to_string());
        assert!(tied_to("note_viewer", "viewer", &old));
        let new_name = client_env("note_viewer");
        let both = |k: &str| {
            if k == new_name {
                Some("viewer".to_string())
            } else {
                (k == old_name).then(|| "other".to_string())
            }
        };
        assert!(!tied_to("note_viewer", "viewer", &both));
    }

    #[test]
    fn a_removal_is_named_from_the_granters_own_grants() {
        let var = |k: &str| (k == client_env("note_viewer")).then(|| "viewer".to_string());
        let serving = [grant(
            "note_viewer",
            false,
            &["std.notes.list", "archiveNote", "addEntry"],
        )];
        let ops = [
            "std.notes.list".to_string(),
            "archiveNote".to_string(),
            "addEntry".to_string(),
        ];
        assert!(losses(&serving, &serving, &ops, &var).is_empty());

        // addEntry gone from the program; archiveNote kept, not granted.
        let new = [grant("note_viewer", false, &["std.notes.list"])];
        let w = losses(&new, &serving, &ops[..2], &var);
        assert_eq!(w.len(), 2, "{w:?}");
        assert!(
            w[0].contains("stops granting archiveNote, granted to note_viewer (grantee `viewer`)"),
            "{}",
            w[0]
        );
        assert!(
            w[0].contains("keep `archiveNote` in `grant note_viewer`"),
            "{}",
            w[0]
        );
        assert!(
            w[1].contains("removes addEntry, granted to note_viewer"),
            "{}",
            w[1]
        );

        // The grant gone: each op named, the fix keeps the grant.
        let w = losses(&[], &serving, &ops, &|_| None);
        assert_eq!(w.len(), 3, "{w:?}");
        assert!(w[0].contains("keep `grant note_viewer`"), "{}", w[0]);
        assert!(!w[0].contains("grantee `"), "{}", w[0]);

        // A provider grant is named as such.
        let provider = [grant("ids", true, &["std.notes.list"])];
        let w = losses(&[], &provider, &ops, &|_| None);
        assert!(
            w[0].contains("granted to every deployment `ids` vouches for"),
            "{}",
            w[0]
        );
    }

    #[test]
    fn breaks_are_found_in_every_served_version() {
        // 3 versions served here: 0.1.0 calls addEntry, 0.2.0 calls
        // addEntry and archiveNote, 0.3.0 calls neither.
        let served = vec![
            ("0.3.0".to_string(), vec![uses("notes", &["myNotes"])]),
            (
                "0.1.0".to_string(),
                vec![
                    uses("notes", &["myNotes", "addEntry"]),
                    uses("billing", &["addEntry"]),
                ],
            ),
            (
                "0.2.0".to_string(),
                vec![uses("notes", &["addEntry", "archiveNote", "myNotes"])],
            ),
        ];
        let all: BTreeSet<&str> = ["myNotes", "addEntry", "archiveNote"].into();
        assert!(breaks(&all, "notes", &served).is_empty());

        let narrowed: BTreeSet<&str> = ["myNotes"].into();
        let b = breaks(&narrowed, "notes", &served);
        assert_eq!(
            b,
            vec![
                Break {
                    op: "addEntry".into(),
                    versions: vec!["0.1.0".into(), "0.2.0".into()],
                },
                Break {
                    op: "archiveNote".into(),
                    versions: vec!["0.2.0".into()],
                },
            ]
        );
        // Another peer's ops are not this one's.
        assert!(breaks(&narrowed, "billing", &served[..1]).is_empty());
        let b = breaks(&narrowed, "billing", &served);
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].versions, vec!["0.1.0".to_string()]);

        // The served set in another order gives the same answer.
        let mut reversed = served.clone();
        reversed.reverse();
        assert_eq!(
            breaks(&narrowed, "notes", &reversed),
            breaks(&narrowed, "notes", &served)
        );
    }

    #[test]
    fn a_granters_answer_reads_the_same_on_every_node() {
        let answer = GranterGrant {
            refused: None,
            grantee: "viewer".into(),
            version: Some("0.2.1".into()),
            release: Some("0.5.1".into()),
            grants: vec![grant("note_viewer", false, &["publicNotes"])],
            ops: Vec::new(),
        };
        let served = vec![(
            "0.2.0".to_string(),
            vec![uses("notes", &["myNotes", "publicNotes"])],
        )];
        let a = GranterSeen::from_answer("notes", "notes", &answer, &served, 10);
        let b = GranterSeen::from_answer("notes", "notes", &answer, &served, 10);
        assert_eq!(a, b);
        assert_eq!(a.serves_line(), "notes serves 0.2.1 (Ordo 0.5.1)");
        assert_eq!(a.granted, vec!["publicNotes".to_string()]);
        let lines = a.break_lines();
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with(
                "peer notes: `myNotes` is no longer granted to this deployment, and version(s) \
                 0.2.0 served here call it"
            ),
            "{}",
            lines[0]
        );
        assert_eq!(breaks_from(&breaks_json(&a.breaks)), a.breaks);
    }
}
