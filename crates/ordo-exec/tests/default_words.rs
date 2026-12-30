//! The default words `today`, `now` and `newid` (DL §2, `dl-spec-gaps` ask
//! 1), written through the pooled executor.
//!
//! - A create that leaves the field out gets a value, and the command log
//!   records that value, never the word.
//! - One write has one now: every row it creates, and its commands, hold
//!   the same instant. A routine's is its run's `$now`.
//! - A converge never applies a default. A value given is kept.
//! - A write that loses a race runs again: what is stored and recorded is
//!   the try that committed.
//! - A revert puts the recorded values back.
//!
//! A regression looks like a log that says less than the row holds, two
//! instants in one write, or a restored row dated the day of the revert.
//!
//! The clock here jumps 100,000 seconds at each reading, so a second
//! reading in one write is another day.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ordo_commandlog::{CommandGroup, CommandKind, SpaceId, Timestamp, Value};
use ordo_conformance::{Fixture, Pg, RunOnPsql, WriteLog};
use ordo_exec::{undo, Executor, LoggedExecutor, Pool, PoolConfig};

const PROGRAM: &str = r#"
entity stamps (key: stm) {
  label: text
  due:   date = today
  seen:  datetime = now
  code:  id = newid unique
  later: date? = today
  hid:   text sealed = "h"
  day:   date sealed = today
  span:  duration(h) = 2d
  low:   int = -3
}

entity tallies (key: tal) {
  name:  text unique
  n:     int = 0
  due:   date = today
  until: date = today
  code:  id = newid
  tag:   id = newid
}

op stamp($label: text) =
  set stamps { label: $label }

op stampFor($label: text, $due: date, $seen: datetime, $code: id) =
  set stamps { label: $label, due: $due, seen: $seen, code: $code, later: null }

op stampTwo($a: text, $b: text) =
  set stamps { label: $a }
  set stamps { label: $b }

op relabel($id: id, $label: text) =
  set stamps { id: $id, label: $label }

op dropStamp($id: id) =
  del stamps { id: $id }

op tally($name: text) =
  set tallies { name: $name, n: n + 1, until: due, tag: code }

op stampAndCount($label: text, $tally: id) =
  set stamps { label: $label }
  set tallies { id: $tally, n: n + 1 }
"#;

/// 2026-10-08T09:00:00Z.
const START: u64 = 1_791_450_000;
const STEP: u64 = 100_000;

struct Env {
    pg: Pg,
    pool: Pool,
    fixture: Arc<Fixture>,
    log: Arc<Mutex<WriteLog>>,
}

async fn env(db: &str) -> Env {
    let src = format!("{}\n{PROGRAM}", ordo_conformance::FIXTURE);
    let f = Fixture::from_source(&src, ordo_conformance::SEED).expect("the program compiles");
    let admin = Pg {
        db: "postgres".into(),
        ..Pg::default()
    };
    let _ = admin.exec(&format!("CREATE DATABASE {db}"));
    let pg = Pg {
        db: db.into(),
        ..Pg::default()
    };
    f.reset(&pg).expect("seeded");
    let pool = Pool::connect(PoolConfig {
        db: db.into(),
        size: 4,
        acquire_timeout: Duration::from_secs(10),
        ..PoolConfig::from_env()
    })
    .await
    .expect("boot");
    pool.rows("DELETE FROM \"$commandlog\"").await.unwrap();
    pool.rows("DELETE FROM \"$checkpoints\"").await.unwrap();
    let readings = AtomicU64::new(0);
    let clock = Arc::new(move || START + STEP * readings.fetch_add(1, Ordering::SeqCst));
    Env {
        pg,
        pool,
        fixture: Arc::new(f),
        log: Arc::new(Mutex::new(WriteLog::serving("0123456789abcdef_", clock))),
    }
}

impl Env {
    fn executor(&self) -> LoggedExecutor {
        LoggedExecutor::new(
            Executor {
                pool: self.pool.clone(),
                schema: self.fixture.schema.clone(),
                registry: self.fixture.registry.clone(),
                keys: self.fixture.keys.clone(),
                space: ordo_conformance::fixture_space(),
            },
            "conformance",
        )
    }

    /// The write, and the group the durable log holds for it.
    async fn write(&self, call: &str) -> CommandGroup {
        self.executor()
            .write_as(
                self.fixture.clone(),
                self.log.clone(),
                call.to_string(),
                "mem_1".into(),
            )
            .await
            .unwrap_or_else(|e| panic!("write `{call}`: {e}"));
        self.last_group().await
    }

    async fn last_group(&self) -> CommandGroup {
        let rows = self
            .pool
            .rows("SELECT \"body\" FROM \"$commandlog\" ORDER BY \"idx\" DESC LIMIT 1")
            .await
            .unwrap();
        let body = ordo_crypto::sealed::unhex(rows[0][0].as_deref().expect("a body")).unwrap();
        ordo_commandlog::chain::decode_group(&body).expect("decodes")
    }

    /// `cols` of one row, datetimes in the log's own spelling.
    fn row(&self, entity: &str, id: &str, cols: &[&str]) -> Vec<String> {
        let cols: Vec<String> = cols
            .iter()
            .map(|c| match *c {
                "seen" => "to_char(\"seen\" AT TIME ZONE 'UTC', \
                           'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')"
                    .to_string(),
                c => format!("coalesce(\"{c}\"::text, 'null')"),
            })
            .collect();
        self.pg
            .query(&format!(
                "SELECT {} FROM \"{entity}\" WHERE \"id\" = '{id}'",
                cols.join(", ")
            ))
            .expect("query")
            .first()
            .unwrap_or_else(|| panic!("no {entity} row {id}"))
            .iter()
            .map(|c| c.clone().unwrap_or_default())
            .collect()
    }
}

fn day(at: Timestamp) -> String {
    instant(at)[..10].to_string()
}

fn instant(at: Timestamp) -> String {
    let (y, m, d, hh, mm, ss) = ordo_write::routine::civil(at.0);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

fn text(v: &Value) -> String {
    match v {
        Value::Text(s) | Value::Id(s) => s.clone(),
        other => panic!("not text: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_create_that_leaves_the_fields_out_stores_and_records_their_values() {
    let e = env("ordo_words_create").await;
    let g = e.write(r#"stamp($label: "a")"#).await;
    let c = &g.commands[0];
    assert_eq!(c.kind, CommandKind::Create);
    let after = c.after.as_ref().expect("an after-image");
    let held = e.row(
        "stamps",
        &c.row_id,
        &["due", "seen", "code", "later", "span", "low"],
    );
    // The clock's first reading, once for the values and the command.
    assert_eq!(c.at.0, START, "one reading");
    assert_eq!(held[0], day(c.at));
    assert_eq!(held[1], instant(c.at));
    assert_eq!(held[3], day(c.at));
    // Literal defaults the insert could not spell before.
    assert_eq!(held[4], "48", "2d in hours");
    assert_eq!(held[5], "-3");
    for (i, field) in ["due", "seen", "code", "later"].iter().enumerate() {
        assert_eq!(text(&after[*field]), held[i], "the log holds `{field}`");
    }
    // The id is of the entity's kind, as a row's is, and names no row.
    assert!(matches!(after["code"], Value::Id(_)), "{:?}", after["code"]);
    assert!(held[2].starts_with("stm_w"), "{}", held[2]);
    assert_ne!(held[2], c.row_id);
    // A sealed field's is sealed: the log holds a handle, not the day.
    assert!(
        !format!("{:?}", after["day"]).contains(&day(c.at)),
        "{:?}",
        after["day"]
    );

    // The next write has its own now, and its own id.
    let next = e.write(r#"stamp($label: "b")"#).await;
    let c2 = &next.commands[0];
    assert_eq!(c2.at.0, START + STEP);
    let held2 = e.row("stamps", &c2.row_id, &["due", "code"]);
    assert_eq!(held2[0], day(c2.at));
    assert_ne!(held2[1], held[2]);
}

/// A value given is kept, a given null included, and a later converge
/// leaves every field it does not name as it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_given_value_is_kept_and_a_converge_applies_no_default() {
    let e = env("ordo_words_given").await;
    let g = e
        .write(
            r#"stampFor($label: "a", $due: 2020-02-02, $seen: "2020-02-02T03:04:05Z", $code: "stm_mine")"#,
        )
        .await;
    let id = g.commands[0].row_id.clone();
    let given = ["2020-02-02", "2020-02-02T03:04:05Z", "stm_mine", "null"];
    let cols = ["due", "seen", "code", "later"];
    assert_eq!(e.row("stamps", &id, &cols), given);
    e.write(&format!(r#"relabel($id: "{id}", $label: "b")"#))
        .await;
    assert_eq!(e.row("stamps", &id, &cols), given);
    assert_eq!(e.row("stamps", &id, &["label"]), ["b"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn every_row_of_one_write_holds_the_same_now_and_its_own_id() {
    let e = env("ordo_words_group").await;
    let g = e.write(r#"stampTwo($a: "a", $b: "b")"#).await;
    let rows: Vec<Vec<String>> = g
        .commands
        .iter()
        .map(|c| e.row("stamps", &c.row_id, &["seen", "code"]))
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][0], rows[1][0]);
    assert_ne!(rows[0][1], rows[1][1]);
    assert_eq!(g.commands[0].at, g.commands[1].at);
}

/// Converge-or-create: the row made holds the defaults, a value that reads
/// a defaulted field reads the one the row gets, and the second call,
/// which finds the row, applies none.
#[tokio::test(flavor = "multi_thread")]
async fn a_converge_or_create_applies_them_when_it_creates() {
    let e = env("ordo_words_upsert").await;
    let g = e.write(r#"tally($name: "t")"#).await;
    let id = g.commands[0].row_id.clone();
    let made = e.row("tallies", &id, &["due", "code", "until", "tag", "n"]);
    assert_eq!(made[0], day(g.commands[0].at));
    assert_eq!(made[2], made[0], "`until: due` read the row's own day");
    assert_eq!(made[3], made[1], "`tag: code` read the row's own id");
    assert_eq!(made[4], "1");
    let again = e.write(r#"tally($name: "t")"#).await;
    assert_eq!(again.commands[0].kind, CommandKind::Converge);
    assert_eq!(
        e.row("tallies", &id, &["due", "code", "until", "tag", "n"]),
        [&made[0], &made[1], &made[2], &made[3], "2"]
    );
}

/// The derived create: its parameter carries the field's word, and leaving
/// it out is leaving the field out.
#[tokio::test(flavor = "multi_thread")]
async fn a_derived_create_resolves_the_words_it_is_not_given() {
    let e = env("ordo_words_std").await;
    let g = e.write(r#"std.stamps.create($label: "a")"#).await;
    let c = &g.commands[0];
    let held = e.row("stamps", &c.row_id, &["due", "seen", "code", "later"]);
    assert_eq!(held[0], day(c.at));
    assert_eq!(held[1], instant(c.at));
    assert!(held[2].starts_with("stm_w"), "{}", held[2]);
    assert_eq!(held[3], day(c.at));
}

/// The write's first try resolves the defaults, then waits for a row
/// another session holds, and loses when that session commits. The second
/// try reads the clock again. The row and the log hold the second try's
/// values, and nothing holds the first's.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_that_runs_again_records_what_its_last_try_stored() {
    let e = env("ordo_words_retry").await;
    let tally = e.write(r#"tally($name: "t")"#).await.commands[0]
        .row_id
        .clone();
    let holder = e.pool.begin().await.expect("a session");
    holder
        .rows(&format!(
            "UPDATE \"tallies\" SET \"n\" = 10 WHERE \"id\" = '{tally}'"
        ))
        .await
        .expect("holds the row");
    let (x, f, l) = (e.executor(), e.fixture.clone(), e.log.clone());
    let call = format!(r#"stampAndCount($label: "a", $tally: "{tally}")"#);
    let write = tokio::spawn(async move { x.write_as(f, l, call, "mem_1".into()).await });
    let started = std::time::Instant::now();
    loop {
        let waiting =
            e.pg.query(
                "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() \
                 AND wait_event_type = 'Lock'",
            )
            .expect("activity")[0][0]
                .clone();
        if waiting.as_deref() == Some("1") {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "never waited");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    holder.commit().await.expect("commits");
    write.await.expect("joins").expect("the second try lands");

    let g = e.last_group().await;
    let c = &g.commands[0];
    // Reading 0 was the tally's, 1 the first try's.
    assert_eq!(c.at.0, START + 2 * STEP, "the second try's reading");
    let after = c.after.as_ref().expect("an after-image");
    let held = e.row("stamps", &c.row_id, &["due", "seen", "code"]);
    assert_eq!(held[0], day(c.at));
    assert_eq!(held[1], instant(c.at));
    for (i, field) in ["due", "seen", "code"].iter().enumerate() {
        assert_eq!(text(&after[*field]), held[i], "{field}");
    }
    let rows = e.pg.query("SELECT count(*) FROM \"stamps\"").unwrap();
    assert_eq!(rows[0][0].as_deref(), Some("1"));
}

/// A deleted row comes back with the day, the time and the id the log
/// recorded, however much later the revert runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_revert_puts_back_the_recorded_values() {
    let e = env("ordo_words_revert").await;
    let id = e.write(r#"stamp($label: "a")"#).await.commands[0]
        .row_id
        .clone();
    let cols = ["due", "seen", "code", "later", "span", "low"];
    let made = e.row("stamps", &id, &cols);
    let gone = e.write(&format!(r#"dropStamp($id: "{id}")"#)).await;
    undo::revert(
        &e.pool,
        &e.fixture.schema,
        Some(e.fixture.keys.as_ref()),
        None,
        None,
        &SpaceId("conformance".into()),
        &gone.correlation,
        "mem_1",
        Timestamp(START + 50 * STEP),
    )
    .await
    .expect("reverts");
    assert_eq!(e.row("stamps", &id, &cols), made);
}
