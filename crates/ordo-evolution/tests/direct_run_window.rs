//! **What the version before writes after a direct run** (`ordo evolve
//! --run`), until its spaces are on the new version, against real Postgres.
//! Amounts converted in place are in `ordo-host/tests/stored_plans.rs`,
//! through the door that moves the pin, and a tree in `tree_moves.rs`.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use ordo_conformance::Pg;
use ordo_evolution::evolve;
use ordo_evolution::schema_apply::Program;
use ordo_evolution::versions::Versions;
use ordo_exec::{Pool, PoolConfig};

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
    async fn write(&self, call: &str) -> Result<(), String> {
        self.exec
            .write_as(
                self.fixture.clone(),
                self.log.clone(),
                call.to_string(),
                "p_ada".into(),
            )
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

async fn pinned_node(pg: &Pg, source: &str, space: &str, epoch: i64) -> Node {
    let mut n = node(&pg.db, source, space).await;
    n.exec.pool = n
        .exec
        .pool
        .for_space(&ordo_crypto::SpaceId(space.to_string()))
        .with_pin_epoch(epoch);
    n
}

async fn epoch_of(pool: &Pool, space: &str) -> i64 {
    let (pins, _) = Versions::on(pool).all_pins().await.expect("the pins");
    pins.into_iter()
        .find(|(s, _, _)| s == space)
        .map(|(_, _, e)| e)
        .unwrap_or_else(|| panic!("{space} has a pin"))
}

/// `x` active and serving the deployment's own space `home`, `rows` in it,
/// and the step to `y` run directly, as `ordo evolve --run` runs it.
async fn ran(stem: &str, x: &str, y: &str, rows: &str) -> (Pg, Pool, Node) {
    let (pg, pool) = empty(stem).await;
    let first = store(&pool, x).await;
    store(&pool, y).await;
    let (_, made) = ordo_evolution::schema_apply::apply(&pool, &first, OWNER, "test").await;
    made.expect("the tables");
    let v = Versions::on(&pool);
    v.activate("1.0.0", OWNER, ordo_commandlog::Timestamp(13))
        .await
        .expect("1.0.0 is active");
    v.own_pin_made("home", OWNER, 14).await.expect("a pin");
    pg.exec(rows).expect("rows");
    let old = pinned_node(&pg, x, "home", epoch_of(&pool, "home").await).await;
    let plan = evolve::evolve(&pool, "1.0.0", "1.1.0", &Default::default(), None, OWNER, 1)
        .await
        .expect("stores")
        .plan;
    evolve::run_step_with(&pool, &pool, "default", &plan, OWNER, &Default::default())
        .await
        .expect("the step runs");
    (pg, pool, old)
}

fn note(version: &str, body: &str) -> String {
    format!(
        "domain notes @ {version}\n\nentity note {{\n  title: text\n  body: {body}?\n}}\n\n\
         op all unbounded =\n  note[id]\n\n\
         op add($title: text, $body: {body}) =\n  \
         set note {{ title: $title, body: $body }}\n\n\
         op retitle($id: id, $title: text) =\n  set note(id == $id) {{ title: $title }}\n"
    )
}

/// **A field changing between `text` and `json`** needs no guard: what
/// 1.0.0 writes after the run is converted by the column as the stored rows
/// were, and text that is not a document is refused, telling the caller.
///
/// A regression looks like a value 1.1.0 cannot read, or a lost row.
#[tokio::test(flavor = "multi_thread")]
async fn a_text_or_json_value_the_version_before_writes_is_kept_or_refused() {
    let row = "INSERT INTO note (\"$space\", id, rev, title, body) \
               VALUES ('home', 'n1', 1, 'one', '{\"a\":1}')";
    for (stem, was, is) in [
        ("ordo_window_json", "text", "json"),
        ("ordo_window_text", "json", "text"),
    ] {
        let (pg, _pool, old) = ran(stem, &note("1.0.0", was), &note("1.1.0", is), row).await;
        old.write(r#"add($title: "doc", $body: "{\"b\":2}")"#)
            .await
            .expect("a document is written");
        old.write(r#"retitle($id: "n1", $title: "new")"#)
            .await
            .expect("another field is written");
        let err = old
            .write(r#"add($title: "words", $body: "hello")"#)
            .await
            .expect_err("not a document");
        assert!(err.starts_with("invalid_"), "{was} to {is}: {err}");
        assert_eq!(
            one(
                &pg,
                "SELECT string_agg(title || ' ' || (body::jsonb)::text, ', ' ORDER BY title) \
                 FROM note"
            ),
            r#"doc {"b": 2}, new {"a": 1}"#,
            "{was} to {is}"
        );
    }
}

/// **Amounts are converted in a step of their own**: a fill beside the
/// conversion needs 1.0.0 writing through it, at the old places.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_of_places_beside_a_fill_is_refused_by_name() {
    let (_pg, pool) = empty("ordo_window_mixed").await;
    let shop = |version: &str, places: u8, more: &str| {
        format!(
            "domain shop @ {version}\n\nentity invoice {{\n  label: text\n  \
             total: money({places})\n{more}}}\n\nop all unbounded =\n  invoice[label]\n"
        )
    };
    store(&pool, &shop("1.0.0", 2, "")).await;
    store(&pool, &shop("1.1.0", 4, "  code: text\n")).await;
    let render = |places: &'static str| {
        let choices = evolve::typed_options(places, "invoice.code=label", "", "").expect("options");
        let pool = pool.clone();
        async move { evolve::evolve(&pool, "1.0.0", "1.1.0", &choices, None, OWNER, 1).await }
    };
    let err = render("invoice.total=rescale")
        .await
        .expect_err("refused")
        .to_string();
    for part in ["places_need_own_step", "make 2 versions", "`invoice.total`"] {
        assert!(err.contains(part), "{part}: {err}");
    }
    // `keep` converts nothing, so nothing is in the way.
    render("invoice.total=keep").await.expect("stores");
}
