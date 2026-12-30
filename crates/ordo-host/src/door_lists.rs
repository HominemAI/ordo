//! **The 4 lists the door answers from, and how old each may be**
//! (`docs/plan-host-jobs.md`, C1).
//!
//! The door reads who was signed out, who is a member, which tenants are
//! paused and each tenant's second-step level from memory. One job re-reads
//! each, and nothing else (C4), so a list is as old as its job's last pass
//! that worked. A replica whose list is older than its limit may serve
//! somebody it should refuse.
//!
//! Such a replica leaves traffic, but only while another replica holds every
//! list fresh (owner, 2026-12-30: "yes, as long as others are serving
//! correctly"). Each says so in its `$nodes` row, by the database's clock.
//! When none does, or there is 1 replica, it keeps serving. Either way the
//! list is on `/health/deep`, and both ends of it are in the deployment's
//! security events.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ordo_commandlog::Timestamp;
use ordo_env::Number;
use ordo_exec::Pool;

use crate::node_status::NodeStatus;
use crate::settings_declared as declared;
use crate::supervisor::{Registered, WorkerStatus};

/// Keeps a stale replica in traffic whatever the others do.
pub const SERVE_WHEN_STALE: &str = "ORDO_SERVE_WHEN_STALE";

/// One list, the job that re-reads it, and the setting for its limit.
pub struct DoorList {
    pub name: &'static str,
    pub job: &'static str,
    pub limit: Number,
}

pub const DOOR_LISTS: [DoorList; 4] = [
    DoorList {
        name: "revoked-sessions",
        job: "sessions.refresh",
        limit: declared::SESSIONS_STALE,
    },
    DoorList {
        name: "members",
        job: "access.refresh",
        limit: declared::MEMBERS_STALE,
    },
    DoorList {
        name: "paused-tenants",
        job: "tenants.pause.refresh",
        limit: declared::PAUSES_STALE,
    },
    DoorList {
        name: "second-step-levels",
        job: "second-step.levels.refresh",
        limit: declared::SECOND_STEP_STALE,
    },
];

impl DoorList {
    /// The limit in force for a job that runs every `period`. One that was
    /// not given is at least 2 periods, so a long period set before these
    /// limits existed still boots. One that was given and is lower is
    /// refused: the list would be stale between 2 good reads.
    pub fn limit_for(&self, given: Option<u64>, period: Duration) -> Result<u64, String> {
        let least = (period * 2).as_millis().div_ceil(1_000) as u64;
        match given {
            None => Ok(self.limit.default().max(least)),
            Some(secs) if secs < least => Err(format!(
                "{} is {secs}, and `{}` reads that list every {} s: set {least} or more, or \
                 read it more often",
                self.limit.name,
                self.job,
                period.as_secs_f64()
            )),
            Some(secs) => Ok(secs),
        }
    }
}

/// What the watch over the lists needs.
pub struct ListWatch {
    /// The limit for each job in [`DOOR_LISTS`], in seconds. A job that is
    /// not named has its list's default.
    pub limits: HashMap<&'static str, u64>,
    /// [`SERVE_WHEN_STALE`].
    pub serve: bool,
    pub node: Arc<NodeStatus>,
    pub stream: Arc<ordo_secevent::Recorder>,
}

/// A list past its limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stale {
    pub list: &'static str,
    pub job: &'static str,
    pub age_secs: u64,
    pub limit_secs: u64,
    pub setting: &'static str,
    /// The job's last error, or empty: a pass that never ended has none.
    pub reason: String,
}

impl Stale {
    fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "list": self.list,
            "job": self.job,
            "age_secs": self.age_secs,
            "limit_secs": self.limit_secs,
            "setting": self.setting,
            "reason": self.reason,
        })
    }
}

/// Whether this replica belongs in traffic, as far as its lists go.
#[derive(Debug, PartialEq, Eq)]
pub enum Traffic {
    Fresh,
    /// Stale and serving, with why.
    Keeps(String),
    /// Stale, and another replica is fresh.
    Leaves(String),
}

/// The lists whose jobs this replica runs.
pub(crate) struct DoorLists {
    watch: ListWatch,
    lists: Vec<(DoorList, u64, Arc<WorkerStatus>)>,
    /// The boot read every list, or refused.
    since: u64,
    /// The lists that were stale at the last look.
    stale: Mutex<Vec<&'static str>>,
}

impl DoorLists {
    pub(crate) fn new(watch: ListWatch, registered: &[Registered], now: u64) -> DoorLists {
        let lists = DOOR_LISTS.into_iter().filter_map(|l| {
            let r = registered.iter().find(|r| r.status.name == l.job)?;
            let limit = watch.limits.get(l.job).copied();
            Some((l, limit, r.status.clone()))
        });
        let lists = lists
            .map(|(l, limit, status)| {
                let limit = limit.unwrap_or(l.limit.default());
                (l, limit, status)
            })
            .collect();
        DoorLists {
            watch,
            lists,
            since: now,
            stale: Mutex::default(),
        }
    }

    /// Every list past its limit at `now`.
    pub(crate) fn stale(&self, now: u64) -> Vec<Stale> {
        let past = self.lists.iter().filter_map(|(l, limit, status)| {
            let read = status.last_success_secs.load(Ordering::Relaxed);
            let age_secs = now.saturating_sub(read.max(self.since));
            (age_secs > *limit).then(|| Stale {
                list: l.name,
                job: l.job,
                age_secs,
                limit_secs: *limit,
                setting: l.limit.name,
                reason: status.reason(),
            })
        });
        past.collect()
    }

    pub(crate) fn json(&self, now: u64) -> serde_json::Value {
        self.stale(now).iter().map(Stale::json).collect()
    }

    /// Say what changed since the last look: in the log, in the deployment's
    /// security events, and in this replica's row for the others to read.
    pub(crate) async fn look(&self, now: u64) {
        let stale = self.stale(now);
        let names: Vec<&'static str> = stale.iter().map(|s| s.list).collect();
        let before = {
            let mut last = self.stale.lock().unwrap_or_else(|e| e.into_inner());
            if *last == names {
                return;
            }
            std::mem::replace(&mut *last, names.clone())
        };
        let node = self.watch.node.node();
        for s in stale.iter().filter(|s| !before.contains(&s.list)) {
            eprintln!(
                "door: the list `{}` was last read {} s ago, past {} ({} s). `{}` reads it: {}",
                s.list, s.age_secs, s.setting, s.limit_secs, s.job, s.reason
            );
            let detail = format!(
                "list={} node={node} age_secs={} limit_secs={}",
                s.list, s.age_secs, s.limit_secs
            );
            self.record("stale", detail, now);
        }
        for list in before.iter().filter(|l| !names.contains(l)) {
            eprintln!("door: the list `{list}` is fresh again");
            self.record("recovered", format!("list={list} node={node}"), now);
        }
        self.watch
            .node
            .stale_lists(names.into_iter().map(str::to_string).collect());
        self.watch.node.write().await;
    }

    fn record(&self, act: &str, detail: String, now: u64) {
        self.watch.stream.observe(
            ordo_secevent::Observation {
                space: None,
                subject: ordo_secevent::Subject::platform("supervisor"),
                op: "door.lists".into(),
                kind: ordo_secevent::EventKind::DoorList {
                    act: act.into(),
                    detail,
                },
                at: Timestamp(now),
                correlation: ordo_secevent::correlation::mint(),
            },
            ordo_secevent::Relationship::Custodian,
        );
    }

    /// Whether this replica belongs in traffic now. The others are read only
    /// when a list here is stale.
    pub(crate) async fn traffic(&self, pool: &Pool, now: u64) -> Traffic {
        let stale = self.stale(now);
        if stale.is_empty() {
            return Traffic::Fresh;
        }
        let each = stale.iter().map(|s| {
            let (list, age, setting, limit) = (s.list, s.age_secs, s.setting, s.limit_secs);
            format!("`{list}` was last read {age} s ago, past {setting} ({limit} s)")
        });
        let what = each.collect::<Vec<_>>().join("; ");
        if self.watch.serve {
            return Traffic::Keeps(format!(
                "{what}. It keeps serving: {SERVE_WHEN_STALE} is on"
            ));
        }
        let me = self.watch.node.node();
        // `None` is a replica of an older Ordo, which does not say. One that
        // cannot be read is not known to be fresh either.
        let fresh = ordo_exec::nodes::live(pool).await.is_ok_and(|all| {
            all.iter()
                .any(|n| n.node != me && n.stale_lists.as_ref().is_some_and(Vec::is_empty))
        });
        if fresh {
            Traffic::Leaves(format!(
                "{what}. Another replica is fresh, so this one leaves traffic until it reads \
                 again. {SERVE_WHEN_STALE}=on keeps it serving"
            ))
        } else {
            Traffic::Keeps(format!(
                "{what}. It keeps serving: no other replica is known to be fresh"
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_is_never_under_2_reads_of_its_list() {
        let list = &DOOR_LISTS[1];
        let every = Duration::from_secs;
        assert_eq!(list.limit_for(None, every(30)), Ok(300));
        assert_eq!(list.limit_for(None, every(3_600)), Ok(7_200));
        assert_eq!(list.limit_for(Some(60), every(30)), Ok(60));
        let e = list.limit_for(Some(59), every(30)).unwrap_err();
        assert!(e.contains("ORDO_MEMBERS_STALE_SECS is 59"), "{e}");
        assert!(e.contains("set 60 or more"), "{e}");
        assert_eq!(list.limit_for(Some(1), Duration::from_millis(500)), Ok(1));
    }
}
