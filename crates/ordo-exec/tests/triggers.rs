//! §7's operational semantics, executed against real Postgres: at-least-once
//! with a dead-letter path, `debounce` trailing-edge batching, `coalesce`,
//! the clock's fires-once, and the listener cursor that holds the archive
//! floor.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).
//!
//! Every test owns its database. These suites run in parallel and each one
//! empties the trigger tables on entry, so a shared database has one test
//! deleting another's committed work — the failure `jobs.rs`'s own suite
//! found the first time it was written.

use ordo_exec::CommandLogTx;
use std::time::Duration;

use ordo_commandlog::{
    Actor, Command, CommandGroup, CommandId, CommandKind, CorrelationId, Image, SpaceId, Timestamp,
};
use ordo_exec::commandlog::PgStore;
use ordo_exec::lease::{BootId, Leases, Settle, Settled};
use ordo_exec::prune::{self, ConsumerKind};
use ordo_exec::triggers::{self, ClockRoutine, Listener, Retries, MAX_ATTEMPTS, TRIGGERS_DDL};
use ordo_exec::{Pool, PoolConfig};
use ordo_syntax::trigger::{ListenerPattern, Modifiers, Schedule};

async fn pool(db: &str) -> Pool {
    // `Pg::named` creates the database; the pool then connects to it and
    // `ensure_platform_tables` puts the trigger tables in.
    let _ = ordo_conformance::Pg::named(db);
    let pool = Pool::connect(PoolConfig {
        db: db.to_string(),
        size: 4,
        acquire_timeout: Duration::from_secs(5),
        ..PoolConfig::from_env()
    })
    .await
    .expect("boot");
    // Idempotent, and asserts the DDL is reachable from a test that did not
    // go through `Pool::connect`'s startup path.
    pool.rows(TRIGGERS_DDL).await.unwrap();
    // `$logconsumers` belongs to the pruning subsystem and is created by
    // its own `ensure_tables`, the way `$artifacts` and `$attestations`
    // are — not by `ensure_platform_tables`. The trigger tables are in the
    // platform set because accumulation rides the WRITE transaction and so
    // must exist before the first write; a consumer cursor is registered by
    // whoever starts the listener.
    prune::ensure_tables(&pool).await.unwrap();
    for t in [
        "$triggerbatches",
        "$triggerdrains",
        "$triggerruns",
        "$deadletters",
        "$schedules",
        "$logconsumers",
        "$commandlog",
    ] {
        pool.rows(&format!("DELETE FROM \"{t}\"")).await.unwrap();
    }
    pool
}

/// One replica's claims, on a lease no test here outlasts.
fn replica() -> std::sync::Arc<Leases> {
    Leases::new(triggers::RUNS, BootId::mint(), Duration::from_secs(60))
}

fn space() -> SpaceId {
    SpaceId("sp_trig".into())
}

fn listener(pattern: &str, modifiers: &str) -> Listener {
    Listener {
        domain: "market".into(),
        pattern: ListenerPattern::parse(pattern).unwrap(),
        routine: "seedTaskNotes".into(),
        version: "1".into(),
        modifiers: Modifiers::parse(modifiers).unwrap(),
    }
}

fn event(entity: &str, row: &str, kind: CommandKind, actor: Actor, corr: &str) -> triggers::Event {
    let g = group(entity, &[(row, kind)], actor, corr);
    triggers::events_of(&g).remove(0)
}

fn group(entity: &str, rows: &[(&str, CommandKind)], actor: Actor, corr: &str) -> CommandGroup {
    CommandGroup {
        correlation: CorrelationId(corr.into()),
        actor,
        commands: rows
            .iter()
            .map(|(row, kind)| Command {
                id: CommandId(format!("cmd_{corr}_{row}")),
                space: space(),
                entity: entity.into(),
                row_id: (*row).into(),
                kind: *kind,
                before: match kind {
                    CommandKind::Create => None,
                    _ => Some(Image::new()),
                },
                after: match kind {
                    CommandKind::Delete => None,
                    _ => Some(Image::new()),
                },
                at: Timestamp(10),
            })
            .collect(),
        owner_administration: false,
        backfill: None,
        restored_unverified: false,
        restore: None,
    }
}

async fn batches(pool: &Pool) -> Vec<(String, String)> {
    pool.rows("SELECT \"listener\", \"ids\" FROM \"$triggerbatches\" ORDER BY \"listener\"")
        .await
        .unwrap()
        .into_iter()
        .map(|r| {
            (
                r[0].clone().unwrap_or_default(),
                r[1].clone().unwrap_or_default(),
            )
        })
        .collect()
}

async fn run_count(pool: &Pool) -> usize {
    pool.rows("SELECT \"run_key\" FROM \"$triggerruns\"")
        .await
        .unwrap()
        .len()
}

/// The property everything else rests on, restated for the trigger layer:
/// a write that does not commit produces no events.
///
/// `jobs.rs` proved it for `enqueue`; accumulation into a batch rides the
/// same transaction for the same reason, so it must hold here too or the
/// two halves of "fires only on commit" would disagree.
#[tokio::test(flavor = "multi_thread")]
async fn an_aborted_write_accumulates_nothing() {
    let pool = pool("ordo_trig_commit").await;
    let l = listener("market.tasks.ingested", "");
    let e = event(
        "tasks",
        "task_6",
        CommandKind::Create,
        Actor::Source("hub".into()),
        "cg_1",
    );

    let tx = pool.begin().await.unwrap();
    triggers::accumulate(&tx, &l, &e, 100).await.unwrap();
    drop(tx); // the crash-shaped ending: no commit, no rollback call
    assert!(
        batches(&pool).await.is_empty(),
        "an aborted write must leave no consequences behind"
    );

    let tx = pool.begin().await.unwrap();
    triggers::accumulate(&tx, &l, &e, 100).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(batches(&pool).await.len(), 1);
}

/// §7: "a run is keyed by **batch id × routine version** — a debounced batch
/// is one identity; redelivery is a no-op".
///
/// Both halves. Ten events collapse into one run because they are one batch,
/// and firing the same batch twice inserts once because the run key is a
/// primary key and the second insert is a no-op in the database rather than
/// in a check above it.
#[tokio::test(flavor = "multi_thread")]
async fn a_debounced_batch_is_one_run_and_redelivery_is_a_no_op() {
    let pool = pool("ordo_trig_batch").await;
    let l = listener("market.tasks.written", "debounce 10s");

    let tx = pool.begin().await.unwrap();
    for i in 0..10 {
        let e = event(
            "tasks",
            &format!("task_{i}"),
            CommandKind::Converge,
            Actor::User("mem_1".into()),
            &format!("cg_{i}"),
        );
        triggers::accumulate(&tx, &l, &e, 100 + i as u64)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    assert_eq!(batches(&pool).await.len(), 1, "ten events, one open batch");

    // Inside the window: nothing fires. Trailing edge means the burst has to
    // stop before the run starts.
    let tx = pool.begin().await.unwrap();
    assert!(triggers::fire_due(&tx, std::slice::from_ref(&l), 112)
        .await
        .unwrap()
        .is_empty());
    tx.commit().await.unwrap();
    assert_eq!(run_count(&pool).await, 0);

    // Ten seconds after the last event, one run.
    let tx = pool.begin().await.unwrap();
    let fired = triggers::fire_due(&tx, std::slice::from_ref(&l), 119)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(fired.len(), 1);
    assert_eq!(run_count(&pool).await, 1);

    // The run carries every row id the batch accumulated, deduplicated,
    // which is what `$trigger.ids` is for.
    let runs = triggers::claim_runs(&replica(), &pool, 10, &[])
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].0.ids.len(), 10);
    assert_eq!(runs[0].0.events.len(), 10);

    // Redelivery: re-enqueueing the same batch is a no-op, not a second run.
    let tx = pool.begin().await.unwrap();
    pool.rows(&format!(
        "INSERT INTO \"$triggerbatches\" \
           (\"space\", \"listener\", \"batch\", \"first_at\", \"last_at\", \"ids\", \"events\") \
         VALUES ('{}', '{}', '{}', 100, 100, '', '')",
        space().0,
        l.key(),
        runs[0].0.batch,
    ))
    .await
    .unwrap();
    let again = triggers::fire_due(&tx, std::slice::from_ref(&l), 300)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(again.len(), 1, "it did fire again");
    assert_eq!(
        run_count(&pool).await,
        1,
        "…and the run key already existed, so nothing was added"
    );
}

/// 2 changes read in the same second, the first one's batch fired in
/// between. `finish_first`: its run has ended before the second change is
/// read. Answers the runs that were handed out.
async fn two_changes_in_one_second(db: &str, finish_first: bool) -> Vec<triggers::Run> {
    let pool = pool(db).await;
    let store = PgStore::new(pool.clone(), tokio::runtime::Handle::current());
    let l = listener("market.tasks.written", "");
    triggers::register_listener(&pool, &space(), &l, 0, 100)
        .await
        .unwrap();
    let replica = replica();
    let mut ran = Vec::new();
    for n in 1..=2 {
        let g = group(
            "tasks",
            &[(&format!("task_{n}"), CommandKind::Converge)],
            Actor::User("mem_1".into()),
            &format!("cg_{n}"),
        );
        store.try_append(&g).await.unwrap();
        let read = triggers::drain_listener(&pool, &store, &space(), &l, 256, 100)
            .await
            .unwrap();
        assert_eq!(read, 1);
        let tx = pool.begin().await.unwrap();
        triggers::fire_due(&tx, std::slice::from_ref(&l), 100)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        if finish_first || n == 2 {
            for (run, lease) in triggers::claim_runs(&replica, &pool, 10, &[])
                .await
                .unwrap()
            {
                let landed = lease.settle(&pool, &Settle::Finish).await.unwrap();
                assert_eq!(landed, Settled::Done);
                ran.push(run);
            }
        }
    }
    ran
}

fn each_change_ran_under_a_key_of_its_own(ran: &[triggers::Run]) {
    let mut ids: Vec<_> = ran.iter().flat_map(|r| r.ids.clone()).collect();
    ids.sort();
    assert_eq!(ids, ["task_1", "task_2"], "a change never ran");
    assert_eq!(ran.len(), 2);
    assert_ne!(ran[0].run_key, ran[1].run_key);
}

/// The second batch used to take the first one's run key, and was dropped
/// while that run was queued: its change never ran.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_opened_in_the_second_of_a_queued_one_still_runs() {
    let ran = two_changes_in_one_second("ordo_trig_second_queued", false).await;
    each_change_ran_under_a_key_of_its_own(&ran);
}

/// The first run has ended, so the second one was queued under the same key.
/// A run commits once by its key, so its writes would be refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_opened_in_the_second_of_a_finished_one_has_its_own_key() {
    let ran = two_changes_in_one_second("ordo_trig_second_finished", true).await;
    each_change_ran_under_a_key_of_its_own(&ran);
}

// ── a change is batched once ─────────────────────────────────────────────

async fn append_tasks(store: &PgStore, tasks: std::ops::RangeInclusive<u32>, chain: &str) {
    for n in tasks {
        let g = group(
            "tasks",
            &[(&format!("task_{n}"), CommandKind::Converge)],
            Actor::User("mem_1".into()),
            &format!("{chain}_{n}"),
        );
        store.try_append(&g).await.unwrap();
    }
}

/// Fire what is due, and answer the row ids of every run queued so far.
async fn fire(pool: &Pool, l: &Listener) -> Vec<Vec<String>> {
    let tx = pool.begin().await.unwrap();
    triggers::fire_due(&tx, std::slice::from_ref(l), 100)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut ran: Vec<Vec<String>> = pool
        .rows("SELECT \"payload\" FROM \"$triggerruns\"")
        .await
        .unwrap()
        .iter()
        .map(|r| {
            let payload = r[0].clone().unwrap();
            let ids = payload.split('\u{1f}').nth(1).unwrap();
            ids.split(',').map(String::from).collect()
        })
        .collect();
    ran.sort();
    ran
}

/// The cursor as a replica left it that stopped after its batch committed.
async fn put_cursor_back(pool: &Pool, l: &Listener, to: u64) {
    pool.rows(&format!(
        "UPDATE \"$logconsumers\" SET \"position\" = {to} WHERE \"consumer\" = '{}'",
        l.key()
    ))
    .await
    .unwrap();
}

/// A replica that has read the cursor and the log, and waits for its 1
/// connection to the batches, which the first value holds.
async fn held_up_drain(
    pool: &Pool,
    l: &Listener,
) -> (
    ordo_exec::TxConn,
    tokio::task::JoinHandle<Result<usize, ordo_exec::PoolError>>,
) {
    let narrow = Pool::connect(PoolConfig {
        size: 1,
        acquire_timeout: Duration::from_secs(30),
        ..pool.config().clone()
    })
    .await
    .unwrap();
    let gate = narrow.begin().await.unwrap();
    let (log, l) = (pool.clone(), l.clone());
    let drain = tokio::spawn(async move {
        let store = PgStore::new(log.clone(), tokio::runtime::Handle::current());
        triggers::drain_listener_to(&log, &store, &narrow, &space(), &l, 256, 100)
            .await
            .map_err(triggers::DrainFault::into_error)
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    (gate, drain)
}

/// A log whose first 4 of 8 entries were pruned, read by 2 replicas around a
/// fired batch, and once more by one that stopped before it moved the cursor.
/// Each change owed is in 1 run, whether the cursor is an index or the row
/// count an older version left, and the drained position is an index too.
#[tokio::test(flavor = "multi_thread")]
async fn two_drains_after_a_prune_make_one_run() {
    // Both cursors name entry 5, which is task_6.
    for (db, cursor) in [("ordo_trig_cut_index", 5), ("ordo_trig_cut_rows", 1)] {
        let pool = pool(db).await;
        let sp = space();
        let store = PgStore::new(pool.clone(), tokio::runtime::Handle::current());
        let l = listener("market.tasks.written", "");
        append_tasks(&store, 1..=8, "cg").await;
        pool.rows("DELETE FROM \"$commandlog\" WHERE \"idx\" < 4")
            .await
            .unwrap();
        triggers::register_listener(&pool, &sp, &l, cursor, 100)
            .await
            .unwrap();
        let (gate, b) = held_up_drain(&pool, &l).await;
        triggers::drain_listener(&pool, &store, &sp, &l, 256, 100)
            .await
            .unwrap();
        let once = ["task_6", "task_7", "task_8"];
        assert_eq!(fire(&pool, &l).await, [once], "{db}");
        gate.commit().await.unwrap();
        b.await.unwrap().unwrap();
        assert_eq!(fire(&pool, &l).await, [once], "{db}");

        let position = pool
            .rows("SELECT \"position\" FROM \"$triggerdrains\"")
            .await
            .unwrap();
        assert_eq!(position[0][0].as_deref(), Some("8"), "{db}");
        assert_eq!(triggers::cursor(&pool, &sp, &l).await.unwrap(), 8, "{db}");

        put_cursor_back(&pool, &l, cursor).await;
        append_tasks(&store, 9..=9, "cg").await;
        triggers::drain_listener(&pool, &store, &sp, &l, 256, 100)
            .await
            .unwrap();
        assert_eq!(
            fire(&pool, &l).await,
            [once.to_vec(), vec!["task_9"]],
            "{db}"
        );
    }
}

/// Replica B reads the cursor and is held up. Replica A reads the same
/// cursor, batches 2 changes, and the batch fires. B goes on: it adds only
/// the change A had not read, so each change is in 1 run.
#[tokio::test(flavor = "multi_thread")]
async fn two_drains_around_a_fired_batch_make_one_run() {
    let pool = pool("ordo_trig_two_drains").await;
    let store = PgStore::new(pool.clone(), tokio::runtime::Handle::current());
    let l = listener("market.tasks.written", "");
    triggers::register_listener(&pool, &space(), &l, 0, 100)
        .await
        .unwrap();
    append_tasks(&store, 1..=2, "cg").await;

    let (gate, b) = held_up_drain(&pool, &l).await;
    let read = triggers::drain_listener(&pool, &store, &space(), &l, 256, 100).await;
    assert_eq!(read.unwrap(), 2);
    assert_eq!(fire(&pool, &l).await, [["task_1", "task_2"]]);

    gate.commit().await.unwrap();
    assert_eq!(b.await.unwrap().unwrap(), 2, "B had read both");
    assert_eq!(
        fire(&pool, &l).await,
        [["task_1", "task_2"]],
        "1 change made 2 runs"
    );
    // Neither drain loses what comes after.
    append_tasks(&store, 3..=3, "cg").await;
    triggers::drain_listener(&pool, &store, &space(), &l, 256, 100)
        .await
        .unwrap();
    assert_eq!(
        fire(&pool, &l).await,
        [vec!["task_1", "task_2"], vec!["task_3"]]
    );
}

/// 8 replicas drain 1 listener at once, over and over, while its batches
/// fire. Every change is in exactly 1 run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_drains_at_once_batch_every_change_once() {
    let pool = pool("ordo_trig_many_drains").await;
    let store = PgStore::new(pool.clone(), tokio::runtime::Handle::current());
    let l = listener("market.tasks.written", "");
    triggers::register_listener(&pool, &space(), &l, 0, 100)
        .await
        .unwrap();
    append_tasks(&store, 1..=60, "cg").await;
    let replicas: Vec<_> = (0..8)
        .map(|n| {
            let (pool, l) = (pool.clone(), l.clone());
            tokio::spawn(async move {
                let store = PgStore::new(pool.clone(), tokio::runtime::Handle::current());
                // Windows of different sizes, so they overlap in part.
                while triggers::drain_listener(&pool, &store, &space(), &l, 3 + n, 100)
                    .await
                    .unwrap()
                    > 0
                {
                    let tx = pool.begin().await.unwrap();
                    triggers::fire_due(&tx, std::slice::from_ref(&l), 100)
                        .await
                        .unwrap();
                    tx.commit().await.unwrap();
                }
            })
        })
        .collect();
    for r in replicas {
        r.await.unwrap();
    }
    let mut ran = fire(&pool, &l).await.concat();
    ran.sort();
    let mut all: Vec<String> = (1..=60).map(|n| format!("task_{n}")).collect();
    all.sort();
    assert_eq!(ran, all);
}

/// A replica stops after its batch committed and before it moved the
/// cursor. The batch fires. The next drain reads the same entries again,
/// adds none of them, and moves the cursor.
#[tokio::test(flavor = "multi_thread")]
async fn a_crash_before_the_cursor_advances_makes_no_second_run() {
    let pool = pool("ordo_trig_crash").await;
    let store = PgStore::new(pool.clone(), tokio::runtime::Handle::current());
    let l = listener("market.tasks.written", "");
    triggers::register_listener(&pool, &space(), &l, 0, 100)
        .await
        .unwrap();
    let sp = space();
    let drain = |limit| triggers::drain_listener(&pool, &store, &sp, &l, limit, 100);
    append_tasks(&store, 1..=4, "cg").await;
    drain(256).await.unwrap();
    let once = [["task_1", "task_2", "task_3", "task_4"]];
    assert_eq!(fire(&pool, &l).await, once);

    put_cursor_back(&pool, &l, 0).await;
    // A window that ends before the drained position, then one that meets it.
    drain(2).await.unwrap();
    assert_eq!(triggers::cursor(&pool, &space(), &l).await.unwrap(), 2);
    append_tasks(&store, 5..=5, "cg").await;
    drain(256).await.unwrap();
    assert_eq!(triggers::cursor(&pool, &space(), &l).await.unwrap(), 5);
    assert_eq!(
        fire(&pool, &l).await,
        [once[0].to_vec(), vec!["task_5"]],
        "a change ran twice, or was lost"
    );
}

/// A tenant's database is restored to an earlier point: its cursor and its
/// chain go back, and the drained position beside the batches does not. The
/// changes made since the restore are at positions it has passed, and run.
#[tokio::test(flavor = "multi_thread")]
async fn changes_after_a_restore_are_batched() {
    let pool = pool("ordo_trig_restored").await;
    let store = PgStore::new(pool.clone(), tokio::runtime::Handle::current());
    let l = listener("market.tasks.written", "");
    triggers::register_listener(&pool, &space(), &l, 0, 100)
        .await
        .unwrap();
    append_tasks(&store, 1..=4, "cg").await;
    let sp = space();
    let drain = || triggers::drain_listener(&pool, &store, &sp, &l, 256, 100);
    drain().await.unwrap();
    fire(&pool, &l).await;

    pool.rows("DELETE FROM \"$commandlog\" WHERE \"idx\" >= 1")
        .await
        .unwrap();
    put_cursor_back(&pool, &l, 1).await;
    append_tasks(&store, 8..=9, "again").await;
    drain().await.unwrap();
    assert!(
        fire(&pool, &l)
            .await
            .contains(&vec!["task_8".into(), "task_9".into()]),
        "a change made after the restore never ran"
    );
}

/// A run commits and leaves the queue while it is being looked up, after the
/// log was read and before the queue was. The answer is that it committed.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_commits_during_the_lookup_is_found() {
    let pool = pool("ordo_trig_standing").await;
    let store = PgStore::new(pool.clone(), tokio::runtime::Handle::current());
    let key = "clock-100:tally@1";
    pool.rows(&format!(
        "INSERT INTO \"$triggerruns\" (\"space\", \"run_key\", \"listener\", \"payload\") \
         VALUES ('{}', '{key}', 'l', 'b')",
        space().0
    ))
    .await
    .unwrap();
    let narrow = Pool::connect(PoolConfig {
        size: 1,
        acquire_timeout: Duration::from_secs(30),
        ..pool.config().clone()
    })
    .await
    .unwrap();
    let gate = narrow.begin().await.unwrap();
    let asked = tokio::spawn({
        let log = pool.clone();
        async move { triggers::run_standing(&log, &narrow, &space(), key).await }
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    let correlation = triggers::run_correlation(&space(), key).unwrap();
    let g = group(
        "tasks",
        &[("task_1", CommandKind::Converge)],
        Actor::Routine("tally@1".into()),
        &correlation.0,
    );
    store.try_append(&g).await.unwrap();
    pool.rows("DELETE FROM \"$triggerruns\"").await.unwrap();
    gate.commit().await.unwrap();
    let standing = asked.await.unwrap().unwrap();
    assert!(
        matches!(standing, triggers::RunStanding::Committed { .. }),
        "{standing:?}"
    );
}

/// §7: "`coalesce` caps pending runs at one".
///
/// And the half that matters more: a coalesced batch that cannot fire is
/// **kept**, not dropped. At-least-once is not negotiable against a
/// modifier, so events that arrive while a run is in flight wait for it.
#[tokio::test(flavor = "multi_thread")]
async fn coalesce_caps_pending_runs_at_one_without_losing_events() {
    let pool = pool("ordo_trig_coalesce").await;
    let l = listener("market.tasks.written", "coalesce");

    let tx = pool.begin().await.unwrap();
    let e = event(
        "tasks",
        "task_1",
        CommandKind::Converge,
        Actor::User("mem_1".into()),
        "cg_1",
    );
    triggers::accumulate(&tx, &l, &e, 100).await.unwrap();
    triggers::fire_due(&tx, std::slice::from_ref(&l), 100)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(run_count(&pool).await, 1);

    // A second burst while the first run is still pending.
    let tx = pool.begin().await.unwrap();
    let e2 = event(
        "tasks",
        "task_2",
        CommandKind::Converge,
        Actor::User("mem_1".into()),
        "cg_2",
    );
    triggers::accumulate(&tx, &l, &e2, 200).await.unwrap();
    let fired = triggers::fire_due(&tx, std::slice::from_ref(&l), 200)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(fired.is_empty(), "at most one pending run");
    assert_eq!(run_count(&pool).await, 1);
    assert_eq!(
        batches(&pool).await.len(),
        1,
        "the batch is KEPT — dropping it would lose task_2"
    );

    // The first run finishes; the held batch is now free to fire.
    let runs = triggers::claim_runs(&replica(), &pool, 10, &[])
        .await
        .unwrap();
    let finished = runs[0].1.settle(&pool, &Settle::Finish).await.unwrap();
    assert_eq!(finished, Settled::Done);
    let tx = pool.begin().await.unwrap();
    let fired = triggers::fire_due(&tx, std::slice::from_ref(&l), 300)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(fired.len(), 1);
    let runs = triggers::claim_runs(&replica(), &pool, 10, &[])
        .await
        .unwrap();
    assert_eq!(runs[0].0.ids, vec!["task_2"], "the held event ran");
}

/// §7: "failures retry with backoff, then **dead-letter as an operator
/// alert**".
///
/// The whole ladder, and the thing at the bottom of it: a dead letter is a
/// row an operator can enumerate, carrying the payload, so the batch's ids
/// survive for whoever replays it. Neither an infinite retry (a listener
/// pinning the floor forever while doing nothing) nor a silent drop
/// (at-least-once quietly becoming zero-times).
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_run_backs_off_then_dead_letters() {
    let pool = pool("ordo_trig_deadletter").await;
    let l = listener("market.tasks.written", "");

    let tx = pool.begin().await.unwrap();
    let e = event(
        "tasks",
        "task_1",
        CommandKind::Converge,
        Actor::User("mem_1".into()),
        "cg_1",
    );
    triggers::accumulate(&tx, &l, &e, 100).await.unwrap();
    triggers::fire_due(&tx, std::slice::from_ref(&l), 100)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    for attempt in 1..=MAX_ATTEMPTS {
        let runs = triggers::claim_runs(&replica(), &pool, 10, &[])
            .await
            .unwrap();
        assert_eq!(runs.len(), 1, "attempt {attempt} must be claimable");
        let (run, lease) = &runs[0];
        assert_eq!(run.attempts, attempt);
        assert!(triggers::past_last_attempt(lease.claim(), &Retries::default()).is_none());
        let how =
            triggers::settle_failed(lease.claim(), "the routine blew up", &Retries::default());
        assert_eq!(lease.settle(&pool, &how).await.unwrap(), Settled::Done);
        if attempt == MAX_ATTEMPTS {
            assert!(matches!(how, Settle::Take { .. }), "{how:?}");
            continue;
        }
        let wait_secs = triggers::backoff_secs(attempt, triggers::BACKOFF_MAX_SECS);
        assert_eq!(how, Settle::Retry { wait_secs });
        // A claim before the backoff elapses finds nothing — that is the
        // backoff being real rather than advisory.
        assert!(
            triggers::claim_runs(&replica(), &pool, 10, &[])
                .await
                .unwrap()
                .is_empty(),
            "still backing off"
        );
        pool.rows("UPDATE \"$triggerruns\" SET \"next_attempt\" = 0")
            .await
            .unwrap();
    }
    assert_eq!(run_count(&pool).await, 0, "no longer in the queue");

    let dl = triggers::dead_letters(&pool, &space()).await.unwrap();
    assert_eq!(dl.len(), 1);
    assert_eq!(dl[0].attempts, MAX_ATTEMPTS);
    assert_eq!(dl[0].listener, l.key());
    assert_eq!(dl[0].reason, "the routine blew up");
}

/// §7: "the archive floor never passes the slowest registered consumer, and
/// **a listener cursor is never evicted** from that calculation … A stalled
/// *mirror* may be evicted so one abandoned device cannot pin a space's
/// history forever; a listener may not, because evicting one and resuming it
/// at the current floor would silently turn at-least-once into zero-times."
///
/// Two consumers, both stalled well past the policy's window, and only one
/// of them leaves.
#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_listener_holds_the_floor_and_a_stalled_mirror_does_not() {
    let pool = pool("ordo_trig_floor").await;
    let sp = space();
    let l = listener("market.tasks.written", "");

    triggers::register_listener(&pool, &sp, &l, 3, 0)
        .await
        .unwrap();
    prune::register_consumer(&pool, &sp, "phone", ConsumerKind::Mirror, 1, 0)
        .await
        .unwrap();

    // Long past any stall window — both are abandoned by the clock's
    // reckoning. The KIND is what decides, not the idleness.
    let policy = ordo_exec::cadence::LogPolicy::DEFAULT;
    let much_later = 10 * policy.consumer_stall.as_secs();
    let f = prune::floor(&pool, &sp, &policy, much_later).await.unwrap();
    let evicted: Vec<&str> = f.evicted.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(
        evicted,
        vec!["phone"],
        "the mirror leaves, the listener stays"
    );
    assert!(
        f.live_bound <= 3,
        "the floor cannot pass the listener at position 3, it is at {}",
        f.live_bound
    );

    // And the supported way out is explicit: deregistration, not a timeout.
    assert!(prune::deregister_consumer(&pool, &sp, &l.key())
        .await
        .unwrap());
    let after = prune::consumers(&pool, &sp).await.unwrap();
    assert!(after.iter().all(|c| c.name != l.key()));
}

/// Reading history forward: a listener drains the chain from its cursor,
/// accumulates only what its pattern matches, and advances only after the
/// batch has committed.
///
/// Ordering is **per space only**, which is §7's promise and the only one a
/// per-space chain can keep.
#[tokio::test(flavor = "multi_thread")]
async fn draining_the_log_wakes_only_matching_listeners() {
    let pool = pool("ordo_trig_drain").await;
    let sp = space();
    let store = PgStore::new(pool.clone(), tokio::runtime::Handle::current());

    // Three groups: an ingest on tasks, an ordinary user write on tasks, and
    // an ingest on a different entity.
    for g in [
        group(
            "tasks",
            &[("task_6", CommandKind::Create)],
            Actor::Source("hub".into()),
            "cg_1",
        ),
        group(
            "tasks",
            &[("task_1", CommandKind::Converge)],
            Actor::User("mem_1".into()),
            "cg_2",
        ),
        group(
            "taskNotes",
            &[("note_9", CommandKind::Create)],
            Actor::Source("hub".into()),
            "cg_3",
        ),
        // What a changed signing key writes: no routine's business.
        group(
            "$checkpoints",
            &[("3:ab:1", CommandKind::Create)],
            Actor::System("checkpoint".into()),
            "cg_4",
        ),
    ] {
        let tx = pool.begin().await.unwrap();
        tx.append_group(&g).await.unwrap();
        tx.commit().await.unwrap();
    }

    let ingests = listener("market.tasks.ingested", "");
    triggers::register_listener(&pool, &sp, &ingests, 0, 0)
        .await
        .unwrap();
    let read = triggers::drain_listener(&pool, &store, &sp, &ingests, 100, 500)
        .await
        .unwrap();
    assert_eq!(read, 4, "the drain read the whole chain");
    assert_eq!(triggers::cursor(&pool, &sp, &ingests).await.unwrap(), 4);

    let b = batches(&pool).await;
    assert_eq!(b.len(), 1);
    assert!(b[0].1.contains("task_6"), "the ingest woke it");
    assert!(!b[0].1.contains("task_1"), "a user write is not an ingest");
    assert!(
        !b[0].1.contains("note_9"),
        "a different entity is not this pattern"
    );

    // Draining again reads nothing: the cursor is where it left off.
    assert_eq!(
        triggers::drain_listener(&pool, &store, &sp, &ingests, 100, 600)
            .await
            .unwrap(),
        0
    );

    // A second listener, registered later, starts where it says it starts —
    // registration takes a position, and `ON CONFLICT DO NOTHING` means
    // re-registering never moves an existing cursor in either direction.
    let writes = Listener {
        routine: "auditAll".into(),
        ..listener("*.*.*", "")
    };
    triggers::register_listener(&pool, &sp, &writes, 0, 0)
        .await
        .unwrap();
    triggers::drain_listener(&pool, &store, &sp, &writes, 100, 700)
        .await
        .unwrap();
    let b = batches(&pool).await;
    let audit = b.iter().find(|(k, _)| k == &writes.key()).unwrap();
    for row in ["task_6", "task_1", "note_9"] {
        assert!(audit.1.contains(row), "`*.*.*` sees {row}");
    }
    assert!(!audit.1.contains("3:ab:1"), "{}", audit.1);
}

/// The clock: fires-once per schedule, per its **own** period.
///
/// `claim_schedule` rather than `claim_due`, for the reason `jobs.rs`
/// records — `claim_due` advances every due schedule by the one period it
/// was handed, so two routines with different cadences would have the loser
/// silently adopt the winner's. Two cadences is the ordinary case for
/// routines, not the exotic one.
#[tokio::test(flavor = "multi_thread")]
async fn the_clock_fires_once_per_schedule_at_its_own_cadence() {
    let pool = pool("ordo_trig_clock").await;
    let sp = space();

    let nightly = ClockRoutine {
        routine: "nightlyStale".into(),
        version: "1".into(),
        schedule: Schedule::parse("every day 02:00Z").unwrap(),
    };
    let heartbeat = ClockRoutine {
        routine: "heartbeat".into(),
        version: "1".into(),
        schedule: Schedule::parse("every 5m").unwrap(),
    };
    let routines = [nightly.clone(), heartbeat.clone()];

    // Registered just after midnight: the nightly is due at 02:00, the
    // heartbeat five minutes from now.
    let now = 60;
    triggers::register_clock(&pool, &routines, now)
        .await
        .unwrap();
    assert!(triggers::fire_clock(&pool, &sp, &routines, now)
        .await
        .unwrap()
        .is_empty());

    // 05:00 minute: the heartbeat is due, the nightly is not.
    let at = 60 + 300;
    let fired = triggers::fire_clock(&pool, &sp, &routines, at)
        .await
        .unwrap();
    assert_eq!(fired.len(), 1);
    assert!(fired[0].contains("heartbeat"), "{fired:?}");

    // Fires-once: a second replica at the same instant claims nothing,
    // because the `next_due` advance committed with the claim.
    assert!(triggers::fire_clock(&pool, &sp, &routines, at)
        .await
        .unwrap()
        .is_empty());

    // 02:00: the nightly. And the heartbeat did NOT inherit a day's period
    // when the nightly fired, nor the nightly a five-minute one.
    let at = 2 * 3600;
    let fired = triggers::fire_clock(&pool, &sp, &routines, at)
        .await
        .unwrap();
    assert_eq!(fired.len(), 2, "both are due by now: {fired:?}");

    // §7: "Clock-fired runs get an empty id set."
    let runs = triggers::claim_runs(&replica(), &pool, 10, &[])
        .await
        .unwrap();
    assert_eq!(runs.len(), 3);
    for (r, _) in &runs {
        assert!(r.ids.is_empty(), "{}: a clock run names no rows", r.run_key);
        assert!(r.context(at).ids.is_empty());
    }
}

async fn append(pool: &Pool, row: &str) {
    let g = group(
        "tasks",
        &[(row, CommandKind::Create)],
        Actor::Source("hub".into()),
        &format!("cg_{row}"),
    );
    let tx = pool.begin().await.unwrap();
    tx.append_group(&g).await.unwrap();
    tx.commit().await.unwrap();
}

/// A listener does not pass an entry it cannot read: what is before it is
/// delivered, the cursor waits at it, and nothing after it is delivered out
/// of order.
#[tokio::test(flavor = "multi_thread")]
async fn a_drain_stops_at_an_entry_a_newer_ordo_wrote() {
    let pool = pool("ordo_trig_newer").await;
    let sp = space();
    let store = PgStore::new(pool.clone(), tokio::runtime::Handle::current());
    for row in ["task_0", "task_1", "task_2"] {
        append(&pool, row).await;
    }
    pool.rows(&ordo_conformance::newer_entry_sql(
        "$commandlog",
        "sp_trig",
        2,
    ))
    .await
    .unwrap();
    append(&pool, "task_3").await;
    let l = listener("market.tasks.ingested", "");
    triggers::register_listener(&pool, &sp, &l, 0, 0)
        .await
        .unwrap();
    for _ in 0..2 {
        let e = triggers::drain_listener(&pool, &store, &sp, &l, 100, 500)
            .await
            .expect_err("the drain reports the entry");
        assert!(matches!(e, ordo_exec::PoolError::NewerForm(_)), "{e}");
        assert_eq!(triggers::cursor(&pool, &sp, &l).await.unwrap(), 2);
    }
    let b = batches(&pool).await;
    assert_eq!(b.len(), 1);
    assert!(b[0].1.contains("task_0") && b[0].1.contains("task_1"));
    assert!(!b[0].1.contains("task_3"), "{b:?}");

    // The same log under an Ordo that reads the entry: it goes on from
    // there, and nothing was lost.
    pool.rows(
        "UPDATE \"$commandlog\" SET \"body\" = substring(\"body\" FOR length(\"body\") - 1) \
         WHERE \"idx\" = 2",
    )
    .await
    .unwrap();
    let read = triggers::drain_listener(&pool, &store, &sp, &l, 100, 600)
        .await
        .expect("readable now");
    assert_eq!(read, 2);
    assert_eq!(triggers::cursor(&pool, &sp, &l).await.unwrap(), 4);
    let b = batches(&pool).await;
    assert!(
        b[0].1.contains("task_2") && b[0].1.contains("task_3"),
        "{b:?}"
    );
}

/// A cursor is a chain index. Once a prune removed a prefix, reading by row
/// count skipped as many live entries as the prune had removed.
#[tokio::test(flavor = "multi_thread")]
async fn a_drain_after_a_prune_skips_nothing() {
    let pool = pool("ordo_trig_pruned").await;
    let sp = space();
    let store = PgStore::new(pool.clone(), tokio::runtime::Handle::current());
    for row in ["task_0", "task_1", "task_2", "task_3"] {
        append(&pool, row).await;
    }
    let l = listener("market.tasks.ingested", "");
    triggers::register_listener(&pool, &sp, &l, 2, 0)
        .await
        .unwrap();
    pool.rows("DELETE FROM \"$commandlog\" WHERE \"idx\" < 2")
        .await
        .unwrap();
    let read = triggers::drain_listener(&pool, &store, &sp, &l, 100, 500)
        .await
        .unwrap();
    assert_eq!(read, 2);
    assert_eq!(triggers::cursor(&pool, &sp, &l).await.unwrap(), 4);
    let b = batches(&pool).await;
    assert!(
        b[0].1.contains("task_2") && b[0].1.contains("task_3"),
        "{b:?}"
    );
}

/// A cursor from before 2026-12-26 that counted rows, below a pruned prefix.
/// It had delivered 1 of the 3 stored entries, and only the other 2 are
/// owed.
#[tokio::test(flavor = "multi_thread")]
async fn a_cursor_that_counted_rows_is_read_as_one() {
    let pool = pool("ordo_trig_row_cursor").await;
    let sp = space();
    let store = PgStore::new(pool.clone(), tokio::runtime::Handle::current());
    for n in 0..7 {
        append(&pool, &format!("task_{n}")).await;
    }
    pool.rows("DELETE FROM \"$commandlog\" WHERE \"idx\" < 4")
        .await
        .unwrap();
    let l = listener("market.tasks.ingested", "");
    triggers::register_listener(&pool, &sp, &l, 1, 0)
        .await
        .unwrap();
    let read = triggers::drain_listener(&pool, &store, &sp, &l, 100, 500)
        .await
        .unwrap();
    assert_eq!(read, 2);
    assert_eq!(triggers::cursor(&pool, &sp, &l).await.unwrap(), 7);
    let b = batches(&pool).await;
    assert!(!b[0].1.contains("task_4"), "{b:?}");
}

/// Give up on the one queued run, at its first attempt here.
async fn give_up(pool: &Pool) -> i32 {
    let once = Retries {
        max_attempts: 1,
        ..Retries::default()
    };
    let runs = triggers::claim_runs(&replica(), pool, 10, &[])
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);
    let (run, lease) = &runs[0];
    assert!(triggers::past_last_attempt(lease.claim(), &once).is_none());
    let how = triggers::settle_failed(lease.claim(), "it blew up", &once);
    assert_eq!(lease.settle(pool, &how).await.unwrap(), Settled::Done);
    run.attempts
}

/// A replayed run is the same run: its key and payload stay, its attempts
/// begin again, and its next dead letter counts the ones before. The fence of
/// its claims never goes down, so a claim from before the replay settles
/// nothing after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_replayed_run_begins_again_and_its_dead_letters_add_up() {
    let pool = pool("ordo_trig_replay").await;
    pool.rows(&format!(
        "INSERT INTO \"$triggerruns\" (\"space\", \"run_key\", \"listener\", \"payload\") \
         VALUES ({}, 'clock-1:tally@v1', 'routine:tally', 'the payload')",
        ordo_exec::sql_lit(&space().0)
    ))
    .await
    .unwrap();
    let none = |_: &Vec<triggers::DeadLetter>| Vec::new();
    for given_up in 1..=3 {
        assert_eq!(give_up(&pool).await, 1, "each replay begins at attempt 1");
        let dead = triggers::dead_letters(&pool, &space()).await.unwrap();
        assert_eq!((dead.len(), dead[0].attempts), (1, given_up));
        let which = triggers::Letters::Run("clock-1:tally@v1");
        let space = space();
        let (a, b) = tokio::join!(
            triggers::replay_dead_letters(&pool, &space, which, 10, &none),
            triggers::replay_dead_letters(&pool, &space, which, 10, &none),
        );
        let taken = a.unwrap().letters.len() + b.unwrap().letters.len();
        assert_eq!(taken, 1, "one of 2 callers replays it");
        let row = pool
            .rows("SELECT \"payload\", \"attempts\", \"spared\" FROM \"$triggerruns\"")
            .await
            .unwrap();
        let claims = Some(given_up.to_string());
        assert_eq!(
            row,
            [vec![Some("the payload".into()), claims.clone(), claims]]
        );
        let dead = triggers::dead_letters(&pool, &space).await.unwrap();
        assert!(dead.is_empty(), "{dead:?}");
    }
}

/// Every dead letter of one routine, the oldest first, up to the limit. Those
/// of other routines and other tenants stay, and a record that cannot be
/// written keeps them all.
#[tokio::test(flavor = "multi_thread")]
async fn a_replay_takes_one_routines_letters_up_to_its_limit() {
    let pool = pool("ordo_trig_replay_many").await;
    let home = ordo_exec::sql_lit(&space().0);
    for (space, key, listener, at) in [
        (&*home, "c", "routine:tally", 3),
        (&*home, "a", "routine:tally", 1),
        (&*home, "b", "routine:tally", 2),
        (&*home, "d", "routine:other", 0),
        ("'elsewhere'", "a", "routine:tally", 0),
    ] {
        pool.rows(&format!(
            "INSERT INTO \"$deadletters\" (\"space\", \"run_key\", \"listener\", \"payload\", \
               \"attempts\", \"at\", \"reason\") \
             VALUES ({space}, '{key}', '{listener}', 'p', 5, {at}, 'why')"
        ))
        .await
        .unwrap();
    }
    let which = triggers::Letters::Listener("routine:tally");
    let none = |_: &Vec<triggers::DeadLetter>| Vec::new();
    let keys = |r: &triggers::Replayed| -> Vec<String> {
        r.letters.iter().map(|d| d.run_key.clone()).collect()
    };
    let first = triggers::replay_dead_letters(&pool, &space(), which, 2, &none)
        .await
        .unwrap();
    assert_eq!(
        (keys(&first), first.left),
        (vec!["a".into(), "b".into()], 1)
    );
    let rest = triggers::replay_dead_letters(&pool, &space(), which, 2, &none)
        .await
        .unwrap();
    assert_eq!((keys(&rest), rest.left), (vec!["c".into()], 0));
    assert_eq!(run_count(&pool).await, 3);
    let left = pool
        .rows("SELECT \"space\", \"run_key\" FROM \"$deadletters\"")
        .await
        .unwrap();
    assert_eq!(left.len(), 2, "{left:?}");
}
