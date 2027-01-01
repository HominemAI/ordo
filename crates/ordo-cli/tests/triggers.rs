//! `ordo triggers ls`, `deregister` and `show` through the door, over a real
//! Postgres (`scripts/conformance-pg.sh start`).
//!
//! Each test owns its database, and a door over it (`support/door.rs`) that
//! serves the listener [`LIVE`] and not [`DEAD`].

use std::net::SocketAddr;
use std::time::Duration;

mod support;
use ordo_commandlog::SpaceId;
use ordo_conformance::Pg;
use ordo_exec::prune::{self, ConsumerKind};
use ordo_exec::secevent::PgSecurityStore;
use ordo_exec::{Pool, PoolConfig};
use ordo_secevent::{EventKind, Scope};
use support::deployment;
use support::door::{runtime, serve_listening, tenant_door, token, DEP_MANAGER, DEP_OWNER};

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
        ordo_host::tenants::ensure_table(&pool).await.unwrap();
        ordo_host::tenants::reserve(&pool, SPACE, "Triggers", "usr_ada", 1, None)
            .await
            .unwrap();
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

/// A door over one database, for as long as the test holds it.
struct Door {
    addr: SocketAddr,
    _server: tokio::runtime::Runtime,
}

/// The door of a deployment that serves `served` ([`serve_listening`]).
fn open_serving(db: &str, served: Option<&[&str]>) -> Door {
    let server = runtime();
    Door {
        addr: server.block_on(serve_listening(db, served)),
        _server: server,
    }
}

fn open(db: &str) -> Door {
    open_serving(db, Some(&[LIVE]))
}

impl Door {
    /// `ordo triggers <sub> --space <SPACE> <rest>` as `who`.
    fn run_as(&self, who: &str, sub: &str, rest: &[&str]) -> deployment::Outcome {
        let mut all: Vec<String> = [sub, "--space", SPACE]
            .iter()
            .chain(rest)
            .map(|s| s.to_string())
            .collect();
        all.extend(tenant_door(self.addr, &token(who)));
        deployment::run("triggers", &all)
    }

    fn run(&self, sub: &str, rest: &[&str]) -> deployment::Outcome {
        self.run_as(DEP_OWNER, sub, rest)
    }

    fn show(&self, key: &str) -> deployment::Outcome {
        self.run("show", &["--run", key])
    }
}

/// The command's whole point: an orphan is retired, its cursor is gone, the
/// others are untouched, and the record says who, what and where it stood.
#[test]
fn an_orphaned_listener_is_deregistered_and_the_act_is_recorded() {
    let db = "ordo_triggers_dereg_orphan";
    let pool = seed(db);
    let door = open(db);
    // The record names who is signed in, so a name given is refused.
    let out = door.run("deregister", &["--listener", DEAD, "--as", "usr_adam"]);
    assert_eq!(out.code, 2, "{}", out.report);
    assert!(out.report.contains("signed in"), "{}", out.report);
    assert_eq!(names(&pool).len(), 3);

    let out = door.run("deregister", &["--listener", DEAD]);
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(out.report.contains("position 7"), "{}", out.report);
    assert_eq!(names(&pool), vec![LIVE.to_string(), "mirror:phone".into()]);
    let rec = records(&pool);
    assert_eq!(rec.len(), 1, "{rec:?}");
    assert_eq!(rec[0].0, format!("user:{DEP_OWNER}"));
    assert_eq!(rec[0].1, "ordo.triggers.deregister");
    assert_eq!(
        rec[0].2,
        format!("listener_deregistered position=7 forced=false listener={DEAD}")
    );
}

/// Only the deployment owner, and only for a tenant that is there.
#[test]
fn a_manager_and_an_unknown_tenant_are_refused() {
    let db = "ordo_triggers_dereg_refused";
    let pool = seed(db);
    let door = open(db);
    for (sub, rest) in [("ls", &[][..]), ("deregister", &["--listener", DEAD][..])] {
        let out = door.run_as(DEP_MANAGER, sub, rest);
        assert_eq!(out.code, 1, "{}", out.report);
        assert!(out.report.contains("[access_denied]"), "{}", out.report);
    }
    assert_eq!(names(&pool).len(), 3);

    let mut args: Vec<String> = ["ls", "--space", "spc_nobody"].map(String::from).to_vec();
    args.extend(tenant_door(door.addr, &token(DEP_OWNER)));
    let out = deployment::run("triggers", &args);
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(
        out.report.contains("no tenant `spc_nobody`"),
        "{}",
        out.report
    );
}

/// An unknown listener is an error and changes nothing, not a silent no-op.
#[test]
fn an_unknown_listener_is_an_error_and_nothing_is_recorded() {
    let db = "ordo_triggers_dereg_unknown";
    let pool = seed(db);
    let out = open(db).run("deregister", &["--listener", "typo:*.*.*"]);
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
    let door = open(db);

    let out = door.run("deregister", &["--listener", LIVE]);
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(out.report.contains("still serves"), "{}", out.report);
    assert!(out.report.contains("at-least-once"), "{}", out.report);
    assert!(out.report.contains("--force"), "{}", out.report);
    assert!(names(&pool).contains(&LIVE.to_string()));
    assert!(records(&pool).is_empty());

    let out = door.run("deregister", &["--listener", LIVE, "--force"]);
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(out.report.contains("(forced)"), "{}", out.report);
    assert!(!names(&pool).contains(&LIVE.to_string()));
    let rec = records(&pool);
    assert_eq!(rec.len(), 1, "{rec:?}");
    assert!(rec[0].2.contains("forced=true"), "{rec:?}");
    assert!(rec[0].2.contains("position=12"), "{rec:?}");
}

/// A replica that has not loaded the tenant's version cannot say what it
/// serves, and that is refused like a live listener. A non-listener cursor
/// is refused outright, forced or not.
#[test]
fn an_unknown_standing_is_refused_and_a_mirror_is_not_a_listener() {
    let db = "ordo_triggers_dereg_nocensus";
    let pool = seed(db);
    let door = open_serving(db, None);
    let out = door.run("ls", &[]);
    assert!(out.report.contains("standing is unknown"), "{}", out.report);
    let out = door.run("deregister", &["--listener", DEAD]);
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(out.report.contains("unknown"), "{}", out.report);
    let out = door.run("deregister", &["--listener", "mirror:phone", "--force"]);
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
    let out = open(db).run("ls", &[]);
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
    assert_eq!(
        ordo_exec::triggers::DEREGISTERED_ACTION,
        "listener_deregistered"
    );
    assert_eq!(
        ordo_host::command_log_ops::RETIRE_RECORD,
        "ordo.triggers.deregister"
    );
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

#[test]
fn show_answers_a_committed_run_with_its_entry() {
    let db = "ordo_triggers_show_done";
    let pool = seed_runs(db);
    let door = open(db);
    let committed = "COMMITTED  at index 1, 2027-01-15 08:00:00Z, by routine:tally@v1";
    let out = door.show("clock-1:tally@v1");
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
    let out = door.show("clock-1:tally@v1");
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(out.report.contains(committed), "{}", out.report);
}

#[test]
fn show_answers_a_queued_and_a_dead_lettered_run() {
    let db = "ordo_triggers_show_waiting";
    let pool = seed_runs(db);
    let door = open(db);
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
    let out = door.show("clock-2:tally@v1");
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(out.report.contains("QUEUED"), "{}", out.report);
    assert!(out.report.contains("Attempts begun: 2"), "{}", out.report);
    assert!(!out.report.contains("ROUNDS LOST"), "{}", out.report);
    // It is claimed for the 5th time and has begun twice.
    sql(
        &pool,
        "UPDATE \"$triggerruns\" SET \"attempts\" = 5, \"spared\" = 3, \"rounds\" = 3",
    );
    let out = door.show("clock-2:tally@v1");
    assert!(out.report.contains("Attempts begun: 2"), "{}", out.report);
    assert!(out.report.contains("ROUNDS LOST  3"), "{}", out.report);
    assert!(
        out.report.contains("ORDO_TRIGGERS_MAX_ROUNDS"),
        "{}",
        out.report
    );
    let out = door.show("clock-3:tally@v1");
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(
        out.report.contains("DEAD-LETTERED") && out.report.contains("division by zero"),
        "{}",
        out.report
    );
}

/// A triggered function's run has no entry under its key. It ran, and its
/// ops may have written, so a script must not take it for a run to repeat.
#[test]
fn show_names_a_functions_run_and_does_not_say_it_did_not_run() {
    let db = "ordo_triggers_show_function";
    let pool = seed_runs(db);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(ordo_host::functions::ensure_tables(&pool))
        .unwrap();
    sql(
        &pool,
        &format!(
            "INSERT INTO \"$fnruns\" (\"function\", \"version\", \"space\", \"wake\", \
               \"principal\", \"started_at\", \"wall_ms\", \"cpu_ms\", \"peak_memory\", \
               \"fetches\", \"hosts\", \"bytes_out\", \"bytes_in\", \"outcome\", \
               \"message\", \"logs\", \"run_key\", \"attempt\") \
             SELECT 'digest', 'v1', '{SPACE}', 'trigger', 'function:digest@v1', 1, 1, 1, 1, 0, \
               '', 0, 0, o, '', '[]', 'clock-9:digest@v1', n \
             FROM (VALUES ('function_error', 1), ('ok', 2)) AS a(o, n) ORDER BY n"
        ),
    );
    let door = open(db);
    let out = door.show("clock-9:digest@v1");
    assert_eq!(out.code, 5, "{}", out.report);
    assert!(
        out.report.contains("FUNCTION RAN  digest@v1, outcome ok."),
        "{}",
        out.report
    );
    // Another run of it has no row, so nothing is known of it.
    let out = door.show("clock-10:digest@v1");
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(out.report.contains("NOT FOUND"), "{}", out.report);
}

/// The log holds the old run's entry, under a correlation that is not made
/// from its key.
#[test]
fn show_does_not_find_a_run_from_before_the_upgrade_and_says_why() {
    let db = "ordo_triggers_show_old";
    let _pool = seed_runs(db);
    let door = open(db);
    let out = door.show("clock-4:tally@v1");
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(out.report.contains("NOT FOUND"), "{}", out.report);
    assert!(
        out.report.contains("Runs before this version carry no key"),
        "{}",
        out.report
    );
    let out = door.run("show", &[]);
    assert_eq!(out.code, 2, "a run key is asked for: {}", out.report);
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

/// A space with a database of its own: its log is there, and its runs are
/// queued in the control database. The server finds both.
#[test]
fn show_and_ls_find_the_space_s_own_database() {
    let (own, control) = ("ordo_triggers_show_far", "ordo_triggers_show_near");
    let far = seed_runs(own);
    let near = seed_runs(control);
    sql(&near, "DELETE FROM \"$commandlog\"");
    sql(&near, "DELETE FROM \"$logconsumers\"");
    sql(
        &near,
        &format!(
            "INSERT INTO \"$triggerruns\" (\"space\", \"run_key\", \"listener\", \"payload\") \
             VALUES ('{SPACE}', 'clock-2:tally@v1', 'l', 'b')"
        ),
    );
    attach(&near, own);
    let door = open(control);
    let out = door.show("clock-1:tally@v1");
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(out.report.contains("COMMITTED"), "{}", out.report);
    let out = door.show("clock-2:tally@v1");
    assert_eq!(out.code, 1, "{}", out.report);
    assert!(out.report.contains("QUEUED"), "{}", out.report);
    let out = door.run("ls", &[]);
    assert!(out.report.contains(DEAD), "{}", out.report);

    // The cursor and the record are both the tenant's database's.
    let out = door.run("deregister", &["--listener", DEAD]);
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(!names(&far).contains(&DEAD.to_string()));
    assert_eq!(records(&far).len(), 1);
    assert!(records(&near).is_empty());
}

/// A script that replays a run on exit 1 must not replay one because the
/// deployment or its database did not answer.
#[test]
fn show_that_was_not_answered_cannot_tell() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut args: Vec<String> = ["show", "--space", SPACE, "--run", "clock-1:tally@v1"]
        .map(String::from)
        .to_vec();
    args.extend(tenant_door(closed, &token(DEP_OWNER)));
    let out = deployment::run("triggers", &args);
    assert_eq!(out.code, 5, "{}", out.report);
    assert!(out.report.contains("CANNOT TELL"), "{}", out.report);
    // The door answers and its database cannot.
    let db = "ordo_triggers_show_unreadable";
    let pool = seed_runs(db);
    let door = open(db);
    sql(
        &pool,
        "ALTER TABLE \"$deadletters\" RENAME COLUMN \"reason\" TO \"gone\"",
    );
    let out = door.show("clock-2:tally@v1");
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
    let door = open(db);
    let out = door.show("b-tally:market.orders.created-100:tally@v1");
    assert_eq!(out.code, 5, "{}", out.report);
    assert!(out.report.contains("2 runs"), "{}", out.report);
    sql(&pool, "DELETE FROM \"$commandlog\" WHERE \"idx\" = 0");
    let out = door.show("clock-9:tally@v1");
    assert_eq!(out.code, 5, "{}", out.report);
    assert!(out.report.contains("pruned"), "{}", out.report);
    assert_eq!(door.show("clock-1:tally@v1").code, 0);
}

/// A run's entry stays when it is reverted, and `show` says both. A revert
/// of the revert puts the writes back.
#[test]
fn show_says_a_committed_run_was_reverted() {
    let db = "ordo_triggers_show_reverted";
    let pool = seed_runs(db);
    let door = open(db);
    let c = ordo_exec::triggers::run_correlation(&space(), "clock-1:tally@v1").unwrap();
    let mut undo = c;
    for (reverted, index) in [(true, "2"), (false, "3")] {
        undo = ordo_commandlog::revert_correlation(&undo);
        append_entry(&pool, undo.clone());
        let out = door.show("clock-1:tally@v1");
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
    let door = open(db);
    sql(
        &pool,
        &ordo_conformance::newer_entry_sql("$commandlog", SPACE, 1),
    );
    let out = door.show("clock-1:tally@v1");
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(
        out.report
            .contains("COMMITTED  at index 1. A newer Ordo wrote"),
        "{}",
        out.report
    );
    assert!(!out.report.contains("no time"), "{}", out.report);
}

/// A replay that would run nothing leaves the dead letter where it is, and
/// says why: here the tenant is paused. `ordo-host`'s
/// `a_dead_letter_that_would_be_skipped_is_refused_and_stays` has the others.
#[test]
fn replay_refuses_what_would_run_nothing_and_keeps_the_dead_letter() {
    let db = "ordo_triggers_replay_refused";
    let pool = seed_runs(db);
    let door = open(db);
    sql(
        &pool,
        &format!(
            "INSERT INTO \"$deadletters\" (\"space\", \"run_key\", \"listener\", \"payload\", \
               \"attempts\", \"at\", \"reason\") \
             VALUES ('{SPACE}', 'clock-3:tally@v1', 'routine:tally', 'b', 5, 1800000000, \
               'division by zero')"
        ),
    );
    for both_or_neither in [
        &[][..],
        &["--run", "clock-3:tally@v1", "--routine", "tally"][..],
    ] {
        let out = door.run("replay", both_or_neither);
        assert_eq!(out.code, 2, "{}", out.report);
        assert!(out.report.contains("--routine <name>"), "{}", out.report);
    }
    runtime().block_on(async {
        use ordo_host::tenants;
        tenants::activate(&pool, SPACE, 2).await.unwrap();
        let by = tenants::PAUSED_BY_DEPLOYMENT;
        tenants::pause(&pool, SPACE, by, "maintenance", 3)
            .await
            .unwrap();
    });
    for named in [["--run", "clock-3:tally@v1"], ["--routine", "tally"]] {
        let out = door.run("replay", &named);
        assert_ne!(out.code, 0, "{}", out.report);
        assert!(
            out.report.to_lowercase().contains("paused"),
            "{named:?}: {}",
            out.report
        );
    }
    let out = door.run_as(DEP_MANAGER, "replay", &["--run", "clock-3:tally@v1"]);
    assert_ne!(out.code, 0, "a manager replays nothing: {}", out.report);
    let out = door.show("clock-3:tally@v1");
    assert!(out.report.contains("DEAD-LETTERED"), "{}", out.report);
}
