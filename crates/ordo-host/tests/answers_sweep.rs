//! `answers.sweep`: the stored answers past `ORDO_IDEMPOTENCY_WINDOW_SECS` are
//! deleted in every database, on the job's own schedule.
//!
//! What one statement deletes is `ordo-exec/tests/replay_durable.rs`. Here is
//! the job that calls it, over a control database, one attached through
//! `$spacedb`, and one that cannot be reached.
//!
//! Needs a Postgres cluster (`scripts/conformance-pg.sh start`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use ordo_conformance::{Fixture, Pg};
use ordo_crypto::custody::{KeyProvider, SpaceId};
use ordo_exec::route::{AttachedPools, Installed, PoolResolver};
use ordo_exec::spacedb::{self, DbAttachment, DbCustody};
use ordo_exec::{Pool, PoolConfig};
use ordo_host::metrics::Metrics;
use ordo_host::supervisor::{Plan, Supervisor};
use ordo_host::workers::AnswersSweep;

const HOUR: Duration = Duration::from_secs(3_600);

fn cfg(db: &str) -> PoolConfig {
    PoolConfig {
        db: db.into(),
        ..PoolConfig::from_env()
    }
}

/// An empty database with the platform's tables and 4 answers: 3 stored 2 hours
/// ago, and `new`. The job below takes 1 of each database in a pass.
async fn with_answers(db: &str) -> Pool {
    let pg = Pg::named(db);
    pg.exec("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .expect("clean");
    let empty = Fixture::from_source("", "").expect("an empty source compiles");
    pg.exec(&empty.ddl).expect("the members table");
    let pool = Pool::connect(cfg(db)).await.expect("pool");
    pool.ensure_platform_tables().await.expect("tables");
    for sql in [
        ordo_exec::replay_cache::IDEMPOTENCY_DDL,
        "INSERT INTO \"$idempotency\" (\"$space\", \"principal\", \"op\", \"key\", \
           \"fingerprint\", \"state\", \"reserved_at\", \"stored_at\") VALUES \
         ('acme', 'ada', 'op', 'a', 'f', 'done', now(), now() - interval '2 hours'), \
         ('acme', 'ada', 'op', 'b', 'f', 'done', now(), now() - interval '2 hours'), \
         ('acme', 'ada', 'op', 'c', 'f', 'done', now(), now() - interval '2 hours'), \
         ('acme', 'ada', 'op', 'new', 'f', 'done', now(), now())",
    ] {
        pool.rows(sql).await.expect("answers");
    }
    pool
}

async fn attach(control: &Pool, space: &str, db: &str) {
    let to = PoolConfig::from_env();
    let to = DbAttachment {
        host: to.host,
        port: to.port,
        user: to.user,
        db: db.into(),
        credential: "local".into(),
        custody: DbCustody::PlatformManaged,
        attached_at: 1,
        attached_by: "mem_owner".into(),
    };
    spacedb::attach(control, &SpaceId(space.into()), &to)
        .await
        .expect("attached");
}

async fn answers(pool: &Pool) -> Vec<String> {
    let rows = pool.rows("SELECT \"key\" FROM \"$idempotency\" ORDER BY 1");
    let rows = rows.await.expect("read");
    rows.into_iter().filter_map(|r| r[0].clone()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_job_deletes_old_answers_in_every_database() {
    const CONTROL: &str = "ordo_answers_sweep_control";
    const TENANT: &str = "ordo_answers_sweep_tenant";
    let control = with_answers(CONTROL).await;
    let tenant = with_answers(TENANT).await;
    spacedb::ensure_table(&control).await.expect("$spacedb");
    // The one that is not there comes first by name, and stops nobody.
    attach(&control, "spc_a_gone", "ordo_answers_sweep_no_such_db").await;
    attach(&control, "spc_b_tenant", TENANT).await;
    let pools: Arc<dyn PoolResolver> = Arc::new(AttachedPools::new(
        control.clone(),
        control.clone(),
        PoolConfig {
            size: 2,
            ..PoolConfig::from_env()
        },
        Arc::new(Installed::new().as_configured("local")),
    ));
    let space = SpaceId("spc_answers_sweep".into());
    let keys: Arc<dyn KeyProvider> = Arc::new(ordo_crypto::TestProvider::with_space(&space.0));
    let deployment =
        ordo_host::deploy::Deployment::empty(space.clone(), control.clone(), keys.clone());
    let sup = Supervisor::start(
        control.clone(),
        keys,
        deployment.expect("empty"),
        Arc::new(Metrics::new()),
        space,
        cfg(CONTROL),
        Plan {
            workers: vec![Arc::new(AnswersSweep {
                pools,
                window: HOUR,
                period: Duration::from_secs(1),
                most: 1,
            })],
            ..Plan::default()
        },
    )
    .await
    .expect("the supervisor starts");

    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(20)
        && (answers(&control).await.len() > 1 || answers(&tenant).await.len() > 1)
    {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(answers(&control).await, ["new"]);
    assert_eq!(answers(&tenant).await, ["new"]);
    let health = sup.health()["answers.sweep"].clone();
    assert_eq!(health["enabled"], serde_json::json!(true), "{health}");
    assert_eq!(health["failures"], serde_json::json!(0), "{health}");
    sup.shutdown(Duration::from_secs(5)).await;
}
