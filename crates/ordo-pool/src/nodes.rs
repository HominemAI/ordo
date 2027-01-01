//! **What each running node serves**, one row per node in the control
//! database, so `ordo apply` can wait until a new version is really served.
//!
//! An apply stores and activates a version and nudges the nodes on
//! `ordo.deploy`. Each node then swaps, rebuilds its access engine and
//! sweeps the tenants' databases forward (`tenant_forward`). Until all of
//! that is done, a page that calls an op the new version added is refused.
//! The row is how a node says it is done, and the apply reads it.
//!
//! # The row
//!
//! - `serving`: the version this node's door serves, written after the
//!   access engine is rebuilt for it. Empty while no version is active.
//! - `caught_up`: the version whose tenant catch-up last finished here.
//! - `held`: the databases that sweep did not bring forward, with reasons,
//!   as a JSON array of `[label, reason]` pairs.
//! - `retrying`: some of `held` may pass on the next sweep (unreachable,
//!   busy). A refused change does not set it.
//! - `beat_secs` and `seen_at`: the node writes the row every `beat_secs`.
//!   A row older than [`stale_after`] is a node that stopped without saying
//!   so, and an apply does not wait for it. `ordo keys destroy` does, until
//!   the node is sure to have stopped sealing ([`keys_behind`]).
//!
//! - `also_serving`: the versions this node serves beside `serving`, to
//!   tenants pinned to them, comma-separated (`plan-versions.md` §1.4,
//!   increment 3). Empty when it serves one.
//! - `new_tenant`: `versions.new_tenant` as this node last read it from
//!   the control database, empty when unset. Informational: since
//!   2026-11-05 every node reads the one stored value, so nodes no longer
//!   compare theirs.
//!
//! - `not_loaded`: the versions a pin names that this node could not load,
//!   with why, as a JSON array of `[version, reason]` pairs. Their tenants
//!   are closed on this node until a load passes (increment 3, session 2).
//!
//! - `loading`: the versions this node is loading now, comma-separated.
//!   A version is in `loading` until it lands in `also_serving` or in
//!   `not_loaded` (increment 3).
//!
//! - `stale_lists`: the lists this node's door answers from that are past
//!   their limit, as a JSON array of names. Empty is a claim: this node
//!   watches every list, each is fresh, and it is ready to serve. Null for a
//!   node that cannot claim it, and for one of an Ordo that did not say
//!   (2026-12-30).
//! - `lists_at`: the `seen_at` of the beat that wrote `stale_lists`. An older
//!   Ordo that takes a row over under the same name moves `seen_at` alone, so
//!   where the 2 differ `stale_lists` is what the node before it said.
//!
//! - `jobs`: this node's background jobs, as JSON, so any node can say what
//!   fails on another and a leader knows whom to leave the lead to
//!   (2026-12-30). Null for a node that does not say.
//!   - `leader`: whether it leads, and `failing`: one entry for each job that
//!     keeps failing here.
//!   - `all`: one entry for every job it runs: its `state` (`running`,
//!     `waiting`, `standby`, `retrying`, `quarantined` or `stopped`), whether
//!     a pass is `owed`, when it last worked and last failed, and the last
//!     error. As of the last beat (2026-12-31).
//!   - `can_lead`: the leader's jobs it runs when it leads.
//!   - `holds_off`: it gave the lead away and does not take it now.
//!   - `gave_away`: the jobs it gave the lead away over, that have not worked
//!     since.
//!   - `worked`: the leader's jobs that worked here since it leads.
//! - `keys_at`: when this node's last whole read of the wrapped keys began, in
//!   milliseconds by the database's clock. `ordo keys destroy` waits until it
//!   is past the rotation on every node. A time, so what an older Ordo leaves
//!   in it is only ever too old. Null for a node that does not say.
//! - `keys_max_secs`: how old that read may be before the node stops sealing.
//! - `fences_at`: the `seen_at` of the last beat by an Ordo that asks a
//!   tenant's own database for its fence before it stores what it sealed
//!   (`keystore::FENCE_DDL`, 2026-12-31). As with `lists_at`, an older Ordo
//!   that takes the row over leaves it behind `seen_at`.
//!
//! `seen_at` is the database's clock, both when written and when read, so
//! two machines with different clocks still agree on which rows are live.
//!
//! Like `$fleet` this is a report and never an authority: the serving version
//! is the registry's, and a tenant's version is in its own `$migrations`. Two
//! things do depend on it:
//!
//! - A node whose lists are stale leaves traffic only while a row here says
//!   another node serves with fresh ones ([`Node::serves_fresh`]).
//! - **A node seals only while its row says that it is there**
//!   ([`Node::may_seal_for`]). One that cannot write its row goes on serving,
//!   and after that time refuses every write that seals a value.

use crate::{sql_lit, Pool, PoolError};

pub const NODES_TABLE: &str = "$nodes";

pub const NODES_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$nodes\" ( \
  \"node\" text NOT NULL PRIMARY KEY, \
  \"serving\" text NOT NULL, \
  \"caught_up\" text NOT NULL, \
  \"held\" text NOT NULL, \
  \"retrying\" boolean NOT NULL, \
  \"sweep_ms\" bigint NOT NULL, \
  \"beat_secs\" bigint NOT NULL, \
  \"seen_at\" bigint NOT NULL \
); \
ALTER TABLE \"$nodes\" ADD COLUMN IF NOT EXISTS \"also_serving\" text NOT NULL DEFAULT ''; \
ALTER TABLE \"$nodes\" ADD COLUMN IF NOT EXISTS \"new_tenant\" text NOT NULL DEFAULT ''; \
ALTER TABLE \"$nodes\" ADD COLUMN IF NOT EXISTS \"not_loaded\" text NOT NULL DEFAULT '[]'; \
ALTER TABLE \"$nodes\" ADD COLUMN IF NOT EXISTS \"loading\" text NOT NULL DEFAULT ''; \
ALTER TABLE \"$nodes\" ADD COLUMN IF NOT EXISTS \"stale_lists\" text; \
ALTER TABLE \"$nodes\" ADD COLUMN IF NOT EXISTS \"lists_at\" bigint; \
ALTER TABLE \"$nodes\" ADD COLUMN IF NOT EXISTS \"jobs\" text; \
ALTER TABLE \"$nodes\" ADD COLUMN IF NOT EXISTS \"keys_at\" bigint; \
ALTER TABLE \"$nodes\" ADD COLUMN IF NOT EXISTS \"keys_max_secs\" bigint; \
ALTER TABLE \"$nodes\" ADD COLUMN IF NOT EXISTS \"fences_at\" bigint";

/// What one node last said about itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Node {
    pub node: String,
    pub serving: String,
    pub caught_up: String,
    pub held: Vec<(String, String)>,
    pub retrying: bool,
    /// How long the last finished catch-up sweep took.
    pub sweep_ms: u64,
    /// Versions served beside `serving`, by name.
    pub also_serving: Vec<String>,
    /// `versions.new_tenant` as this node read it; empty when unset.
    pub new_tenant: String,
    /// Versions a pin names that this node could not load, with why.
    pub not_loaded: Vec<(String, String)>,
    /// Versions this node is loading now, by name.
    pub loading: Vec<String>,
    /// The door's lists past their limit here, by name. Empty only on a node
    /// that is ready to serve, `None` when the node does not say.
    pub stale_lists: Option<Vec<String>>,
    /// Its background jobs, as the module doc says.
    pub jobs: Option<serde_json::Value>,
    /// This node's last read of the wrapped keys, `None` when it does not say.
    pub keys_read: Option<ordo_crypto::KeysRead>,
    /// It asks a tenant's fence. Read only: [`beat`] always says so.
    pub fences: bool,
    pub beat_secs: u64,
    /// Seconds since this node last wrote its row, by the database's clock.
    /// `seen_at` and this are rounded, so it may be 1 too many.
    pub age_secs: u64,
    /// The same and never too many: at least this many seconds have passed.
    pub silent_secs: u64,
}

impl Node {
    /// The jobs that keep failing on this node.
    pub fn failing_jobs(&self) -> &[serde_json::Value] {
        let failing = self.jobs.as_ref().and_then(|j| j["failing"].as_array());
        failing.map_or(&[], Vec::as_slice)
    }

    /// The names under `key` in what this node says of its jobs, or `None`
    /// when it does not say.
    pub fn jobs_under(&self, key: &str) -> Option<Vec<&str>> {
        let names = self.jobs.as_ref()?[key].as_array()?;
        Some(names.iter().filter_map(|n| n.as_str()).collect())
    }

    /// Whether what this node says of its jobs has `key` set.
    pub fn jobs_say(&self, key: &str) -> bool {
        self.jobs.as_ref().is_some_and(|j| j[key] == true)
    }

    /// How long after its last row this node may still seal under the keys it
    /// has: up to when the next row was due, and their age from there. A node
    /// that does not say its limit gets `unsaid`.
    ///
    /// Not from when it read the keys: that is not known. A node that cannot
    /// write its row may go on reading them, and then the last read is later
    /// than the row says. So the node keeps to this itself: past it, it seals
    /// nothing, whatever it read ([`ordo_crypto::KeyProvider::seal_until`]).
    pub fn may_seal_for(&self, unsaid: u64) -> u64 {
        self.beat_secs.max(1) + self.keys_read.map_or(unsaid, |k| k.max_age_secs)
    }

    /// How long after its last row this node is sure to have stopped sealing,
    /// though its clock is slower than the database's by up to `slack` percent
    /// ([`crate::settings::KEYS_STOP_SLACK`]).
    ///
    /// The bound, with `T` for [`Node::may_seal_for`]:
    ///
    /// - The node takes the time before it sends the row, so not after the time
    ///   in the row, and refuses once `T` has passed since by either of its
    ///   clocks ([`ordo_crypto::Moment`]). One of them goes on while the machine
    ///   is suspended.
    /// - This is compared with [`Node::silent_secs`], which is never more than
    ///   what has passed. So the whole of the slack is there for the clocks.
    /// - A value sealed just before the end is in a transaction that is open, and
    ///   the command waits for those after this. One that is stored later asks
    ///   for its key first ([`crate::keystore::key_stands`]).
    ///
    /// Not covered: a virtual machine that was frozen and whose wall clock was
    /// not set right when it went on. It cannot know that time has passed.
    pub fn sure_to_have_stopped_after(&self, unsaid: u64, slack: u64) -> u64 {
        let most = self.may_seal_for(unsaid);
        most + (most * slack).div_ceil(100)
    }

    /// Not one missed beat. Stricter than [`stale_after`], for what is left
    /// to this node because its row says it can.
    pub fn heard_now(&self) -> bool {
        self.age_secs <= self.beat_secs.max(1) + 2
    }

    /// Whether this node serves with every list of the door fresh, as far as
    /// a row can say.
    pub fn serves_fresh(&self) -> bool {
        self.stale_lists.as_ref().is_some_and(Vec::is_empty) && self.heard_now()
    }
}

/// How old a row may be before its node counts as gone: three missed beats
/// and two seconds of slack.
pub fn stale_after(beat_secs: u64) -> u64 {
    beat_secs.max(1) * 3 + 2
}

pub async fn ensure_table(pool: &Pool) -> Result<(), PoolError> {
    // Retried once: `CREATE TABLE IF NOT EXISTS` is not race-free between
    // two booting nodes.
    if pool.rows(NODES_DDL).await.is_err() {
        pool.rows(NODES_DDL).await?;
    }
    Ok(())
}

/// Write this node's row, stamped with the database's clock.
pub async fn beat(pool: &Pool, n: &Node) -> Result<(), PoolError> {
    let held = serde_json::to_string(&n.held).unwrap_or_else(|_| "[]".into());
    pool.rows(&format!(
        "INSERT INTO \"{NODES_TABLE}\" (\"node\", \"serving\", \"caught_up\", \"held\", \
           \"retrying\", \"sweep_ms\", \"beat_secs\", \"also_serving\", \"new_tenant\", \
           \"not_loaded\", \"loading\", \"stale_lists\", \"jobs\", \"keys_at\", \
           \"keys_max_secs\", \"seen_at\", \"lists_at\", \"fences_at\") \
         VALUES ({}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, \
           extract(epoch from statement_timestamp())::bigint, \
           extract(epoch from statement_timestamp())::bigint, \
           extract(epoch from statement_timestamp())::bigint) \
         ON CONFLICT (\"node\") DO UPDATE SET \
           \"serving\" = EXCLUDED.\"serving\", \"caught_up\" = EXCLUDED.\"caught_up\", \
           \"held\" = EXCLUDED.\"held\", \"retrying\" = EXCLUDED.\"retrying\", \
           \"sweep_ms\" = EXCLUDED.\"sweep_ms\", \"beat_secs\" = EXCLUDED.\"beat_secs\", \
           \"also_serving\" = EXCLUDED.\"also_serving\", \
           \"new_tenant\" = EXCLUDED.\"new_tenant\", \
           \"not_loaded\" = EXCLUDED.\"not_loaded\", \"loading\" = EXCLUDED.\"loading\", \
           \"stale_lists\" = EXCLUDED.\"stale_lists\", \"jobs\" = EXCLUDED.\"jobs\", \
           \"keys_at\" = EXCLUDED.\"keys_at\", \
           \"keys_max_secs\" = EXCLUDED.\"keys_max_secs\", \
           \"seen_at\" = EXCLUDED.\"seen_at\", \"lists_at\" = EXCLUDED.\"lists_at\", \
           \"fences_at\" = EXCLUDED.\"fences_at\"",
        sql_lit(&n.node),
        sql_lit(&n.serving),
        sql_lit(&n.caught_up),
        sql_lit(&held),
        n.retrying,
        n.sweep_ms,
        n.beat_secs.max(1),
        sql_lit(&n.also_serving.join(",")),
        sql_lit(&n.new_tenant),
        sql_lit(&serde_json::to_string(&n.not_loaded).unwrap_or_else(|_| "[]".into())),
        sql_lit(&n.loading.join(",")),
        n.stale_lists.as_ref().map_or("NULL".into(), |l| {
            sql_lit(&serde_json::to_string(l).unwrap_or_else(|_| "[]".into()))
        }),
        n.jobs
            .as_ref()
            .map_or("NULL".into(), |j| sql_lit(&j.to_string())),
        n.keys_read.map_or("NULL".into(), |k| k.at_ms.to_string()),
        n.keys_read
            .map_or("NULL".into(), |k| k.max_age_secs.to_string()),
    ))
    .await?;
    Ok(())
}

/// Remove this node's row: called when it shuts down, so an apply does not
/// wait for a node that is gone.
pub async fn leave(pool: &Pool, node: &str) -> Result<(), PoolError> {
    pool.rows(&format!(
        "DELETE FROM \"{NODES_TABLE}\" WHERE \"node\" = {}",
        sql_lit(node)
    ))
    .await?;
    Ok(())
}

/// Delete the rows of nodes that stopped without saying so. [`live`] already
/// passes over them. A node takes a new name at each start, so nothing else
/// would ever remove one. A node that was only held up writes its row again.
///
/// A row stays for as long as `ordo keys destroy` waits for its node
/// ([`keys_behind`]): without it, a server that is cut off and still seals
/// under the old key would not be waited for. The slack, and the age of the keys
/// of a node that does not say it, are the most that can be set, because the
/// command may run with other settings than this process.
pub async fn forget_gone(pool: &Pool) -> Result<(), PoolError> {
    for n in every(pool).await? {
        use crate::settings::{KEYS_MAX_AGE_CAP, KEYS_STOP_SLACK_CAP};
        let waited_for = n.sure_to_have_stopped_after(KEYS_MAX_AGE_CAP, KEYS_STOP_SLACK_CAP);
        if n.silent_secs <= waited_for.max(2 * stale_after(n.beat_secs)) {
            continue;
        }
        // Not one that has written its row since it was read.
        pool.rows(&format!(
            "DELETE FROM \"{NODES_TABLE}\" WHERE \"node\" = {} AND \"seen_at\" <= \
               extract(epoch from clock_timestamp())::bigint - {}",
            sql_lit(&n.node),
            n.age_secs
        ))
        .await?;
    }
    Ok(())
}

/// Every node whose row is fresh, in node order. An absent table is no
/// nodes: a deployment whose nodes predate this table has none to wait for.
pub async fn live(pool: &Pool) -> Result<Vec<Node>, PoolError> {
    let mut nodes = every(pool).await?;
    nodes.retain(|n| n.age_secs <= stale_after(n.beat_secs));
    Ok(nodes)
}

/// Every row, a node that stopped without saying so included.
async fn every(pool: &Pool) -> Result<Vec<Node>, PoolError> {
    let rows = match pool
        .rows(&format!(
            "SELECT \"node\", \"serving\", \"caught_up\", \"held\", \"retrying\"::text, \
               \"sweep_ms\", \"beat_secs\", \
               extract(epoch from clock_timestamp())::bigint - \"seen_at\", \
               \"also_serving\", \"new_tenant\", \"not_loaded\", \"loading\", \
               CASE WHEN \"lists_at\" = \"seen_at\" THEN \"stale_lists\" END, \
               CASE WHEN \"lists_at\" = \"seen_at\" THEN \"jobs\" END, \
               \"keys_at\", \"keys_max_secs\", \
               coalesce(\"fences_at\" = \"seen_at\", false)::text, \
               floor(extract(epoch from clock_timestamp()) - \"seen_at\" - 0.5)::bigint \
             FROM \"{NODES_TABLE}\" ORDER BY \"node\""
        ))
        .await
    {
        Ok(r) => r,
        // Told by SQLSTATE: a table or a column a newer node added.
        Err(e) if e.is_missing_table() || e.is_missing_column() => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(rows
        .iter()
        .map(|row| {
            let cell = |i: usize| row.get(i).and_then(|c| c.as_deref()).unwrap_or_default();
            Node {
                node: cell(0).to_string(),
                serving: cell(1).to_string(),
                caught_up: cell(2).to_string(),
                held: serde_json::from_str(cell(3)).unwrap_or_default(),
                retrying: matches!(cell(4), "true" | "t"),
                sweep_ms: cell(5).parse().unwrap_or(0),
                beat_secs: cell(6).parse().unwrap_or(1),
                age_secs: cell(7).parse::<i64>().unwrap_or(0).max(0) as u64,
                also_serving: cell(8)
                    .split(',')
                    .filter(|v| !v.is_empty())
                    .map(str::to_string)
                    .collect(),
                new_tenant: cell(9).to_string(),
                not_loaded: serde_json::from_str(cell(10)).unwrap_or_default(),
                loading: cell(11)
                    .split(',')
                    .filter(|v| !v.is_empty())
                    .map(str::to_string)
                    .collect(),
                stale_lists: serde_json::from_str(cell(12)).ok(),
                jobs: serde_json::from_str(cell(13)).ok(),
                keys_read: match (cell(14).parse(), cell(15).parse()) {
                    (Ok(at_ms), Ok(max_age_secs)) => Some(ordo_crypto::KeysRead {
                        at_ms,
                        max_age_secs,
                    }),
                    _ => None,
                },
                fences: matches!(cell(16), "true" | "t"),
                // `seen_at` is rounded, and up to half a second too early.
                silent_secs: cell(17).parse::<i64>().unwrap_or(0).max(0) as u64,
            }
        })
        .collect())
}

/// A node that may still seal under a key that was replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Behind {
    pub node: String,
    pub why: String,
    /// For a node that went silent: the seconds after which it is no longer
    /// waited for. Nobody has to act on one that was killed, and nobody can: a
    /// server that takes its place has a name of its own.
    pub ends_in: Option<u64>,
}

/// The nodes that may still seal under a key replaced before `since`
/// ([`crate::keystore::ask_to_read_again`] gives it). `in_its_own`: the space
/// has a database of its own, so a node that does not ask that one's fence is
/// behind too: it may store what it sealed long before. Asked again and again, so
/// it changes nothing: the caller runs [`ensure_table`] once before the first,
/// or a table an older Ordo made reads as no nodes.
pub async fn keys_behind(
    pool: &Pool,
    since_ms: u64,
    in_its_own: bool,
) -> Result<Vec<Behind>, PoolError> {
    let limits = Limits {
        unsaid: crate::settings::KEYS_MAX_AGE.checked(),
        slack: crate::settings::KEYS_STOP_SLACK.checked(),
    };
    Ok(behind(&every(pool).await?, since_ms, limits, in_its_own))
}

/// What [`Node::sure_to_have_stopped_after`] takes.
#[derive(Clone, Copy)]
struct Limits {
    unsaid: u64,
    slack: u64,
}

/// A node that went silent may be running and unable to write its row. It is
/// waited for until it is sure to have stopped sealing by itself
/// ([`Node::sure_to_have_stopped_after`]).
fn behind(nodes: &[Node], since_ms: u64, limits: Limits, in_its_own: bool) -> Vec<Behind> {
    nodes
        .iter()
        .filter_map(|n| {
            let silent = n.age_secs > stale_after(n.beat_secs);
            let stopped = n.sure_to_have_stopped_after(limits.unsaid, limits.slack);
            let ends_in = silent.then(|| stopped.saturating_sub(n.silent_secs));
            let why = match n.keys_read {
                Some(k) if k.at_ms >= since_ms && (n.fences || !in_its_own) => return None,
                _ if ends_in == Some(0) => return None,
                _ if silent => format!(
                    "has said nothing for {} s. It was killed, or it cannot reach the database \
                     and may still hold the old key. It is waited for another {} s",
                    n.age_secs,
                    ends_in.unwrap_or_default()
                ),
                Some(k) if k.at_ms >= since_ms => "runs an Ordo that does not ask a tenant's own \
                         database whether a key still stands: upgrade it or stop it"
                    .to_string(),
                Some(k) => format!(
                    "last read the keys {} s before this command asked it to",
                    (since_ms - k.at_ms).div_ceil(1000)
                ),
                None => "does not say when it last read the keys. It runs an older Ordo, or the \
                         `test` key provider: upgrade it or stop it"
                    .to_string(),
            };
            Some(Behind {
                node: n.node.clone(),
                why,
                ends_in,
            })
        })
        .collect()
}

/// Where a version stands across the live nodes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Progress {
    /// Live nodes that serve the version and finished its catch-up with
    /// nothing left to retry.
    pub done: Vec<String>,
    /// `(node, what it is still doing)` for each live node that is not.
    pub pending: Vec<(String, String)>,
    /// `(node, database, reason)` for each database a finished sweep left
    /// behind. Its tenant stays closed until the reason is fixed.
    pub held: Vec<(String, String, String)>,
}

impl Progress {
    /// True when no live node is still working on the version. A held
    /// database does not stop it: the version is served, and that tenant
    /// is closed with its reason.
    pub fn settled(&self) -> bool {
        self.pending.is_empty()
    }
}

/// Where `version` stands on `nodes`.
pub fn progress(nodes: &[Node], version: &str) -> Progress {
    let mut out = Progress::default();
    for n in nodes {
        let pending = if n.serving != version {
            let now = if n.serving.is_empty() {
                "nothing".to_string()
            } else {
                n.serving.clone()
            };
            Some(format!("still serves {now}"))
        } else if n.caught_up != version {
            Some("serves it; the tenant catch-up is running".to_string())
        } else if n.retrying {
            Some(format!(
                "serves it; {} tenant database(s) will be tried again",
                n.held.len()
            ))
        } else {
            None
        };
        if n.serving == version && n.caught_up == version {
            for (db, why) in &n.held {
                out.held.push((n.node.clone(), db.clone(), why.clone()));
            }
        }
        match pending {
            Some(what) => out.pending.push((n.node.clone(), what)),
            None => out.done.push(n.node.clone()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str, serving: &str, caught_up: &str) -> Node {
        Node {
            node: name.into(),
            serving: serving.into(),
            caught_up: caught_up.into(),
            beat_secs: 5,
            ..Node::default()
        }
    }

    #[test]
    fn a_version_is_settled_only_when_every_node_serves_it_and_caught_up() {
        let nodes = vec![node("a", "v2", "v2"), node("b", "v2", "v1")];
        let p = progress(&nodes, "v2");
        assert!(!p.settled());
        assert_eq!(p.done, vec!["a".to_string()]);
        assert_eq!(p.pending[0].0, "b");

        let nodes = vec![node("a", "v2", "v2"), node("b", "v1", "v1")];
        let p = progress(&nodes, "v2");
        assert_eq!(p.pending, vec![("b".into(), "still serves v1".into())]);

        let p = progress(&[node("a", "v2", "v2")], "v2");
        assert!(p.settled());
        assert!(progress(&[], "v2").settled());
    }

    #[test]
    fn a_hold_that_may_pass_keeps_waiting_and_a_refusal_is_reported() {
        let mut n = node("a", "v2", "v2");
        n.held = vec![("db1".into(), "unreachable: refused".into())];
        n.retrying = true;
        let p = progress(std::slice::from_ref(&n), "v2");
        assert!(!p.settled());
        assert_eq!(p.held.len(), 1);

        n.retrying = false;
        let p = progress(&[n], "v2");
        assert!(p.settled());
        assert_eq!(
            p.held,
            vec![("a".into(), "db1".into(), "unreachable: refused".into())]
        );
    }

    #[test]
    fn a_node_is_behind_until_it_read_the_keys_or_cannot_seal() {
        let with = |name: &str, at_ms: Option<u64>, age_secs: u64| Node {
            keys_read: at_ms.map(|at_ms| ordo_crypto::KeysRead {
                at_ms,
                max_age_secs: 300,
            }),
            age_secs,
            silent_secs: age_secs,
            ..node(name, "v1", "v1")
        };
        let limits = Limits {
            unsaid: 600,
            slack: 2,
        };
        let nodes = [
            with("read", Some(10_000), 1),
            with("stale", Some(9_999), 1),
            // A row is due 5 s after the last, and the keys last 300. 2 percent
            // of that is 6.1.
            with("silent", Some(1), 305),
            with("the last second", Some(1), 311),
            with("dead", Some(1), 312),
            // Rounded, its age says 1 s more than has passed.
            Node {
                silent_secs: 311,
                ..with("rounded", Some(1), 312)
            },
            with("older", None, 1),
            with("older and silent", None, 60),
            with("older and dead", None, 618),
        ];
        let named: Vec<_> = behind(&nodes, 10_000, limits, false)
            .into_iter()
            .map(|b| (b.node, b.ends_in))
            .collect();
        let want = [
            ("stale", None),
            ("silent", Some(7)),
            ("the last second", Some(1)),
            ("rounded", Some(1)),
            ("older", None),
            ("older and silent", Some(558)),
        ];
        assert_eq!(named, want.map(|(n, s)| (n.to_string(), s)));

        // Over a tenant's own database a node has to ask its fence as well.
        let read = |fences: bool| Node {
            fences,
            ..with("read", Some(10_000), 1)
        };
        let behind = |n: Node| behind(&[n], 10_000, limits, true);
        assert!(behind(read(true)).is_empty());
        let old = behind(read(false));
        assert!(old[0].why.contains("upgrade it or stop it"), "{old:?}");
    }

    /// Between when a node stops by its own clock and when it is no longer
    /// waited for there is room for a clock that is slow, at every limit.
    #[test]
    fn a_node_has_stopped_before_it_is_no_longer_waited_for() {
        use crate::settings::{KEYS_MAX_AGE, KEYS_MAX_AGE_CAP, KEYS_STOP_SLACK};
        // Per million. What is allowed to a clock that works is 500.
        let slowest = 5_000;
        for max_age_secs in [10, KEYS_MAX_AGE.default(), KEYS_MAX_AGE_CAP] {
            let n = Node {
                keys_read: Some(ordo_crypto::KeysRead {
                    at_ms: 1,
                    max_age_secs,
                }),
                ..node("a", "v1", "v1")
            };
            for slack in [1, KEYS_STOP_SLACK.default()] {
                let stops = n.may_seal_for(0) * (1_000_000 + slowest);
                let waited = n.sure_to_have_stopped_after(0, slack) * 1_000_000;
                assert!(stops < waited, "{max_age_secs} s, {slack} percent");
            }
        }
    }

    #[test]
    fn a_node_is_gone_after_three_missed_beats() {
        assert_eq!(stale_after(5), 17);
        assert_eq!(stale_after(0), 5);
    }
}
