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
use refine_support::{call, door_over, encode};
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

entity squads {
  name:  text
  owner -> members
  access read   open
  access write  seats(member == $caller) or owner == $caller
}

entity seats {
  squad  -> squads
  member -> members
  access read   open
  access write  squad.owner == $caller
}

op moveThenClaim($moves: list of { seat: id, squad: id }, $claims: list of { squad: id }) =
  $moves each ->
    set seats { id: $moves.seat, squad: $moves.squad }
  $claims each ->
    set squads { id: $claims.squad, owner: $caller }

op moveAndClaim($seat: id, $squad: id) =
  set seats { id: $seat, squad: $squad }
  set squads { id: $squad, owner: $caller }

op moveSeat($seat: id, $squad: id) =
  set seats { id: $seat, squad: $squad }

op rename($edits: list of { squad: id, name: text }) =
  $edits each ->
    set squads { id: $edits.squad, name: $edits.name }

op seatAll($rows: list of { squad: id, member: id }) =
  $rows each ->
    set seats { squad: $rows.squad, member: $rows.member }

op unseat($gone: list of { seat: id }) =
  $gone each ->
    del seats { id: $gone.seat }

op setThenDrop($sets: list of { tag: id, n: int }, $gone: list of { tag: id }) =
  $sets each ->
    set tags { id: $sets.tag, n: $sets.n }
  $gone each ->
    del tags { id: $gone.tag }

op keyThenDrop($sets: list of { name: text, n: int }, $gone: list of { tag: id }) =
  $sets each ->
    set tags { name: $sets.name, n: $sets.n }
  $gone each ->
    del tags { id: $gone.tag }

op keyThenRekey($sets: list of { name: text, n: int }, $to: list of { tag: id, name: text }) =
  $sets each ->
    set tags { name: $sets.name, n: $sets.n }
  $to each ->
    set tags { id: $to.tag, name: $to.name }

op keyThenDropOne($name: text, $tag: id) =
  set tags { name: $name, n: 5 }
  del tags { id: $tag }

op dropThenSetOne($tag: id) =
  del tags { id: $tag }
  set tags { id: $tag, n: 5 }

op twice($c: id) =
  set counters { id: $c, n: n + 1 }
  set counters { id: $c, n: n + 10 }

op twiceEach($rows: list of { counter: id }) =
  $rows each ->
    set counters { id: $rows.counter, n: n + 1 }
    set counters { id: $rows.counter, n: n + 10 }

entity bills {
  squad -> squads
  rank:   int = 0
  weight: int = 0
  amount: money(2)
  access read  open
  access write squad.owner == $caller
}

op splitBill($bill: list of { squad: id, weight: int, rank: int = 0 }, $total: money(2)) =
  $bill each ->
    set bills { squad: $bill.squad, rank: $bill.rank, weight: $bill.weight, amount: allocate($total, $bill.weight) }

op splitFirst($bill: list of { squad: id, weight: int }, $total: money(2)) =
  $bill each ->
    set bills { squad: $bill.squad, amount: allocate($total, $bill.weight, first) }

op splitLast($bill: list of { squad: id, weight: int }, $total: money(2)) =
  $bill each ->
    set bills { squad: $bill.squad, amount: allocate($total, $bill.weight, last) }

op splitLargest($bill: list of { squad: id, weight: int }, $total: money(2)) =
  $bill each ->
    set bills { squad: $bill.squad, amount: allocate($total, $bill.weight, largestShare) }

op splitTwice($bill: list of { squad: id, weight: int, tips: int }, $total: money(2), $tip: money(2)) =
  set tags { name: "head" }
  $bill each ->
    set bills { squad: $bill.squad, amount: allocate($total, $bill.weight) + allocate($tip, $bill.tips) }
    set bills { squad: $bill.squad, rank: 1, amount: allocate(1.00, $bill.weight) }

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

// ── each element is authorized as a call of its own ─────────────────────

/// `mem_1` owns squad `sq_a` and sits in it; `mem_2` owns `sq_b`. One more
/// squad and its seat are another tenant's.
async fn squads(pool: &Pool) {
    let mine = ordo_host::DEFAULT_SPACE;
    pool.rows(&format!(
        "INSERT INTO squads (\"$space\", id, name, owner) VALUES \
         ('{mine}', 'sq_a', 'a', 'mem_1'), ('{mine}', 'sq_b', 'b', 'mem_2')"
    ))
    .await
    .expect("squads");
    pool.rows(&format!(
        "INSERT INTO seats (\"$space\", id, squad, member) VALUES \
         ('{mine}', 'st_1', 'sq_a', 'mem_1'), ('{mine}', 'st_2', 'sq_b', 'mem_2')"
    ))
    .await
    .expect("seats");
}

async fn cells(pool: &Pool, sql: &str) -> Vec<String> {
    pool.rows(sql)
        .await
        .expect("reads")
        .into_iter()
        .map(|r| {
            r.into_iter()
                .map(|c| c.unwrap_or("-".into()))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

/// A pure delete is a `DELETE`: its list rides the query, as JSON text.
async fn unseat(state: &ApiState, gone: &Value) -> (StatusCode, Value) {
    let path = format!("/op/unseat?gone={}", encode(&gone.to_string()));
    call(state, "DELETE", &path, None).await
}

const SQUADS: &str = "SELECT id, name, owner FROM squads ORDER BY id";
const SEATS: &str = "SELECT id, squad FROM seats ORDER BY id";

/// The attack: an element moves my seat into a squad that is not mine,
/// which no single write may do, and a later one claims the squad through
/// that seat. Once claimed, the move would look allowed.
#[tokio::test(flavor = "multi_thread")]
async fn a_later_element_cannot_use_authority_an_earlier_one_was_not_allowed_to_take() {
    let (state, _, pool) = door("ordo_each_door_claim").await;
    squads(&pool).await;
    let whole = json!({
        "moves": [{"seat": "st_1", "squad": "sq_b"}],
        "claims": [{"squad": "sq_b"}],
    });
    let one = json!({"seat": "st_1", "squad": "sq_b"});
    for (op, body, param) in [
        ("moveSeat", one.clone(), Value::Null),
        ("moveAndClaim", one, Value::Null),
        ("moveThenClaim", whole, json!("moves[0]")),
    ] {
        let (status, body) = post(&state, op, body).await;
        assert!(status.is_client_error(), "{op}: {body}");
        assert_eq!(body["error"]["code"], "access_guard", "{op}: {body}");
        assert_eq!(body["error"]["param"], param, "{op}: {body}");
        assert_eq!(cells(&pool, SQUADS).await, ["sq_a a mem_1", "sq_b b mem_2"]);
        assert_eq!(cells(&pool, SEATS).await, ["st_1 sq_a", "st_2 sq_b"]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_element_that_names_another_members_row_or_another_tenants_is_refused() {
    let (state, _, pool) = door("ordo_each_door_authz").await;
    squads(&pool).await;
    pool.rows(
        "INSERT INTO members (\"$space\", id, principal, \"displayName\", kind, \
         \"memberCount\", role, status, joined) \
         SELECT 'elsewhere', 'mem_far', 'mem_1', \"displayName\", kind, \"memberCount\", role, \
         status, joined FROM members WHERE id = 'mem_1'",
    )
    .await
    .expect("a member elsewhere");
    pool.rows("INSERT INTO squads (\"$space\", id, name, owner) VALUES ('elsewhere', 'sq_far', 'far', 'mem_far')")
        .await
        .expect("a squad elsewhere");
    pool.rows("INSERT INTO seats (\"$space\", id, squad, member) VALUES ('elsewhere', 'st_far', 'sq_far', 'mem_far')")
        .await
        .expect("a seat elsewhere");
    let squads_before = cells(&pool, SQUADS).await;
    let seats_before = cells(&pool, SEATS).await;

    for (op, body, code, param) in [
        (
            "rename",
            json!({"edits": [{"squad": "sq_a", "name": "x"}, {"squad": "sq_b", "name": "x"}]}),
            "access_guard",
            "edits[1]",
        ),
        (
            "rename",
            json!({"edits": [{"squad": "sq_a", "name": "x"}, {"squad": "sq_far", "name": "x"}]}),
            "not_found",
            "edits[1]",
        ),
        (
            "seatAll",
            json!({"rows": [{"squad": "sq_a", "member": "mem_3"}, {"squad": "sq_b", "member": "mem_3"}]}),
            "access_guard",
            "rows[1]",
        ),
        (
            "unseat",
            json!({"gone": [{"seat": "st_1"}, {"seat": "st_2"}]}),
            "access_guard",
            "gone[1]",
        ),
        (
            "unseat",
            json!({"gone": [{"seat": "st_1"}, {"seat": "st_far"}]}),
            "not_found",
            "gone[1]",
        ),
    ] {
        let (status, answer) = if op == "unseat" {
            unseat(&state, &body["gone"]).await
        } else {
            post(&state, op, body.clone()).await
        };
        assert!(status.is_client_error(), "{op} {body}: {answer}");
        assert_eq!(answer["error"]["code"], code, "{op} {body}: {answer}");
        assert_eq!(answer["error"]["param"], param, "{op} {body}: {answer}");
        assert_eq!(cells(&pool, SQUADS).await, squads_before, "{op} {body}");
        assert_eq!(cells(&pool, SEATS).await, seats_before, "{op} {body}");
    }

    // The same ops over rows that are the caller's.
    let (status, body) = post(
        &state,
        "seatAll",
        json!({"rows": [{"squad": "sq_a", "member": "mem_3"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = unseat(&state, &json!([{"seat": "st_1"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

// ── a row a call writes more than once ──────────────────────────────────

async fn tag(pool: &Pool, id: &str, name: &str) {
    pool.rows(&format!(
        "INSERT INTO tags (\"$space\", id, name, n) VALUES ('{}', '{id}', '{name}', 1)",
        ordo_host::DEFAULT_SPACE
    ))
    .await
    .expect("a tag");
}

const TAGS: &str = "SELECT id, name, n FROM tags ORDER BY id";

/// A block that deletes or re-keys what an earlier block wrote is served,
/// and one revert puts the row back as it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_later_block_may_delete_or_rekey_what_an_earlier_one_wrote() {
    let (state, f, pool) = door("ordo_each_door_blocks").await;
    tag(&pool, "tag_1", "a").await;
    let none: &[&str] = &[];
    for (op, body, after) in [
        (
            "setThenDrop",
            json!({"sets": [{"tag": "tag_1", "n": 5}], "gone": [{"tag": "tag_1"}]}),
            none,
        ),
        (
            "keyThenDrop",
            json!({"sets": [{"name": "a", "n": 5}], "gone": [{"tag": "tag_1"}]}),
            none,
        ),
        (
            "keyThenRekey",
            json!({"sets": [{"name": "a", "n": 5}], "to": [{"tag": "tag_1", "name": "b"}]}),
            &["tag_1 b 5"],
        ),
        // The same in an ordinary op.
        ("keyThenDropOne", json!({"name": "a", "tag": "tag_1"}), none),
    ] {
        let (status, answer) = post(&state, op, body).await;
        assert_eq!(status, StatusCode::OK, "{op}: {answer}");
        assert_eq!(cells(&pool, TAGS).await, after, "{op}");
        revert_last(&f, &pool).await.expect(op);
        assert_eq!(cells(&pool, TAGS).await, ["tag_1 a 1"], "{op}, reverted");
    }

    let (status, answer) = post(&state, "dropThenSetOne", json!({"tag": "tag_1"})).await;
    assert!(status.is_client_error(), "{answer}");
    assert_eq!(answer["error"]["code"], "not_found", "{answer}");
    assert_eq!(cells(&pool, TAGS).await, ["tag_1 a 1"]);
}

/// Two statements on one row, in an ordinary op and in one element: each
/// command holds its own step, so the group can be taken back.
#[tokio::test(flavor = "multi_thread")]
async fn an_op_that_writes_one_row_twice_can_be_reverted() {
    let (state, f, pool) = door("ordo_each_door_twice").await;
    let (_, body) = post(&state, "std.counters.create", json!({})).await;
    let id = body["rows"][0]["created"].as_str().expect("an id");
    for (op, body, n) in [
        ("twice", json!({"c": id}), "11"),
        (
            "twiceEach",
            json!({"rows": [{"counter": id}, {"counter": id}]}),
            "22",
        ),
    ] {
        let (status, answer) = post(&state, op, body).await;
        assert_eq!(status, StatusCode::OK, "{op}: {answer}");
        assert_eq!(cells(&pool, "SELECT n FROM counters").await, [n], "{op}");
        revert_last(&f, &pool).await.expect(op);
        assert_eq!(cells(&pool, "SELECT n FROM counters").await, ["0"], "{op}");
    }
}

// ── the call around the list ────────────────────────────────────────────

/// [`post`] under an `Idempotency-Key`.
async fn post_keyed(state: &ApiState, op: &str, key: &str, body: Value) -> (StatusCode, Value) {
    use tower::util::ServiceExt;
    let req = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/op/{op}"))
        .header("x-ordo-space", ordo_host::DEFAULT_SPACE)
        .header("authorization", "Bearer member:mem_1")
        .header("content-type", "application/json")
        .header("idempotency-key", key)
        .body(axum::body::Body::from(body.to_string()))
        .expect("a request");
    let resp = ordo_api::router(state.clone())
        .oneshot(req)
        .await
        .expect("answers");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .expect("a body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idempotency_key_covers_the_whole_list() {
    let (state, _, pool) = door("ordo_each_door_idem").await;
    let two = json!({"shares": [{"owner": "cust_1"}, {"owner": "cust_1"}]});
    let (status, first) = post_keyed(&state, "anySplit", "k-1", two.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, again) = post_keyed(&state, "anySplit", "k-1", two).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(first["rows"], again["rows"], "the first answer, replayed");
    assert_eq!(count(&pool, "shares").await, "2");

    let three = json!({"shares": vec![json!({"owner": "cust_1"}); 3]});
    let (status, body) = post_keyed(&state, "anySplit", "k-1", three).await;
    assert!(status.is_client_error(), "{body}");
    assert_eq!(body["error"]["code"], "idempotency_mismatch", "{body}");
    assert_eq!(count(&pool, "shares").await, "2", "nothing more is written");
}

/// An element's text is one spelling, as a parameter's is: `e` with a
/// combining accent and `\u{e9}` name one tag.
#[tokio::test(flavor = "multi_thread")]
async fn an_elements_text_is_normalised() {
    let (state, _, pool) = door("ordo_each_door_nfc").await;
    let tags = json!([{"name": "caf\u{e9}", "n": 1}, {"name": "cafe\u{301}", "n": 2}]);
    let (status, body) = post(&state, "retag", json!({ "tags": tags })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        cells(&pool, "SELECT name, n FROM tags").await,
        ["caf\u{e9} 2"]
    );
}

/// The retry is the whole call again: the attempt that lost its race
/// leaves neither an element's write nor a group.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_race_runs_the_whole_list_again() {
    let (state, _, pool) = door("ordo_each_door_retry").await;
    let (_, body) = post(&state, "std.counters.create", json!({})).await;
    let id = body["rows"][0]["created"].as_str().expect("an id");
    let groups: usize = count(&pool, "$commandlog").await.parse().expect("a count");
    // The second update ever made loses, once. A sequence keeps its count
    // through the rollback.
    for sql in [
        "CREATE SEQUENCE tries",
        "CREATE FUNCTION lose_one() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
         IF nextval('tries') = 2 THEN \
         RAISE EXCEPTION 'lost' USING ERRCODE = '40001'; END IF; RETURN NEW; END $$",
        "CREATE TRIGGER lose_one BEFORE UPDATE ON counters \
         FOR EACH ROW EXECUTE FUNCTION lose_one()",
    ] {
        pool.rows(sql).await.expect(sql);
    }
    let bumps = json!([
        {"counter": id, "n": 1}, {"counter": id, "n": 2}, {"counter": id, "n": 4},
    ]);
    let (status, body) = post(&state, "bump", json!({ "bumps": bumps })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(cells(&pool, "SELECT n, rev FROM counters").await, ["7 4"]);
    assert_eq!(
        cells(&pool, "SELECT last_value FROM tries").await,
        ["5"],
        "2 updates in the lost attempt, then all 3"
    );
    assert_eq!(count(&pool, "$commandlog").await, (groups + 1).to_string());
}

/// At the default limit a call is served whole. The time is printed, not
/// judged: it is the machine's.
#[tokio::test(flavor = "multi_thread")]
async fn a_list_at_the_default_limit_is_served() {
    let (state, _, pool) = door("ordo_each_door_500").await;
    let max = ordo_schema::list_limit::DEFAULT_MAX_ELEMENTS;
    let shares = vec![json!({"owner": "cust_1"}); max];
    let at = std::time::Instant::now();
    let (status, body) = post(&state, "anySplit", json!({ "shares": shares })).await;
    println!("{max} elements in {:?}", at.elapsed());
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(count(&pool, "shares").await, max.to_string());
}

// ── allocate ────────────────────────────────────────────────────────────

const AMOUNTS: &str = "SELECT amount FROM bills ORDER BY rank, id";

/// A bill over squads of `mem_1`, one weight each.
fn bill(weights: &[i64], total: &str) -> Value {
    let rows: Vec<Value> = weights
        .iter()
        .map(|w| json!({"squad": "sq_a", "weight": w}))
        .collect();
    json!({ "bill": rows, "total": total })
}

/// The parts sum to the total, whatever it is, and go to the elements in
/// list order.
#[tokio::test(flavor = "multi_thread")]
async fn a_split_writes_parts_that_sum_to_the_total() {
    let (state, f, pool) = door("ordo_each_door_split").await;
    squads(&pool).await;
    let many: Vec<i64> = (0..100).map(|i| (i * 7) % 11).collect();
    let largest = "92233720368547758.07";
    for (op, weights, total, wants) in [
        (
            "splitBill",
            &[1, 1, 1][..],
            "100.00",
            &["3334", "3333", "3333"][..],
        ),
        (
            "splitFirst",
            &[1, 1, 1],
            "100.00",
            &["3334", "3333", "3333"],
        ),
        ("splitLast", &[1, 1, 1], "100.00", &["3333", "3333", "3334"]),
        ("splitBill", &[1, 1, 4], "0.03", &["1", "0", "2"]),
        ("splitLargest", &[1, 1, 4], "0.03", &["0", "0", "3"]),
        ("splitBill", &[0, 5, 0], "0.01", &["0", "1", "0"]),
        (
            "splitBill",
            &[1, 1, 1],
            "-100.00",
            &["-3333", "-3333", "-3334"],
        ),
        ("splitBill", &[7], "0.00", &["0"]),
        (
            "splitBill",
            &[1, 1],
            largest,
            &["4611686018427387904", "4611686018427387903"],
        ),
        ("splitBill", &many, "99999.99", &[]),
    ] {
        let (status, body) = post(&state, op, bill(weights, total)).await;
        assert_eq!(status, StatusCode::OK, "{op} {total}: {body}");
        let got = cells(&pool, AMOUNTS).await;
        assert_eq!(got.len(), weights.len());
        if !wants.is_empty() {
            assert_eq!(got, wants, "{op} {total} over {weights:?}");
        }
        let sum: i128 = got
            .iter()
            .map(|m| m.parse::<i128>().expect("a money"))
            .sum();
        let want: i128 = total.replace('.', "").parse().expect("cents");
        assert_eq!(sum, want, "{op} {total} over {weights:?}");
        // One revert takes every part back.
        revert_last(&f, &pool).await.expect("the revert applies");
        assert_eq!(count(&pool, "bills").await, "0");
    }
}

/// Two splits in one element, one of them an amount the op writes out, and
/// a part inside a larger value.
#[tokio::test(flavor = "multi_thread")]
async fn an_element_may_take_a_part_of_more_than_one_total() {
    let (state, _, pool) = door("ordo_each_door_splits").await;
    squads(&pool).await;
    let rows = json!([
        {"squad": "sq_a", "weight": 1, "tips": 0},
        {"squad": "sq_a", "weight": 1, "tips": 0},
        {"squad": "sq_a", "weight": 1, "tips": 9},
    ]);
    let body = json!({"bill": rows, "total": "100.00", "tip": "5.01"});
    let (status, body) = post(&state, "splitTwice", body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        cells(&pool, AMOUNTS).await,
        ["3334", "3333", "3834", "34", "33", "33"]
    );
}

/// What cannot be split is refused before anything is written, and the
/// refusal names the weight or the list.
#[tokio::test(flavor = "multi_thread")]
async fn weights_with_nothing_to_split_among_are_refused() {
    let (state, _, pool) = door("ordo_each_door_weights").await;
    squads(&pool).await;
    let groups = count(&pool, "$commandlog").await;
    for (weights, code, param, says) in [
        (
            &[1, 2, 0, -1][..],
            "invalid_param",
            "bill[3].weight",
            "a weight is 0 or more",
        ),
        (&[0, 0], "arithmetic_error", "bill", "sum to zero"),
        (&[], "arithmetic_error", "bill", "sum to zero"),
    ] {
        let (status, body) = post(&state, "splitBill", bill(weights, "9.00")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{weights:?}: {body}");
        assert_eq!(body["error"]["code"], code, "{body}");
        assert_eq!(body["error"]["param"], param, "{body}");
        let message = body["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains(says), "{body}");
        assert!(message.contains(&format!("`{param}`")), "{body}");
    }
    // A total finer than its places never reaches the split.
    let (status, body) = post(&state, "splitBill", bill(&[1], "9.005")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["param"], "total", "{body}");
    // Nor does a statement that runs once run.
    let none = json!({"bill": [], "total": "1.00", "tip": "1.00"});
    let (status, body) = post(&state, "splitTwice", none).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(count(&pool, "tags").await, "0");
    assert_eq!(count(&pool, "bills").await, "0");
    assert_eq!(count(&pool, "$commandlog").await, groups);
}

/// Each element is still a write of its own to the guard: a part for a
/// squad that is not mine is refused, and mine before it is undone.
#[tokio::test(flavor = "multi_thread")]
async fn a_split_checks_every_element_as_a_call_of_its_own() {
    let (state, _, pool) = door("ordo_each_door_splitauth").await;
    squads(&pool).await;
    let mut body = bill(&[1, 1, 1], "100.00");
    body["bill"][2]["squad"] = json!("sq_b");
    let (status, answer) = post(&state, "splitBill", body).await;
    assert!(status.is_client_error(), "{answer}");
    assert_eq!(answer["error"]["code"], "access_guard", "{answer}");
    assert_eq!(answer["error"]["param"], "bill[2]", "{answer}");
    assert_eq!(count(&pool, "bills").await, "0", "the first two are undone");
}

/// The descriptor says what the door refuses: a weight's floor, and the
/// split that has no answer.
#[tokio::test(flavor = "multi_thread")]
async fn the_descriptor_states_a_weights_floor() {
    let (_, f, _) = door("ordo_each_door_splitdesc").await;
    let doc = ordo_plan::artifact::op_artifact(&f.schema, &f.registry, "splitBill").expect("it");
    let fields = doc["params"][0]["fields"].as_array().expect("fields");
    let min = |n: &str| fields.iter().find(|f| f["name"] == n).expect(n)["min"].clone();
    assert_eq!(min("weight"), "0");
    assert_eq!(min("rank"), Value::Null);
}
