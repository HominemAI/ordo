//! **What the version before writes after a direct run** (`ordo evolve
//! --run`), until its spaces are on the new version, against real Postgres.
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
async fn ran(stem: &str, x: &str, y: &str, rows: &str, options: [&str; 3]) -> (Pg, Pool, Node) {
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
    let [places, fill, casts] = options;
    let choices = evolve::typed_options(places, fill, casts, "").expect("options");
    let plan = evolve::evolve(&pool, "1.0.0", "1.1.0", &choices, None, OWNER, 1)
        .await
        .expect("stores")
        .plan;
    evolve::run_step_with(&pool, &pool, "default", &plan, OWNER, &Default::default())
        .await
        .expect("the step runs");
    (pg, pool, old)
}

fn invoices(version: &str, places: u8) -> String {
    format!(
        "domain shop @ {version}\n\nentity invoice {{\n  label: text\n  \
         total: money({places})\n}}\n\n\
         op all unbounded =\n  invoice[label, total]\n\n\
         op add($label: text, $total: money({places})) =\n  \
         set invoice {{ label: $label, total: $total }}\n"
    )
}

/// A regression looks like 29.99 written by 1.0.0 read as 0.2999 by 1.1.0.
#[tokio::test(flavor = "multi_thread")]
async fn an_amount_the_version_before_writes_after_a_rescale_is_not_off() {
    let (pg, pool, old) = ran(
        "ordo_window_money",
        &invoices("1.0.0", 2),
        &invoices("1.1.0", 4),
        "INSERT INTO invoice (\"$space\", id, rev, label, total) \
         VALUES ('home', 'i1', 1, 'before', 2999)",
        ["invoice.total=rescale", "", ""],
    )
    .await;
    let wrote = old.write(r#"add($label: "after", $total: 29.99)"#).await;
    Versions::on(&pool)
        .activate("1.1.0", OWNER, ordo_commandlog::Timestamp(20))
        .await
        .expect("1.1.0 is active");
    assert_eq!(
        one(
            &pg,
            "SELECT string_agg(label || ' ' || total, ', ' ORDER BY label DESC) FROM invoice"
        ),
        "before 299900, after 299900",
        "each is 29.99 at 4 places; 1.0.0's write answered {wrote:?}"
    );
}
