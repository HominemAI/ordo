//! A version that adds a field defaulted to `today`, `now` or `newid` to an
//! entity with rows. The default is worked out when a row is created, so it
//! says nothing about the rows already there: the step is refused
//! (`fill_required`) until the developer states what they get (`--fill`,
//! owner ruling `forward-gaps` ask 3). The rows made after get the default.
//!
//! A regression looks like old rows dated the migration day with nobody
//! having said so.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use ordo_conformance::Pg;
use ordo_evolution::backfill::BackfillSettings;
use ordo_evolution::evolve::{self, StepContext, StepRun};
use ordo_evolution::schema_apply::{self as sa, Choices, Program};
use ordo_evolution::versions::Versions;
use ordo_exec::{Pool, PoolConfig};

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

fn note(version: &str, fields: &str) -> String {
    format!(
        "domain notes @ {version}\n\nentity note {{\n  title: text\n{fields}}}\n\n\
         op allNotes unbounded =\n  note[title]\n"
    )
}

const STAMPED: &str = "  due: date = today\n  seen: datetime = now\n  code: id = newid unique\n";

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the `fill_required` refusal and the `today`, `now`, `newid` fills of PR 286"]
async fn a_new_field_with_a_default_word_waits_for_the_developers_fill() {
    let (_r, registry) = empty("ordo_word_fill_reg").await;
    let (tpg, tenant) = empty("ordo_word_fill_tenant").await;
    let first = store(&registry, &note("1.0.0", "")).await;
    store(&registry, &note("1.1.0", STAMPED)).await;

    let none = evolve::render(&registry, "1.0.0", "1.1.0", &Choices::default())
        .await
        .map_err(|e| e.to_string())
        .expect_err("old rows need a value");
    assert!(none.contains("fill_required"), "{none}");
    for fill in ["note.due=today", "note.seen=now", "note.code=newid"] {
        assert!(none.contains(&format!("--fill {fill}")), "{none}");
    }

    let (_, created) = sa::apply(&tenant, &first, "test", "test").await;
    assert!(
        matches!(created, Ok(sa::Applied::Created(_))),
        "{created:?}"
    );
    tpg.exec(
        "INSERT INTO note (\"$space\", id, rev, title) VALUES \
         ('acme', 'note_1', 1, 'a'), ('acme', 'note_2', 1, 'b')",
    )
    .expect("rows");
    let choices = evolve::typed_options(
        "",
        "note.due=2020-02-02;note.seen=now;note.code=newid",
        "",
        "",
    )
    .expect("options parse");
    let owner = "deployment-owner:ada";
    let plan = evolve::evolve(&registry, "1.0.0", "1.1.0", &choices, None, owner, 1)
        .await
        .expect("the step stores")
        .plan;
    let ctx = StepContext {
        settings: BackfillSettings::default(),
        functions: None,
        keys: None,
        fence: None,
        fences: Vec::new(),
    };
    let ran = evolve::run_step_with(&registry, &tenant, "db", &plan, owner, &ctx)
        .await
        .expect("the step runs");
    assert!(matches!(ran, StepRun::Ran { .. }), "{ran:?}");
    let cell = |sql: &str| tpg.query(sql).expect("query")[0][0].clone();
    assert_eq!(
        cell("SELECT count(*) FROM note WHERE due = DATE '2020-02-02' AND seen IS NOT NULL"),
        Some("2".into()),
        "the developer's value, not the migration day"
    );
    assert_eq!(
        cell("SELECT count(DISTINCT code) FROM note"),
        Some("2".into())
    );
    // The new column has no `DEFAULT`: a later row's value is Ordo's to give.
    assert_eq!(
        cell(
            "SELECT count(*) FROM information_schema.columns WHERE table_name = 'note' \
             AND column_name IN ('due', 'seen', 'code') AND column_default IS NOT NULL"
        ),
        Some("0".into())
    );
}
