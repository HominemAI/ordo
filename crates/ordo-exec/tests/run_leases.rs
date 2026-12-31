//! A claim on `$triggerruns` is a lease (`docs/plan-run-claims.md` section
//! 11, tests 1 to 6 and 8 to 10): it hides the row, ends by itself, is
//! renewed by key, and fences every settle. Replicas of the version before
//! run beside it.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`). Every
//! test owns its database.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use ordo_exec::lease::{self, BootId, Claim, Leases, Settle, Settled};
use ordo_exec::triggers::{self, Retries, MAX_ATTEMPTS, RUNS, TRIGGERS_DDL};
use ordo_exec::{sql_lit, Pool, PoolConfig, PoolError};

/// `$triggerruns` as the version before leases made it.
const OLD_DDL: &str = "CREATE TABLE \"$triggerruns\" ( \
  \"space\" text NOT NULL, \
  \"run_key\" text NOT NULL, \
  \"listener\" text NOT NULL, \
  \"payload\" text NOT NULL, \
  \"attempts\" int NOT NULL DEFAULT 0, \
  \"next_attempt\" bigint NOT NULL DEFAULT 0, \
  \"claimed\" boolean NOT NULL DEFAULT false, \
  PRIMARY KEY (\"space\", \"run_key\") \
)";

async fn pool(db: &str) -> Pool {
    let _ = ordo_conformance::Pg::named(db);
    let pool = Pool::connect(PoolConfig {
        db: db.to_string(),
        size: 6,
        acquire_timeout: Duration::from_secs(5),
        ..PoolConfig::from_env()
    })
    .await
    .expect("boot");
    for t in ["$triggerruns", "$deadletters"] {
        pool.rows(&format!("DELETE FROM \"{t}\"")).await.unwrap();
    }
    pool
}

/// A second pool on the same database, standing for a second replica.
async fn beside(db: &str) -> Pool {
    Pool::connect_without_ddl(PoolConfig {
        db: db.to_string(),
        size: 6,
        ..PoolConfig::from_env()
    })
    .await
    .expect("the second replica dials")
}

async fn enqueue(pool: &Pool, keys: impl IntoIterator<Item = String>) {
    for k in keys {
        pool.rows(&format!(
            "INSERT INTO \"$triggerruns\" (\"space\", \"run_key\", \"listener\", \"payload\") \
             VALUES ('sp', {}, 'l', 'b')",
            sql_lit(&k)
        ))
        .await
        .unwrap();
    }
}

fn key(k: &str) -> Vec<String> {
    vec!["sp".into(), k.into()]
}

async fn cell(pool: &Pool, sql: &str) -> String {
    pool.rows(sql)
        .await
        .unwrap()
        .first()
        .and_then(|r| r.first().cloned().flatten())
        .unwrap_or_default()
}

/// One row, whole, as text.
async fn row(pool: &Pool, k: &str) -> String {
    cell(
        pool,
        &format!(
            "SELECT r::text FROM \"$triggerruns\" AS r WHERE \"run_key\" = {}",
            sql_lit(k)
        ),
    )
    .await
}

async fn claim(pool: &Pool, by: &BootId, secs: u64, n: i64) -> Vec<Claim> {
    lease::claim(pool, &RUNS, by, secs, n, &[])
        .await
        .unwrap()
        .into_iter()
        .map(|(c, _)| c)
        .collect()
}

/// The row's lease ends now, with nothing else changed.
async fn end_leases(pool: &Pool) {
    pool.rows("UPDATE \"$triggerruns\" SET \"next_attempt\" = 0")
        .await
        .unwrap();
}

// ── mixed versions: the old statements, as the version before ran them ───

async fn old_claim(pool: &Pool, now: u64, n: i64) -> Result<Vec<(String, i32)>, PoolError> {
    let rows = pool
        .rows(&format!(
            "WITH \"next\" AS MATERIALIZED ( \
               SELECT \"space\", \"run_key\" FROM \"$triggerruns\" \
               WHERE NOT \"claimed\" AND \"next_attempt\" <= {now} \
               ORDER BY \"next_attempt\", \"run_key\" LIMIT {n} FOR UPDATE SKIP LOCKED) \
             UPDATE \"$triggerruns\" AS r SET \"claimed\" = true, \"attempts\" = r.\"attempts\" + 1 \
             FROM \"next\" WHERE r.\"space\" = \"next\".\"space\" AND r.\"run_key\" = \"next\".\"run_key\" \
             RETURNING r.\"space\", r.\"run_key\", r.\"listener\", r.\"payload\", r.\"attempts\""
        ))
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r[1].clone().unwrap(),
                r[4].clone().unwrap().parse().unwrap(),
            )
        })
        .collect())
}

async fn old_finish(pool: &Pool, k: &str) -> Result<(), PoolError> {
    pool.rows(&format!(
        "DELETE FROM \"$triggerruns\" WHERE \"space\" = 'sp' AND \"run_key\" = {}",
        sql_lit(k)
    ))
    .await
    .map(|_| ())
}

async fn old_fail(pool: &Pool, k: &str, at: u64) -> Result<(), PoolError> {
    pool.rows(&format!(
        "UPDATE \"$triggerruns\" SET \"claimed\" = false, \"next_attempt\" = {at} \
         WHERE \"space\" = 'sp' AND \"run_key\" = {}",
        sql_lit(k)
    ))
    .await
    .map(|_| ())
}

/// Later than any instant these tests write, for the old claim's clock.
const LATE: u64 = 1 << 40;

/// A database the version before made and filled, one run stranded in it,
/// brought to this version the way a boot does.
async fn upgraded(db: &str) -> Pool {
    let pool = pool(db).await;
    pool.rows("DROP TABLE \"$triggerruns\"").await.unwrap();
    pool.rows(OLD_DDL).await.unwrap();
    enqueue(&pool, ["stranded".into()]).await;
    assert_eq!(
        old_claim(&pool, LATE, 1).await.unwrap(),
        [("stranded".to_string(), 1)]
    );
    enqueue(&pool, ["waiting".into()]).await;
    pool.ensure_platform_tables().await.expect("the upgrade");
    // Twice, as every replica's boot does.
    pool.rows(TRIGGERS_DDL).await.expect("and again");
    pool
}

/// Test 10, the statements one by one.
#[tokio::test(flavor = "multi_thread")]
async fn an_old_claim_and_a_lease_are_told_apart_on_an_upgraded_table() {
    const DB: &str = "ordo_lease_mixed";
    let pool = upgraded(DB).await;
    assert_eq!(
        cell(&pool, "SELECT count(*) FROM \"$triggerruns\"").await,
        "2"
    );
    let new = BootId::mint();

    // The stranded run is not taken for a lease that ended, though its due
    // time is long past. The waiting one is claimed.
    let mine = claim(&pool, &new, 60, 10).await;
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].key, key("waiting"));

    // An old replica takes neither: a lease reads as claimed to it, even
    // once the lease has ended.
    assert!(old_claim(&pool, LATE, 10).await.unwrap().is_empty());

    // A lease given back is anyone's. The old replica claims it, and that is
    // an old claim: no lease, so no new replica takes it.
    let back = lease::retry(&pool, &RUNS, &new, &mine[0], 0).await.unwrap();
    assert_eq!(back, Settled::Done);
    assert_eq!(
        old_claim(&pool, LATE, 10).await.unwrap(),
        [("waiting".to_string(), 2)]
    );
    end_leases(&pool).await;
    assert!(claim(&pool, &new, 60, 10).await.is_empty());

    // Both are adopted once, and are due only after the grace.
    assert_eq!(lease::adopt(&pool, &RUNS, 100).await.unwrap(), 2);
    assert_eq!(lease::adopt(&pool, &RUNS, 100).await.unwrap(), 0);
    assert!(claim(&pool, &new, 60, 10).await.is_empty(), "in the grace");
    let left = cell(
        &pool,
        "SELECT min(\"next_attempt\") - floor(extract(epoch from clock_timestamp()))::bigint \
         FROM \"$triggerruns\"",
    )
    .await;
    assert!((95..=100).contains(&left.parse::<i64>().unwrap()), "{left}");

    // The old replica was alive after all: it fails the adopted run and
    // claims it again. That claim is not covered by the first grace, and
    // earns a fresh one.
    old_fail(&pool, "waiting", 0).await.unwrap();
    assert_eq!(
        old_claim(&pool, LATE, 10).await.unwrap(),
        [("waiting".to_string(), 3)]
    );
    end_leases(&pool).await;
    let mine = claim(&pool, &new, 60, 10).await;
    assert_eq!(mine.len(), 1, "the stranded run's grace ended: {mine:?}");
    assert_eq!(mine[0].key, key("stranded"));
    assert_eq!(mine[0].attempts, 2);
    assert_eq!(lease::adopt(&pool, &RUNS, 0).await.unwrap(), 1);

    // It finishes, unfenced, before anyone else has the row.
    old_finish(&pool, "waiting").await.unwrap();
    let end = lease::finish(&pool, &RUNS, &new, &mine[0]).await.unwrap();
    assert_eq!(end, Settled::Done);
    assert_eq!(
        cell(&pool, "SELECT count(*) FROM \"$triggerruns\"").await,
        "0"
    );
}

/// Test 10, all at once: old and new replicas drain one table together,
/// failing some runs on the way, with the adoption running throughout. Every
/// attempt is one replica's alone and every run finishes exactly once.
#[tokio::test(flavor = "multi_thread")]
async fn old_and_new_replicas_drain_one_table_and_every_run_finishes_once() {
    use std::sync::{Arc, Mutex};
    const DB: &str = "ordo_lease_rollout";
    const RUNS_N: usize = 150;
    let pool = upgraded(DB).await;
    old_finish(&pool, "stranded").await.unwrap();
    old_finish(&pool, "waiting").await.unwrap();
    enqueue(&pool, (0..RUNS_N).map(|i| format!("r{i:03}"))).await;

    // (run, attempt) for every attempt executed, and every finish.
    let executed: Arc<Mutex<Vec<(String, i32)>>> = Arc::default();
    let finished: Arc<Mutex<Vec<String>>> = Arc::default();
    // Every third run fails its first attempt.
    let fails = |k: &str, attempt: i32| attempt == 1 && k[1..].parse::<u32>().unwrap() % 3 == 0;

    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..4 {
        let (pool, executed, finished) = (beside(DB).await, executed.clone(), finished.clone());
        tasks.spawn(async move {
            let by = BootId::mint();
            loop {
                if i % 2 == 0 {
                    for (k, attempt) in old_claim(&pool, LATE, 5).await.unwrap() {
                        executed.lock().unwrap().push((k.clone(), attempt));
                        tokio::time::sleep(Duration::from_millis(1)).await;
                        if fails(&k, attempt) {
                            old_fail(&pool, &k, 0).await.unwrap();
                        } else {
                            finished.lock().unwrap().push(k.clone());
                            old_finish(&pool, &k).await.unwrap();
                        }
                    }
                } else {
                    for c in claim(&pool, &by, 60, 5).await {
                        let k = c.key[1].clone();
                        executed.lock().unwrap().push((k.clone(), c.attempts));
                        tokio::time::sleep(Duration::from_millis(1)).await;
                        let end = if fails(&k, c.attempts) {
                            lease::retry(&pool, &RUNS, &by, &c, 0).await.unwrap()
                        } else {
                            finished.lock().unwrap().push(k.clone());
                            lease::finish(&pool, &RUNS, &by, &c).await.unwrap()
                        };
                        assert_eq!(end, Settled::Done, "{c:?} was taken from its claimant");
                    }
                    lease::adopt(&pool, &RUNS, 600).await.unwrap();
                }
                if cell(&pool, "SELECT count(*) FROM \"$triggerruns\"").await == "0" {
                    return;
                }
            }
        });
    }
    tokio::time::timeout(Duration::from_secs(60), async {
        while let Some(t) = tasks.join_next().await {
            t.expect("a replica");
        }
    })
    .await
    .expect("the table drains");

    let executed = executed.lock().unwrap().clone();
    let once: HashSet<_> = executed.iter().cloned().collect();
    assert_eq!(once.len(), executed.len(), "an attempt ran on two replicas");
    let mut finishes: BTreeMap<String, usize> = BTreeMap::new();
    for k in finished.lock().unwrap().iter() {
        *finishes.entry(k.clone()).or_default() += 1;
    }
    assert_eq!(finishes.len(), RUNS_N, "a run was lost");
    assert!(finishes.values().all(|n| *n == 1), "{finishes:?}");
    assert_eq!(executed.len(), RUNS_N + RUNS_N / 3);
}

// ── the lease ────────────────────────────────────────────────────────────

/// Test 1.
#[tokio::test(flavor = "multi_thread")]
async fn two_claimers_never_get_one_row_and_a_claim_never_exceeds_its_chunk() {
    const DB: &str = "ordo_lease_race";
    let a = pool(DB).await;
    let b = beside(DB).await;
    enqueue(&a, (0..200).map(|i| format!("r{i:03}"))).await;
    // Statistics, so the plan is one a table with rows in it gets.
    a.rows("ANALYZE \"$triggerruns\"").await.unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    for pool in [a.clone(), b.clone(), a.clone(), b] {
        tasks.spawn(async move {
            let by = BootId::mint();
            let mut got = Vec::new();
            loop {
                let c = claim(&pool, &by, 60, 7).await;
                assert!(c.len() <= 7, "claimed {}", c.len());
                if c.is_empty() {
                    return got;
                }
                got.extend(c);
            }
        });
    }
    let mut all = Vec::new();
    while let Some(got) = tasks.join_next().await {
        all.extend(got.unwrap());
    }
    let keys: HashSet<_> = all.iter().map(|c| c.key.clone()).collect();
    assert_eq!((all.len(), keys.len()), (200, 200));
    assert!(all.iter().all(|c| (c.attempts, c.counted()) == (1, 0)));
}

/// Test 2, on the database's real clock.
#[tokio::test(flavor = "multi_thread")]
async fn a_claimed_row_comes_due_when_its_lease_ends_with_no_other_act() {
    const DB: &str = "ordo_lease_ends";
    let a = pool(DB).await;
    let b = beside(DB).await;
    enqueue(&a, ["r".into()]).await;
    let (one, two) = (BootId::mint(), BootId::mint());
    let started = std::time::Instant::now();
    let first = claim(&a, &one, 2, 10).await;
    assert_eq!(first.len(), 1);
    let again = loop {
        let c = claim(&b, &two, 2, 10).await;
        if !c.is_empty() {
            break c;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "never due");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    // Never early: the process that claimed it gives up at 2 s.
    assert!(
        started.elapsed() >= Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(again[0].attempts, 2);
}

/// Tests 3 and 4.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_replica_changes_nothing_after_the_row_was_claimed_again() {
    let pool = pool("ordo_lease_fence").await;
    enqueue(&pool, ["r".into()]).await;
    let (late, now) = (BootId::mint(), BootId::mint());
    let stale = claim(&pool, &late, 60, 1).await.remove(0);
    end_leases(&pool).await;
    let live = claim(&pool, &now, 60, 1).await.remove(0);
    assert_eq!((stale.attempts, live.attempts), (1, 2));
    let before = row(&pool, "r").await;

    let how = triggers::settle_failed(
        &Claim {
            attempts: MAX_ATTEMPTS,
            ..stale.clone()
        },
        "late",
        &Retries::default(),
    );
    let Settle::Take { insert } = how else {
        panic!("the last attempt dead-letters: {how:?}")
    };
    // The late claim, and one that carries the live attempt under another
    // `claimed_by`: a commit a failover lost.
    let same_attempt = live.clone();
    for c in [&stale, &same_attempt] {
        assert_eq!(
            lease::finish(&pool, &RUNS, &late, c).await.unwrap(),
            Settled::Lost
        );
        assert_eq!(
            lease::retry(&pool, &RUNS, &late, c, 5).await.unwrap(),
            Settled::Lost
        );
        assert_eq!(
            lease::spare(&pool, &RUNS, &late, c, 5).await.unwrap(),
            Settled::Lost
        );
        assert_eq!(
            lease::take(&pool, &RUNS, &late, c, &insert).await.unwrap(),
            Settled::Lost
        );
        let one = std::slice::from_ref(c);
        assert_eq!(lease::release(&pool, &RUNS, &late, one).await.unwrap(), 0);
        assert!(lease::begin(&pool, &RUNS, &late, one)
            .await
            .unwrap()
            .is_empty());
        assert!(lease::renew(&pool, &RUNS, &late, 600, one)
            .await
            .unwrap()
            .is_empty());
    }
    assert_eq!(row(&pool, "r").await, before, "the newer claim's row moved");
    assert_eq!(
        cell(&pool, "SELECT count(*) FROM \"$deadletters\"").await,
        "0"
    );
    assert_eq!(
        lease::take(&pool, &RUNS, &now, &live, &insert)
            .await
            .unwrap(),
        Settled::Done
    );
    assert_eq!(
        cell(&pool, "SELECT count(*) FROM \"$deadletters\"").await,
        "1"
    );
    assert_eq!(
        cell(&pool, "SELECT count(*) FROM \"$triggerruns\"").await,
        "0"
    );
}

/// Test 5.
#[tokio::test(flavor = "multi_thread")]
async fn a_renewal_extends_exactly_the_claims_it_names() {
    let pool = pool("ordo_lease_renew").await;
    enqueue(&pool, ["gone", "kept", "unlisted"].map(String::from)).await;
    let (me, other) = (BootId::mint(), BootId::mint());
    let mine = claim(&pool, &me, 60, 3).await;
    assert_eq!(mine.len(), 3);
    pool.rows("UPDATE \"$triggerruns\" SET \"next_attempt\" = 0 WHERE \"run_key\" = 'gone'")
        .await
        .unwrap();
    assert_eq!(claim(&pool, &other, 60, 3).await.len(), 1);
    end_leases(&pool).await;

    let listed: Vec<Claim> = mine
        .iter()
        .filter(|c| c.key[1] != "unlisted")
        .cloned()
        .collect();
    let kept = lease::renew(&pool, &RUNS, &me, 60, &listed).await.unwrap();
    assert_eq!(kept, HashSet::from([key("kept")]));
    let due = claim(&pool, &other, 60, 3).await;
    let mut due: Vec<_> = due.iter().map(|c| c.key[1].as_str()).collect();
    due.sort_unstable();
    assert_eq!(due, ["gone", "unlisted"], "both ran out; `kept` is renewed");
}

/// Test 5, on the claims one process has: a claim whose answer was lost is in
/// the table and in no task, and is not renewed.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_renews_only_the_claims_it_has_and_hears_of_the_lost_ones() {
    let pool = pool("ordo_lease_process").await;
    enqueue(&pool, ["a", "b", "c"].map(String::from)).await;
    let leases = Leases::new(RUNS, BootId::mint(), Duration::from_secs(60));
    let mut runs = triggers::claim_runs(&leases, &pool, 3, &[]).await.unwrap();
    runs.sort_by(|a, b| a.0.run_key.cmp(&b.0.run_key));
    let (_, c) = runs.pop().unwrap();
    let (_, b) = runs.pop().unwrap();
    let (_, a) = runs.pop().unwrap();
    drop(b); // its task ended with no settle
    end_leases(&pool).await;
    pool.rows("UPDATE \"$triggerruns\" SET \"attempts\" = 2 WHERE \"run_key\" = 'c'")
        .await
        .unwrap();
    assert_eq!(leases.renew(&pool).await.unwrap(), 1);
    assert_eq!(a.gone(), None);
    assert_eq!(c.lost().await, lease::Gone::Claimed);
    let due = cell(
        &pool,
        "SELECT string_agg(\"run_key\", ',' ORDER BY \"run_key\") FROM \"$triggerruns\" \
         WHERE \"next_attempt\" = 0",
    )
    .await;
    assert_eq!(due, "b,c");
    // Given back at shutdown: due at once, and the attempt is spared.
    drop(c);
    let waiting = tokio::spawn(async move { a.lost().await });
    assert_eq!(
        leases
            .release_all(&pool, Duration::from_secs(2))
            .await
            .unwrap(),
        1
    );
    assert_eq!(waiting.await.unwrap(), lease::Gone::Released);
    assert!(
        leases.claim(&pool, 3, &[]).await.unwrap().is_empty(),
        "closed"
    );
    let next = claim(&pool, &BootId::mint(), 60, 3).await;
    let a = next
        .iter()
        .find(|c| c.key == key("a"))
        .expect("due at once");
    assert_eq!((a.attempts, a.counted()), (2, 0));
}

/// A shutdown that meets a run which has just ended leaves its row to the
/// settle. The settle waits for a connection here, so the release gets to the
/// database first; given back, the finished run would run again.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_leaves_a_run_that_is_settling_to_its_settle() {
    const DB: &str = "ordo_leases_release_settle";
    let pool = pool(DB).await;
    let narrow = Pool::connect_without_ddl(PoolConfig {
        db: DB.to_string(),
        size: 1,
        acquire_timeout: Duration::from_secs(10),
        ..PoolConfig::from_env()
    })
    .await
    .unwrap();
    enqueue(&pool, ["ended".to_string(), "going".to_string()]).await;
    let leases = Leases::new(RUNS, BootId::mint(), Duration::from_secs(60));
    let mut got = leases.claim(&pool, 2, &[]).await.unwrap();
    let (going, _) = got.pop().unwrap();
    let (ended, _) = got.pop().unwrap();
    let [ended_key, going_key] = [&ended, &going].map(|l| l.claim().key[1].clone());

    let busy = narrow.begin().await.unwrap();
    let release = {
        let (leases, pool) = (leases.clone(), pool.clone());
        tokio::spawn(async move { leases.release_all(&pool, Duration::from_millis(500)).await })
    };
    // Told, and still its own to settle.
    ended.lost().await;
    let settle = tokio::spawn({
        let narrow = narrow.clone();
        async move { ended.settle(&narrow, &Settle::Finish).await }
    });
    assert_eq!(
        release.await.unwrap().unwrap(),
        1,
        "only the unfinished run"
    );
    busy.commit().await.unwrap();
    assert_eq!(settle.await.unwrap().unwrap(), Settled::Done);
    assert_eq!(row(&pool, &ended_key).await, "");
    assert!(!row(&pool, &going_key).await.is_empty());
}

/// A claim nobody renews is given up by the process's own clock, a lease
/// after it was sent. The row comes due later than that.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_gives_up_before_its_row_comes_due() {
    let pool = pool("ordo_lease_deadline").await;
    enqueue(&pool, ["r".into()]).await;
    let leases = Leases::new(RUNS, BootId::mint(), Duration::from_secs(1));
    let before = cell(&pool, "SELECT extract(epoch from clock_timestamp())").await;
    let sent = std::time::Instant::now();
    let (_, lease) = triggers::claim_runs(&leases, &pool, 1, &[])
        .await
        .unwrap()
        .remove(0);
    let due = cell(&pool, "SELECT \"next_attempt\" FROM \"$triggerruns\"").await;
    let hidden = due.parse::<f64>().unwrap() - before.parse::<f64>().unwrap();
    assert!(hidden > 1.0, "the row is due {hidden} s after the claim");
    assert_eq!(lease.lost().await, lease::Gone::Expired);
    assert!(sent.elapsed() >= Duration::from_secs(1));
}

/// Test 6: a run enqueued by a replica whose clock is a day ahead, or
/// decades behind, is due at once and leased by the database's clock. No
/// statement of the lease takes a time.
#[tokio::test(flavor = "multi_thread")]
async fn no_replica_clock_reaches_a_queue_row() {
    let pool = pool("ordo_lease_clock").await;
    let sp = ordo_commandlog::SpaceId("sp".into());
    let ahead = ordo_exec::clock::now_secs() + 86_400;
    ordo_exec::skips::ensure_tables(&pool).await.unwrap();
    for (i, now) in [ahead, 100].into_iter().enumerate() {
        let r = triggers::ClockRoutine {
            routine: format!("skewed{i}"),
            version: "1".into(),
            schedule: ordo_syntax::trigger::Schedule::parse("every 5m").unwrap(),
        };
        let tx = pool.begin().await.unwrap();
        tx.schedule(&r.key(), 0).await.unwrap();
        tx.commit().await.unwrap();
        pool.rows(&format!(
            "UPDATE \"$schedules\" SET \"next_due\" = 0 WHERE \"name\" = {}",
            sql_lit(&r.key())
        ))
        .await
        .unwrap();
        let fired = triggers::fire_clock(&pool, &sp, &[r], now).await.unwrap();
        assert_eq!(fired.len(), 1);
    }
    let by = BootId::mint();
    assert_eq!(claim(&pool, &by, 60, 10).await.len(), 2, "both due at once");
    let off = cell(
        &pool,
        "SELECT max(abs(\"next_attempt\" - 61 - extract(epoch from clock_timestamp())))::int \
         FROM \"$triggerruns\"",
    )
    .await;
    assert!(off.parse::<i64>().unwrap() <= 3, "{off}");
}

/// Test 8.
#[tokio::test(flavor = "multi_thread")]
async fn the_claim_after_the_last_attempt_is_a_dead_letter() {
    let pool = pool("ordo_lease_last").await;
    enqueue(&pool, ["r".into(), "spared".into()]).await;
    pool.rows(&format!(
        "UPDATE \"$triggerruns\" SET \"attempts\" = {MAX_ATTEMPTS}, \
         \"spared\" = CASE WHEN \"run_key\" = 'spared' THEN 1 ELSE 0 END"
    ))
    .await
    .unwrap();
    let leases = Leases::new(RUNS, BootId::mint(), Duration::from_secs(60));
    for (run, lease) in triggers::claim_runs(&leases, &pool, 10, &[]).await.unwrap() {
        let past = triggers::past_last_attempt(lease.claim(), &Retries::default());
        if run.run_key == "spared" {
            assert_eq!(past, None, "a spared claim does not count");
            continue;
        }
        let why = past.expect("no attempt is left");
        assert_eq!(
            why,
            "the replica running attempt 5 stopped; no attempt is left"
        );
        let how = triggers::dead_letter(lease.claim().counted(), &why);
        assert_eq!(lease.settle(&pool, &how).await.unwrap(), Settled::Done);
    }
    let dead = triggers::dead_letters(&pool, &ordo_commandlog::SpaceId("sp".into()))
        .await
        .unwrap();
    assert_eq!(dead.len(), 1);
    assert_eq!((dead[0].run_key.as_str(), dead[0].attempts), ("r", 5));
    assert!(dead[0].reason.contains("attempt 5 stopped"), "{dead:?}");
}

/// Test 7, and what an attempt is. A claim counts none, however it ends. The
/// mark that the work begins counts 1, once however often it is sent. A
/// spared release gives it back, a retry keeps it, and `attempts`, the fence,
/// rises with every claim.
#[tokio::test(flavor = "multi_thread")]
async fn an_attempt_is_counted_when_the_work_begins_and_a_spared_one_is_not() {
    let pool = pool("ordo_lease_counts").await;
    enqueue(&pool, ["r".into()]).await;
    let by = BootId::mint();
    let counts = "SELECT \"attempts\" || ' ' || \"attempts\" - \"spared\" FROM \"$triggerruns\"";
    let counts = counts.replace("\"attempts\" - \"spared\"", "(\"attempts\" - \"spared\")");
    // Claimed and left to run out: a process that stopped.
    claim(&pool, &by, 60, 1).await;
    assert_eq!(cell(&pool, &counts).await, "1 0");
    end_leases(&pool).await;
    // Begun, marked twice as a lost answer would have it, and spared.
    let c = claim(&pool, &by, 60, 1).await;
    for _ in 0..2 {
        assert_eq!(lease::begin(&pool, &RUNS, &by, &c).await.unwrap().len(), 1);
        assert_eq!(cell(&pool, &counts).await, "2 1");
    }
    let spared = lease::spare(&pool, &RUNS, &by, &c[0], 0).await.unwrap();
    assert_eq!(spared, Settled::Done);
    assert_eq!(cell(&pool, &counts).await, "2 0");
    // Begun and given back by a shutdown.
    let c = claim(&pool, &by, 60, 1).await;
    lease::begin(&pool, &RUNS, &by, &c).await.unwrap();
    assert_eq!(lease::release(&pool, &RUNS, &by, &c).await.unwrap(), 1);
    assert_eq!(cell(&pool, &counts).await, "3 0");
    // Failed, whether or not it had begun.
    for (begins, after) in [(true, "4 1"), (false, "5 2")] {
        let c = claim(&pool, &by, 60, 1).await;
        if begins {
            lease::begin(&pool, &RUNS, &by, &c).await.unwrap();
        }
        let back = lease::retry(&pool, &RUNS, &by, &c[0], 0).await.unwrap();
        assert_eq!(back, Settled::Done);
        assert_eq!(cell(&pool, &counts).await, after);
    }
}

/// 600 claims at once: every one is renewed by key in 1 statement, all are
/// marked as begun together, and only the ones a claim skips are left.
#[tokio::test(flavor = "multi_thread")]
async fn hundreds_of_claims_are_renewed_and_begun_together() {
    let pool = pool("ordo_lease_many").await;
    enqueue(&pool, (0..600).map(|i| format!("r{i:03}"))).await;
    pool.rows(
        "INSERT INTO \"$triggerruns\" (\"space\", \"run_key\", \"listener\", \"payload\") \
         VALUES ('busy', 'a', 'l', 'b')",
    )
    .await
    .unwrap();
    let leases = Leases::new(RUNS, BootId::mint(), Duration::from_secs(60));
    let got = leases
        .claim(&pool, 1000, &["busy".to_string()])
        .await
        .unwrap();
    assert_eq!(got.len(), 600);
    let young = Duration::from_secs(60);
    assert_eq!(leases.waiting(young), 600);
    assert_eq!(leases.waiting(Duration::ZERO), 0, "held up by its own");

    // A row trigger that counts statements.
    pool.rows(
        "DROP SEQUENCE IF EXISTS statements; CREATE SEQUENCE statements; \
         CREATE OR REPLACE FUNCTION count_statement() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN PERFORM nextval('statements'); RETURN NULL; END $$; \
         DROP TRIGGER IF EXISTS count_statement ON \"$triggerruns\"; \
         CREATE TRIGGER count_statement AFTER UPDATE ON \"$triggerruns\" \
         FOR EACH STATEMENT EXECUTE FUNCTION count_statement()",
    )
    .await
    .unwrap();
    let sent = || cell(&pool, "SELECT last_value FROM statements");
    let started = std::time::Instant::now();
    assert_eq!(leases.renew(&pool).await.unwrap(), 600);
    println!("600 renewed in {:?}", started.elapsed());
    assert_eq!(sent().await, "1");

    let started = std::time::Instant::now();
    let mut tasks = tokio::task::JoinSet::new();
    for (lease, _) in &got {
        let (mark, pool) = (lease.mark(), pool.clone());
        tasks.spawn(async move { mark.begin(&pool).await.unwrap() });
    }
    while let Some(done) = tasks.join_next().await {
        assert_eq!(done.unwrap(), Settled::Done);
    }
    let statements: i64 = sent().await.parse().unwrap();
    println!(
        "600 begun in {:?}, {statements} statements",
        started.elapsed()
    );
    assert!(statements < 200, "{statements} statements for 600 marks");
    assert_eq!(leases.waiting(young), 0);
    let begun = "SELECT count(*) FROM \"$triggerruns\" WHERE \"attempts\" - \"spared\" = 1";
    assert_eq!(cell(&pool, begun).await, "600");
}

/// Test 9: the claim reads the head of the queue by index and never sorts
/// the table.
#[tokio::test(flavor = "multi_thread")]
async fn the_claim_reads_the_queue_by_its_index() {
    let pool = pool("ordo_lease_plan").await;
    pool.rows(
        "INSERT INTO \"$triggerruns\" (\"space\", \"run_key\", \"listener\", \"payload\", \"next_attempt\") \
         SELECT 'sp', 'r' || i, 'l', 'b', i FROM generate_series(1, 20000) AS i",
    )
    .await
    .unwrap();
    pool.rows("ANALYZE \"$triggerruns\"").await.unwrap();
    let plan: Vec<String> = pool
        .rows(&format!(
            "EXPLAIN {}",
            RUNS.claim_sql(&BootId::mint(), 60, 16, &["busy".to_string()])
        ))
        .await
        .unwrap()
        .into_iter()
        .filter_map(|r| r[0].clone())
        .collect();
    let plan = plan.join("\n");
    assert!(plan.contains("$triggerruns_due"), "{plan}");
    assert!(
        !plan.contains("Seq Scan") && !plan.contains("Sort"),
        "{plan}"
    );
}
