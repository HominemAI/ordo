//! The deployment's background jobs, for the console's Health page
//! (`docs/plan-host-jobs.md` C9): `ordo-host`'s own supervisor over jobs that
//! do nothing, or fail when a test says so. What the page reads is what a
//! deployment answers: the supervisor writes each replica's row, and
//! `ordo_host::serve::replicas` reads them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ordo_exec::{Pool, PoolConfig};
use ordo_host::door_lists::ListWatch;
use ordo_host::node_status::NodeStatus;
use ordo_host::supervisor::{Plan, Supervisor, Timing};
use ordo_host::worker::{BoxFut, Cadence, Progress, Worker, WorkerCtx, WorkerError};
use serde_json::{json, Value};

/// The jobs each replica runs, under names a deployment has, and whether only
/// the leader runs it.
const JOBS: [(&str, bool); 4] = [
    ("blob.gc", true),
    ("mail.send", false),
    ("sessions.refresh", false),
    ("triggers.clock", true),
];

/// A job, and why each pass fails while it is set.
struct Job(&'static str, bool, Arc<Mutex<Option<String>>>);

impl Worker for Job {
    fn name(&self) -> &'static str {
        self.0
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(Duration::from_millis(200))
    }
    fn requires_leadership(&self) -> bool {
        self.1
    }
    fn run<'a>(&'a self, _: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            match self.2.lock().expect("fails lock").as_deref() {
                Some(why) => Err(why.into()),
                None => Ok(Progress::did(1)),
            }
        })
    }
}

struct Replica {
    node: Arc<NodeStatus>,
    supervisor: Supervisor,
    beats: tokio::task::JoinHandle<()>,
    fails: HashMap<&'static str, Arc<Mutex<Option<String>>>>,
}

pub struct Jobs {
    pool: Pool,
    home: &'static str,
    replicas: tokio::sync::Mutex<HashMap<String, Replica>>,
}

impl Jobs {
    /// `first` is the door's own replica, which is always there.
    pub async fn start(home: &'static str, first: Arc<NodeStatus>) -> Jobs {
        // Its own connections, so a job never waits for the door's.
        let pool = Pool::connect(PoolConfig {
            size: 3,
            ..PoolConfig::from_env()
        })
        .await
        .expect("e2e door: the jobs' connections");
        pool.ensure_platform_tables()
            .await
            .expect("e2e door: the platform tables");
        let jobs = Jobs {
            pool,
            home,
            replicas: Default::default(),
        };
        jobs.add(first).await;
        jobs
    }

    async fn add(&self, node: Arc<NodeStatus>) {
        let keys: Arc<dyn ordo_crypto::KeyProvider> =
            Arc::new(ordo_crypto::TestProvider::with_space(self.home));
        let space = ordo_crypto::SpaceId(self.home.into());
        let deployment =
            ordo_host::deploy::Deployment::empty(space.clone(), self.pool.clone(), keys.clone())
                .expect("e2e door: a deployment with no program");
        let fails: HashMap<_, _> = JOBS.iter().map(|(n, _)| (*n, Arc::default())).collect();
        let workers = JOBS.iter().map(|(name, leader)| {
            let fails: &Arc<Mutex<Option<String>>> = &fails[name];
            Arc::new(Job(name, *leader, fails.clone())) as Arc<dyn Worker>
        });
        let plan = Plan {
            workers: workers.collect(),
            disabled: vec![("usage.flush".into(), "ORDO_USAGE_LEDGER is off".into())],
            // A deployment's own, sped up: a job is quarantined in seconds and
            // tried every second from then on.
            timing: Timing {
                backoff_unit: Duration::from_millis(10),
                leader_tick: Duration::from_millis(500),
                retry_max: Duration::from_secs(1),
                settle: Duration::from_secs(1),
                ..Timing::default()
            },
            lists: Some(ListWatch {
                limits: HashMap::new(),
                serve: true,
                takes_traffic: true,
                unread: Vec::new(),
                node: node.clone(),
                stream: Arc::default(),
            }),
            ..Plan::default()
        };
        let supervisor = Supervisor::start(
            self.pool.clone(),
            keys,
            deployment,
            Arc::new(ordo_host::metrics::Metrics::new()),
            space,
            PoolConfig::from_env(),
            plan,
        )
        .await
        .expect("e2e door: the jobs start");
        let beats = node.spawn_heartbeat();
        let replica = Replica {
            node: node.clone(),
            supervisor,
            beats,
            fails,
        };
        self.replicas.lock().await.insert(node.node(), replica);
    }

    /// `POST /e2e/jobs`. `{node, job, fails}` makes that replica's job fail
    /// with `fails`, or work again where it is null; a replica not there yet
    /// is started. `{node, gone: true}` stops one.
    pub async fn say(&self, body: &Value) -> Result<(), String> {
        let node = body["node"].as_str().ok_or("name a node")?.to_string();
        if body["gone"] == true {
            let gone = self.replicas.lock().await.remove(&node);
            let gone = gone.ok_or_else(|| format!("no replica {node}"))?;
            gone.beats.abort();
            gone.supervisor.shutdown(Duration::from_secs(5)).await;
            gone.node.leave().await;
            return Ok(());
        }
        if !self.replicas.lock().await.contains_key(&node) {
            let beat = Duration::from_secs(1);
            self.add(NodeStatus::new(self.pool.clone(), node.clone(), beat))
                .await;
        }
        let Some(job) = body["job"].as_str() else {
            return Ok(());
        };
        let all = self.replicas.lock().await;
        let fails = all[&node].fails.get(job);
        let fails = fails.ok_or_else(|| format!("no job {job}"))?;
        *fails.lock().expect("fails lock") = body["fails"].as_str().map(str::to_string);
        Ok(())
    }

    /// What `/health/deep` says of the jobs, answered by the replica `first`.
    pub async fn health(&self, first: &str) -> Value {
        let nodes = ordo_exec::nodes::live(&self.pool).await.unwrap_or_default();
        let failing = nodes.iter().any(|n| !n.failing_jobs().is_empty());
        let all = self.replicas.lock().await;
        let asked = &all[first].supervisor;
        json!({
            "status": if failing { "degraded" } else { "ok" },
            "workers": asked.health(),
            "supervisor": asked.overview(),
            "replicas": ordo_host::serve::replicas(&nodes),
        })
    }
}
