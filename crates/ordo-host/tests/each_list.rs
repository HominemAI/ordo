//! A list parameter at the real door, against Postgres (DL §3, "`each`
//! over a list parameter"; `docs/plan-each-list-parameter.md` §4.6, §4.8).
//!
//! The door checks every element as it checks a parameter and names the
//! element and the field. A call is one command group in one transaction:
//! one bad element writes nothing, and one revert takes all of it back.
//! And a sealed field's value stays sealed when it arrives inside a list.
//!
//! A regression looks like a refusal that names only the list, rows left
//! behind by a refused call, a revert that undoes one element, or a sealed
//! value readable anywhere in the database.
//!
//! Needs the conformance cluster. Its own databases, prefixed
//! `ordo_each_door_`.

mod refine_support;

use std::sync::Arc;

use axum::http::StatusCode;
use ordo_api::ApiState;
use ordo_commandlog::{CorrelationId, SpaceId, Timestamp};
use ordo_conformance::{Fixture, FIXTURE, SEED};
use ordo_exec::{undo, Pool, PoolConfig};
use refine_support::{call, door_over};
use serde_json::{json, Value};

const PROGRAM: &str = r#"
entity shares {
  owner -> customers
  weight: int
  note:   text? sealed
  code:   text? sealed indexed
}

entity tags {
  name: text unique
  n:    int = 0
}

entity counters {
  n: int = 0
  check n < 100
}

op split($shares: list of { owner: id, weight: int <= 1000 = 1, note: text(20) = null, code: text = null } <= 5) =
  $shares each ->
    set shares { owner: $shares.owner, weight: $shares.weight, note: $shares.note, code: $shares.code }

op anySplit($shares: list of { owner: id }) =
  $shares each ->
    set shares { owner: $shares.owner, weight: 1 }

op bump($bumps: list of { counter: id, n: int }) =
  $bumps each ->
    set counters { id: $bumps.counter, n: n + $bumps.n }

op retag($tags: list of { name: text, n: int }) =
  $tags each ->
    set tags { name: $tags.name, n: $tags.n }

op shareList =
  shares[owner, weight, note]
  sort weight
"#;

async fn door(db: &str) -> (ApiState, Arc<Fixture>, Pool) {
    let f = Fixture::from_source(&format!("{FIXTURE}\n{PROGRAM}"), SEED).expect("the program");
    door_over(Arc::new(f), db, 50, PoolConfig::from_env(), |k| k).await
}

async fn post(state: &ApiState, op: &str, body: Value) -> (StatusCode, Value) {
    call(state, "POST", &format!("/op/{op}"), Some(body)).await
}

async fn count(pool: &Pool, table: &str) -> String {
    pool.rows(&format!("SELECT count(*) FROM \"{table}\""))
        .await
        .expect("counts")[0][0]
        .clone()
        .expect("a count")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_door_names_the_element_and_the_field_and_writes_nothing() {
    let (state, _, pool) = door("ordo_each_door_named").await;
    let good = json!({"owner": "cust_1", "weight": 2});
    let long = "x".repeat(21);
    for (shares, code, param) in [
        (json!({"owner": "cust_1"}), "invalid_param", "shares"),
        (json!("[]"), "invalid_param", "shares"),
        (Value::Null, "missing_param", "shares"),
        (json!([good, 7]), "invalid_param", "shares[1]"),
        (json!([good, null]), "invalid_param", "shares[1]"),
        (
            json!([good, good, {"owner": "cust_1", "wieght": 1}]),
            "unknown_param",
            "shares[2].wieght",
        ),
        (
            json!([good, {"weight": 1}]),
            "missing_param",
            "shares[1].owner",
        ),
        (
            json!([good, {"owner": null}]),
            "missing_param",
            "shares[1].owner",
        ),
        (
            json!([good, {"owner": "cust_1", "weight": "1"}]),
            "invalid_param",
            "shares[1].weight",
        ),
        (
            json!([good, {"owner": "cust_1", "weight": 1001}]),
            "bound_violation",
            "shares[1].weight",
        ),
        (
            json!([good, {"owner": "cust_1", "note": long}]),
            "bound_violation",
            "shares[1].note",
        ),
    ] {
        let (status, body) = post(&state, "split", json!({ "shares": shares })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{shares}: {body}");
        assert_eq!(body["error"]["code"], code, "{shares}: {body}");
        assert_eq!(body["error"]["param"], param, "{shares}: {body}");
        let message = body["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains(&format!("`{param}`")), "{body}");
    }
    assert_eq!(count(&pool, "shares").await, "0", "nothing was written");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_smaller_limit_refuses_and_is_the_one_named() {
    let (state, _, pool) = door("ordo_each_door_limit").await;
    let many = |n: usize| json!({ "shares": vec![json!({"owner": "cust_1"}); n] });

    // The op's own bound, below the setting.
    let (status, body) = post(&state, "split", many(6)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "bound_violation", "{body}");
    assert_eq!(body["error"]["param"], "shares", "{body}");
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("6 elements") && message.contains("`<= 5`"),
        "{body}"
    );
    assert!(!message.contains("ORDO_LIST_MAX_ELEMENTS"), "{body}");

    // No bound of its own: the setting, at its default.
    let max = ordo_schema::list_limit::DEFAULT_MAX_ELEMENTS;
    let (status, body) = post(&state, "anySplit", many(max + 1)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "bound_violation", "{body}");
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("501 elements") && message.contains("`ORDO_LIST_MAX_ELEMENTS` (500)"),
        "{body}"
    );
    assert_eq!(count(&pool, "shares").await, "0");

    let (status, body) = post(&state, "split", many(5)).await;
    assert_eq!(status, StatusCode::OK, "at the limit: {body}");
    assert_eq!(count(&pool, "shares").await, "5");
    let (status, body) = post(&state, "split", many(0)).await;
    assert_eq!(status, StatusCode::OK, "an empty list is a value: {body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_from_the_write_names_the_element_and_undoes_the_ones_before_it() {
    let (state, _, pool) = door("ordo_each_door_atomic").await;
    let (_, body) = post(&state, "std.counters.create", json!({})).await;
    let id = body["rows"][0]["created"]
        .as_str()
        .expect("an id")
        .to_string();
    let groups = count(&pool, "$commandlog").await;

    // The declared check refuses the third.
    let bumps = json!([
        {"counter": id, "n": 1}, {"counter": id, "n": 2}, {"counter": id, "n": 500},
    ]);
    let (status, body) = post(&state, "bump", json!({ "bumps": bumps })).await;
    assert!(status.is_client_error(), "{body}");
    assert_eq!(body["error"]["code"], "check_violation", "{body}");
    assert_eq!(body["error"]["param"], "bumps[2]", "{body}");
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(message.starts_with("element 2 of `bumps`: "), "{body}");

    // And so does the write path itself.
    let bumps = json!([{"counter": id, "n": 1}, {"counter": "counter_none", "n": 1}]);
    let (status, body) = post(&state, "bump", json!({ "bumps": bumps })).await;
    assert!(status.is_client_error(), "{body}");
    assert_eq!(body["error"]["param"], "bumps[1]", "{body}");

    let n = pool.rows("SELECT n FROM counters").await.expect("reads");
    assert_eq!(n[0][0].as_deref(), Some("0"), "no element was applied");
    assert_eq!(count(&pool, "$commandlog").await, groups, "nor logged");
}

/// Revert the newest group in the log, as `mem_1`.
async fn revert_last(f: &Fixture, pool: &Pool) -> Result<(), String> {
    let logged = pool
        .rows(
            "SELECT \"space\", \"correlation\" FROM \"$commandlog\" ORDER BY \"idx\" DESC LIMIT 1",
        )
        .await
        .expect("the log");
    let (space, correlation) = (logged[0][0].clone().unwrap(), logged[0][1].clone().unwrap());
    undo::revert(
        pool,
        &f.schema,
        Some(f.keys.as_ref()),
        None,
        None,
        &SpaceId(space),
        &CorrelationId(correlation),
        "mem_1",
        Timestamp(1),
    )
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_is_one_command_group_and_one_revert_undoes_all_of_it() {
    let (state, f, pool) = door("ordo_each_door_revert").await;
    let (_, body) = post(&state, "std.counters.create", json!({})).await;
    let id = body["rows"][0]["created"]
        .as_str()
        .expect("an id")
        .to_string();
    let groups: usize = count(&pool, "$commandlog").await.parse().expect("a count");
    let n = || async { pool.rows("SELECT n FROM counters").await.expect("reads")[0][0].clone() };

    // The same row twice: the images of the second start from the first's.
    let bumps = json!([{"counter": id, "n": 2}, {"counter": id, "n": 40}]);
    let (status, body) = post(&state, "bump", json!({ "bumps": bumps })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(n().await.as_deref(), Some("42"));
    assert_eq!(
        count(&pool, "$commandlog").await,
        (groups + 1).to_string(),
        "one group for the two elements"
    );
    revert_last(&f, &pool).await.expect("the revert applies");
    assert_eq!(n().await.as_deref(), Some("0"), "both elements are undone");

    // A row one element creates and the next converges under its key.
    let tags = json!([{"name": "a", "n": 1}, {"name": "a", "n": 2}, {"name": "b", "n": 3}]);
    let (status, body) = post(&state, "retag", json!({ "tags": tags })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(count(&pool, "tags").await, "2");
    revert_last(&f, &pool).await.expect("the revert applies");
    assert_eq!(
        count(&pool, "tags").await,
        "0",
        "and the created row is gone"
    );
}

/// What the revision check is for still holds when the group wrote the row
/// twice: a later write by somebody else refuses the whole revert.
#[tokio::test(flavor = "multi_thread")]
async fn a_revert_still_refuses_a_row_written_since() {
    let (state, f, pool) = door("ordo_each_door_since").await;
    let tags = json!([{"name": "a", "n": 1}, {"name": "a", "n": 2}]);
    let (status, body) = post(&state, "retag", json!({ "tags": tags })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    pool.rows("UPDATE tags SET n = 9, rev = rev + 1")
        .await
        .expect("somebody else's write");
    let e = revert_last(&f, &pool).await.expect_err("written since");
    assert!(e.contains("cas_miss"), "{e}");
    let n = pool.rows("SELECT n FROM tags").await.expect("reads");
    assert_eq!(n[0][0].as_deref(), Some("9"), "nothing was undone");
}

/// The security half. A value for a sealed field comes in inside the list,
/// beside open ones; afterwards no text or byte column of any table holds
/// it, the command log and the replay table included, and no refusal
/// repeats it.
#[tokio::test(flavor = "multi_thread")]
async fn a_sealed_value_that_arrives_in_a_list_is_nowhere_in_clear() {
    let (state, _, pool) = door("ordo_each_door_sealed").await;
    let (note, code) = ("hush-note-81", "hush-code-82");
    let share = json!({"owner": "cust_1", "note": note, "code": code});
    let (status, body) = post(&state, "split", json!({ "shares": [share, share] })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.to_string().contains("hush"), "{body}");
    let (_, body) = call(&state, "GET", "/op/shareList", None).await;
    assert_eq!(body["rows"][1]["note"], note, "it is there: {body}");

    // A refusal of the element that holds it does not repeat it.
    let bad = json!({"owner": "cust_none", "note": note, "code": code});
    let (status, body) = post(&state, "split", json!({ "shares": [bad] })).await;
    assert!(status.is_client_error(), "{body}");
    assert!(!body.to_string().contains("hush"), "{body}");

    let columns = pool
        .rows(
            "SELECT table_name, column_name FROM information_schema.columns \
             WHERE table_schema = 'public'",
        )
        .await
        .expect("the catalog");
    // Where a value is in clear, as text or as the bytes a `bytea` holds.
    let holding = |needle: &'static str| {
        let (pool, columns) = (pool.clone(), columns.clone());
        async move {
            let hex: String = needle.bytes().map(|b| format!("{b:02x}")).collect();
            let mut out = Vec::new();
            for c in &columns {
                let (t, col) = (c[0].clone().unwrap(), c[1].clone().unwrap());
                let found = pool
                    .rows(&format!(
                        "SELECT count(*) FROM \"{t}\" WHERE \"{col}\"::text ILIKE '%{needle}%' \
                         OR \"{col}\"::text ILIKE '%{hex}%'"
                    ))
                    .await
                    .expect("scans");
                if found[0][0].as_deref() != Some("0") {
                    out.push(format!("{t}.{col}"));
                }
            }
            out
        }
    };
    // The scan sees what the log holds in clear: the element's open field.
    let open = holding("cust_1").await;
    assert!(open.contains(&"$commandlog.body".to_string()), "{open:?}");
    for needle in [note, code] {
        assert_eq!(holding(needle).await, Vec::<String>::new(), "`{needle}`");
    }
}
