//! A derived `put` at the real door, against Postgres (owner, 2026-12-30:
//! "we don't overwrite values that exist").
//!
//! A key left out of the request keeps what the row holds. A key sent as
//! `null` empties a field that may be empty.
//!
//! A regression looks like a value gone after a `put` that never named it,
//! or a field a caller cannot empty through the SDK.
//!
//! Needs the conformance cluster. Its own databases, prefixed
//! `ordo_put_door_`.

mod refine_support;

use std::sync::Arc;

use axum::http::StatusCode;
use ordo_api::ApiState;
use ordo_conformance::{Fixture, FIXTURE, SEED};
use ordo_exec::{Pool, PoolConfig};
use refine_support::{call, door_over};
use serde_json::{json, Value};

const PROGRAM: &str = r#"
entity memos (key: mmo) {
  name:   text unique
  title:  text
  memo:   text?
  count:  int?
  flag:   bool?
  day:    date?
  doc:    json?
  parent -> memos?
  n:      int = 5
  later:  date? = today
  price:  money(2)?
  hush:   text? sealed
}
"#;

const COLS: [&str; 10] = [
    "memo", "count", "flag", "day", "doc", "parent", "n", "later", "price", "hush",
];

async fn door(db: &str) -> (ApiState, Pool) {
    let src = format!("{FIXTURE}\n{PROGRAM}");
    let f = Fixture::from_source(&src, SEED).expect("the program compiles");
    let cfg = PoolConfig {
        size: 4,
        ..PoolConfig::from_env()
    };
    let (state, _, pool) = door_over(Arc::new(f), db, 100, cfg, |k| k).await;
    (state, pool)
}

async fn put(state: &ApiState, params: Value) {
    let (status, body) = call(state, "POST", "/op/std.memos.put", Some(params)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// `COLS` of the row named `name`, an empty one as `null`.
async fn row(pool: &Pool, name: &str) -> Vec<String> {
    let cols: Vec<String> = COLS
        .iter()
        .map(|c| format!("coalesce(\"{c}\"::text, 'null')"))
        .collect();
    pool.rows(&format!(
        "SELECT {} FROM \"memos\" WHERE \"name\" = '{name}'",
        cols.join(", ")
    ))
    .await
    .expect("reads")
    .remove(0)
    .into_iter()
    .map(Option::unwrap_or_default)
    .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_left_out_keeps_and_a_null_empties() {
    let (state, pool) = door("ordo_put_door_null").await;
    put(&state, json!({"name": "p", "title": "top"})).await;
    let parent = pool
        .rows("SELECT \"id\" FROM \"memos\" WHERE \"name\" = 'p'")
        .await
        .expect("reads")[0][0]
        .clone()
        .expect("an id");
    put(
        &state,
        json!({"name": "a", "title": "one", "memo": "m", "count": 3, "flag": true,
               "day": "2020-02-02", "doc": {"k": 1}, "parent": parent, "n": 9,
               "later": "2020-03-03", "price": "12.50", "hush": "secret"}),
    )
    .await;
    let stored = row(&pool, "a").await;
    assert!(!stored.contains(&"null".to_string()), "{stored:?}");

    put(&state, json!({"name": "a", "title": "two"})).await;
    assert_eq!(row(&pool, "a").await, stored, "left out: kept");

    // `n` cannot be empty, so its `null` says nothing: the row keeps 9.
    put(
        &state,
        json!({"name": "a", "title": "two", "memo": null, "count": null, "flag": null,
               "day": null, "doc": null, "parent": null, "n": null, "later": null,
               "price": null, "hush": null}),
    )
    .await;
    assert_eq!(
        row(&pool, "a").await,
        ["null", "null", "null", "null", "null", "null", "9", "null", "null", "null"]
    );

    // A required field given `null` is missing, and nothing is written.
    let (status, body) = call(
        &state,
        "POST",
        "/op/std.memos.put",
        Some(json!({"name": "a", "title": null})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "missing_param", "{body}");
    assert_eq!(body["error"]["param"], "title", "{body}");

    // On a new row: `n` takes its default, and a `later` given as `null` is
    // empty, not today.
    put(
        &state,
        json!({"name": "b", "title": "one", "n": null, "later": null}),
    )
    .await;
    let made = row(&pool, "b").await;
    assert_eq!(made[6..8], ["5", "null"]);
}
