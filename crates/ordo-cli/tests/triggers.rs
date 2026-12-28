//! `ordo triggers ls` and `ordo triggers deregister`, against a real
//! Postgres (`scripts/conformance-pg.sh start`).
//!
//! Each test owns its database. The running deployment's orphan census is a
//! canned `/health/deep` answer served from a loopback socket, because the
//! census is the deployment's to give and the command only reads it.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

mod support;
use ordo_commandlog::SpaceId;
use ordo_conformance::Pg;
use ordo_exec::prune::{self, ConsumerKind};
use ordo_exec::secevent::PgSecurityStore;
use ordo_exec::{Pool, PoolConfig};
use ordo_secevent::{EventKind, Scope};
use support::deployment;

const SPACE: &str = "spc_triggers_dereg";
const LIVE: &str = "digest:*.tasks.created";
const DEAD: &str = "oldname:*.tasks.created";

fn space() -> SpaceId {
    SpaceId(SPACE.into())
}

/// A database of this test's own, with one dead and one live listener
/// cursor and a mirror, and an empty security stream for the space.
fn seed(db: &str) -> Pool {
    let admin = Pg {
        db: "postgres".into(),
        ..Pg::default()
    };
    let _ = admin.exec(&format!("CREATE DATABASE {db}"));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let pool = Pool::connect(PoolConfig {
            db: db.to_string(),
            size: 4,
            acquire_timeout: Duration::from_secs(5),
            ..PoolConfig::from_env()
        })
        .await
        .expect("boot");
        prune::ensure_tables(&pool).await.unwrap();
        pool.rows("DELETE FROM \"$logconsumers\"").await.unwrap();
        pool.rows("DELETE FROM \"$secevents\"").await.unwrap();
        let s = space();
        prune::register_consumer(&pool, &s, DEAD, ConsumerKind::Listener, 7, 100)
            .await
            .unwrap();
        prune::register_consumer(&pool, &s, LIVE, ConsumerKind::Listener, 12, 100)
            .await
            .unwrap();
        prune::register_consumer(&pool, &s, "mirror:phone", ConsumerKind::Mirror, 3, 100)
            .await
            .unwrap();
        pool
    })
}

fn names(pool: &Pool) -> Vec<String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        prune::consumers(pool, &space())
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.name)
            .collect()
    })
}

/// The `CustodyAction` records in the space's security stream, as
/// `(subject, op, action)`.
fn records(pool: &Pool) -> Vec<(String, String, String)> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let store = PgSecurityStore::new(pool.clone(), tokio::runtime::Handle::current());
        store
            .try_entries(&Scope::Space(space()), 0, 100)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|c| match c.entry.kind {
                EventKind::CustodyAction { action } => {
                    Some((c.entry.subject.render(), c.entry.op, action))
                }
                _ => None,
            })
            .collect()
    })
}

/// A one-shot deployment: answers one `GET /health/deep` with a census
/// naming `orphans`, then stops. Returns its `--host` value.
fn deployment(orphans: &[&str]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let body = serde_json::json!({
        "space": SPACE,
        "supervisor": {
            "orphaned_listeners": orphans.iter()
                .map(|o| serde_json::json!({ "consumer": o, "position": 0 }))
                .collect::<Vec<_>>()
        }
    })
    .to_string();
    std::thread::spawn(move || {
        if let Ok((mut s, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    format!("http://{addr}")
}

fn args(db: &str, rest: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = ["--space", SPACE, "--db", db]
        .iter()
        .map(|s| s.to_string())
        .collect();
    v.extend(rest.iter().map(|s| s.to_string()));
    v
}

fn run(sub: &str, a: Vec<String>) -> deployment::Outcome {
    let mut all = vec![sub.to_string()];
    all.extend(a);
    deployment::run("triggers", &all)
}

/// The command's whole point: an orphan is retired, its cursor is gone, the
/// others are untouched, and the record says who, what and where it stood.
#[test]
fn an_orphaned_listener_is_deregistered_and_the_act_is_recorded() {
    let db = "ordo_triggers_dereg_orphan";
    let pool = seed(db);
    let host = deployment(&[DEAD]);
    let out = run(
        "deregister",
        args(
            db,
            &[
                "--listener",
                DEAD,
                "--as",
                "usr_adam",
                "--host",
                &host,
                "--token",
                "t",
            ],
        ),
    );
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(out.report.contains("position 7"), "{}", out.report);
    assert_eq!(names(&pool), vec![LIVE.to_string(), "mirror:phone".into()]);
    let rec = records(&pool);
    assert_eq!(rec.len(), 1, "{rec:?}");
    assert_eq!(rec[0].0, "user:usr_adam");
    assert_eq!(rec[0].1, "ordo.triggers.deregister");
    assert_eq!(
        rec[0].2,
        format!("listener_deregistered position=7 forced=false listener={DEAD}")
    );
}

/// A deregistration with no `--as` is recorded as the deployment owner's.
#[test]
fn a_deregistration_with_no_name_is_recorded_as_the_deployment_owners() {
    let db = "ordo_triggers_dereg_unnamed";
    let pool = seed(db);
    let host = deployment(&[DEAD]);
    let out = run(
        "deregister",
        args(db, &["--listener", DEAD, "--host", &host, "--token", "t"]),
    );
    assert_eq!(out.code, 0, "{}", out.report);
    let rec = records(&pool);
    assert!(
        rec[0].0.ends_with("deployment-owner:unattributed"),
        "{rec:?}"
    );
}

/// An unknown listener is an error and changes nothing, not a silent no-op.
#[test]
fn an_unknown_listener_is_an_error_and_nothing_is_recorded() {
    let db = "ordo_triggers_dereg_unknown";
    let pool = seed(db);
    let host = deployment(&[DEAD]);
    let out = run(
        "deregister",
        args(
            db,
            &["--listener", "typo:*.*.*", "--host", &host, "--token", "t"],
        ),
    );
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(
        out.report.contains("no consumer is registered"),
        "{}",
        out.report
    );
    assert_eq!(names(&pool).len(), 3);
    assert!(records(&pool).is_empty());
}

/// A listener the running deployment still serves is refused without
/// `--force`, with the reason, and goes with `--force`, recorded as forced.
#[test]
fn a_live_listener_is_refused_without_force_and_goes_with_it() {
    let db = "ordo_triggers_dereg_live";
    let pool = seed(db);

    let host = deployment(&[DEAD]);
    let out = run(
        "deregister",
        args(db, &["--listener", LIVE, "--host", &host, "--token", "t"]),
    );
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(out.report.contains("still serves"), "{}", out.report);
    assert!(out.report.contains("at-least-once"), "{}", out.report);
    assert!(names(&pool).contains(&LIVE.to_string()));
    assert!(records(&pool).is_empty());

    let host = deployment(&[DEAD]);
    let out = run(
        "deregister",
        args(
            db,
            &[
                "--listener",
                LIVE,
                "--force",
                "--as",
                "usr_adam",
                "--host",
                &host,
                "--token",
                "t",
            ],
        ),
    );
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(!names(&pool).contains(&LIVE.to_string()));
    let rec = records(&pool);
    assert_eq!(rec.len(), 1, "{rec:?}");
    assert!(rec[0].2.contains("forced=true"), "{rec:?}");
    assert!(rec[0].2.contains("position=12"), "{rec:?}");
}

/// With no deployment asked, standing is unknown and that is refused like a
/// live listener. A non-listener cursor is refused outright.
#[test]
fn without_a_census_it_refuses_and_a_mirror_is_not_a_listener() {
    let db = "ordo_triggers_dereg_nocensus";
    let pool = seed(db);
    // `ORDO_HOST` would make this ask a deployment; the test means none.
    std::env::remove_var("ORDO_HOST");
    let out = run("deregister", args(db, &["--listener", DEAD]));
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(out.report.contains("unknown"), "{}", out.report);
    let out = run("deregister", args(db, &["--listener", "mirror:phone"]));
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(
        out.report.contains("not a trigger listener"),
        "{}",
        out.report
    );
    assert_eq!(names(&pool).len(), 3);
    assert!(records(&pool).is_empty());
}

/// `ls` shows each cursor with kind, position, idle time and standing.
#[test]
fn ls_lists_each_cursor_with_its_standing() {
    let db = "ordo_triggers_dereg_ls";
    let _pool = seed(db);
    let host = deployment(&[DEAD]);
    let out = run("ls", args(db, &["--host", &host, "--token", "t"]));
    assert_eq!(out.code, 0, "{}", out.report);
    let line = |name: &str| {
        out.report
            .lines()
            .find(|l| l.starts_with(name))
            .unwrap_or_else(|| panic!("no line for {name}: {}", out.report))
            .to_string()
    };
    assert!(line(DEAD).contains("listener  7"), "{}", out.report);
    assert!(line(DEAD).ends_with("orphaned"), "{}", out.report);
    assert!(line(LIVE).ends_with("live"), "{}", out.report);
    assert!(line("mirror:phone").ends_with('-'), "{}", out.report);
}

/// The action name is what alerting keys off, so it does not drift.
#[test]
fn the_recorded_action_name_is_stable() {
    assert_eq!(ordo_cli::triggers::ACTION, "listener_deregistered");
    assert_eq!(ordo_cli::triggers::OP, "ordo.triggers.deregister");
}

// ── show: did a run commit ───────────────────────────────────────────────

/// An entry of the routine `tally`.
fn entry(correlation: ordo_commandlog::CorrelationId) -> ordo_commandlog::CommandGroup {
    use ordo_commandlog::{Actor, Command, CommandGroup, CommandId, CommandKind, Image, Timestamp};
    CommandGroup {
        correlation,
        actor: Actor::Routine("tally@v1".into()),
        commands: vec![Command {
            id: CommandId("cmd_1".into()),
            space: space(),
            entity: "orders".into(),
            row_id: "ord_1".into(),
            kind: CommandKind::Create,
            before: None,
            after: Some(Image::new()),
            at: Timestamp(1_800_000_000),
        }],
        owner_administration: false,
        backfill: None,
        restored_unverified: false,
        restore: None,
    }
}

fn append_entry(pool: &Pool, correlation: ordo_commandlog::CorrelationId) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            ordo_exec::commandlog::PgStore::new(pool.clone(), tokio::runtime::Handle::current())
                .try_append(&entry(correlation))
                .await
                .unwrap()
        });
}

/// A database whose log holds a committed run, and a routine's entry from
/// the version before, whose correlation is minted.
fn seed_runs(db: &str) -> Pool {
    use ordo_commandlog::CorrelationId;
    use ordo_exec::commandlog::PgStore;
    let pool = seed(db);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        for t in ["$commandlog", "$triggerruns", "$deadletters"] {
            pool.rows(&format!("DELETE FROM \"{t}\"")).await.unwrap();
        }
        let store = PgStore::new(pool.clone(), tokio::runtime::Handle::current());
        for c in [
            CorrelationId("cg_old".into()),
            ordo_exec::triggers::run_correlation(&space(), "clock-1:tally@v1").unwrap(),
        ] {
            store.try_append(&entry(c)).await.unwrap();
        }
    });
    pool
}

fn sql(pool: &Pool, statement: &str) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(pool.rows(statement))
        .unwrap();
}

fn show(db: &str, key: &str) -> ordo_cli::deployment::Outcome {
    run("show", args(db, &["--run", key]))
}

#[test]
fn show_answers_a_committed_run_with_its_entry() {
    let db = "ordo_triggers_show_done";
    let pool = seed_runs(db);
    let committed = "COMMITTED  at index 1, 2027-01-15 08:00:00Z, by routine:tally@v1";
    let out = show(db, "clock-1:tally@v1");
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(out.report.contains(committed), "{}", out.report);
    // Its settle was lost, so it is still queued. The log is the proof.
    sql(
        &pool,
        &format!(
            "INSERT INTO \"$triggerruns\" (\"space\", \"run_key\", \"listener\", \"payload\") \
             VALUES ('{SPACE}', 'clock-1:tally@v1', 'l', 'b')"
        ),
    );
    let out = show(db, "clock-1:tally@v1");
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(out.report.contains(committed), "{}", out.report);
}

#[test]
fn show_answers_a_queued_and_a_dead_lettered_run() {
    let db = "ordo_triggers_show_waiting";
    let pool = seed_runs(db);
    sql(
        &pool,
        &format!(
            "INSERT INTO \"$triggerruns\" \
               (\"space\", \"run_key\", \"listener\", \"payload\", \"attempts\") \
             VALUES ('{SPACE}', 'clock-2:tally@v1', 'l', 'b', 2)"
        ),
    );
    sql(
        &pool,
        &format!(
            "INSERT INTO \"$deadletters\" (\"space\", \"run_key\", \"listener\", \"payload\", \
               \"attempts\", \"at\", \"reason\") \
             VALUES ('{SPACE}', 'clock-3:tally@v1', 'l', 'b', 5, 1800000000, 'division by zero'), \
               ('{SPACE}', 'another', 'l', 'b', 5, 1, 'not this one')"
        ),
    );
    let out = show(db, "clock-2:tally@v1");
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(out.report.contains("QUEUED"), "{}", out.report);
    assert!(out.report.contains("Attempts begun: 2"), "{}", out.report);
    assert!(!out.report.contains("ROUNDS LOST"), "{}", out.report);
    // It is claimed for the 5th time and has begun twice.
    sql(
        &pool,
        "UPDATE \"$triggerruns\" SET \"attempts\" = 5, \"spared\" = 3, \"rounds\" = 3",
    );
    let out = show(db, "clock-2:tally@v1");
    assert!(out.report.contains("Attempts begun: 2"), "{}", out.report);
    assert!(out.report.contains("ROUNDS LOST  3"), "{}", out.report);
    assert!(
        out.report.contains("ORDO_TRIGGERS_MAX_ROUNDS"),
        "{}",
        out.report
    );
    let out = show(db, "clock-3:tally@v1");
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(
        out.report.contains("DEAD-LETTERED") && out.report.contains("division by zero"),
        "{}",
        out.report
    );
}

/// The log holds the old run's entry, under a correlation that is not made
/// from its key.
#[test]
fn show_does_not_find_a_run_from_before_the_upgrade_and_says_why() {
    let db = "ordo_triggers_show_old";
    let _pool = seed_runs(db);
    let out = show(db, "clock-4:tally@v1");
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(out.report.contains("NOT FOUND"), "{}", out.report);
    assert!(
        out.report.contains("Runs before this version carry no key"),
        "{}",
        out.report
    );
    let out = run("show", args(db, &[]));
    assert_eq!(out.code, 2, "a run key is asked for: {}", out.report);
}

/// A space with a database of its own: its log is there, and its runs are
/// queued in the control database.
#[test]
fn show_reads_the_queue_from_the_control_database() {
    let (db, control) = ("ordo_triggers_show_own", "ordo_triggers_show_control");
    let _own = seed_runs(db);
    let pool = seed_runs(control);
    sql(
        &pool,
        &format!(
            "INSERT INTO \"$triggerruns\" (\"space\", \"run_key\", \"listener\", \"payload\") \
             VALUES ('{SPACE}', 'clock-2:tally@v1', 'l', 'b')"
        ),
    );
    let out = show(db, "clock-2:tally@v1");
    assert!(out.report.contains("--control-db"), "{}", out.report);
    let out = run(
        "show",
        args(db, &["--run", "clock-2:tally@v1", "--control-db", control]),
    );
    assert!(out.report.contains("QUEUED"), "{}", out.report);
}

/// Attach the test's space to `own` in `control`'s directory.
fn attach(control: &Pool, own: &str) {
    let env = PoolConfig::from_env();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            ordo_exec::spacedb::ensure_table(control).await.unwrap();
            control.rows("DELETE FROM \"$spacedb\"").await.unwrap();
            ordo_exec::spacedb::attach(
                control,
                &ordo_crypto::SpaceId(SPACE.into()),
                &ordo_exec::spacedb::DbAttachment {
                    host: env.host.clone(),
                    port: env.port,
                    user: env.user.clone(),
                    db: own.into(),
                    credential: "$deployment".into(),
                    custody: ordo_exec::spacedb::DbCustody::PlatformManaged,
                    attached_at: 1,
                    attached_by: "mem_owner".into(),
                },
            )
            .await
            .expect("attached");
        });
}

/// The control database's log knows nothing of a space with a database of
/// its own, and its silence is not "it did not commit".
#[test]
fn show_finds_the_space_s_own_database_and_refuses_another() {
    let (own, control) = ("ordo_triggers_show_far", "ordo_triggers_show_near");
    let _far = seed_runs(own);
    let near = seed_runs(control);
    sql(&near, "DELETE FROM \"$commandlog\"");
    attach(&near, own);
    let ask = |rest: &[&str]| {
        let mut a = vec!["--space", SPACE, "--run", "clock-1:tally@v1"];
        a.extend(rest);
        run("show", a.iter().map(|s| s.to_string()).collect())
    };
    let out = ask(&["--control-db", control]);
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(out.report.contains("COMMITTED"), "{}", out.report);
    let out = ask(&["--db", control]);
    assert_eq!(out.code, 5, "{}", out.report);
    assert!(
        out.report.contains(own) && out.report.contains("--db"),
        "{}",
        out.report
    );
    assert!(!out.report.contains("did not commit"), "{}", out.report);
    let out = ask(&["--db", own, "--control-db", control]);
    assert_eq!(out.code, 0, "{}", out.report);
}

/// A script that replays a run on exit 1 must not replay one because the
/// database did not answer.
#[test]
fn show_with_the_database_down_cannot_tell() {
    let out = show("ordo_triggers_show_no_such_database", "clock-1:tally@v1");
    assert_eq!(out.code, 5, "{}", out.report);
    assert!(out.report.contains("CANNOT TELL"), "{}", out.report);
    // It answers the connection and not the read.
    let db = "ordo_triggers_show_unreadable";
    let pool = seed_runs(db);
    sql(
        &pool,
        "ALTER TABLE \"$deadletters\" RENAME COLUMN \"reason\" TO \"gone\"",
    );
    let out = show(db, "clock-2:tally@v1");
    sql(
        &pool,
        "ALTER TABLE \"$deadletters\" RENAME COLUMN \"gone\" TO \"reason\"",
    );
    assert_eq!(out.code, 5, "{}", out.report);
}

/// Entries that were pruned, and keys 2 runs may share, leave no answer.
#[test]
fn show_cannot_tell_where_the_record_cannot_say() {
    let db = "ordo_triggers_show_pruned";
    let pool = seed_runs(db);
    let out = show(db, "b-tally:market.orders.created-100:tally@v1");
    assert_eq!(out.code, 5, "{}", out.report);
    assert!(out.report.contains("2 runs"), "{}", out.report);
    sql(&pool, "DELETE FROM \"$commandlog\" WHERE \"idx\" = 0");
    let out = show(db, "clock-9:tally@v1");
    assert_eq!(out.code, 5, "{}", out.report);
    assert!(out.report.contains("pruned"), "{}", out.report);
    assert_eq!(show(db, "clock-1:tally@v1").code, 0);
}

/// A run's entry stays when it is reverted, and `show` says both. A revert
/// of the revert puts the writes back.
#[test]
fn show_says_a_committed_run_was_reverted() {
    let db = "ordo_triggers_show_reverted";
    let pool = seed_runs(db);
    let c = ordo_exec::triggers::run_correlation(&space(), "clock-1:tally@v1").unwrap();
    let mut undo = c;
    for (reverted, index) in [(true, "2"), (false, "3")] {
        undo = ordo_commandlog::revert_correlation(&undo);
        append_entry(&pool, undo.clone());
        let out = show(db, "clock-1:tally@v1");
        assert_eq!(out.code, 0, "{}", out.report);
        assert!(
            out.report.contains("COMMITTED  at index 1"),
            "{}",
            out.report
        );
        assert_eq!(
            out.report.contains(&format!("REVERTED   at index {index}")),
            reverted,
            "{}",
            out.report
        );
    }
}

/// An entry in a form a newer Ordo wrote carries the run's correlation, so
/// the run committed. What cannot be read is said, and nothing is guessed.
#[test]
fn show_finds_an_entry_a_newer_ordo_wrote() {
    let db = "ordo_triggers_show_newer";
    let pool = seed_runs(db);
    sql(
        &pool,
        &ordo_conformance::newer_entry_sql("$commandlog", SPACE, 1),
    );
    let out = show(db, "clock-1:tally@v1");
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(
        out.report
            .contains("COMMITTED  at index 1. A newer Ordo wrote"),
        "{}",
        out.report
    );
    assert!(!out.report.contains("no time"), "{}", out.report);
}
