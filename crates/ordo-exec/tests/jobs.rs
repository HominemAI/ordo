//! F5's remainder, executed: commit-only firing, and clock leadership as two separate properties.

use ordo_conformance::RunOnPsql;
use std::time::Duration;

use ordo_exec::{Pool, PoolConfig};

/// Each test owns its database. These suites run in parallel and every
/// one of them starts by emptying the schedules, so a shared database has one
/// test deleting another's committed work — which is exactly the failure
/// that showed up the first time this was written.
async fn fresh(db: &str, size: usize) -> Pool {
    let admin = ordo_conformance::Pg {
        db: "postgres".into(),
        ..ordo_conformance::Pg::default()
    };
    let _ = admin.exec(&format!("CREATE DATABASE {db}"));
    let pool = Pool::connect(PoolConfig {
        db: db.to_string(),
        size,
        acquire_timeout: Duration::from_millis(500),
        ..PoolConfig::from_env()
    })
    .await
    .expect("boot");
    pool.rows("DELETE FROM \"$schedules\"").await.unwrap();
    pool
}

/// Leadership and fires-once are separate properties, and the schedule
/// row's own claim is the one that actually delivers "once".
#[tokio::test(flavor = "multi_thread")]
async fn leadership_bounds_who_tries_and_the_claim_delivers_once() {
    let pool = fresh("ordo_jobs_clock", 6).await;
    let setup = pool.begin().await.unwrap();
    setup.schedule("nightly", 100).await.unwrap();
    setup.commit().await.unwrap();

    // At-most-one-holder: a second contender for the same realm fails to
    // take leadership while the first holds it.
    let leader = pool.begin().await.unwrap();
    assert!(leader.try_lead(42).await.unwrap(), "first claim wins");
    let contender = pool.begin().await.unwrap();
    assert!(
        !contender.try_lead(42).await.unwrap(),
        "a second replica does not also lead"
    );
    // ...and leadership is per realm, not global.
    assert!(contender.try_lead(43).await.unwrap());
    contender.rollback().await.unwrap();

    // Fires-once comes from the claim, NOT from leadership. Two firers
    // racing the same due schedule: one claims it, the other sees nothing.
    let x = pool.begin().await.unwrap();
    let y = pool.begin().await.unwrap();
    let due_x = x.claim_due(150, 100).await.unwrap();
    let due_y = y.claim_due(150, 100).await.unwrap();
    assert_eq!(
        due_x.len() + due_y.len(),
        1,
        "fired exactly once: {due_x:?} {due_y:?}"
    );
    x.commit().await.unwrap();
    y.commit().await.unwrap();

    // The advance committed with the claim, so it is not due again yet.
    let again = pool.begin().await.unwrap();
    assert!(again.claim_due(150, 100).await.unwrap().is_empty());
    // And it IS due once the clock passes the new time.
    assert_eq!(again.claim_due(260, 100).await.unwrap(), vec!["nightly"]);
    again.commit().await.unwrap();

    let count = pool
        .rows("SELECT \"fires\" FROM \"$schedules\" WHERE \"name\" = 'nightly'")
        .await
        .unwrap();
    assert_eq!(
        count[0][0].as_deref(),
        Some("2"),
        "two fires, no duplicates"
    );
    leader.rollback().await.unwrap();
}

/// A crash before firing leaves the schedule due; a crash after leaves it
/// advanced. There is no ordering in which it fires twice or vanishes.
#[tokio::test(flavor = "multi_thread")]
async fn a_crashed_firer_leaves_the_schedule_due() {
    let pool = fresh("ordo_jobs_crash", 4).await;
    let setup = pool.begin().await.unwrap();
    setup.schedule("hourly", 10).await.unwrap();
    setup.commit().await.unwrap();

    // Claim, then die without committing.
    let doomed = pool.begin().await.unwrap();
    assert_eq!(doomed.claim_due(20, 60).await.unwrap(), vec!["hourly"]);
    drop(doomed);

    // Still due — the fire never happened, so it must still be owed.
    let next = pool.begin().await.unwrap();
    assert_eq!(
        next.claim_due(20, 60).await.unwrap(),
        vec!["hourly"],
        "a crash before commit leaves the work owed"
    );
    next.commit().await.unwrap();
    let after = pool.begin().await.unwrap();
    assert!(after.claim_due(20, 60).await.unwrap().is_empty());
    after.rollback().await.unwrap();
}

/// The property joined to a real write: an accepted write publishes its
/// invalidation, and a REFUSED one publishes nothing — because the signal
/// is sent in the transaction the refusal rolls back.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_publishes_its_invalidation_only_when_it_commits() {
    use std::sync::{Arc, Mutex};

    use ordo_conformance::{Fixture, Pg, WriteLog};
    use ordo_exec::Executor;

    let f = Fixture::load().expect("fixture");
    let admin = Pg {
        db: "postgres".into(),
        ..Pg::default()
    };
    let _ = admin.exec("CREATE DATABASE ordo_jobs_write");
    let pg = Pg {
        db: "ordo_jobs_write".into(),
        ..Pg::default()
    };
    f.reset(&pg).expect("seeded");
    let pool = fresh("ordo_jobs_write", 4).await;
    let schema = f.schema.clone();
    let registry = f.registry.clone();
    let fixture = Arc::new(f);
    let log = Arc::new(Mutex::new(WriteLog::new()));
    let x = Executor {
        pool: pool.clone(),
        schema,
        registry,
        keys: fixture.keys.clone(),
        space: ordo_conformance::fixture_space(),
    };

    let (_listener, mut heard) =
        ordo_exec::jobs::listen(&pool.config(), &[ordo_exec::jobs::INVALIDATE_CHANNEL])
            .await
            .expect("listening");
    // Postgres delivers notices in commit order, so the next one heard is the
    // first one sent since the last.
    let mut next = async || {
        tokio::time::timeout(Duration::from_secs(10), heard.recv())
            .await
            .expect("in time")
            .expect("still listening")
            .payload
    };

    // Bram cannot write in proj_1: the whole group rolls back, and the
    // invalidation rolls back with it.
    let e = x
        .write_leased(
            fixture.clone(),
            log.clone(),
            r#"renameTask($task: "task_1", $title: "refused")"#.into(),
            "mem_2".into(),
            None,
        )
        .await
        .expect_err("guard refuses");
    assert!(format!("{e}").contains("access_guard"), "{e}");

    // Ana's write commits and is the first one heard, and the signal names the entity — not the rows,
    // which subscribers refetch under their own guards.
    x.write_leased(
        fixture.clone(),
        log.clone(),
        r#"renameTask($task: "task_1", $title: "published")"#.into(),
        "mem_1".into(),
        None,
    )
    .await
    .expect("Ana may write");
    assert_eq!(next().await, "tasks");

    // A multi-row group invalidates every entity it touched: the acl
    // create and its bootstrap access row are two entities, one commit.
    x.write_leased(
        fixture.clone(),
        log.clone(),
        r#"addBoard($name: "jobs board")"#.into(),
        "mem_3".into(),
        None,
    )
    .await
    .expect("exempt create");
    assert_eq!(next().await, "boards");
    // And nothing after it: the group's own entity, once.
    let tx = pool.begin().await.unwrap();
    tx.notify(ordo_exec::jobs::INVALIDATE_CHANNEL, "last")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(next().await, "last");
}

/// A write with no log to append to leaves no row in any table of Ordo's own.
/// Each one queued a row in `$jobs`, which nothing read or deleted,
/// so that table grew for as long as a deployment was written to
/// (2026-12-30).
#[tokio::test(flavor = "multi_thread")]
async fn steady_writes_queue_nothing() {
    use std::sync::{Arc, Mutex};

    use ordo_conformance::{Fixture, Pg, WriteLog};
    use ordo_exec::Executor;

    const DB: &str = "ordo_jobs_bounded";
    let f = Fixture::load().expect("fixture");
    f.reset(&Pg::named(DB)).expect("seeded");
    let pool = fresh(DB, 4).await;
    let x = Executor {
        pool: pool.clone(),
        schema: f.schema.clone(),
        registry: f.registry.clone(),
        keys: f.keys.clone(),
        space: ordo_conformance::fixture_space(),
    };
    let fixture = Arc::new(f);
    let log = Arc::new(Mutex::new(WriteLog::new()));
    let before = platform_rows(&pool).await;
    for n in 0..20 {
        x.write_leased(
            fixture.clone(),
            log.clone(),
            format!(r#"renameTask($task: "task_1", $title: "title {n}")"#),
            "mem_1".into(),
            None,
        )
        .await
        .expect("Ana may write");
    }
    let after = platform_rows(&pool).await;
    let grown: Vec<_> = after
        .iter()
        .map(|(t, n)| (t.as_str(), n - before.get(t).unwrap_or(&0)))
        .filter(|(_, more)| *more != 0)
        .collect();
    assert_eq!(grown, [], "rows added by 20 writes");
    // The count looked at them: this is one that every database has.
    assert!(after.contains_key("$schedules"), "{after:?}");
}

/// How many rows each of Ordo's own tables holds.
async fn platform_rows(pool: &Pool) -> std::collections::BTreeMap<String, i64> {
    let tables = pool
        .rows(
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = current_schema() AND table_name LIKE '$%'",
        )
        .await
        .unwrap();
    let mut held = std::collections::BTreeMap::new();
    for t in tables {
        let t = t[0].clone().unwrap();
        let n = pool.rows(&format!("SELECT count(*) FROM \"{t}\"")).await;
        held.insert(t, n.unwrap()[0][0].as_deref().unwrap().parse().unwrap());
    }
    held
}

/// The leader's own session has the limits, and not only the text that sets
/// them: without the call a lost machine kept the lead for over 2 hours.
#[tokio::test(flavor = "multi_thread")]
async fn the_leaders_session_notices_a_lost_machine() {
    const DB: &str = "ordo_jobs_lost_leader";
    let _pool = fresh(DB, 2).await;
    let cfg = PoolConfig {
        db: DB.into(),
        ..PoolConfig::from_env()
    };
    let lost = Duration::from_secs(40);
    let leader = ordo_exec::jobs::Leadership::acquire(&cfg, "lost", lost).await;
    let leader = leader.expect("dials").expect("leads");
    // `source`, because the values read 0 on a socket that is not TCP, and on
    // a system without the option.
    let rows = leader
        .session()
        .query(
            "SELECT name FROM pg_settings WHERE source = 'session' \
             AND name LIKE 'tcp\\_%' ORDER BY name",
            &[],
        )
        .await
        .expect("read");
    let set: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
    assert_eq!(
        set,
        [
            "tcp_keepalives_count",
            "tcp_keepalives_idle",
            "tcp_keepalives_interval",
            "tcp_user_timeout"
        ]
    );
}

/// A listener whose connection is cut opens another by itself, says that it
/// was away, and hears again. It ended for good, and a server went deaf to
/// deploys, new tenants, pins and key changes until a restart (2026-12-30).
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_listener_is_opened_again_and_says_so() {
    use ordo_exec::jobs::{keep_listening, Heard, Notification, KEYS_CHANNEL, MEMBERS_CHANNEL};
    let pool = fresh("ordo_jobs_relisten", 2).await;
    let mut heard = keep_listening(&pool.config(), &[MEMBERS_CHANNEL, KEYS_CHANNEL]).await;
    let ten = Duration::from_secs(10);
    for channel in [MEMBERS_CHANNEL, KEYS_CHANNEL] {
        let say = format!("SELECT pg_notify('{channel}', 'acme')");
        let notice = Heard::Notice(Notification {
            channel: channel.into(),
            payload: "acme".into(),
        });
        pool.rows(&say).await.unwrap();
        let first = tokio::time::timeout(ten, heard.recv()).await;
        assert_eq!(first.expect("in time"), Some(notice.clone()));

        let cut = pool
            .rows(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
                 WHERE datname = current_database() AND query LIKE 'LISTEN %'",
            )
            .await
            .unwrap();
        assert_eq!(cut.len(), 1, "one connection for every channel");
        let away = tokio::time::timeout(ten, heard.recv()).await;
        assert_eq!(away.expect("in time"), Some(Heard::Reopened));
        pool.rows(&say).await.unwrap();
        let again = tokio::time::timeout(ten, heard.recv()).await;
        assert_eq!(again.expect("in time"), Some(notice));
    }
}
