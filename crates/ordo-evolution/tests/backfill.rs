//! The backfill worker (`plan-versions.md` increment 10b;
//! `plan-backfill-dual-writes.md` B1, B3, B6), against real Postgres:
//!
//! - a backfill killed midway, with a chunk in flight, resumes from its
//!   cursor: the database still serves the version before the step, reads
//!   of the old shape are right, and the next run fills only what is left;
//! - verify: every row holds the mapping, each space's count and content
//!   hash recompute; a value changed after its chunk fails verify, naming
//!   the space, and nothing is made required;
//! - the audit record: one summarised group per space in each space's
//!   chain, or with `--audit-images` one image group per space per chunk,
//!   each converge with full images; the chain verifies either way;
//! - retry and the dead letter: a chunk that cannot get its lock fails 5
//!   times and the cursor is `dead`, naming the error; a run again finishes;
//! - the render: a field made required with no fill names `--fill`; a
//!   mapping over a missing field, or of the wrong type, is a plan error; a
//!   stray fill is refused; a fill shows in the receipt and the digest;
//! - backfill functions (B6): called once per chunk with exactly the
//!   secrets and hosts the plan declares (Q14), its values written; a
//!   function the version lacks, or a host it does not declare, is a plan
//!   error; a function that calls out is marked not reproducible.
//!
//! A regression looks like a backfill that starts over after a kill, a
//! tenant serving a half-filled column as required, a summary written
//! twice, or a function reaching a host the plan did not show.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ordo_commandlog::{BackfillAudit, CommandGroup};
use ordo_conformance::Pg;
use ordo_evolution::backfill::{
    Backfill, BackfillFunctions, BackfillRefusal, BackfillSettings, FunctionChunk, FunctionFailure,
};
use ordo_evolution::evolve::{self, EvolveRefusal, StepContext, StepRun};
use ordo_evolution::schema_apply::{self as sa, Choices, Program};
use ordo_evolution::versions::Versions;
use ordo_exec::{Pool, PoolConfig};
use serde_json::{json, Value};

const OWNER: &str = "deployment-owner:ada";

fn v1() -> String {
    "domain notes @ 1.0.0\n\nentity note {\n  title: text\n  body: text?\n}\n\n\
     op allNotes unbounded =\n  note[title]\n"
        .into()
}

/// v1 with `heading`, a new required field with no default: B2.
fn v2() -> String {
    "domain notes @ 1.1.0\n\nentity note {\n  title: text\n  body: text?\n  heading: text\n}\n\n\
     op allNotes unbounded =\n  note[title, heading]\n"
        .into()
}

/// v2 with a function that may reach one host and one secret.
fn v2_fn() -> String {
    "domain notes @ 1.1.0\n\nentity note {\n  title: text\n  body: text?\n  heading: text\n}\n\n\
     op allNotes unbounded =\n  note[title, heading]\n\n\
     secret apiKey\n\n\
     function headline in notes {\n  call() -> json\n  code \"fn/headline.js\"\n  \
     egress api.example.com\n  secrets apiKey\n}\n"
        .into()
}

fn cfg(db: &str) -> PoolConfig {
    PoolConfig {
        db: db.into(),
        size: 4,
        ..PoolConfig::from_env()
    }
}

async fn empty(stem: &str) -> (Pg, Pool) {
    let pg = Pg::scoped(stem);
    pg.exec("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .expect("reset");
    let pool = Pool::connect(cfg(&pg.db)).await.expect("a pool");
    (pg, pool)
}

/// Store a version in the registry, as `ordo apply --no-activate` leaves
/// it. Each function gets a code hash, as the apply gives it.
async fn store(pool: &Pool, source: &str) -> Program {
    let mut p = Program::compile(source).expect("compiles");
    if let Some(fs) = p.doc["functions"].as_array_mut() {
        for f in fs {
            f["code_hash"] = json!("sha256:headline");
        }
    }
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

fn fills(spec: &str, images: &str) -> Choices {
    evolve::typed_options("", spec, images, "").expect("options parse")
}

/// A registry with v1 and `next` stored, the step stored with `choices`,
/// and a tenant database on v1 holding 150 notes in `acme` and 100 in
/// `beta`, ids `n000` up.
async fn setup(
    stem: &str,
    next: &str,
    choices: &Choices,
) -> (Pg, Pool, Pg, Pool, evolve::StoredPlan) {
    let (reg_pg, registry) = empty(&format!("{stem}_reg")).await;
    let (tenant_pg, tenant) = empty(&format!("{stem}_tenant")).await;
    let first = store(&registry, &v1()).await;
    store(&registry, next).await;
    let done = evolve::evolve(&registry, "1.0.0", "1.1.0", choices, None, OWNER, 1)
        .await
        .expect("the step stores");
    let (_, created) = sa::apply(&tenant, &first, "test", "test").await;
    assert!(
        matches!(created, Ok(sa::Applied::Created(_))),
        "{created:?}"
    );
    tenant_pg
        .exec(
            "INSERT INTO note (\"$space\", id, rev, title) \
             SELECT 'acme', 'n' || lpad(i::text, 3, '0'), 1, 'acme ' || i FROM generate_series(0, 149) i; \
             INSERT INTO note (\"$space\", id, rev, title) \
             SELECT 'beta', 'n' || lpad(i::text, 3, '0'), 1, 'beta ' || i FROM generate_series(0, 99) i",
        )
        .expect("rows");
    (reg_pg, registry, tenant_pg, tenant, done.plan)
}

fn settings(chunk_rows: u32, budget: Option<u32>) -> StepContext {
    StepContext {
        settings: BackfillSettings {
            chunk_rows,
            budget,
            ..BackfillSettings::default()
        },
        functions: None,
        keys: None,
        fence: None,
        fences: Vec::new(),
        ..StepContext::default()
    }
}

/// The backfill groups in `space`'s chain, decoded, after checking the
/// whole chain links and hashes.
fn backfill_groups(pg: &Pg, space: &str) -> Vec<CommandGroup> {
    let rows = pg
        .query(&format!(
            "SELECT prev, hash, body FROM \"$commandlog\" WHERE space = '{space}' ORDER BY idx"
        ))
        .expect("the chain");
    let mut prev = ordo_commandlog::ChainHash::GENESIS;
    let mut out = Vec::new();
    for r in rows {
        let bytes = |i: usize| ordo_exec::commandlog::bytea_of(r[i].as_ref()).expect("bytea");
        let group = ordo_commandlog::decode_group(&bytes(2)).expect("a group decodes");
        assert_eq!(bytes(0), prev.0.to_vec(), "the chain links");
        let hash = ordo_commandlog::hash_group(prev, &group);
        assert_eq!(bytes(1), hash.0.to_vec(), "the stored hash recomputes");
        prev = hash;
        if group.backfill.is_some() {
            out.push(group);
        }
    }
    out
}

fn recorded(pg: &Pg) -> String {
    one(
        pg,
        "SELECT to_version FROM \"$migrations\" WHERE phase <> 'failed' ORDER BY seq DESC LIMIT 1",
    )
}

/// **A backfill killed midway resumes from its cursor** (10b's "done
/// when"). One chunk commits, the next is killed while it waits on a row
/// lock, and the run after fills only the 150 rows left. Through it all
/// the database serves 1.0.0 and reads the old shape right; after it, the
/// field is required, every row holds its title, and each space's chain
/// holds one summarised record.
#[tokio::test(flavor = "multi_thread")]
async fn a_backfill_killed_midway_resumes_from_its_cursor() {
    let choices = fills("note.heading=title", "");
    let (_rpg, registry, tpg, tenant, plan) = setup("ordo_backfill_kill", &v2(), &choices).await;

    // Part 1: one chunk, then the budget stops it.
    let ran = evolve::run_step_with(
        &registry,
        &tenant,
        "acme-db",
        &plan,
        OWNER,
        &settings(100, Some(1)),
    )
    .await
    .expect("the first chunk runs");
    assert!(matches!(ran, StepRun::Backfilling { .. }), "{ran:?}");
    assert_eq!(recorded(&tpg), "1.0.0", "the database still serves 1.0.0");
    assert_eq!(
        one(&tpg, "SELECT count(*) FROM note WHERE heading IS NOT NULL"),
        "100"
    );
    assert_eq!(
        one(&tpg, "SELECT is_nullable FROM information_schema.columns WHERE table_name = 'note' AND column_name = 'heading'"),
        "YES",
        "the column is not required while it fills"
    );
    // The old shape reads as it did.
    assert_eq!(
        one(&tpg, "SELECT count(*) FROM note WHERE title IS NOT NULL"),
        "250"
    );
    assert_eq!(
        one(
            &tpg,
            "SELECT cursor_space || '/' || cursor_id || ' ' || rows_done FROM \"$backfills\""
        ),
        "acme/n099 100"
    );

    // Part 2: kill the next chunk while it waits on a row it must fill.
    let holder = Pool::connect(cfg(&tpg.db)).await.expect("a second pool");
    let held = holder.begin().await.expect("a transaction");
    held.rows("SELECT 1 FROM note WHERE \"$space\" = 'acme' AND id = 'n120' FOR UPDATE")
        .await
        .expect("the row is held");
    let (r, t) = (registry.clone(), tenant.clone());
    let p = plan.clone();
    let worker = tokio::spawn(async move {
        evolve::run_step_with(&r, &t, "acme-db", &p, OWNER, &settings(100, None)).await
    });
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!worker.is_finished(), "the chunk waits on the held row");
    worker.abort();
    let _ = worker.await;
    held.rollback().await.expect("released");
    assert_eq!(
        one(&tpg, "SELECT rows_done FROM \"$backfills\""),
        "100",
        "the killed chunk committed nothing"
    );
    assert_eq!(recorded(&tpg), "1.0.0");

    // Part 3: the run after resumes. The killed chunk's backend may hold the
    // backfill lock for a moment after its client went; a busy answer is
    // retried, as a person would.
    let mut tries = 0;
    let ran = loop {
        match evolve::run_step_with(
            &registry,
            &tenant,
            "acme-db",
            &plan,
            OWNER,
            &settings(100, None),
        )
        .await
        {
            Err(EvolveRefusal::Run {
                class: "backfill_busy",
                ..
            }) if tries < 20 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            other => break other.expect("the step finishes"),
        }
    };
    let StepRun::Ran { backfills, .. } = &ran else {
        panic!("{ran:?}")
    };
    assert_eq!(
        backfills[0]["progress"]["rowsThisRun"], 150,
        "it filled what was left, not all 250 again: {backfills:?}"
    );
    assert_eq!(backfills[0]["verified"]["rows"], 250);
    assert_eq!(recorded(&tpg), "1.1.0");
    assert_eq!(
        one(
            &tpg,
            "SELECT count(*) FROM note WHERE heading IS DISTINCT FROM title"
        ),
        "0"
    );
    assert_eq!(
        one(&tpg, "SELECT is_nullable FROM information_schema.columns WHERE table_name = 'note' AND column_name = 'heading'"),
        "NO",
        "the field is required once verified"
    );
    // One summarised record per space, attesting its own rows.
    for (space, rows) in [("acme", 150u64), ("beta", 100)] {
        let groups = backfill_groups(&tpg, space);
        assert_eq!(groups.len(), 1, "{space}: one record");
        let g = &groups[0];
        assert!(g.commands.is_empty());
        assert_eq!(g.actor.to_string(), "system:backfill");
        let rec = g.backfill.as_ref().unwrap();
        assert_eq!(rec.kind, BackfillAudit::Summarised);
        assert_eq!(rec.rows, rows);
        assert_eq!(
            (
                rec.entity.as_str(),
                rec.field.as_str(),
                rec.mapping.as_str()
            ),
            ("note", "heading", "title")
        );
        assert_eq!(rec.step, plan.digest);
    }
    // Running the step again changes nothing and writes no second record.
    let again = evolve::run_step_with(
        &registry,
        &tenant,
        "acme-db",
        &plan,
        OWNER,
        &settings(100, None),
    )
    .await
    .expect("runs again");
    assert_eq!(again, StepRun::Current);
    assert_eq!(backfill_groups(&tpg, "acme").len(), 1);
}

/// **Full images on request** (B3's option): one group per space per
/// chunk, each converge with the row's before and after images, and no
/// summary.
#[tokio::test(flavor = "multi_thread")]
async fn images_write_a_group_per_space_per_chunk() {
    let choices = fills("note.heading=title", "note.heading");
    let (_rpg, registry, tpg, tenant, plan) = setup("ordo_backfill_images", &v2(), &choices).await;
    let ran = evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &settings(100, None))
        .await
        .expect("runs");
    assert!(matches!(ran, StepRun::Ran { .. }), "{ran:?}");
    // Chunks: acme 0-99 | acme 100-149 + beta 0-49 | beta 50-99.
    let acme = backfill_groups(&tpg, "acme");
    let beta = backfill_groups(&tpg, "beta");
    assert_eq!((acme.len(), beta.len()), (2, 2));
    let total: usize = acme.iter().chain(&beta).map(|g| g.commands.len()).sum();
    assert_eq!(total, 250);
    for g in acme.iter().chain(&beta) {
        let rec = g.backfill.as_ref().unwrap();
        assert_eq!(rec.kind, BackfillAudit::Images);
        assert_eq!(rec.rows as usize, g.commands.len());
        let c = &g.commands[0];
        let before = c.before.as_ref().unwrap();
        let after = c.after.as_ref().unwrap();
        assert_eq!(before.get("heading"), Some(&ordo_commandlog::Value::Null));
        assert_eq!(
            after.get("heading"),
            after.get("title"),
            "after holds the mapping"
        );
        assert_eq!(
            before.get("title"),
            after.get("title"),
            "a full image of the row"
        );
    }
}

/// **`ordo revert` of a backfill group is refused by name**
/// (`plan-schema-evolution.md` §7.2, increment 10b). An image group would
/// write the values from before the migration into one chunk of rows; a
/// summary holds no images at all. Both answer `unrevertable_backfill`,
/// naming the step and the field and what undoes a migration, and no row
/// changes.
#[tokio::test(flavor = "multi_thread")]
async fn a_revert_of_a_backfill_group_is_refused_by_name() {
    use ordo_exec::undo;
    for (stem, images) in [
        ("ordo_backfill_revert_images", "note.heading"),
        ("ordo_backfill_revert_summary", ""),
    ] {
        let choices = fills("note.heading=title", images);
        let (_rpg, registry, tpg, tenant, plan) = setup(stem, &v2(), &choices).await;
        let ran =
            evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &settings(100, None))
                .await
                .expect("runs");
        assert!(matches!(ran, StepRun::Ran { .. }), "{ran:?}");
        let schema = Program::compile(&v2()).expect("compiles").schema;
        let g = backfill_groups(&tpg, "acme").remove(0);
        let rec = g.backfill.clone().unwrap();
        let before = one(&tpg, "SELECT count(*) FROM note WHERE heading = title");
        for dry in [true, false] {
            let e = if dry {
                undo::plan_revert(
                    &tenant,
                    &schema,
                    None,
                    &rec.space,
                    &g.correlation,
                    "dev:ada",
                    ordo_commandlog::Timestamp(9),
                )
                .await
                .map(|_| ())
            } else {
                undo::revert(
                    &tenant,
                    &schema,
                    None,
                    None,
                    None,
                    &rec.space,
                    &g.correlation,
                    "dev:ada",
                    ordo_commandlog::Timestamp(9),
                )
                .await
                .map(|_| ())
            }
            .unwrap_err()
            .to_string();
            assert!(e.starts_with("unrevertable_backfill: "), "{stem}: {e}");
            for want in [
                plan.digest.as_str(),
                "`note.heading`",
                "ordo evolve",
                "--revert",
            ] {
                assert!(e.contains(want), "{stem} {want}: {e}");
            }
        }
        assert_eq!(
            one(&tpg, "SELECT count(*) FROM note WHERE heading = title"),
            before,
            "{stem}: no row changed"
        );
        assert_eq!(
            backfill_groups(&tpg, "acme").len(),
            if images.is_empty() { 1 } else { 2 }
        );
    }
}

/// **Verify catches a value changed after its chunk**, names the space,
/// and makes nothing required.
#[tokio::test(flavor = "multi_thread")]
async fn verify_refuses_a_value_changed_after_its_chunk() {
    let choices = fills("note.heading=title", "");
    let (_rpg, registry, tpg, tenant, plan) = setup("ordo_backfill_verify", &v2(), &choices).await;
    // Fill everything, stopping before verify: the budget is the chunks.
    let ran = evolve::run_step_with(
        &registry,
        &tenant,
        "db",
        &plan,
        OWNER,
        &settings(250, Some(1)),
    )
    .await
    .expect("fills");
    assert!(matches!(ran, StepRun::Backfilling { .. }), "{ran:?}");
    tpg.exec("UPDATE note SET heading = 'changed' WHERE \"$space\" = 'beta' AND id = 'n007'")
        .expect("a write behind the cursor");
    let err = evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &settings(250, None))
        .await
        .expect_err("verify refuses");
    let text = err.to_string();
    assert!(text.contains("backfill_verify_failed"), "{text}");
    assert!(text.contains("beta/n007"), "names the first row: {text}");
    assert_eq!(recorded(&tpg), "1.0.0");
    assert_eq!(
        one(&tpg, "SELECT is_nullable FROM information_schema.columns WHERE table_name = 'note' AND column_name = 'heading'"),
        "YES"
    );
    assert!(
        backfill_groups(&tpg, "beta").is_empty(),
        "no record of a failed backfill"
    );
}

/// **5 failed chunks mark the cursor dead**, naming the last error; a run
/// again retries from the cursor and finishes.
#[tokio::test(flavor = "multi_thread")]
async fn five_failed_chunks_mark_the_cursor_dead_and_a_run_again_finishes() {
    let choices = fills("note.heading=title", "");
    let (_rpg, registry, tpg, tenant, plan) = setup("ordo_backfill_dead", &v2(), &choices).await;
    // The expand and a first chunk, then a row of the next chunk held.
    evolve::run_step_with(
        &registry,
        &tenant,
        "db",
        &plan,
        OWNER,
        &settings(100, Some(1)),
    )
    .await
    .expect("one chunk");
    let holder = Pool::connect(cfg(&tpg.db)).await.expect("a second pool");
    let held = holder.begin().await.expect("a transaction");
    held.rows("SELECT 1 FROM note WHERE \"$space\" = 'acme' AND id = 'n100' FOR UPDATE")
        .await
        .expect("a row of the next chunk is held");
    let quick = StepContext {
        settings: BackfillSettings {
            chunk_rows: 100,
            chunk_timeout: Duration::from_millis(200),
            ..BackfillSettings::default()
        },
        functions: None,
        keys: None,
        fence: None,
        fences: Vec::new(),
        ..StepContext::default()
    };
    let err = evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &quick)
        .await
        .expect_err("every chunk times out");
    let text = err.to_string();
    assert!(text.contains("backfill_dead"), "{text}");
    assert!(text.contains("5 chunks"), "{text}");
    assert!(text.contains("timeout"), "names the error: {text}");
    assert!(
        text.contains("ordo evolve --from <version> --to <version> --run")
            && text.contains("backfill.chunk_timeout"),
        "names the setting and the run again: {text}"
    );
    assert_eq!(
        one(&tpg, "SELECT state || ' ' || attempts FROM \"$backfills\""),
        "dead 5"
    );
    assert_eq!(
        one(&tpg, "SELECT rows_done FROM \"$backfills\""),
        "100",
        "the cursor stayed"
    );
    assert_eq!(recorded(&tpg), "1.0.0");
    held.rollback().await.expect("released");
    let ran = evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &settings(100, None))
        .await
        .expect("a run again finishes");
    assert!(matches!(ran, StepRun::Ran { .. }), "{ran:?}");
    assert_eq!(one(&tpg, "SELECT state FROM \"$backfills\""), "done");
}

/// **The render refuses what a backfill cannot do**, each naming its fix,
/// and stores nothing.
#[tokio::test(flavor = "multi_thread")]
async fn the_render_refuses_a_fill_it_cannot_run() {
    let (_pg, pool) = empty("ordo_backfill_render").await;
    store(&pool, &v1()).await;
    store(&pool, &v2()).await;
    let render = |c: Choices| {
        let pool = pool.clone();
        async move { evolve::render(&pool, "1.0.0", "1.1.0", &c).await }
    };
    // No fill: the field cannot be required, and the fix is `--fill`.
    let err = render(Choices::default()).await.expect_err("no fill");
    assert!(err.to_string().contains("--fill note.heading="), "{err}");
    // A field the mapping names that is not there.
    let err = render(fills("note.heading=titel", ""))
        .await
        .expect_err("unknown field");
    assert!(err.to_string().contains("mapping_unknown_field"), "{err}");
    // A value of the wrong type for the column: text into an int.
    {
        let (_pg, pool) = empty("ordo_backfill_render_type").await;
        store(&pool, &v1()).await;
        store(&pool, &v2().replace("heading: text", "heading: int")).await;
        let err = evolve::render(&pool, "1.0.0", "1.1.0", &fills("note.heading=title", ""))
            .await
            .expect_err("wrong type");
        assert!(err.to_string().contains("mapping_invalid"), "{err}");
        assert!(err.to_string().contains("bigint"), "names the type: {err}");
        evolve::render(&pool, "1.0.0", "1.1.0", &fills("note.heading=1 + 2", ""))
            .await
            .expect("an int is an int");
    }
    // A fill for a field the step does not make required.
    let err = render(fills("note.heading=title;note.title=body", ""))
        .await
        .expect_err("stray fill");
    assert!(matches!(err, EvolveRefusal::Options(_)), "{err:?}");
    // A function v2 does not declare.
    let err = render(fills("note.heading=fn headline", ""))
        .await
        .expect_err("no function");
    assert!(
        err.to_string().contains("backfill_function_invalid"),
        "{err}"
    );

    // A fill renders into the receipt, and so into the digest.
    let ok = render(fills("note.heading=title", ""))
        .await
        .expect("renders");
    let b = &ok.receipt["backfills"][0];
    assert_eq!(b["mapping"], "title");
    assert_eq!(b["sql"], "\"title\"");
    assert_eq!(b["audit"], "summarised");
    assert_eq!(b["reproducible"], true);
    assert!(b["oldValues"].as_str().unwrap().contains("backup"));
    assert_eq!(
        ok.receipt["after"][0],
        "ALTER TABLE \"note\" ALTER COLUMN \"heading\" SET NOT NULL;"
    );
    let other = render(fills("note.heading=body", ""))
        .await
        .expect("renders");
    assert_ne!(ok.digest, other.digest, "the mapping is in the digest");
    // The options round-trip through `$plans`.
    let stored = evolve::options_text(&fills("note.heading=title", "note.heading"));
    assert_eq!(
        evolve::parse_options(&stored).unwrap(),
        fills("note.heading=title", "note.heading")
    );
}

/// The function runner a test gives: it answers each row's title upper
/// cased, and keeps what it was handed.
#[derive(Default)]
struct Upper {
    calls: Mutex<Vec<FunctionChunk>>,
}

#[async_trait::async_trait]
impl BackfillFunctions for Upper {
    async fn call(&self, chunk: FunctionChunk) -> Result<Value, FunctionFailure> {
        let values: Vec<Value> = chunk.input["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| json!(r["title"].as_str().unwrap_or_default().to_uppercase()))
            .collect();
        self.calls.lock().unwrap().push(chunk);
        Ok(json!({ "values": values }))
    }
}

/// **Backfill functions (B6, Q14)**: called once per chunk per space, with
/// exactly the declared secrets and hosts; a host the function does not
/// declare is a plan error; a function that calls out is not reproducible.
#[tokio::test(flavor = "multi_thread")]
async fn a_backfill_function_runs_per_chunk_with_only_what_the_plan_declares() {
    let (_pg, pool) = empty("ordo_backfill_fn_render").await;
    store(&pool, &v1()).await;
    store(&pool, &v2_fn()).await;
    let err = evolve::render(
        &pool,
        "1.0.0",
        "1.1.0",
        &fills("note.heading=fn headline hosts evil.example.com", ""),
    )
    .await
    .expect_err("a host the function does not declare");
    assert!(err.to_string().contains("evil.example.com"), "{err}");
    let err = evolve::render(
        &pool,
        "1.0.0",
        "1.1.0",
        &fills("note.heading=fn headline secrets other", ""),
    )
    .await
    .expect_err("a secret the function does not declare");
    assert!(err.to_string().contains("other"), "{err}");

    let choices = fills(
        "note.heading=fn headline secrets apiKey hosts api.example.com",
        "",
    );
    let (_rpg, registry, tpg, tenant, plan) = setup("ordo_backfill_fn", &v2_fn(), &choices).await;
    let receipt: Value = serde_json::from_str(&plan.receipt).unwrap();
    let b = &receipt["backfills"][0];
    assert_eq!(b["function"]["name"], "headline");
    assert_eq!(b["function"]["codeHash"], "sha256:headline");
    assert_eq!(b["function"]["hosts"], json!(["api.example.com"]));
    assert_eq!(
        b["reproducible"], false,
        "it calls out, so staging may differ"
    );
    assert!(b["sql"].is_null());

    // Without a runner the step refuses, naming why, and changes no row.
    let err = evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &settings(100, None))
        .await
        .expect_err("no runner");
    assert!(
        err.to_string().contains("runs no backend functions"),
        "{err}"
    );

    let upper = Arc::new(Upper::default());
    let ctx = StepContext {
        settings: BackfillSettings {
            chunk_rows: 100,
            ..BackfillSettings::default()
        },
        functions: Some(upper.clone()),
        keys: None,
        fence: None,
        fences: Vec::new(),
        ..StepContext::default()
    };
    let ran = evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &ctx)
        .await
        .expect("runs");
    assert!(matches!(ran, StepRun::Ran { .. }), "{ran:?}");
    assert_eq!(
        one(
            &tpg,
            "SELECT heading FROM note WHERE \"$space\" = 'beta' AND id = 'n007'"
        ),
        "BETA 7"
    );
    assert_eq!(
        one(
            &tpg,
            "SELECT count(*) FROM note WHERE heading IS DISTINCT FROM upper(title)"
        ),
        "0"
    );
    let calls = upper.calls.lock().unwrap();
    // Chunks: acme 100 | acme 50 + beta 50 | beta 50: one call per space.
    assert_eq!(calls.len(), 4, "once per chunk per space");
    for c in calls.iter() {
        assert_eq!(c.secrets, vec!["apiKey".to_string()]);
        assert_eq!(c.hosts, vec!["api.example.com".to_string()]);
        assert_eq!((c.version.as_str(), c.name.as_str()), ("1.1.0", "headline"));
    }
    let rec = backfill_groups(&tpg, "acme")[0].backfill.clone().unwrap();
    assert_eq!(
        rec.mapping,
        "fn headline secrets apiKey hosts api.example.com"
    );
}

/// **The worker alone**: a backfill already `done` does nothing on a run
/// again, and a second worker on the same database is told it is busy.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_worker_is_busy_and_a_done_backfill_does_nothing() {
    let choices = fills("note.heading=title", "");
    let (_rpg, registry, tpg, tenant, plan) = setup("ordo_backfill_worker", &v2(), &choices).await;
    // The expand alone, by running one chunk.
    evolve::run_step_with(
        &registry,
        &tenant,
        "db",
        &plan,
        OWNER,
        &settings(10, Some(1)),
    )
    .await
    .expect("one chunk");
    let program = Program::compile(&v2()).unwrap();
    let triaged = {
        let live = ordo_exec::migrate::live_shape(&tenant, tenant.schema())
            .await
            .unwrap();
        let changes = ordo_schema::diff_with(&live, None, None, &program.schema);
        let assessed = sa::assess_with(&tenant, &program.schema, &live, changes, &choices).await;
        sa::triage_counted(
            &program.schema,
            &live,
            &assessed,
            &choices,
            "1.1.0",
            &Default::default(),
        )
        .unwrap()
    };
    let step = triaged.backfills[0].clone();
    let s = BackfillSettings::default();
    let w = Backfill {
        pool: &tenant,
        step: &plan.digest,
        version: "1.1.0",
        fill: &step,
        entity: program.schema.native("note").unwrap(),
        settings: &s,
        functions: None,
        keys: None,
        space: None,
    };
    // Another worker holds the lock.
    let holder = Pool::connect(cfg(&tpg.db)).await.expect("a second pool");
    let held = holder.begin().await.unwrap();
    held.rows(&format!(
        "SELECT pg_advisory_xact_lock({}, hashtext('note/heading'))",
        ordo_evolution::backfill::BACKFILL_LOCK_NS
    ))
    .await
    .unwrap();
    assert_eq!(w.run().await.unwrap_err(), BackfillRefusal::Busy);
    held.rollback().await.unwrap();
    let p = w.run().await.expect("runs");
    assert!(p.ended);
    assert_eq!(p.rows_done, 250);
    w.verify_and_close().await.expect("verifies");
    let again = w.run().await.expect("runs again");
    assert_eq!((again.state.as_str(), again.rows_this_run), ("done", 0));
    assert!(w.verify_and_close().await.unwrap().already);
}

/// **A `$backfills` made before its `space` column keeps its walk**
/// (board task `evolution-3-refusals-still-in-place`, ask 2): a walk
/// stopped by the release before, its table keyed by `(step, entity,
/// field)`, is changed in place on the next run. Its row is the walk of
/// the whole table (`space` `''`), and it resumes from its cursor: no row
/// is filled twice, and verify passes.
#[tokio::test(flavor = "multi_thread")]
async fn a_backfill_row_made_before_the_space_column_resumes_after_the_upgrade() {
    let choices = fills("note.heading=title", "");
    let (_rpg, registry, tpg, tenant, plan) = setup("ordo_backfill_upgrade", &v2(), &choices).await;
    // One chunk of 50, as the release before would have left it.
    evolve::run_step_with(
        &registry,
        &tenant,
        "db",
        &plan,
        OWNER,
        &settings(50, Some(1)),
    )
    .await
    .expect("one chunk");
    // The table as that release made it.
    tpg.exec(
        "DROP INDEX \"$backfills_key\"; \
         ALTER TABLE \"$backfills\" DROP COLUMN \"space\"; \
         ALTER TABLE \"$backfills\" ADD PRIMARY KEY (\"step\", \"entity\", \"field\")",
    )
    .expect("the old shape");
    assert_eq!(
        one(
            &tpg,
            "SELECT rows_done || ' ' || cursor_id FROM \"$backfills\""
        ),
        "50 n049"
    );

    let done = evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &settings(50, None))
        .await
        .expect("resumes and finishes");
    assert!(matches!(done, StepRun::Ran { .. }), "{done:?}");
    assert_eq!(
        one(
            &tpg,
            "SELECT count(*) || ' ' || min(space) || ' ' || min(state) || ' ' || min(rows_done) \
             FROM \"$backfills\""
        ),
        "1  done 250",
        "the one row, the whole table's, carried on to the end"
    );
    assert_eq!(
        one(
            &tpg,
            "SELECT count(*) FROM pg_constraint WHERE conname = '$backfills_pkey'"
        ),
        "0"
    );
    assert_eq!(
        one(&tpg, "SELECT to_regclass('\"$backfills_key\"') IS NOT NULL"),
        "t"
    );
    assert_eq!(
        one(
            &tpg,
            "SELECT count(*) FROM note WHERE heading IS DISTINCT FROM title"
        ),
        "0"
    );
}

// ── failing rows (owner ruling 2026-11-30, asks 2 to 4) ─────────────────

type Answerer = dyn Fn(&FunctionChunk, usize) -> Result<Value, FunctionFailure> + Send + Sync;

/// A runner a test scripts: `answer` is given each call and its number
/// (from 1), and every call is kept.
struct Script {
    calls: Mutex<Vec<FunctionChunk>>,
    answer: Box<Answerer>,
}

impl Script {
    fn new(
        answer: impl Fn(&FunctionChunk, usize) -> Result<Value, FunctionFailure> + Send + Sync + 'static,
    ) -> Arc<Script> {
        Arc::new(Script {
            calls: Mutex::new(Vec::new()),
            answer: Box::new(answer),
        })
    }

    /// Each call's rows, as `space/id`.
    fn rows(&self) -> Vec<Vec<String>> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|c| {
                c.input["rows"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| format!("{}/{}", c.space, r["id"].as_str().unwrap()))
                    .collect()
            })
            .collect()
    }
}

#[async_trait::async_trait]
impl BackfillFunctions for Script {
    async fn call(&self, chunk: FunctionChunk) -> Result<Value, FunctionFailure> {
        let n = {
            let mut calls = self.calls.lock().unwrap();
            calls.push(chunk.clone());
            calls.len()
        };
        (self.answer)(&chunk, n)
    }
}

fn titles(c: &FunctionChunk) -> Vec<String> {
    c.input["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["title"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn threw() -> FunctionFailure {
    FunctionFailure::Failed {
        class: "threw".into(),
        // A function's own message may hold a value: the list never keeps it.
        message: "Error: cannot headline secret-value".into(),
    }
}

fn with(functions: Arc<Script>, s: BackfillSettings) -> StepContext {
    StepContext {
        settings: s,
        functions: Some(functions),
        keys: None,
        fence: None,
        fences: Vec::new(),
        ..StepContext::default()
    }
}

fn quick(chunk_rows: u32) -> BackfillSettings {
    BackfillSettings {
        chunk_rows,
        function_backoff: Duration::ZERO,
        ..BackfillSettings::default()
    }
}

/// The list as the database holds it: `space/row class outcome`.
fn the_list(pg: &Pg) -> Vec<String> {
    pg.query(
        "SELECT space || '/' || row_id || ' ' || class || ' ' || outcome \
         FROM \"$backfill_failures\" ORDER BY space, row_id",
    )
    .expect("the list")
    .into_iter()
    .filter_map(|r| r.first().cloned().flatten())
    .collect()
}

fn nullable(pg: &Pg) -> String {
    one(
        pg,
        "SELECT is_nullable FROM information_schema.columns WHERE table_name = 'note' \
         AND column_name = 'heading'",
    )
}

/// **A row the function fails on is listed, and the fill goes on** (ask
/// 2). A throw is narrowed to its row; a null and a wrong type are known
/// per row before any write. The step does not finish while the list holds
/// a row, naming the list and the run again. A throw is never asked again,
/// and no chunk is called 5 times. A run again, after the rows are fixed,
/// calls only those rows and finishes.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_row_is_listed_the_fill_goes_on_and_a_run_again_retries_only_it() {
    let choices = fills("note.heading=fn headline", "");
    let (_rpg, registry, tpg, tenant, plan) =
        setup("ordo_backfill_listed", &v2_fn(), &choices).await;
    let script = Script::new(|c, _| {
        let t = titles(c);
        if t.iter().any(|t| t == "acme 7" || t == "beta 3") {
            return Err(threw());
        }
        let values: Vec<Value> = t
            .iter()
            .map(|t| match t.as_str() {
                "acme 11" => Value::Null,
                "acme 12" => json!(42),
                t => json!(t.to_uppercase()),
            })
            .collect();
        Ok(json!({ "values": values }))
    });
    let ctx = with(script.clone(), quick(100));
    let err = evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &ctx)
        .await
        .expect_err("rows are listed");
    let text = err.to_string();
    assert!(text.contains("backfill_rows_listed"), "{text}");
    assert!(text.contains("4 row(s)"), "{text}");
    assert!(
        text.contains("ordo evolve --failures") && text.contains("run the step again"),
        "names the list and the run again: {text}"
    );
    assert!(text.contains("fn headline else <expression>"), "{text}");
    assert_eq!(
        the_list(&tpg),
        [
            "acme/n007 threw listed",
            "acme/n011 null listed",
            "acme/n012 wrong_type listed",
            "beta/n003 threw listed",
        ]
    );
    // Never a value, nor the function's own message.
    let reasons = one(
        &tpg,
        "SELECT string_agg(reason, ' | ') FROM \"$backfill_failures\"",
    );
    assert!(!reasons.contains("secret-value"), "{reasons}");
    assert!(
        !reasons.contains("acme 7") && !reasons.contains("42"),
        "{reasons}"
    );
    assert!(reasons.contains("ordo fn runs headline"), "{reasons}");
    assert!(reasons.contains("takes a string"), "{reasons}");
    // Every other row is filled; the field is not required; 1.0.0 is served.
    assert_eq!(
        one(&tpg, "SELECT count(*) FROM note WHERE heading IS NULL"),
        "4"
    );
    assert_eq!(
        one(
            &tpg,
            "SELECT count(*) FROM note WHERE heading = upper(title)"
        ),
        "246"
    );
    assert_eq!(nullable(&tpg), "YES");
    assert_eq!(recorded(&tpg), "1.0.0");
    assert_eq!(one(&tpg, "SELECT state FROM \"$backfills\""), "listed");
    // A chunk with no failing row is called once: no retry of the chunk.
    let calls = script.rows();
    for r in ["beta/n050", "beta/n099", "acme/n120"] {
        assert_eq!(
            calls.iter().filter(|c| c.contains(&r.to_string())).count(),
            1,
            "{r} is called once"
        );
    }
    // A throw is narrowed to its row and that row is asked once.
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.as_slice() == ["acme/n007".to_string()])
            .count(),
        1
    );
    // The list through the door's reader.
    let read = ordo_evolution::backfill::failures(&tenant, Some("beta"), 100)
        .await
        .expect("reads");
    assert_eq!(read.len(), 1);
    assert_eq!(
        (read[0].row.as_str(), read[0].class.as_str()),
        ("n003", "threw")
    );

    // The rows fixed, a run again calls only them, and the step finishes.
    tpg.exec(
        "UPDATE note SET title = 'fixed ' || id WHERE (\"$space\", id) IN \
         (('acme', 'n007'), ('acme', 'n011'), ('acme', 'n012'), ('beta', 'n003'))",
    )
    .expect("fixed");
    script.calls.lock().unwrap().clear();
    let ran = evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &ctx)
        .await
        .expect("finishes");
    assert!(matches!(ran, StepRun::Ran { .. }), "{ran:?}");
    let mut again: Vec<String> = script.rows().concat();
    again.sort();
    assert_eq!(again, ["acme/n007", "acme/n011", "acme/n012", "beta/n003"]);
    assert!(the_list(&tpg).is_empty(), "a filled row is off the list");
    assert_eq!(nullable(&tpg), "NO");
    assert_eq!(recorded(&tpg), "1.1.0");
    assert_eq!(
        one(
            &tpg,
            "SELECT heading FROM note WHERE \"$space\" = 'acme' AND id = 'n011'"
        ),
        "FIXED N011"
    );
    assert_eq!(
        backfill_groups(&tpg, "acme").len(),
        1,
        "one record per space"
    );
}

/// **The fill stops at `backfill.max_failed_rows`** (ask 3): a function
/// that fails on every row lists that many and stops calling, and the
/// refusal names the setting.
#[tokio::test(flavor = "multi_thread")]
async fn a_fill_stops_at_max_failed_rows() {
    let choices = fills("note.heading=fn headline", "");
    let (_rpg, registry, tpg, tenant, plan) = setup("ordo_backfill_cap", &v2_fn(), &choices).await;
    let script = Script::new(|_, _| Err(threw()));
    let ctx = with(
        script.clone(),
        BackfillSettings {
            max_failed_rows: 5,
            ..quick(100)
        },
    );
    let err = evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &ctx)
        .await
        .expect_err("stops");
    let text = err.to_string();
    assert!(text.contains("backfill_rows_listed"), "{text}");
    assert!(
        text.contains("`backfill.max_failed_rows` (5)")
            && text.contains("ordo versions set backfill.max_failed_rows"),
        "{text}"
    );
    assert_eq!(the_list(&tpg).len(), 5);
    let calls = script.calls.lock().unwrap().len();
    assert!(calls < 20, "it stopped calling: {calls} calls");
    // No row of beta was reached.
    assert!(script
        .rows()
        .concat()
        .iter()
        .all(|r| r.starts_with("acme/")));
    assert_eq!(nullable(&tpg), "YES");
    // The default is 20, and the setting refuses 0 by name.
    assert_eq!(BackfillSettings::default().max_failed_rows, 20);
    let refused = ordo_evolution::backfill::check_setting("backfill.max_failed_rows", Some("0"))
        .expect_err("0 rows");
    assert!(
        refused.to_string().contains("ordo versions set"),
        "{refused}"
    );
    for (s, v) in [
        ("backfill.function_retries", "0"),
        ("backfill.function_backoff", "0"),
        ("backfill.function_backoff", "2s"),
    ] {
        ordo_evolution::backfill::check_setting(s, Some(v)).expect("takes it");
    }
}

/// **A transient failure is asked again with backoff** (ask 2): an outside
/// call that fails twice, then answers, fills every row. One that never
/// answers is asked `backfill.function_retries` + 1 times, its rows listed
/// as `outside_call`, never narrowed.
#[tokio::test(flavor = "multi_thread")]
async fn a_transient_failure_is_retried_with_backoff() {
    let choices = fills("note.heading=fn headline", "");
    let (_rpg, registry, tpg, tenant, plan) =
        setup("ordo_backfill_transient", &v2_fn(), &choices).await;
    let outside = || FunctionFailure::Transient {
        class: "outside_call".into(),
        message: "api.example.com: 503".into(),
    };
    let script = Script::new(move |c, n| {
        if n <= 2 {
            return Err(outside());
        }
        Ok(json!({ "values": titles(c).iter().map(|t| t.to_uppercase()).collect::<Vec<_>>() }))
    });
    let ran = evolve::run_step_with(
        &registry,
        &tenant,
        "db",
        &plan,
        OWNER,
        &with(script.clone(), quick(100)),
    )
    .await
    .expect("the third try answers");
    assert!(matches!(ran, StepRun::Ran { .. }), "{ran:?}");
    // 2 failed tries, then one call per chunk per space.
    assert_eq!(script.calls.lock().unwrap().len(), 2 + 4);
    assert!(the_list(&tpg).is_empty());

    // Never answering: 3 tries of the first call, its rows listed up to the
    // cap, and the fill stops.
    let (_rpg, registry, tpg, tenant, plan) =
        setup("ordo_backfill_transient_out", &v2_fn(), &choices).await;
    let script = Script::new(move |_, _| Err(outside()));
    let ctx = with(
        script.clone(),
        BackfillSettings {
            function_retries: 2,
            ..quick(100)
        },
    );
    let err = evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &ctx)
        .await
        .expect_err("listed");
    assert!(err.to_string().contains("backfill_rows_listed"), "{err}");
    assert_eq!(script.calls.lock().unwrap().len(), 3, "never narrowed");
    let list = the_list(&tpg);
    assert_eq!(list.len(), 20);
    assert!(
        list.iter().all(|l| l.ends_with("outside_call listed")),
        "{list:?}"
    );
    assert!(one(&tpg, "SELECT reason FROM \"$backfill_failures\" LIMIT 1").contains("3 time(s)"));
}

/// **A wrong-type answer is listed, never sent to the database** (defect
/// 2): it names what came and what the field takes, never the value, and
/// it is not a store error retried.
#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_type_answer_is_listed_by_row() {
    let v2_int = v2_fn().replace("heading: text", "heading: int");
    let choices = fills("note.heading=fn headline", "");
    let (_rpg, registry, tpg, tenant, plan) =
        setup("ordo_backfill_wrong_type", &v2_int, &choices).await;
    let script = Script::new(|c, _| {
        let values: Vec<Value> = titles(c)
            .iter()
            .map(|t| match t.as_str() {
                "acme 5" => json!("abc"),
                "acme 6" => json!(1.5),
                t => json!(t.len()),
            })
            .collect();
        Ok(json!({ "values": values }))
    });
    let err = evolve::run_step_with(
        &registry,
        &tenant,
        "db",
        &plan,
        OWNER,
        &with(script.clone(), quick(100)),
    )
    .await
    .expect_err("listed");
    assert!(err.to_string().contains("backfill_rows_listed"), "{err}");
    assert_eq!(
        the_list(&tpg),
        ["acme/n005 wrong_type listed", "acme/n006 wrong_type listed"]
    );
    let reason = one(
        &tpg,
        "SELECT reason FROM \"$backfill_failures\" WHERE row_id = 'n005'",
    );
    assert!(
        reason.contains("a string") && reason.contains("a whole number"),
        "{reason}"
    );
    assert!(!reason.contains("abc"), "{reason}");
    assert_eq!(
        script.calls.lock().unwrap().len(),
        4,
        "no chunk called twice"
    );
}

/// **A declared fallback fills the row the function fails on** (ask 2):
/// `else <expression>` is in the plan, its digest and the receipt; the
/// step finishes; the run's answer and the list name each row that took
/// it.
#[tokio::test(flavor = "multi_thread")]
async fn a_declared_fallback_fills_a_failing_row_and_says_so() {
    let (_pg, pool) = empty("ordo_backfill_fallback_render").await;
    store(&pool, &v1()).await;
    store(&pool, &v2_fn()).await;
    let plain = evolve::render(
        &pool,
        "1.0.0",
        "1.1.0",
        &fills("note.heading=fn headline", ""),
    )
    .await
    .expect("renders");
    let fell = evolve::render(
        &pool,
        "1.0.0",
        "1.1.0",
        &fills("note.heading=fn headline else title", ""),
    )
    .await
    .expect("renders");
    assert_ne!(plain.digest, fell.digest, "the fallback is in the digest");
    let b = &fell.receipt["backfills"][0];
    assert_eq!(b["function"]["fallback"], "title");
    assert_eq!(b["mapping"], "fn headline else title");
    assert!(plain.receipt["backfills"][0]["function"]["fallback"].is_null());
    // A fallback the database refuses is a plan error.
    let err = evolve::render(
        &pool,
        "1.0.0",
        "1.1.0",
        &fills("note.heading=fn headline else titel", ""),
    )
    .await
    .expect_err("no such field");
    assert!(err.to_string().contains("mapping_unknown_field"), "{err}");

    let choices = fills("note.heading=fn headline else title", "");
    let (_rpg, registry, tpg, tenant, plan) =
        setup("ordo_backfill_fallback", &v2_fn(), &choices).await;
    let script = Script::new(|c, _| {
        let t = titles(c);
        if t.iter().any(|t| t == "acme 7") {
            return Err(threw());
        }
        Ok(json!({ "values": t.iter().map(|t| t.to_uppercase()).collect::<Vec<_>>() }))
    });
    let ran = evolve::run_step_with(
        &registry,
        &tenant,
        "db",
        &plan,
        OWNER,
        &with(script, quick(100)),
    )
    .await
    .expect("finishes");
    let StepRun::Ran { backfills, .. } = &ran else {
        panic!("{ran:?}")
    };
    assert_eq!(
        backfills[0]["progress"]["fallbackRows"],
        json!([{ "space": "acme", "row": "n007", "class": "threw" }])
    );
    assert_eq!(
        one(
            &tpg,
            "SELECT heading FROM note WHERE \"$space\" = 'acme' AND id = 'n007'"
        ),
        "acme 7"
    );
    assert_eq!(the_list(&tpg), ["acme/n007 threw fallback"]);
    assert_eq!(nullable(&tpg), "NO");
}

/// **A row a write adds behind the cursor is filled by a run again**, with
/// no dual writes: verify names it, the walk starts over, and the next run
/// fills only what is empty.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_added_behind_the_cursor_is_filled_by_a_run_again() {
    let choices = fills("note.heading=title", "");
    let (_rpg, registry, tpg, tenant, plan) = setup("ordo_backfill_behind", &v2(), &choices).await;
    evolve::run_step_with(
        &registry,
        &tenant,
        "db",
        &plan,
        OWNER,
        &settings(100, Some(1)),
    )
    .await
    .expect("one chunk");
    tpg.exec("INSERT INTO note (\"$space\", id, rev, title) VALUES ('acme', 'm000', 1, 'late')")
        .expect("a row behind the cursor");
    let err = evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &settings(100, None))
        .await
        .expect_err("verify names it");
    let text = err.to_string();
    assert!(
        text.contains("backfill_verify_failed") && text.contains("acme/m000"),
        "{text}"
    );
    let ran = evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &settings(100, None))
        .await
        .expect("a run again finishes");
    assert!(matches!(ran, StepRun::Ran { .. }), "{ran:?}");
    assert_eq!(
        one(&tpg, "SELECT heading FROM note WHERE id = 'm000'"),
        "late"
    );
    assert_eq!(nullable(&tpg), "NO");
}

// ── sealed fields (ask 4) ───────────────────────────────────────────────

fn sealed_v1() -> String {
    "domain notes @ 1.0.0\n\nentity note {\n  title: text\n  token: text sealed\n}\n\n\
     op allNotes unbounded =\n  note[title]\n"
        .into()
}

/// sealed_v1 with `heading`, filled by a function that may call one host.
fn sealed_v2() -> String {
    "domain notes @ 1.1.0\n\nentity note {\n  title: text\n  token: text sealed\n  \
     heading: text\n}\n\nop allNotes unbounded =\n  note[title]\n\n\
     function headline in notes {\n  call() -> json\n  code \"fn/headline.js\"\n  \
     egress api.example.com\n}\n"
        .into()
}

/// v1 with `heading` sealed, filled by a function.
fn sealed_out_v2() -> String {
    "domain notes @ 1.1.0\n\nentity note {\n  title: text\n  body: text?\n  \
     heading: text sealed\n}\n\nop allNotes unbounded =\n  note[title]\n\n\
     function headline in notes {\n  call() -> json\n  code \"fn/headline.js\"\n}\n"
        .into()
}

/// **A sealed field reaches the function as a handle** (ask 4): each row's
/// `token` is `{"$sealed": n}` and the value is held beside the call, never
/// in its input. Without key custody the fill refuses, naming it, and
/// lists nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_sealed_field_reaches_a_backfill_function_as_a_handle() {
    use ordo_crypto::KeyProvider;
    let (reg_pg, registry) = empty("ordo_backfill_sealed_in_reg").await;
    let (tpg, tenant) = empty("ordo_backfill_sealed_in_tenant").await;
    let _keep = reg_pg;
    let first = store(&registry, &sealed_v1()).await;
    store(&registry, &sealed_v2()).await;
    let done = evolve::evolve(
        &registry,
        "1.0.0",
        "1.1.0",
        &fills("note.heading=fn headline hosts api.example.com", ""),
        None,
        OWNER,
        1,
    )
    .await
    .expect("the step stores");
    let (_, created) = sa::apply(&tenant, &first, "test", "test").await;
    assert!(
        matches!(created, Ok(sa::Applied::Created(_))),
        "{created:?}"
    );
    let keys: Arc<dyn KeyProvider> = Arc::new(ordo_crypto::TestProvider::new());
    for i in 0..30 {
        let space = if i < 20 { "acme" } else { "beta" };
        let id = format!("n{i:03}");
        let lease = keys
            .release(
                &ordo_crypto::SpaceId(space.into()),
                ordo_crypto::Purpose::Write,
                "test",
            )
            .unwrap();
        let sealed = keys
            .seal_at(
                &lease,
                "note",
                "token",
                ordo_crypto::Anchor::Row(&id),
                format!("tok-{space}-{i}").as_bytes(),
            )
            .unwrap();
        let hexed: String = sealed.iter().map(|b| format!("{b:02x}")).collect();
        tpg.exec(&format!(
            "INSERT INTO note (\"$space\", id, rev, title, token) \
             VALUES ('{space}', '{id}', 1, '{space} {i}', '\\x{hexed}'::bytea)"
        ))
        .expect("a sealed row");
    }
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let script = {
        let seen = seen.clone();
        Script::new(move |c, _| {
            assert!(
                !c.input.to_string().contains("tok-"),
                "no value in the input"
            );
            assert_eq!(c.sealed_fields, vec!["token".to_string()]);
            let mut values = Vec::new();
            for r in c.input["rows"].as_array().unwrap() {
                let n = r["token"]["$sealed"].as_u64().expect("a handle") as usize;
                let held = String::from_utf8(c.held[n].clone()).unwrap();
                seen.lock()
                    .unwrap()
                    .push((r["id"].as_str().unwrap().to_string(), held));
                values.push(json!(r["title"].as_str().unwrap().to_uppercase()));
            }
            Ok(json!({ "values": values }))
        })
    };
    let mut ctx = with(script.clone(), quick(100));
    // No custody: refused by name, nothing listed, nothing filled.
    let err = evolve::run_step_with(&registry, &tenant, "db", &done.plan, OWNER, &ctx)
        .await
        .expect_err("no custody");
    assert!(err.to_string().contains("no key custody"), "{err}");
    assert!(the_list(&tpg).is_empty());
    assert!(script.calls.lock().unwrap().is_empty());
    ctx.keys = Some(keys.clone());
    let ran = evolve::run_step_with(&registry, &tenant, "db", &done.plan, OWNER, &ctx)
        .await
        .expect("runs");
    assert!(matches!(ran, StepRun::Ran { .. }), "{ran:?}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 30);
    assert!(seen.contains(&("n021".to_string(), "tok-beta-21".to_string())));
    assert_eq!(
        one(
            &tpg,
            "SELECT count(*) FROM note WHERE heading = upper(title)"
        ),
        "30"
    );
}

/// **A function's answer for a sealed field is sealed by the fill**, under
/// the row's space key at its row (ask 4), and verifies. A fallback for a
/// sealed field is refused: it would compute plaintext in the database.
#[tokio::test(flavor = "multi_thread")]
async fn a_function_fills_a_sealed_field_and_the_fill_seals_it() {
    use ordo_crypto::KeyProvider;
    let (_pg, pool) = empty("ordo_backfill_sealed_out_render").await;
    store(&pool, &v1()).await;
    store(&pool, &sealed_out_v2()).await;
    let err = evolve::render(
        &pool,
        "1.0.0",
        "1.1.0",
        &fills("note.heading=fn headline else title", ""),
    )
    .await
    .expect_err("a fallback for a sealed field");
    assert!(err.to_string().contains("plaintext"), "{err}");
    // An expression fill of a sealed field is still not built.
    let err = evolve::render(&pool, "1.0.0", "1.1.0", &fills("note.heading=title", ""))
        .await
        .expect_err("an expression");
    assert!(
        err.to_string().contains("sealed_backfill_not_built"),
        "{err}"
    );

    let choices = fills("note.heading=fn headline", "");
    let (_rpg, registry, tpg, tenant, plan) =
        setup("ordo_backfill_sealed_out", &sealed_out_v2(), &choices).await;
    let keys: Arc<dyn KeyProvider> = Arc::new(ordo_crypto::TestProvider::new());
    let script = Script::new(|c, _| {
        Ok(json!({ "values": titles(c).iter().map(|t| t.to_uppercase()).collect::<Vec<_>>() }))
    });
    let mut ctx = with(script, quick(100));
    ctx.keys = Some(keys.clone());
    let ran = evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &ctx)
        .await
        .expect("runs");
    assert!(matches!(ran, StepRun::Ran { .. }), "{ran:?}");
    assert_eq!(
        one(
            &tpg,
            "SELECT data_type FROM information_schema.columns WHERE table_name = 'note' \
             AND column_name = 'heading'"
        ),
        "bytea"
    );
    assert_eq!(nullable(&tpg), "NO");
    // Each value opens at its own row to the function's answer.
    for (space, i) in [("acme", 7), ("beta", 42)] {
        let id = format!("n{i:03}");
        let hexed = one(
            &tpg,
            &format!(
                "SELECT encode(heading, 'hex') FROM note WHERE \"$space\" = '{space}' AND id = '{id}'"
            ),
        );
        let bytes: Vec<u8> = (0..hexed.len())
            .step_by(2)
            .map(|k| u8::from_str_radix(&hexed[k..k + 2], 16).unwrap())
            .collect();
        let lease = keys
            .release(
                &ordo_crypto::SpaceId(space.into()),
                ordo_crypto::Purpose::Read,
                "test",
            )
            .unwrap();
        let open = keys
            .open_at(
                &lease,
                "note",
                "heading",
                ordo_crypto::Anchor::Row(&id),
                &bytes,
            )
            .expect("opens at its row");
        assert_eq!(
            String::from_utf8(open).unwrap(),
            format!("{} {i}", space.to_uppercase())
        );
    }
}

/// A chunk whose values are sealed under an epoch that is being destroyed is not
/// stored. The process that runs it may be one no server knows of, so in the
/// tenant's own database the fence is what stops it.
#[tokio::test(flavor = "multi_thread")]
async fn a_fenced_epoch_takes_no_chunk() {
    use ordo_crypto::KeyProvider;
    let choices = fills("note.heading=fn headline", "");
    let (_rpg, registry, tpg, tenant, plan) =
        setup("ordo_backfill_fenced", &sealed_out_v2(), &choices).await;
    let keys: Arc<dyn KeyProvider> = Arc::new(ordo_crypto::TestProvider::new());
    let script = Script::new(|c, _| {
        Ok(json!({ "values": titles(c).iter().map(|t| t.to_uppercase()).collect::<Vec<_>>() }))
    });
    let mut ctx = with(script, quick(100));
    ctx.keys = Some(keys);
    let acme = ordo_crypto::SpaceId("acme".into());
    ordo_exec::keystore::raise_fence(&tenant, &acme, 1)
        .await
        .expect("the fence");
    let ran = evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &ctx).await;
    assert!(!matches!(ran, Ok(StepRun::Ran { .. })), "{ran:?}");
    // The step may not have got as far as adding the column.
    let columns = "SELECT count(*) FROM information_schema.columns \
                   WHERE table_name = 'note' AND column_name = 'heading'";
    assert_eq!(one(&tpg, columns), "1", "{ran:?}");
    let sealed = "SELECT count(*) FROM note WHERE \"$space\" = 'acme' AND heading IS NOT NULL";
    assert_eq!(one(&tpg, sealed), "0", "{ran:?}");
}

// ── a function fills a blind-indexed field ──────────────────────────────

/// v1 with `heading` sealed and blind-indexed, filled by a function.
fn indexed_out_v2() -> String {
    "domain notes @ 1.1.0\n\nentity note {\n  title: text\n  body: text?\n  \
     heading: text sealed indexed\n}\n\nop allNotes unbounded =\n  note[title]\n\n\
     function headline in notes {\n  call() -> json\n  code \"fn/headline.js\"\n}\n"
        .into()
}

/// **A function's answer for a `sealed indexed` field is sealed and
/// indexed by the fill.** The blind index is the one ordinary writes
/// compute (`KeyProvider::blind_index`), so an equality lookup of a
/// filled value finds its row, in its own space only.
///
/// Ignored: today the plan refuses any fill of a blind-indexed field
/// (`sealed_backfill_not_built`, `schema_apply/steps.rs` the `f.indexed`
/// test). Lifting it takes a design choice: the digest column is always
/// `NOT NULL` (`ordo-schema/src/ddl.rs`), so the add-field step needs it
/// nullable until the fill ends, the function chunk
/// (`backfill.rs` `write_function_chunk`) must write the digest beside
/// the sealed value in the same UPDATE through `index_of`'s computation,
/// and verify, reset and `unique` need the B8 treatment.
#[ignore = "a fill of a blind-indexed field is refused at plan time; see doc"]
#[tokio::test(flavor = "multi_thread")]
async fn a_function_fills_a_blind_indexed_field_and_a_lookup_finds_the_row() {
    use ordo_crypto::KeyProvider;
    let choices = fills("note.heading=fn headline", "");
    let (_rpg, registry, tpg, tenant, plan) =
        setup("ordo_backfill_indexed_out", &indexed_out_v2(), &choices).await;
    let keys: Arc<dyn KeyProvider> = Arc::new(ordo_crypto::TestProvider::new());
    let script = Script::new(|c, _| {
        Ok(json!({ "values": titles(c).iter().map(|t| t.to_uppercase()).collect::<Vec<_>>() }))
    });
    let mut ctx = with(script, quick(100));
    ctx.keys = Some(keys.clone());
    let ran = evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &ctx)
        .await
        .expect("runs");
    assert!(matches!(ran, StepRun::Ran { .. }), "{ran:?}");
    for (space, i) in [("acme", 7), ("beta", 42)] {
        let want = keys
            .blind_index(
                &ordo_crypto::SpaceId(space.into()),
                "note",
                "heading",
                Some(format!("{} {i}", space.to_uppercase()).as_str()).into(),
            )
            .unwrap();
        let hexed: String = want.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            one(
                &tpg,
                &format!(
                    "SELECT id FROM note WHERE \"$space\" = '{space}' \
                     AND \"heading$bidx\" = '\\x{hexed}'::bytea"
                )
            ),
            format!("n{i:03}"),
            "a lookup of the filled value finds its row"
        );
    }
}

/// **Today a fill of a blind-indexed field is refused by name**, at the
/// plan, before any row is touched: the digest column would stay empty and
/// an equality lookup would find nothing. A regression looks like the
/// refusal gone with no digest written.
#[tokio::test(flavor = "multi_thread")]
async fn a_fill_of_a_blind_indexed_field_is_refused_at_the_plan() {
    let (_pg, pool) = empty("ordo_backfill_indexed_refused").await;
    store(&pool, &v1()).await;
    store(&pool, &indexed_out_v2()).await;
    let err = evolve::render(
        &pool,
        "1.0.0",
        "1.1.0",
        &fills("note.heading=fn headline", ""),
    )
    .await
    .expect_err("a fill of a blind-indexed field");
    let said = err.to_string();
    assert!(said.contains("sealed_backfill_not_built"), "{said}");
    // The cause, then each way round the tests above prove.
    assert!(said.contains("has a blind index"), "{said}");
    assert!(said.contains("cannot write its digest yet"), "{said}");
    assert!(
        said.contains("add the field `sealed` without `indexed`, fill it by function"),
        "{said}"
    );
    assert!(
        said.contains("then add `indexed` in the next version"),
        "{said}"
    );
    assert!(
        said.contains("add the field open, fill it, make it `sealed` in the next version"),
        "{said}"
    );
    assert!(said.contains("Fix: do one of"), "{said}");
}

// ── the ways round a refused fill of a blind-indexed field ──────────────
//
// Owner, 2026-12-06: the fill stays refused ("Refuse, warn, offer
// alternatives"). The refusal names only the ways round proved below.

/// 1.2.0 of both ways round: `heading` is `sealed indexed`.
fn indexed_later_v3() -> String {
    "domain notes @ 1.2.0\n\nentity note {\n  title: text\n  body: text?\n  \
     heading: text sealed indexed\n}\n\nop allNotes unbounded =\n  note[title]\n\n\
     function headline in notes {\n  call() -> json\n  code \"fn/headline.js\"\n}\n"
        .into()
}

/// 1.1.0 of the open way: `heading` added open and filled by a function.
fn open_out_v2() -> String {
    "domain notes @ 1.1.0\n\nentity note {\n  title: text\n  body: text?\n  \
     heading: text\n}\n\nop allNotes unbounded =\n  note[title]\n\n\
     function headline in notes {\n  call() -> json\n  code \"fn/headline.js\"\n}\n"
        .into()
}

/// 1.2.0 of the open way: `heading` becomes sealed.
fn open_then_sealed_v3() -> String {
    "domain notes @ 1.2.0\n\nentity note {\n  title: text\n  body: text?\n  \
     heading: text sealed\n}\n\nop allNotes unbounded =\n  note[title]\n\n\
     function headline in notes {\n  call() -> json\n  code \"fn/headline.js\"\n}\n"
        .into()
}

/// Plan `from` to `to` on the registry and run it to its end.
async fn advance(
    registry: &Pool,
    tenant: &Pool,
    from: &str,
    to: &str,
    ctx: &StepContext,
    choices: &Choices,
) {
    let done = evolve::evolve(registry, from, to, choices, None, OWNER, 2)
        .await
        .unwrap_or_else(|e| panic!("{from} to {to} plans: {e}"));
    for _ in 0..20 {
        let ran = evolve::run_step_with(registry, tenant, "db", &done.plan, OWNER, ctx)
            .await
            .unwrap_or_else(|e| panic!("{from} to {to} runs: {e}"));
        if matches!(ran, StepRun::Ran { .. }) {
            return;
        }
    }
    panic!("{from} to {to} did not finish");
}

/// An equality lookup by the digest an ordinary write computes finds each
/// filled row, in its own space only, and no row lacks a digest.
fn assert_lookup_finds_filled_rows(tpg: &Pg, keys: &Arc<dyn ordo_crypto::KeyProvider>) {
    for (space, i) in [("acme", 7), ("beta", 42)] {
        let want = keys
            .blind_index(
                &ordo_crypto::SpaceId(space.into()),
                "note",
                "heading",
                Some(format!("{} {i}", space.to_uppercase()).as_str()).into(),
            )
            .unwrap();
        let hexed: String = want.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            one(
                tpg,
                &format!(
                    "SELECT id FROM note WHERE \"$space\" = '{space}' \
                     AND \"heading$bidx\" = '\\x{hexed}'::bytea"
                )
            ),
            format!("n{i:03}"),
            "a lookup of the filled value finds its row"
        );
    }
    assert_eq!(
        one(
            tpg,
            "SELECT count(*) FROM note WHERE \"heading$bidx\" IS NULL"
        ),
        "0"
    );
}

fn upper_script() -> Arc<Script> {
    Script::new(|c, _| {
        Ok(json!({ "values": titles(c).iter().map(|t| t.to_uppercase()).collect::<Vec<_>>() }))
    })
}

/// **Way round 1: seal and fill first, add `indexed` in the next version.**
/// 1.1.0 adds `heading: text sealed`, filled by a function. 1.2.0 adds
/// `indexed` to the same field: the step computes every row's digest from
/// its sealed value (B8), and an equality lookup then finds each row.
#[tokio::test(flavor = "multi_thread")]
async fn a_blind_index_added_in_the_next_version_covers_the_function_filled_rows() {
    use ordo_crypto::KeyProvider;
    let choices = fills("note.heading=fn headline", "");
    let (_rpg, registry, tpg, tenant, _plan) =
        setup("ordo_backfill_way_sealed_first", &sealed_out_v2(), &choices).await;
    store(&registry, &indexed_later_v3()).await;
    let keys: Arc<dyn KeyProvider> = Arc::new(ordo_crypto::TestProvider::new());
    let mut ctx = with(upper_script(), quick(100));
    ctx.keys = Some(keys.clone());
    advance(&registry, &tenant, "1.0.0", "1.1.0", &ctx, &choices).await;
    assert_eq!(
        one(
            &tpg,
            "SELECT count(*) FROM information_schema.columns WHERE table_name = 'note' \
             AND column_name = 'heading$bidx'"
        ),
        "0",
        "1.1.0 has no digest column"
    );
    advance(
        &registry,
        &tenant,
        "1.1.0",
        "1.2.0",
        &ctx,
        &Choices::default(),
    )
    .await;
    assert_eq!(recorded(&tpg), "1.2.0");
    assert_lookup_finds_filled_rows(&tpg, &keys);
}

/// **Way round 2: fill it open, seal it, then add `indexed`.** 1.1.0 adds
/// `heading` open, filled by a function. 1.2.0 seals it (B7). 1.3.0 adds
/// `indexed` (B8). The lookup finds each row.
#[tokio::test(flavor = "multi_thread")]
async fn a_field_filled_open_then_sealed_then_indexed_is_found_by_lookup() {
    use ordo_crypto::KeyProvider;
    let choices = fills("note.heading=fn headline", "");
    let (_rpg, registry, tpg, tenant, _plan) =
        setup("ordo_backfill_way_open_first", &open_out_v2(), &choices).await;
    store(&registry, &open_then_sealed_v3()).await;
    store(&registry, &indexed_later_v3().replace("@ 1.2.0", "@ 1.3.0")).await;
    let keys: Arc<dyn KeyProvider> = Arc::new(ordo_crypto::TestProvider::new());
    let mut ctx = with(upper_script(), quick(100));
    ctx.keys = Some(keys.clone());
    advance(&registry, &tenant, "1.0.0", "1.1.0", &ctx, &choices).await;
    let none = Choices::default();
    advance(&registry, &tenant, "1.1.0", "1.2.0", &ctx, &none).await;
    advance(&registry, &tenant, "1.2.0", "1.3.0", &ctx, &none).await;
    assert_eq!(recorded(&tpg), "1.3.0");
    assert_lookup_finds_filled_rows(&tpg, &keys);
}

/// **Not a way round: a new optional `sealed indexed` field on a table
/// that holds rows, with no fill.** Its digest column is `NOT NULL` with
/// no default, so the step is refused by name
/// (`blind_index_backfill_required`, `schema_apply/triaging.rs`).
#[tokio::test(flavor = "multi_thread")]
async fn an_optional_blind_indexed_field_on_a_table_with_rows_is_refused() {
    let next = "domain notes @ 1.1.0\n\nentity note {\n  title: text\n  body: text?\n  \
                heading: text? sealed indexed\n}\n\nop allNotes unbounded =\n  note[title]\n";
    let (_rpg, registry, tpg, tenant, plan) =
        setup("ordo_backfill_way_optional", next, &Choices::default()).await;
    let err = evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &settings(100, None))
        .await
        .expect_err("a digest column cannot land on rows");
    assert!(
        err.to_string().contains("blind_index_backfill_required"),
        "{err}"
    );
    assert_eq!(recorded(&tpg), "1.0.0", "nothing ran");
}
