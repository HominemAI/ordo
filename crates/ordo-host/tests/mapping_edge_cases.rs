//! **The mapping edge cases** (owner, 2026-11-29, board
//! `versions-remainders-the-build-left-with` ask 2: *"yes"*), against real
//! Postgres, each moving real rows on a tenant's own database:
//!
//! - **a merge through a link that is not unique**: `address` gone, every
//!   field moved into `person` by `--correspond "address.person latest by
//!   at"`, one way. The version before keeps the moved values current; on
//!   the new version a person with addresses deletes; the revert is
//!   refused; the close orphans `address` whole;
//! - **a moved link**: `town -> cities?` moves from `address` into
//!   `person`, with its reference. A merge reverts in the soak with every
//!   write kept; a one way move clears the old column when its city goes.
//!   An owned link is refused by name, `move_ref_owned`.
//!
//! A regression looks like a merge through a link that is not unique that
//! stores without `--one-way`, a person holding another address's values
//! than its rule names, a delete that a stale old column holds back, or a
//! moved link whose new column names a city that is gone.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use ordo_conformance::Pg;
use ordo_exec::{Pool, PoolConfig};
use ordo_host::dual_writes::{self, MoveContext};
use ordo_host::evolve::{self, EvolveRefusal};
use ordo_host::schema_apply::{Choices, Program};
use ordo_host::versions::{MovePhase, Versions};

const OWNER: &str = "deployment-owner:ada";

async fn empty(stem: &str) -> (Pg, Pool) {
    let pg = Pg::scoped(stem);
    pg.exec("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .expect("reset");
    let pool = Pool::connect(PoolConfig {
        db: pg.db.clone(),
        size: 4,
        ..PoolConfig::from_env()
    })
    .await
    .expect("a pool");
    (pg, pool)
}

async fn store(pool: &Pool, source: &str) -> Program {
    let p = Program::compile(source).expect("compiles");
    Versions::on(pool).ensure().await.expect("registry");
    ordo_exec::registry::store(
        pool,
        &ordo_exec::registry::Artifact {
            version: p.version.clone(),
            artifact: ordo_plan::artifact::to_bytes(&p.doc),
            source: p.source.clone(),
            ddl: p.ddl.clone(),
            applied_at: ordo_commandlog::Timestamp(0),
            actor: "dev:ada".into(),
        },
    )
    .await
    .expect("stored");
    p
}

fn one(pg: &Pg, sql: &str) -> String {
    pg.query(sql)
        .expect("query")
        .first()
        .and_then(|r| r.first().cloned().flatten())
        .unwrap_or_default()
}

/// `id=value` for each row of `table`, by id.
fn values(pg: &Pg, table: &str, column: &str) -> String {
    pg.query(&format!(
        "SELECT id || '=' || coalesce({column}::text, 'null') FROM {table} ORDER BY id"
    ))
    .expect("reads")
    .into_iter()
    .filter_map(|r| r.into_iter().next().flatten())
    .collect::<Vec<_>>()
    .join(" ")
}

fn options(correspond: &str, one_way: bool) -> Choices {
    let mut c = evolve::typed_options_with("", "", "", "", "", one_way).expect("options");
    c.parse_correspond(correspond).expect("a rule");
    c
}

/// A control database with `acme` reserved and `later` stored, and
/// `acme`'s own database on `first`, holding `rows`.
async fn tenant(stem: &str, first: &str, later: &[&str], rows: &str) -> (Pool, Pg, Pool) {
    let (_reg_pg, registry) = empty(&format!("{stem}_reg")).await;
    ordo_host::tenants::ensure_table(&registry)
        .await
        .expect("$spaces");
    assert!(
        ordo_host::tenants::reserve(&registry, "acme", "acme", "dev:ada", 10, None)
            .await
            .expect("reserved")
    );
    ordo_host::tenants::activate(&registry, "acme", 11)
        .await
        .expect("active");
    let (tpg, own) = empty(&format!("{stem}_tenant")).await;
    let program = store(&registry, first).await;
    for v in later {
        store(&registry, v).await;
    }
    let (_, created) = ordo_host::schema_apply::apply(&own, &program, "test", "test").await;
    assert!(
        matches!(created, Ok(ordo_host::schema_apply::Applied::Created(_))),
        "{created:?}"
    );
    tpg.exec(rows).expect("rows");
    Versions::on(&registry)
        .pin("acme", &program.version, OWNER, 12)
        .await
        .expect("acme pinned");
    (registry, tpg, own)
}

/// A real write node over `db` serving `source`, writing as `space`.
struct Node {
    exec: ordo_exec::Executor,
    fixture: std::sync::Arc<ordo_conformance::Fixture>,
    log: std::sync::Arc<std::sync::Mutex<ordo_conformance::WriteLog>>,
}

async fn node(db: &str, source: &str, space: &str) -> Node {
    let f = ordo_conformance::Fixture::from_source(source, "")
        .expect("compiles")
        .in_space(space);
    let pool = Pool::connect(PoolConfig {
        db: db.to_string(),
        size: 3,
        ..PoolConfig::from_env()
    })
    .await
    .expect("a pool");
    Node {
        exec: ordo_exec::Executor {
            pool,
            schema: f.schema.clone(),
            registry: f.registry.clone(),
            keys: f.keys.clone(),
            space: ordo_crypto::SpaceId(space.to_string()),
        },
        fixture: std::sync::Arc::new(f),
        log: std::sync::Arc::new(std::sync::Mutex::new(ordo_conformance::WriteLog::serving(
            format!("{space}_"),
            std::sync::Arc::new(|| 1),
        ))),
    }
}

impl Node {
    async fn write(&self, call: &str) {
        self.try_write(call)
            .await
            .unwrap_or_else(|e| panic!("{call}: {e}"));
    }

    async fn try_write(&self, call: &str) -> Result<(), String> {
        self.try_write_by("p_ada", call).await
    }

    /// A write as `caller`, the members row a guard names.
    async fn write_by(&self, caller: &str, call: &str) {
        self.try_write_by(caller, call)
            .await
            .unwrap_or_else(|e| panic!("{call}: {e}"));
    }

    /// A write as `caller`, its group on the space's durable chain, as a
    /// deployment writes.
    async fn chained_by(&self, caller: &str, call: &str) {
        self.exec
            .write_chained(
                self.fixture.clone(),
                self.log.clone(),
                call.to_string(),
                caller.into(),
                None,
            )
            .await
            .unwrap_or_else(|e| panic!("{call}: {e}"));
    }

    async fn try_write_by(&self, caller: &str, call: &str) -> Result<(), String> {
        self.exec
            .write_as(
                self.fixture.clone(),
                self.log.clone(),
                call.to_string(),
                caller.into(),
            )
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

fn step_context() -> evolve::StepContext {
    evolve::StepContext {
        settings: ordo_host::backfill::BackfillSettings {
            chunk_rows: 2,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn errors_of(e: EvolveRefusal) -> Vec<(String, String)> {
    match e {
        EvolveRefusal::Errors { errors, .. } => errors
            .into_iter()
            .map(|x| (x.class, format!("{} {}", x.why, x.fix)))
            .collect(),
        EvolveRefusal::Options(o) => vec![("options".into(), o)],
        other => vec![(other.class().to_string(), other.to_string())],
    }
}

fn has(errs: &[(String, String)], class: &str, text: &str) -> bool {
    errs.iter().any(|(c, w)| c == class && w.contains(text))
}

// ── a merge through a link that is not unique ───────────────────────────

/// 1.0.0: a person, and any number of addresses.
const MANY: &str = "domain people @ 1.0.0\n\n\
    entity person {\n  name: text\n}\n\n\
    entity address (key: adr) {\n  person -> person owned\n  at: int = 0\n  street: text?\n}\n\n\
    op everyone unbounded =\n  person[id, name]\n\n\
    op addresses unbounded =\n  address[id, person, at, street]\n\n\
    op addAddress($person: id, $at: int, $street: text) =\n  \
      set address { person: $person, at: $at, street: $street }\n\n\
    op dropAddress($id: id) =\n  del address { id: $id }\n";

/// 1.1.0: `address` merged into `person`, the latest address giving.
const MERGED: &str = "domain people @ 1.1.0\n\n\
    entity person {\n  name: text\n  at: int = 0 prev(address.at)\n  \
      street: text? prev(address.street)\n}\n\n\
    op everyone unbounded =\n  person[id, name, at, street]\n\n\
    op removePerson($id: id) =\n  del person { id: $id }\n";

/// **A merge through a link that is not unique: the rule picks the address
/// each person takes, one way.** Without `--one-way` it is refused, naming
/// the orphaned table that keeps the rows left out. The copy runs in chunks
/// of 2; meanwhile the version before adds a later address for Bob and
/// drops Ada's latest: each person follows. On 1.1.0 a person with
/// addresses deletes, and its addresses go with it. The revert is refused;
/// the close orphans `address` whole and drops its references.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_through_a_link_that_is_not_unique_takes_the_row_its_rule_names() {
    let (registry, tpg, own) = tenant(
        "ordo_edge_merge_many",
        MANY,
        &[MERGED],
        "INSERT INTO person (\"$space\", id, rev, name) VALUES ('acme', 'p1', 1, 'Ada'), \
         ('acme', 'p2', 1, 'Bob'), ('acme', 'p3', 1, 'Cy'); \
         INSERT INTO address (\"$space\", id, rev, person, at, street) VALUES \
         ('acme', 'a1', 1, 'p1', 1, 'Old'), ('acme', 'a2', 1, 'p1', 2, 'New'), \
         ('acme', 'a3', 1, 'p2', 1, 'Office')",
    )
    .await;
    let rule = "address.person latest by at";
    let errs = errors_of(
        evolve::evolve(
            &registry,
            "1.0.0",
            "1.1.0",
            &options(rule, false),
            None,
            OWNER,
            1,
        )
        .await
        .expect_err("one way"),
    );
    assert!(
        has(&errs, "one_way_unconfirmed", "orphaned `address` table"),
        "{errs:?}"
    );
    let plan = evolve::evolve(
        &registry,
        "1.0.0",
        "1.1.0",
        &options(rule, true),
        None,
        OWNER,
        1,
    )
    .await
    .expect("stores")
    .plan;
    let receipt: serde_json::Value = serde_json::from_str(&plan.receipt).expect("receipt");
    assert_eq!(receipt["entityMoves"][0]["merge"], true, "{receipt}");

    let shared = ordo_exec::route::SinglePool::new(own.clone());
    let checks = ordo_host::precheck::precheck(&registry, &shared, &plan)
        .await
        .expect("checked");
    assert!(checks.issues.is_empty(), "{:?}", checks.issues);
    let cx = MoveContext {
        control: &registry,
        pools: &shared,
        spaces: None,
    };
    let week = 7 * 86_400;
    let mut ctx = step_context();
    ctx.settings.budget = Some(1);
    dual_writes::run(&cx, "acme", &plan, &ctx, week, OWNER)
        .await
        .expect("the copy starts");
    let on_x = node(&tpg.db, MANY, "acme").await;
    on_x.write(r#"addAddress($person: "p2", $at: 5, $street: "Home")"#)
        .await;
    on_x.write(r#"dropAddress($id: "a2")"#).await;
    let moved = dual_writes::run(&cx, "acme", &plan, &step_context(), week, OWNER)
        .await
        .expect("acme moves");
    assert_eq!(moved.phase, MovePhase::Soaking, "{moved:?}");
    assert_eq!(values(&tpg, "person", "street"), "p1=Old p2=Home p3=null");
    assert_eq!(values(&tpg, "person", "at"), "p1=1 p2=5 p3=0");

    // The new version deletes a person that has addresses.
    let on_y = node(&tpg.db, MERGED, "acme").await;
    on_y.write(r#"removePerson($id: "p1")"#).await;
    assert_eq!(
        one(&tpg, "SELECT count(*) FROM address WHERE person = 'p1'"),
        "0"
    );
    let err = dual_writes::revert(&cx, "acme", OWNER)
        .await
        .expect_err("one way");
    assert_eq!(err.class(), "one_way_step", "{err}");
    let closed = dual_writes::close(&cx, "acme", OWNER)
        .await
        .expect("closes");
    assert!(
        closed.orphaned.contains(&"address".to_string()),
        "{:?}",
        closed.orphaned
    );
    assert_eq!(one(&tpg, "SELECT count(*) FROM \"$renames\""), "0");
    assert_eq!(
        one(
            &tpg,
            "SELECT count(*) FROM pg_constraint WHERE conrelid = 'address'::regclass \
             AND contype = 'f'"
        ),
        "0"
    );
    // Bob's older address stays only in the orphaned table.
    assert_eq!(
        one(&tpg, "SELECT street FROM address WHERE id = 'a3'"),
        "Office"
    );
}

// ── a moved link ────────────────────────────────────────────────────────

/// 1.0.0: a person, its address, and the city the address is in.
const LINKED: &str = "domain people @ 1.0.0\n\n\
    entity cities {\n  name: text\n}\n\n\
    entity person {\n  name: text\n}\n\n\
    entity address (key: adr) {\n  person -> person owned unique\n  street: text?\n  \
      town -> cities?\n}\n\n\
    op everyone unbounded =\n  person[id, name]\n\n\
    op setAddress($person: id, $street: text, $town: id) =\n  \
      set address { person: $person, street: $street, town: $town }\n\n\
    op dropAddress($id: id) =\n  del address { id: $id }\n\n\
    op dropCity($id: id) =\n  del cities { id: $id }\n";

/// 1.1.0: the address merged into `person`, its town with it.
const LINK_MERGED: &str = "domain people @ 1.1.0\n\n\
    entity cities {\n  name: text\n}\n\n\
    entity person {\n  name: text\n  street: text? prev(address.street)\n  \
      town -> cities? prev(address.town)\n}\n\n\
    op everyone unbounded =\n  person[id, name, street, town]\n\n\
    op moveTo($id: id, $rev: int, $town: id) =\n  set person { id: $id, rev: $rev, town: $town }\n\n\
    op dropCity($id: id) =\n  del cities { id: $id }\n";

/// 1.2.0: only the town moves; the address stays.
const LINK_MOVED: &str = "domain people @ 1.2.0\n\n\
    entity cities {\n  name: text\n}\n\n\
    entity person {\n  name: text\n  town -> cities? prev(address.town)\n}\n\n\
    entity address (key: adr) {\n  person -> person owned unique\n  street: text?\n}\n\n\
    op everyone unbounded =\n  person[id, name, town]\n\n\
    op moveTo($id: id, $rev: int, $town: id) =\n  set person { id: $id, rev: $rev, town: $town }\n\n\
    op dropCity($id: id) =\n  del cities { id: $id }\n";

/// 1.3.0: an owned link moved, refused.
const OWNED_MOVED: &str = "domain people @ 1.3.0\n\n\
    entity cities {\n  name: text\n}\n\n\
    entity person {\n  name: text\n  street: text? prev(address.street)\n  \
      town -> cities owned? prev(address.town)\n}\n\n\
    op everyone unbounded =\n  person[id, name, street, town]\n";

const LINKED_ROWS: &str = "INSERT INTO cities (\"$space\", id, rev, name) VALUES \
    ('acme', 'c1', 1, 'York'), ('acme', 'c2', 1, 'Leeds'), ('acme', 'c3', 1, 'Hull'); \
    INSERT INTO person (\"$space\", id, rev, name) VALUES ('acme', 'p1', 1, 'Ada'), \
    ('acme', 'p2', 1, 'Bob'), ('acme', 'p3', 1, 'Cy'); \
    INSERT INTO address (\"$space\", id, rev, person, street, town) VALUES \
    ('acme', 'adr_p1', 1, 'p1', 'Lane', 'c1'), ('acme', 'adr_p2', 1, 'p2', 'Road', 'c2')";

/// **A link merged with its entity moves with its reference, and reverts
/// in the soak with every write kept.** Copied in chunks: each person names
/// its address's town. On the version before a new town reaches the person;
/// on the new version a moved town reaches the address. The new column's
/// reference holds: a city a person names does not delete. Reverted, the
/// address reads as 1.1.0 left it; moved again and closed, the reference
/// is checked at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_moved_link_keeps_its_reference_and_reverts_in_the_soak() {
    let (registry, tpg, own) =
        tenant("ordo_edge_link_merge", LINKED, &[LINK_MERGED], LINKED_ROWS).await;
    let plan = evolve::evolve(
        &registry,
        "1.0.0",
        "1.1.0",
        &options("address.person", false),
        None,
        OWNER,
        1,
    )
    .await
    .expect("stores")
    .plan;
    let shared = ordo_exec::route::SinglePool::new(own.clone());
    let cx = MoveContext {
        control: &registry,
        pools: &shared,
        spaces: None,
    };
    let week = 7 * 86_400;
    let mut ctx = step_context();
    ctx.settings.budget = Some(1);
    dual_writes::run(&cx, "acme", &plan, &ctx, week, OWNER)
        .await
        .expect("the copy starts");
    let on_x = node(&tpg.db, LINKED, "acme").await;
    on_x.write(r#"setAddress($person: "p3", $street: "Way", $town: "c3")"#)
        .await;
    let moved = dual_writes::run(&cx, "acme", &plan, &step_context(), week, OWNER)
        .await
        .expect("acme moves");
    assert_eq!(moved.phase, MovePhase::Soaking, "{moved:?}");
    assert_eq!(values(&tpg, "person", "town"), "p1=c1 p2=c2 p3=c3");

    let on_y = node(&tpg.db, LINK_MERGED, "acme").await;
    let rev = one(&tpg, "SELECT rev FROM person WHERE id = 'p1'");
    on_y.write(&format!(r#"moveTo($id: "p1", $rev: {rev}, $town: "c2")"#))
        .await;
    assert_eq!(
        one(&tpg, "SELECT town FROM address WHERE person = 'p1'"),
        "c2"
    );
    assert!(
        on_y.try_write(r#"dropCity($id: "c3")"#).await.is_err(),
        "a city a person names stays"
    );

    let reverted = dual_writes::revert(&cx, "acme", OWNER)
        .await
        .expect("reverts");
    assert_eq!(reverted.phase, MovePhase::Gated, "{reverted:?}");
    assert_eq!(
        tpg.query("SELECT person || '=' || town FROM address ORDER BY person")
            .expect("reads")
            .into_iter()
            .filter_map(|r| r.into_iter().next().flatten())
            .collect::<Vec<_>>()
            .join(" "),
        "p1=c2 p2=c2 p3=c3"
    );
    dual_writes::run(&cx, "acme", &plan, &step_context(), week, OWNER)
        .await
        .expect("moves again");
    dual_writes::close(&cx, "acme", OWNER)
        .await
        .expect("closes");
    assert_eq!(
        one(
            &tpg,
            "SELECT condeferrable::text || convalidated::text FROM pg_constraint \
             WHERE conname = 'person$town$fk'"
        ),
        "falsetrue"
    );
}

/// **A link moved one way: the old column never holds back a delete.** The
/// address stays and its town moves into `person`, `--one-way`. On the new
/// version a person's town changes and the city its address still names is
/// deleted: the old column clears. An owned link is refused by name.
#[tokio::test(flavor = "multi_thread")]
async fn a_link_moved_one_way_clears_its_old_column() {
    let (registry, tpg, own) = tenant(
        "ordo_edge_link_move",
        LINKED,
        &[LINK_MOVED, OWNED_MOVED],
        LINKED_ROWS,
    )
    .await;
    let errs = errors_of(
        evolve::evolve(
            &registry,
            "1.0.0",
            "1.3.0",
            &options("address.person", false),
            None,
            OWNER,
            1,
        )
        .await
        .expect_err("an owned link"),
    );
    assert!(has(&errs, "move_ref_owned", "not owned"), "{errs:?}");
    let plan = evolve::evolve(
        &registry,
        "1.0.0",
        "1.2.0",
        &options("address.person", true),
        None,
        OWNER,
        1,
    )
    .await
    .expect("stores")
    .plan;
    let shared = ordo_exec::route::SinglePool::new(own.clone());
    let cx = MoveContext {
        control: &registry,
        pools: &shared,
        spaces: None,
    };
    let moved = dual_writes::run(&cx, "acme", &plan, &step_context(), 7 * 86_400, OWNER)
        .await
        .expect("acme moves");
    assert_eq!(moved.phase, MovePhase::Soaking, "{moved:?}");
    assert_eq!(values(&tpg, "person", "town"), "p1=c1 p2=c2 p3=null");
    let on_y = node(&tpg.db, LINK_MOVED, "acme").await;
    let rev = one(&tpg, "SELECT rev FROM person WHERE id = 'p1'");
    on_y.write(&format!(r#"moveTo($id: "p1", $rev: {rev}, $town: "c3")"#))
        .await;
    on_y.write(r#"dropCity($id: "c1")"#).await;
    assert_eq!(
        one(
            &tpg,
            "SELECT coalesce(town, 'null') FROM address WHERE id = 'adr_p1'"
        ),
        "null"
    );
    let closed = dual_writes::close(&cx, "acme", OWNER)
        .await
        .expect("closes");
    assert!(
        closed.orphaned.contains(&"address.town".to_string()),
        "{:?}",
        closed.orphaned
    );
}

// ── a split whose whole is renamed ──────────────────────────────────────

/// 1.0.0: a person with an address on the row.
const WHOLE: &str = "domain people @ 1.0.0\n\n\
    entity person {\n  name: text\n  street: text?\n  city: text = \"\"\n}\n\n\
    op everyone unbounded =\n  person[id, name, street, city]\n\n\
    op addPerson($name: text, $street: text, $city: text) =\n  \
      set person { name: $name, street: $street, city: $city }\n\n\
    op moveHouse($id: id, $rev: int, $street: text) =\n  \
      set person { id: $id, rev: $rev, street: $street }\n\n\
    op removePerson($id: id) =\n  del person { id: $id }\n";

/// 1.1.0: `person` renamed `people`, its address split off it.
const RENAMED_SPLIT: &str = "domain people @ 1.1.0\n\n\
    entity people (prev: person) {\n  name: text\n}\n\n\
    entity address (key: adr, prev: person) {\n  person -> people owned unique\n  \
      street: text?\n  city: text = \"\"\n}\n\n\
    op everyone unbounded =\n  people[id, name]\n\n\
    op addPerson($name: text) =\n  set people { name: $name }\n\n\
    op setAddress($person: id, $street: text, $city: text) =\n  \
      set address { person: $person, street: $street, city: $city }\n\n\
    op removePerson($id: id) =\n  del people { id: $id }\n";

/// 1.2.0: the same, with `city` in neither: refused by name.
const RENAMED_SPLIT_SHORT: &str = "domain people @ 1.2.0\n\n\
    entity people (prev: person) {\n  name: text\n}\n\n\
    entity address (key: adr, prev: person) {\n  person -> people owned unique\n  \
      street: text?\n}\n\n\
    op everyone unbounded =\n  people[id, name]\n";

/// Each person as `name|street|city`, read from `people` and `address`.
fn split_reads(pg: &Pg) -> String {
    pg.query(
        "SELECT p.name || '|' || coalesce(a.street, 'none') || '|' || coalesce(a.city, 'none') \
         FROM people p LEFT JOIN address a ON a.\"$space\" = p.\"$space\" AND a.person = p.id \
         ORDER BY p.name",
    )
    .expect("reads")
    .into_iter()
    .filter_map(|r| r.into_iter().next().flatten())
    .collect::<Vec<_>>()
    .join("; ")
}

/// Each person as `name|street|city`, read from `person` as 1.0.0 does.
fn whole_reads(pg: &Pg) -> String {
    pg.query(
        "SELECT name || '|' || coalesce(street, 'none') || '|' || city FROM person ORDER BY name",
    )
    .expect("reads")
    .into_iter()
    .filter_map(|r| r.into_iter().next().flatten())
    .collect::<Vec<_>>()
    .join("; ")
}

/// **A split whose whole is renamed in the same version: `person` becomes
/// `people`, and `address` splits off it.** The entity every other links
/// to is the renamed whole. Copied in chunks: each person is in `people`,
/// and its address in `address`. The version before writes on: a moved
/// house, a new person and a removed one reach both. The new version sets
/// an address and adds a person: `person` reads them. Reverted, 1.0.0
/// reads every write; moved again and closed, `person` is orphaned whole
/// and nothing is left in `$renames`. A field neither keeps is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_split_whose_whole_is_renamed_moves_and_reverts() {
    let (registry, tpg, own) = tenant(
        "ordo_edge_split_renamed",
        WHOLE,
        &[RENAMED_SPLIT, RENAMED_SPLIT_SHORT],
        "INSERT INTO person (\"$space\", id, rev, name, street, city) VALUES \
         ('acme', 'p1', 1, 'Ada', 'Lane', 'York'), ('acme', 'p2', 1, 'Bob', NULL, ''), \
         ('acme', 'p3', 1, 'Cy', 'Road', 'Hull')",
    )
    .await;
    let errs = errors_of(
        evolve::evolve(
            &registry,
            "1.0.0",
            "1.2.0",
            &options("address.person", false),
            None,
            OWNER,
            1,
        )
        .await
        .expect_err("city is left behind"),
    );
    assert!(
        has(&errs, "rename_entity_reshaped", "neither holds `city`"),
        "{errs:?}"
    );
    let plan = evolve::evolve(
        &registry,
        "1.0.0",
        "1.1.0",
        &options("address.person", false),
        None,
        OWNER,
        1,
    )
    .await
    .expect("stores")
    .plan;
    let receipt: serde_json::Value = serde_json::from_str(&plan.receipt).expect("receipt");
    let codes: Vec<&str> = receipt["changes"]
        .as_array()
        .expect("changes")
        .iter()
        .filter_map(|c| c["code"].as_str())
        .collect();
    assert!(codes.contains(&"B4") && codes.contains(&"B13"), "{receipt}");

    let shared = ordo_exec::route::SinglePool::new(own.clone());
    let checks = ordo_host::precheck::precheck(&registry, &shared, &plan)
        .await
        .expect("checked");
    assert!(checks.issues.is_empty(), "{:?}", checks.issues);
    let cx = MoveContext {
        control: &registry,
        pools: &shared,
        spaces: None,
    };
    let week = 7 * 86_400;
    let mut ctx = step_context();
    ctx.settings.budget = Some(1);
    dual_writes::run(&cx, "acme", &plan, &ctx, week, OWNER)
        .await
        .expect("the copy starts");
    let on_x = node(&tpg.db, WHOLE, "acme").await;
    let rev = one(&tpg, "SELECT rev FROM person WHERE id = 'p1'");
    on_x.write(&format!(
        r#"moveHouse($id: "p1", $rev: {rev}, $street: "Moved")"#
    ))
    .await;
    on_x.write(r#"addPerson($name: "Dee", $street: "Way", $city: "Bath")"#)
        .await;
    on_x.write(r#"removePerson($id: "p3")"#).await;
    let moved = dual_writes::run(&cx, "acme", &plan, &step_context(), week, OWNER)
        .await
        .expect("acme moves");
    assert_eq!(moved.phase, MovePhase::Soaking, "{moved:?}");
    assert_eq!(split_reads(&tpg), "Ada|Moved|York; Bob|none|; Dee|Way|Bath");

    let on_y = node(&tpg.db, RENAMED_SPLIT, "acme").await;
    on_y.write(r#"setAddress($person: "p2", $street: "New", $city: "Leeds")"#)
        .await;
    on_y.write(r#"addPerson($name: "Eve")"#).await;
    assert_eq!(
        whole_reads(&tpg),
        "Ada|Moved|York; Bob|New|Leeds; Dee|Way|Bath; Eve|none|"
    );
    let reverted = dual_writes::revert(&cx, "acme", OWNER)
        .await
        .expect("reverts");
    assert_eq!(reverted.phase, MovePhase::Gated, "{reverted:?}");
    dual_writes::run(&cx, "acme", &plan, &step_context(), week, OWNER)
        .await
        .expect("moves again");
    let closed = dual_writes::close(&cx, "acme", OWNER)
        .await
        .expect("closes");
    assert!(
        closed.orphaned.contains(&"person".to_string()),
        "{:?}",
        closed.orphaned
    );
    assert_eq!(one(&tpg, "SELECT count(*) FROM \"$renames\""), "0");
    assert_eq!(
        split_reads(&tpg),
        "Ada|Moved|York; Bob|New|Leeds; Dee|Way|Bath; Eve|none|none"
    );
}

// ── an entity with `acl` ────────────────────────────────────────────────

/// 1.0.0 with `acl` on `person`: each person carries access rows.
fn whole_acl() -> String {
    WHOLE.replace(
        "  city: text = \"\"\n}",
        "  city: text = \"\"\n  acl (read, write, admin)\n}",
    )
}

/// 1.1.0: the address split off a person that keeps its `acl`.
fn split_acl(version: &str, address_acl: &str) -> String {
    format!(
        "domain people @ {version}\n\n\
         entity person {{\n  name: text\n  acl (read, write, admin)\n}}\n\n\
         entity address (key: adr, prev: person) {{\n  person -> person owned unique\n  \
           street: text?\n  city: text = \"\"\n{address_acl}}}\n\n\
         op everyone unbounded =\n  person[id, name]\n"
    )
}

/// **A split off an entity with `acl`: its access rows stay, and the part
/// reads by them.** `address` is owned by `person`, so it takes the
/// person's access through its link: the rows move and every access row
/// stays where it was. A part with `acl` of its own starts with copies of
/// them: `a_part_with_acl_of_its_own_starts_with_the_grants_of_its_whole`.
#[tokio::test(flavor = "multi_thread")]
async fn a_split_off_an_entity_with_acl_keeps_its_access() {
    let first = whole_acl();
    let ok = split_acl("1.1.0", "");
    // The part is guarded by the person's access rows, through its link.
    let f = ordo_conformance::Fixture::from_source(&ok, "").expect("compiles");
    let guards = f
        .schema
        .native("address")
        .and_then(|e| e.guards.clone())
        .expect("address is guarded");
    assert!(
        matches!(&guards.source, ordo_schema::GuardSource::Inherited { from } if from == "person"),
        "{:?}",
        guards.source
    );
    let (registry, tpg, own) = tenant(
        "ordo_edge_acl_split",
        &first,
        &[&ok],
        "INSERT INTO members (\"$space\", id, rev, principal, \"displayName\", kind, \
         \"memberCount\", role, status, joined) VALUES ('acme', 'mem_ada', 1, 'p_ada', 'Ada', \
         'principal', 1, 'editor', 'active', '2024-03-01'); \
         INSERT INTO person (\"$space\", id, rev, name, street, city) VALUES \
         ('acme', 'p1', 1, 'Ada', 'Lane', 'York'), ('acme', 'p2', 1, 'Bob', NULL, ''); \
         INSERT INTO \"personAccess\" (\"$space\", id, rev, person, member, level) VALUES \
         ('acme', 'pac_1', 1, 'p1', 'mem_ada', 'admin')",
    )
    .await;
    let plan = evolve::evolve(
        &registry,
        "1.0.0",
        "1.1.0",
        &options("address.person", false),
        None,
        OWNER,
        1,
    )
    .await
    .expect("stores")
    .plan;
    let shared = ordo_exec::route::SinglePool::new(own.clone());
    let cx = MoveContext {
        control: &registry,
        pools: &shared,
        spaces: None,
    };
    let moved = dual_writes::run(&cx, "acme", &plan, &step_context(), 7 * 86_400, OWNER)
        .await
        .expect("acme moves");
    assert_eq!(moved.phase, MovePhase::Soaking, "{moved:?}");
    assert_eq!(values(&tpg, "address", "street"), "adr_p1=Lane adr_p2=null");
    let reverted = dual_writes::revert(&cx, "acme", OWNER)
        .await
        .expect("reverts");
    assert_eq!(reverted.phase, MovePhase::Gated, "{reverted:?}");
    dual_writes::run(&cx, "acme", &plan, &step_context(), 7 * 86_400, OWNER)
        .await
        .expect("moves again");
    dual_writes::close(&cx, "acme", OWNER)
        .await
        .expect("closes");
    assert_eq!(
        one(
            &tpg,
            "SELECT person || ' ' || member || ' ' || level FROM \"personAccess\""
        ),
        "p1 mem_ada admin"
    );
}

// ── a part with `acl` of its own ────────────────────────────────────────

/// A version with `address` split off `person`, both with `acl`: the part's
/// levels are `levels`.
fn part_acl(version: &str, levels: &str) -> String {
    format!(
        "domain people @ {version}\n\n\
         entity person {{\n  name: text\n  acl (read, write, admin)\n}}\n\n\
         entity address (key: adr, prev: person) {{\n  person -> person owned unique\n  \
           street: text?\n  city: text = \"\"\n  acl ({levels})\n}}\n\n\
         op everyone unbounded =\n  person[id, name]\n\n\
         op addresses unbounded =\n  address[id, street]\n"
    )
}

/// Ada, Bob and Carol, each a member of `acme`.
const MEMBERS: &str = "INSERT INTO members (\"$space\", id, rev, principal, \"displayName\", \
    kind, \"memberCount\", role, status, joined) VALUES \
    ('acme', 'mem_ada', 1, 'p_ada', 'Ada', 'principal', 1, 'editor', 'active', '2024-03-01'), \
    ('acme', 'mem_bob', 1, 'p_bob', 'Bob', 'principal', 1, 'editor', 'active', '2024-03-01'), \
    ('acme', 'mem_carol', 1, 'p_carol', 'Carol', 'principal', 1, 'editor', 'active', \
    '2024-03-01'); ";

/// Each access row of `table`, `<row> <member> <level>`, its row `link`.
fn grants(pg: &Pg, table: &str, link: &str) -> String {
    pg.query(&format!(
        "SELECT {link} || ' ' || member || ' ' || level FROM \"{table}\" ORDER BY 1"
    ))
    .expect("reads")
    .into_iter()
    .filter_map(|r| r.into_iter().next().flatten())
    .collect::<Vec<_>>()
    .join(", ")
}

/// The `address` rows `who` reads on `node`, by the guards, `id=street`.
async fn reads_as(node: &Node, who: &str) -> String {
    let mut ids: Vec<String> = node
        .exec
        .read_as("addresses", Some(who))
        .await
        .expect("reads")
        .iter()
        .filter_map(|r| {
            Some(format!(
                "{}={}",
                r["id"].as_str()?,
                r["street"].as_str().unwrap_or("null")
            ))
        })
        .collect();
    ids.sort();
    ids.join(" ")
}

/// The groups on `acme`'s command log attributed to `actor`.
fn groups_by(pg: &Pg, actor: &ordo_commandlog::Actor) -> Vec<ordo_commandlog::CommandGroup> {
    pg.query("SELECT body FROM \"$commandlog\" WHERE space = 'acme' ORDER BY idx")
        .expect("the chain")
        .into_iter()
        .map(|r| {
            let bytes = ordo_exec::commandlog::bytea_of(r[0].as_ref()).expect("bytea");
            ordo_commandlog::decode_group(&bytes).expect("a group decodes")
        })
        .filter(|g| g.actor == *actor)
        .collect()
}

/// **A part with `acl` of its own starts with the grants of its whole**
/// (owner, 2026-11-29, board `versions-remainders-the-build-left-with` ask
/// 6: *"It would make sense for the new entity to have the same
/// permissions granted and recorded on the log"*). Ada shared her person
/// with Bob. The copy runs in chunks of 2; meanwhile the version before
/// grants Carol, and adds Dee, whose creator grant follows. On 1.1.0 Bob
/// reads Ada's address and no other; each grant the copy made is on the
/// log as a create, its actor naming the step. Reverted in the soak, the
/// version before grants Bob his own person and revokes Carol: the part
/// follows. The receipt's reverse drops the part's access rows with it,
/// and runs.
///
/// A regression looks like Bob reading nothing on 1.1.0, a grant made
/// during the move missing from `addressAccess`, or a copied grant missing
/// from the log.
#[tokio::test(flavor = "multi_thread")]
async fn a_part_with_acl_of_its_own_starts_with_the_grants_of_its_whole() {
    let first = whole_acl();
    let later = part_acl("1.1.0", "read, write, admin");
    let (registry, tpg, own) = tenant(
        "ordo_edge_acl_copy",
        &first,
        &[&later],
        &format!(
            "{MEMBERS}\
             INSERT INTO person (\"$space\", id, rev, name, street, city) VALUES \
             ('acme', 'p1', 1, 'Ada', 'Lane', 'York'), ('acme', 'p2', 1, 'Bob', 'Mill', ''), \
             ('acme', 'p3', 1, 'Cy', 'Hill', 'Leeds'); \
             INSERT INTO \"personAccess\" (\"$space\", id, rev, person, member, level) VALUES \
             ('acme', 'pac_1', 1, 'p1', 'mem_ada', 'admin'), \
             ('acme', 'pac_2', 1, 'p1', 'mem_bob', 'read'), \
             ('acme', 'pac_3', 1, 'p2', 'mem_ada', 'admin'), \
             ('acme', 'pac_4', 1, 'p3', 'mem_ada', 'admin')"
        ),
    )
    .await;
    let plan = evolve::evolve(
        &registry,
        "1.0.0",
        "1.1.0",
        &options("address.person", false),
        None,
        OWNER,
        1,
    )
    .await
    .expect("stores")
    .plan;
    let receipt: serde_json::Value = serde_json::from_str(&plan.receipt).expect("receipt");
    let access = &receipt["backfills"][0]["partOf"]["access"];
    assert_eq!(access["from"], "personAccess", "{receipt}");
    assert_eq!(access["to"], "addressAccess", "{receipt}");
    let key = access["key"].as_str().expect("a key").to_string();

    let shared = ordo_exec::route::SinglePool::new(own.clone());
    let cx = MoveContext {
        control: &registry,
        pools: &shared,
        spaces: None,
    };
    let week = 7 * 86_400;
    let mut ctx = step_context();
    ctx.settings.budget = Some(1);
    let started = dual_writes::run(&cx, "acme", &plan, &ctx, week, OWNER)
        .await
        .expect("the copy starts");
    assert_eq!(started.phase, MovePhase::Backfilling, "{started:?}");
    // The version before writes during the copy: Carol is granted Ada's
    // person, and Ada adds Dee, whose creator grant is hers.
    let on_x = node(&tpg.db, &first, "acme").await;
    on_x.chained_by(
        ADA,
        r#"grantPersonAccess($person: "p1", $member: "mem_carol", $level: "write")"#,
    )
    .await;
    on_x.chained_by(
        ADA,
        r#"addPerson($name: "Dee", $street: "Way", $city: "Bath")"#,
    )
    .await;
    let dee = one(&tpg, "SELECT id FROM person WHERE name = 'Dee'");
    let moved = dual_writes::run(&cx, "acme", &plan, &step_context(), week, OWNER)
        .await
        .expect("acme moves");
    assert_eq!(moved.phase, MovePhase::Soaking, "{moved:?}");

    // Every grant of the whole is on the part, the same member and level.
    let mapped = grants(&tpg, "personAccess", "'adr_' || person");
    assert!(mapped.contains("adr_p1 mem_bob read"), "{mapped}");
    assert!(mapped.contains("adr_p1 mem_carol write"), "{mapped}");
    assert!(
        mapped.contains(&format!("adr_{dee} mem_ada admin")),
        "{mapped}"
    );
    assert_eq!(grants(&tpg, "addressAccess", "addres"), mapped);

    // Bob reads Ada's address on 1.1.0, and no other.
    let on_y = node(&tpg.db, &later, "acme").await;
    assert_eq!(reads_as(&on_y, BOB).await, "adr_p1=Lane");

    // Each grant the copy made, and each the dual write mirrored while
    // the version before wrote, is on the log, as a grant is: a create of
    // its access row, with its image, the actor naming the step.
    let actor = ordo_host::backfill::grant_copy_actor(&plan.digest);
    let logged = |kind: ordo_commandlog::CommandKind| -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for g in &groups_by(&tpg, &actor) {
            assert!(g.backfill.is_none());
            for c in g.commands.iter().filter(|c| c.kind == kind) {
                assert_eq!(c.entity, "addressAccess");
                let image = c.after.as_ref().or(c.before.as_ref()).expect("an image");
                let text = |k: &str| match image.get(k) {
                    Some(ordo_commandlog::Value::Id(s) | ordo_commandlog::Value::Text(s)) => {
                        s.clone()
                    }
                    other => format!("{other:?}"),
                };
                out.push(format!(
                    "{} {} {} {}",
                    c.row_id,
                    text("addres"),
                    text("member"),
                    text("level")
                ));
            }
        }
        out.sort();
        out
    };
    assert!(
        !groups_by(&tpg, &actor).is_empty(),
        "no group names the step"
    );
    let carol = one(
        &tpg,
        "SELECT id FROM \"personAccess\" WHERE member = 'mem_carol'",
    );
    let dees = one(
        &tpg,
        &format!("SELECT id FROM \"personAccess\" WHERE person = '{dee}'"),
    );
    let mut expected = vec![
        format!("{key}_pac_1 adr_p1 mem_ada admin"),
        format!("{key}_pac_2 adr_p1 mem_bob read"),
        format!("{key}_pac_3 adr_p2 mem_ada admin"),
        format!("{key}_pac_4 adr_p3 mem_ada admin"),
        format!("{key}_{carol} adr_p1 mem_carol write"),
        format!("{key}_{dees} adr_{dee} mem_ada admin"),
    ];
    expected.sort();
    assert_eq!(logged(ordo_commandlog::CommandKind::Create), expected);
    assert!(logged(ordo_commandlog::CommandKind::Delete).is_empty());

    // Reverted in the soak, the version before writes again: Bob is
    // granted his own person, and Carol revoked. The part follows.
    let reverted = dual_writes::revert(&cx, "acme", OWNER)
        .await
        .expect("reverts");
    assert_eq!(reverted.phase, MovePhase::Gated, "{reverted:?}");
    on_x.chained_by(
        ADA,
        r#"grantPersonAccess($person: "p2", $member: "mem_bob", $level: "read")"#,
    )
    .await;
    on_x.chained_by(
        ADA,
        r#"revokePersonAccess($person: "p1", $member: "mem_carol")"#,
    )
    .await;
    assert_eq!(
        grants(&tpg, "addressAccess", "addres"),
        grants(&tpg, "personAccess", "'adr_' || person")
    );
    // The mirrored revoke is on the log too: a delete of Carol's copied
    // grant, so the log never says a revoked grant stands.
    assert_eq!(
        logged(ordo_commandlog::CommandKind::Delete),
        vec![format!("{key}_{carol} adr_p1 mem_carol write")]
    );
    let bobs = one(
        &tpg,
        "SELECT id FROM \"personAccess\" WHERE person = 'p2' AND member = 'mem_bob'",
    );
    assert!(
        logged(ordo_commandlog::CommandKind::Create)
            .contains(&format!("{key}_{bobs} adr_p2 mem_bob read")),
        "Bob's mirrored grant is not on the log"
    );
    dual_writes::run(&cx, "acme", &plan, &step_context(), week, OWNER)
        .await
        .expect("moves again");
    assert_eq!(reads_as(&on_y, BOB).await, "adr_p1=Lane adr_p2=Mill");
    dual_writes::close(&cx, "acme", OWNER)
        .await
        .expect("closes");

    // The receipt's reverse drops the part's access rows, then the part.
    let reverse: Vec<String> = receipt["changes"]
        .as_array()
        .expect("changes")
        .iter()
        .filter(|c| c["code"] == "B13")
        .flat_map(|c| c["reverse"].as_array().cloned().unwrap_or_default())
        .filter_map(|s| s.as_str().map(String::from))
        .collect();
    let at = |sql: &str| reverse.iter().position(|s| s == sql);
    let drop_access = at("DROP TABLE IF EXISTS \"addressAccess\";");
    assert!(
        drop_access.is_some() && drop_access < at("DROP TABLE \"address\";"),
        "{reverse:?}"
    );
    tpg.exec(&reverse.join("\n")).expect("the reverse runs");
    assert_eq!(
        one(
            &tpg,
            "SELECT coalesce(to_regclass('\"addressAccess\"')::text, 'gone') || ' ' || \
             coalesce(to_regclass('address')::text, 'gone')"
        ),
        "gone gone"
    );
}

/// Ada and Bob, as a guard names them: their members rows.
const ADA: &str = "mem_ada";
const BOB: &str = "mem_bob";

/// **A part whose levels do not hold the whole's the same way is refused**
/// (`split_acl_level`), naming the level and the ladder to declare: a level
/// it lacks, and a level at another place, which would confer more. A part
/// with `acl` split off a whole with none stays refused
/// (`split_entity_acl`): there is nothing to copy.
#[tokio::test(flavor = "multi_thread")]
async fn a_part_whose_levels_differ_from_its_whole_is_refused() {
    let first = whole_acl();
    let short = part_acl("1.2.0", "read, admin");
    let shifted = part_acl("1.3.0", "view, read, write, admin");
    let plain = WHOLE.replace("@ 1.0.0", "@ 0.9.0");
    let unshared = "domain people @ 1.4.0\n\n\
        entity person {\n  name: text\n}\n\n\
        entity address (key: adr, prev: person) {\n  person -> person owned unique\n  \
          street: text?\n  city: text = \"\"\n  acl (read, write, admin)\n}\n\n\
        op everyone unbounded =\n  person[id, name]\n";
    let (registry, _tpg, _own) =
        tenant("ordo_edge_acl_levels", &first, &[&short, &shifted], MEMBERS).await;
    store(&registry, &plain).await;
    store(&registry, unshared).await;
    let mut out = Vec::new();
    for (from, to) in [("1.0.0", "1.2.0"), ("1.0.0", "1.3.0"), ("0.9.0", "1.4.0")] {
        out.push(errors_of(
            evolve::evolve(
                &registry,
                from,
                to,
                &options("address.person", false),
                None,
                OWNER,
                1,
            )
            .await
            .expect_err("refused"),
        ));
    }
    assert!(
        has(&out[0], "split_acl_level", "no level `write`")
            && has(
                &out[0],
                "split_acl_level",
                "`acl (read, write, admin)` on `address`"
            ),
        "{:?}",
        out[0]
    );
    assert!(
        has(
            &out[1],
            "split_acl_level",
            "`read` reads on `person` and writes on `address`"
        ),
        "{:?}",
        out[1]
    );
    assert!(
        has(&out[2], "split_entity_acl", "`person` has none"),
        "{:?}",
        out[2]
    );
}
