//! **The 4 lists the door answers from, and how old each may be**
//! (`docs/plan-host-jobs.md`, C1).
//!
//! The door reads who was signed out, who is a member, which tenants are
//! paused and each tenant's second-step level from memory. One job re-reads
//! each, and nothing else (C4), so a list is as old as its job's last pass
//! that worked. A replica whose list is older than its limit may serve
//! somebody it should refuse.
//!
//! Such a replica leaves traffic, but only while another replica serves with
//! every list fresh (owner, 2026-12-30: "yes, as long as others are serving
//! correctly"). Each says so in its `$nodes` row, by the database's clock,
//! and only when it watches every list and its other readiness checks pass. It
//! needs no request to say so: on a quiet deployment a stale replica leaves
//! too (owner, 2026-12-30). A process that serves nobody must not count, and
//! that is its own configuration's to say: one whose `ORDO_WORKERS` leaves one
//! of the jobs out does not, and neither does one with
//! `ORDO_TAKES_TRAFFIC=off`.
//! It leaves only once its own row has said for one look that it is stale. So
//! 2 replicas that go stale together never both leave: each writes its own row
//! before it reads the other's.
//! When none does, or there is 1 replica, it keeps serving. Either way the
//! list is on `/health/deep`, and both ends of it are in the deployment's
//! security events.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use ordo_commandlog::Timestamp;
use ordo_env::Number;
use ordo_exec::Pool;

use crate::node_status::NodeStatus;
use crate::settings_declared as declared;
use crate::supervisor::{Registered, WorkerStatus};

/// Keeps a stale replica in traffic whatever the others do.
pub const SERVE_WHEN_STALE: &str = "ORDO_SERVE_WHEN_STALE";

/// Whether requests are routed to this process. Off for one that only runs
/// jobs: a stale replica never leaves its traffic to it.
pub const TAKES_TRAFFIC: &str = "ORDO_TAKES_TRAFFIC";

/// One list, the job that re-reads it, and the setting for its limit.
pub struct DoorList {
    pub name: &'static str,
    pub job: &'static str,
    pub limit: Number,
}

/// The one job whose list the boot goes on without. The others' it reads, or
/// refuses.
pub(crate) const SECOND_STEP_JOB: &str = "second-step.levels.refresh";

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
        job: SECOND_STEP_JOB,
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
    /// [`TAKES_TRAFFIC`].
    pub takes_traffic: bool,
    /// The jobs in [`DOOR_LISTS`] whose list the boot could not read. It is
    /// stale from the start.
    pub unread: Vec<&'static str>,
    pub node: Arc<NodeStatus>,
    pub stream: Arc<ordo_secevent::Recorder>,
}

/// A list past its limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stale {
    pub list: &'static str,
    pub job: &'static str,
    /// `None`: it was never read.
    pub age_secs: Option<u64>,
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

    fn says(&self) -> String {
        let Stale {
            list,
            setting,
            limit_secs,
            ..
        } = self;
        match self.age_secs {
            Some(age) => {
                format!("`{list}` was last read {age} s ago, past {setting} ({limit_secs} s)")
            }
            None => format!("`{list}` was never read"),
        }
    }
}

/// Whether this replica belongs in traffic, as far as its lists go.
#[derive(Debug, PartialEq, Eq)]
pub enum Traffic {
    Fresh,
    /// Stale and serving, with why.
    Keeps(String),
    /// Stale, and another replica serves with fresh lists.
    Leaves(String),
}

/// This replica's readiness checks other than the lists'.
pub(crate) type Ready = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

/// How long the readiness checks may take before the replica counts as not
/// ready.
const READY_WAIT: Duration = Duration::from_secs(2);

/// A list whose job this replica runs.
struct Watched {
    list: DoorList,
    limit_secs: u64,
    status: Arc<WorkerStatus>,
    /// When the boot read it, if it did.
    booted: Option<Instant>,
}

/// The lists whose jobs this replica runs.
pub(crate) struct DoorLists {
    watch: ListWatch,
    lists: Vec<Watched>,
    /// This process is one that serves: [`TAKES_TRAFFIC`] is on, and
    /// `ORDO_WORKERS` leaves none of the jobs out.
    serves: bool,
    ready: OnceLock<Ready>,
    /// The readiness checks still running from an earlier look. A check that
    /// hangs is waited for, and not started again.
    asking: tokio::sync::Mutex<Option<tokio::task::JoinHandle<bool>>>,
    /// The time between 2 looks.
    every_look: Duration,
    /// The lists that were stale at the last look.
    stale: Mutex<Vec<&'static str>>,
    /// The replica this one left traffic to. Set when it leaves, and cleared
    /// by the first look that finds it back.
    left_to: Mutex<Option<String>>,
}

impl DoorLists {
    /// `omitted` are the jobs `ORDO_WORKERS` leaves out.
    pub(crate) fn new(
        watch: ListWatch,
        registered: &[Registered],
        omitted: &[&'static str],
        every_look: Duration,
    ) -> DoorLists {
        let now = Instant::now();
        let every = !DOOR_LISTS.iter().any(|l| omitted.contains(&l.job));
        let serves = every && watch.takes_traffic;
        let lists = DOOR_LISTS.into_iter().filter_map(|list| {
            let r = registered.iter().find(|r| r.status.name == list.job)?;
            let limit = watch.limits.get(list.job).copied();
            Some(Watched {
                limit_secs: limit.unwrap_or(list.limit.default()),
                status: r.status.clone(),
                booted: (!watch.unread.contains(&list.job)).then_some(now),
                list,
            })
        });
        DoorLists {
            lists: lists.collect(),
            watch,
            serves,
            ready: OnceLock::new(),
            asking: tokio::sync::Mutex::default(),
            every_look,
            stale: Mutex::default(),
            left_to: Mutex::default(),
        }
    }

    /// What answers whether this replica could serve, its lists aside. Until
    /// it is given, the replica's row does not say that it does.
    pub(crate) fn judged_by(&self, ready: Ready) {
        let _ = self.ready.set(ready);
    }

    /// Every list past its limit. Ages are by this process's own clock that
    /// only goes forward, so a clock set back does not keep a list fresh.
    pub(crate) fn stale(&self) -> Vec<Stale> {
        let past = self.lists.iter().filter_map(|w| {
            let read = w.status.last_success().max(w.booted);
            let age_secs = read.map(|at| at.elapsed().as_secs());
            age_secs.is_none_or(|a| a > w.limit_secs).then(|| Stale {
                list: w.list.name,
                job: w.list.job,
                age_secs,
                limit_secs: w.limit_secs,
                setting: w.list.limit.name,
                reason: w.status.reason(),
            })
        });
        past.collect()
    }

    pub(crate) fn json(&self) -> serde_json::Value {
        self.stale().iter().map(Stale::json).collect()
    }

    /// What this replica's row says of its lists ([`ListWatch::node`]).
    async fn row(&self, stale: &[&'static str]) -> Option<Vec<String>> {
        if stale.is_empty() && !(self.serves && self.is_ready().await) {
            return None;
        }
        Some(stale.iter().map(|s| s.to_string()).collect())
    }

    async fn is_ready(&self) -> bool {
        let Some(ready) = self.ready.get() else {
            return false;
        };
        let mut asking = self.asking.lock().await;
        let checks = asking.get_or_insert_with(|| tokio::spawn(ready()));
        match tokio::time::timeout(READY_WAIT, checks).await {
            Ok(answered) => {
                *asking = None;
                answered.unwrap_or(false)
            }
            Err(_) => false,
        }
    }

    /// Say what changed since the last look: in the log, in the deployment's
    /// security events, and in this replica's row for the others to read.
    pub(crate) async fn look(&self, pool: &Pool, now: u64) {
        // Until the next look has had its time to answer.
        let fresh_until = Instant::now() + self.every_look + READY_WAIT;
        let stale = self.stale();
        let names: Vec<&'static str> = stale.iter().map(|s| s.list).collect();
        let before = {
            let mut last = self.stale.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *last, names.clone())
        };
        let node = self.watch.node.node();
        for s in stale.iter().filter(|s| !before.contains(&s.list)) {
            eprintln!("door: {}. `{}` reads it: {}", s.says(), s.job, s.reason);
            let age = s.age_secs.map_or("never-read".into(), |a| a.to_string());
            let detail = format!(
                "list={} node={node} age_secs={age} limit_secs={}",
                s.list, s.limit_secs
            );
            self.record("stale", detail, now);
        }
        for list in before.iter().filter(|l| !names.contains(l)) {
            eprintln!("door: the list `{list}` is fresh again");
            self.record("recovered", format!("list={list} node={node}"), now);
        }
        let row = self.row(&names).await;
        if self.watch.node.stale_lists(row, fresh_until) {
            self.watch.node.write().await;
        }
        let to = self.judge(pool).await.1;
        self.say_who_serves(to, now);
    }

    /// Say it when this replica leaves traffic, and to which one. If that one
    /// serves nobody ([`TAKES_TRAFFIC`]), this is where it can be seen.
    fn say_who_serves(&self, to: Option<String>, now: u64) {
        let before = {
            let mut left = self.left_to.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *left, to.clone())
        };
        match (before, to) {
            (None, Some(to)) => {
                eprintln!(
                    "door: this replica left traffic, because replica {to} serves with fresh \
                     lists. If no request is routed to {to}, set {TAKES_TRAFFIC}=off there"
                );
                let detail = format!("node={} to={to}", self.watch.node.node());
                self.record("left-traffic", detail, now);
            }
            (Some(_), None) => eprintln!("door: this replica is back in traffic"),
            _ => {}
        }
    }

    /// This process's `$nodes` row.
    pub(crate) fn node(&self) -> &NodeStatus {
        &self.watch.node
    }

    /// The deployment's security events.
    pub(crate) fn stream(&self) -> &ordo_secevent::Recorder {
        &self.watch.stream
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
    /// when a list here is stale. An answer that takes it out is said here
    /// too: it can be back before the next look, and nothing would say that
    /// it had left.
    pub(crate) async fn traffic(&self, pool: &Pool, now: u64) -> Traffic {
        let (traffic, to) = self.judge(pool).await;
        if to.is_some() {
            self.say_who_serves(to, now);
        }
        traffic
    }

    /// [`DoorLists::traffic`], and the replica it leaves to.
    async fn judge(&self, pool: &Pool) -> (Traffic, Option<String>) {
        let stale = self.stale();
        if stale.is_empty() {
            return (Traffic::Fresh, None);
        }
        let what = stale.iter().map(Stale::says).collect::<Vec<_>>().join("; ");
        let keeps = |why: &str| {
            (
                Traffic::Keeps(format!("{what}. It keeps serving{why}")),
                None,
            )
        };
        if self.watch.serve {
            return keeps(&format!(": {SERVE_WHEN_STALE} is on"));
        }
        let said = self.watch.node.said_stale_for();
        if said.is_none_or(|d| d < self.every_look) {
            return keeps(" until the other replicas could read that it is stale");
        }
        let me = self.watch.node.node();
        // Rows that cannot be read are of replicas not known to be fresh.
        let all = ordo_exec::nodes::live(pool).await.unwrap_or_default();
        let Some(to) = all.iter().find(|n| n.node != me && n.serves_fresh()) else {
            return keeps(": no other replica is known to be fresh");
        };
        let to = &to.node;
        let why = format!(
            "{what}. Replica {to} serves with fresh lists, so this one leaves traffic until it \
             reads again. {SERVE_WHEN_STALE}=on keeps it serving. If no request is routed to \
             {to}, set {TAKES_TRAFFIC}=off there"
        );
        (Traffic::Leaves(why), Some(to.clone()))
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
