//! A list at the ceiling of `ORDO_LIST_MAX_ELEMENTS` (10,000), at the real
//! door against Postgres: it is served whole, as one command group.
//!
//! A file of its own because the setting is read once per process, and
//! `each_list.rs` tests its default. The times are printed, not judged:
//! they are the machine's. A regression looks like a call that is refused,
//! or one that takes minutes because a pass costs more the later it runs.
//!
//! Needs the conformance cluster. Its own database, `ordo_each_cap`.

mod refine_support;

use std::sync::Arc;
use std::time::Instant;

use axum::http::StatusCode;
use ordo_conformance::{Fixture, FIXTURE, SEED};
use ordo_exec::PoolConfig;
use refine_support::{call, door_over};
use serde_json::json;

const CAP: usize = 10_000;

const PROGRAM: &str = r#"
entity squads {
  name:  text
  owner -> members
  access read   open
  access write  owner == $caller
}

entity seats {
  squad -> squads
  n:     int
  access read   open
  access write  squad.owner == $caller
}

op addSquad($name: text) =
  set squads { name: $name, owner: $caller }

op seatAll($rows: list of { squad: id, n: int }) =
  $rows each ->
    set seats { squad: $rows.squad, n: $rows.n }

op renumber($rows: list of { seat: id, n: int }) =
  $rows each ->
    set seats { id: $rows.seat, n: $rows.n }
"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_list_at_the_cap_is_served_as_one_group() {
    ordo_schema::list_limit::install(CAP);
    let f = Fixture::from_source(&format!("{FIXTURE}\n{PROGRAM}"), SEED).expect("the program");
    let cfg = PoolConfig::from_env();
    let (state, _, pool) = door_over(Arc::new(f), "ordo_each_cap", 50, cfg, |k| k).await;
    let (_, body) = call(&state, "POST", "/op/addSquad", Some(json!({"name": "a"}))).await;
    let squad = body["rows"][0]["created"].as_str().expect("an id");

    let rows: Vec<_> = (0..CAP).map(|n| json!({"squad": squad, "n": n})).collect();
    let at = Instant::now();
    let (status, body) = call(&state, "POST", "/op/seatAll", Some(json!({ "rows": rows }))).await;
    println!("{CAP} guarded creates in {:?}", at.elapsed());
    assert_eq!(status, StatusCode::OK, "{}", body["error"]);

    // What autovacuum does soon after: without it the plans are for an
    // empty table, and the updates take about 3 times as long.
    for table in ["squads", "seats"] {
        let sql = format!("ANALYZE {table}");
        pool.rows(&sql).await.expect("analyzes");
    }
    let rows: Vec<_> = pool
        .rows("SELECT id FROM seats")
        .await
        .expect("reads")
        .into_iter()
        .map(|r| json!({"seat": r[0], "n": 1}))
        .collect();
    assert_eq!(rows.len(), CAP);
    for n in [500, CAP] {
        let body = json!({ "rows": rows[..n] });
        let at = Instant::now();
        let (status, body) = call(&state, "POST", "/op/renumber", Some(body)).await;
        println!("{n} guarded updates in {:?}", at.elapsed());
        assert_eq!(status, StatusCode::OK, "{}", body["error"]);
    }
    let groups = pool
        .rows("SELECT count(*) FROM \"$commandlog\"")
        .await
        .expect("reads");
    assert_eq!(
        groups[0][0].as_deref(),
        Some("4"),
        "one group for each call"
    );
}
