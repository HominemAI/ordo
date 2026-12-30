//! Two changes over rows (`plan-schema-evolution.md` B1 and B9; owner
//! rulings `forward-gaps` asks 3 and 5), against real Postgres:
//!
//! - **a value no old row has** (B1): the step is refused until the
//!   developer says what old rows get, the refusal naming both options and
//!   the flag; `--fill <entity>.<field>=today` gives them the migration
//!   day, `now` its time, `newid` a fresh id each, and an expression the
//!   value it states;
//! - **an entity that becomes a tree** (B9): each row's path and depth come
//!   from its parent ref; a row in a cycle, under a missing parent or too
//!   deep is listed by the pre-check, and the step refuses; with no parent
//!   ref in the version before, the render refuses.
//!
//! A regression looks like an old row given a date nobody chose, one id on
//! every row, a tree whose stored path is not its chain of parents, or a
//! cycle that hangs or lands.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use ordo_conformance::Pg;
use ordo_evolution::backfill::BackfillSettings;
use ordo_evolution::evolve::{self, EvolveRefusal, StepContext, StepRun};
use ordo_evolution::schema_apply::{self as sa, Choices, Program};
use ordo_evolution::versions::Versions;
use ordo_exec::{Pool, PoolConfig};

const OWNER: &str = "deployment-owner:ada";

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
/// it.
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

fn fills(spec: &str, images: &str) -> Choices {
    evolve::typed_options("", spec, images, "").expect("options parse")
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

fn recorded(pg: &Pg) -> String {
    one(
        pg,
        "SELECT to_version FROM \"$migrations\" WHERE phase <> 'failed' ORDER BY seq DESC LIMIT 1",
    )
}

/// A registry holding `x` and `y`, the step between them stored with
/// `choices`, and a tenant database on `x`.
async fn setup(
    stem: &str,
    x: &str,
    y: &str,
    choices: &Choices,
) -> (Pg, Pool, Pg, Pool, evolve::StoredPlan) {
    let (reg_pg, registry) = empty(&format!("{stem}_reg")).await;
    let (tenant_pg, tenant) = empty(&format!("{stem}_tenant")).await;
    let first = store(&registry, x).await;
    store(&registry, y).await;
    let done = evolve::evolve(&registry, "1.0.0", "1.1.0", choices, None, OWNER, 1)
        .await
        .expect("the step stores");
    let (_, created) = sa::apply(&tenant, &first, "test", "test").await;
    assert!(
        matches!(created, Ok(sa::Applied::Created(_))),
        "{created:?}"
    );
    (reg_pg, registry, tenant_pg, tenant, done.plan)
}

async fn render(
    stem: &str,
    x: &str,
    y: &str,
    choices: &Choices,
) -> Result<evolve::Rendered, String> {
    let (_pg, pool) = empty(stem).await;
    store(&pool, x).await;
    store(&pool, y).await;
    evolve::render(&pool, "1.0.0", "1.1.0", choices)
        .await
        .map_err(|e| e.to_string())
}

// ── B1: a value no old row has ──────────────────────────────────────────

fn note(version: &str, fields: &str) -> String {
    format!(
        "domain notes @ {version}\n\nentity note {{\n  title: text\n{fields}}}\n\n\
         op allNotes unbounded =\n  note[title]\n"
    )
}

const STAMPED: &str = "  due: date\n  seen: datetime\n  code: id unique\n";

/// **The developer's choice, the migration's own value** (`forward-gaps`
/// ask 3). Every old row gets the migration day, its time, and an id of its
/// own; the fields are then required, and the receipt says how each was
/// filled.
#[tokio::test(flavor = "multi_thread")]
async fn old_rows_get_the_migration_day_and_an_id_each_when_the_plan_says_so() {
    let (_r, registry, tpg, tenant, plan) = setup(
        "ordo_stamp",
        &note("1.0.0", ""),
        &note("1.1.0", STAMPED),
        &fills("note.due=today;note.seen=now;note.code=newid", ""),
    )
    .await;
    tpg.exec(
        "INSERT INTO note (\"$space\", id, rev, title) \
         SELECT 'acme', 'n' || lpad(i::text, 3, '0'), 1, 'n' FROM generate_series(0, 249) i",
    )
    .expect("rows");
    let shown = evolve::receipt_lines(&serde_json::from_str(&plan.receipt).expect("json"));
    let shown = shown.join("\n");
    assert!(shown.contains("backfill: note.due = today"), "{shown}");
    // Stopped after one chunk, then run again: a value given is kept.
    let ran = evolve::run_step_with(
        &registry,
        &tenant,
        "db",
        &plan,
        OWNER,
        &settings(100, Some(1)),
    )
    .await
    .expect("one chunk");
    assert!(matches!(ran, StepRun::Backfilling { .. }), "{ran:?}");
    tpg.exec("UPDATE note SET due = DATE '2020-02-02' WHERE id = 'n205'")
        .expect("a value from before");
    let ran = evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &settings(100, None))
        .await
        .expect("the step runs");
    assert!(matches!(ran, StepRun::Ran { .. }), "{ran:?}");
    assert_eq!(recorded(&tpg), "1.1.0");
    assert_eq!(
        one(
            &tpg,
            "SELECT count(*) FROM note WHERE due = (now() AT TIME ZONE 'UTC')::date \
             AND seen > now() - interval '10 minutes'"
        ),
        "249"
    );
    assert_eq!(
        one(&tpg, "SELECT due FROM note WHERE id = 'n205'"),
        "2020-02-02"
    );
    assert_eq!(one(&tpg, "SELECT count(DISTINCT code) FROM note"), "250");
    assert_eq!(
        one(
            &tpg,
            "SELECT count(*) FROM information_schema.columns WHERE table_name = 'note' \
             AND column_name IN ('due', 'seen', 'code') AND is_nullable = 'NO'"
        ),
        "3"
    );
}

/// `today` is a date, `now` a datetime and `newid` an id: on a field of
/// another type each is refused by name, where the database would cast it.
/// A field of the row with that name is that field.
#[tokio::test(flavor = "multi_thread")]
async fn a_migration_value_fits_its_own_type_and_a_field_of_that_name_wins() {
    let x = note("1.0.0", "");
    for (ty, word) in [("text", "today"), ("date", "now"), ("text", "newid")] {
        let err = render(
            "ordo_stamp_type",
            &x,
            &note("1.1.0", &format!("  due: {ty}\n")),
            &fills(&format!("note.due={word}"), ""),
        )
        .await
        .expect_err("another type");
        assert!(err.contains("mapping_invalid"), "{ty} {word}: {err}");
        assert!(err.contains(&format!("`{word}`")), "{err}");
    }
    let ok = render(
        "ordo_stamp_field",
        &note("1.0.0", "  today: date\n"),
        &note("1.1.0", "  today: date\n  due: date\n"),
        &fills("note.due=today", ""),
    )
    .await
    .expect("the row's own field");
    assert_eq!(ok.receipt["backfills"][0]["sql"], "\"today\"");
}

/// **A default worked out when a row is written** says nothing about old
/// rows, so the step waits for the developer's choice: the refusal names
/// the field, both options and the flag. The language refuses such a
/// default today (`unsupported_default`), so this reads the change itself.
#[test]
fn a_computed_default_waits_for_the_developers_choice() {
    let schema = |f: &str| {
        let p = ordo_syntax::parse_program(&note("1.1.0", f)).expect("parses");
        ordo_schema::build(&p).expect("a schema")
    };
    let x = Program::compile(&note("1.0.0", "")).expect("compiles");
    let mut live = ordo_schema::LiveShape::default();
    for (column, ty) in [
        ("$space", "text"),
        ("id", "text"),
        ("rev", "bigint"),
        ("title", "text"),
    ] {
        live.column(
            "note",
            column,
            ordo_schema::diff::LiveColumn {
                ty: ty.into(),
                nullable: false,
                has_default: false,
            },
        );
    }
    for (field, word) in [("due: date", "today"), ("code: id", "newid")] {
        let y = schema(&format!("  {field} = {word}\n"));
        let name = field.split(':').next().unwrap();
        let changes: Vec<_> = ordo_schema::diff(&live, Some(&x.schema), &y)
            .into_iter()
            .filter(|c| c.entity() == "note")
            .collect();
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(changes[0].code(), "B1");
        let assessed = [sa::Assessed {
            change: changes[0].clone(),
            refused: Vec::new(),
            readers: Vec::new(),
            probe: None,
            extent: None,
        }];
        let triage = |c: &Choices| {
            sa::triage_counted(&y, &live, &assessed, c, "1.1.0", &Default::default())
                .expect("triaged")
        };
        let none = triage(&Choices::default());
        let r = &none.refused[0];
        assert_eq!(r.class, "fill_required", "{r:?}");
        assert!(r.why.contains(&format!("`note.{name}`")), "{}", r.why);
        assert!(
            r.why.contains(&format!("--fill note.{name}={word}"))
                && r.why.contains(&format!("--fill note.{name}=<expression>")),
            "{}",
            r.why
        );
        let filled = triage(&fills(&format!("note.{name}={word}"), ""));
        assert!(filled.refused.is_empty(), "{:?}", filled.refused);
        assert_eq!(filled.backfills[0].code, "B1");
        assert!(
            filled.steps[0].sql.contains("ADD COLUMN"),
            "{:?}",
            filled.steps
        );
        assert!(
            filled.after[0].sql.contains("SET NOT NULL"),
            "{:?}",
            filled.after
        );
        let err = Program::compile(&note("1.1.0", &format!("  {field} = {word}\n")))
            .expect_err("not built in the language");
        assert!(err.to_string().contains("unsupported_default"), "{err}");
    }
}

/// A sealed field's literal default is sealed at the write, so it is one of
/// these too, and the one a definition file reaches today. Only a function
/// can fill it.
#[tokio::test(flavor = "multi_thread")]
async fn a_sealed_default_names_the_fill_that_can_seal_it() {
    let err = render(
        "ordo_stamp_sealed",
        &note("1.0.0", ""),
        &note("1.1.0", "  memo: text sealed = \"none\"\n"),
        &Choices::default(),
    )
    .await
    .expect_err("no fill");
    assert!(err.contains("B1") && err.contains("fill_required"), "{err}");
    assert!(err.contains("--fill note.memo=fn <function>"), "{err}");
}

// ── B9: an entity becomes a tree ────────────────────────────────────────

fn category(version: &str, fields: &str) -> String {
    format!(
        "domain shop @ {version}\n\nentity category {{\n  name: text\n{fields}}}\n\n\
         op allCategories unbounded =\n  category[name]\n"
    )
}

fn flat() -> String {
    category("1.0.0", "  parent -> category?\n")
}

fn tree() -> String {
    category("1.1.0", "  parent -> category? tree\n")
}

/// Rows `id parent` in `space`, a root where the parent is `-`.
fn grow(pg: &Pg, space: &str, rows: &[(&str, &str)]) {
    for (id, _) in rows {
        pg.exec(&format!(
            "INSERT INTO category (\"$space\", id, rev, name) VALUES ('{space}', '{id}', 1, '{id}')"
        ))
        .expect("a row");
    }
    for (id, p) in rows.iter().filter(|(_, p)| *p != "-") {
        pg.exec(&format!(
            "UPDATE category SET parent = '{p}' WHERE \"$space\" = '{space}' AND id = '{id}'"
        ))
        .expect("its parent");
    }
}

fn paths(pg: &Pg, space: &str) -> String {
    one(
        pg,
        &format!(
            "SELECT string_agg(\"$path\" || depth, ' ' ORDER BY id) FROM category \
             WHERE \"$space\" = '{space}'"
        ),
    )
}

/// **Every old row takes its place from its parent ref**, a child whose id
/// sorts before its parent's too. One id in 2 spaces is 2 rows. Then the
/// path and the depth are required, as a new tree's are.
#[tokio::test(flavor = "multi_thread")]
async fn an_entity_becomes_a_tree_from_its_parent_ref() {
    let (_r, registry, tpg, tenant, plan) =
        setup("ordo_tree", &flat(), &tree(), &Choices::default()).await;
    grow(
        &tpg,
        "acme",
        &[("a", "z"), ("m", "a"), ("r", "-"), ("z", "-")],
    );
    grow(&tpg, "beta", &[("a", "-"), ("z", "a")]);
    let shown = evolve::receipt_lines(&serde_json::from_str(&plan.receipt).expect("json"));
    let shown = shown.join("\n");
    assert!(shown.contains("becomes a tree"), "{shown}");
    assert!(shown.contains("DROP COLUMN \"$path\""), "{shown}");
    assert!(shown.contains("undone"), "names what undo loses: {shown}");
    // One row a chunk, stopped once: the place is read from the parents,
    // never from a path another chunk has still to write.
    let ran = evolve::run_step_with(
        &registry,
        &tenant,
        "db",
        &plan,
        OWNER,
        &settings(1, Some(1)),
    )
    .await
    .expect("one chunk");
    assert!(matches!(ran, StepRun::Backfilling { .. }), "{ran:?}");
    assert_eq!(recorded(&tpg), "1.0.0");
    let ran = evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &settings(1, None))
        .await
        .expect("the step runs");
    assert!(matches!(ran, StepRun::Ran { .. }), "{ran:?}");
    assert_eq!(recorded(&tpg), "1.1.0");
    assert_eq!(paths(&tpg, "acme"), "z/a/1 z/a/m/2 r/0 z/0");
    assert_eq!(paths(&tpg, "beta"), "a/0 a/z/1");
    assert_eq!(
        one(
            &tpg,
            "SELECT count(*) FROM information_schema.columns WHERE table_name = 'category' \
             AND column_name IN ('$path', 'depth') AND is_nullable = 'NO'"
        ),
        "2"
    );
}

/// **Rows that are not a tree are listed, and the step refuses** (ask 5):
/// a cycle, a row under one, a parent that is not there, and a row more
/// than 64 levels down. A chain of exactly 64 levels is a tree. Fixed, the
/// step runs.
#[tokio::test(flavor = "multi_thread")]
async fn rows_that_are_not_a_tree_are_listed_and_the_step_waits() {
    let (_r, registry, tpg, tenant, plan) =
        setup("ordo_tree_bad", &flat(), &tree(), &Choices::default()).await;
    grow(
        &tpg,
        "acme",
        &[
            ("loopa", "loopb"),
            ("loopb", "loopa"),
            ("under", "loopa"),
            ("self", "self"),
        ],
    );
    let deep: Vec<(String, String)> = (0..=65)
        .map(|i| {
            (
                format!("d{i:02}"),
                if i == 0 {
                    "-".into()
                } else {
                    format!("d{:02}", i - 1)
                },
            )
        })
        .collect();
    let deep: Vec<(&str, &str)> = deep.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    grow(&tpg, "beta", &deep);
    tpg.exec("ALTER TABLE category DROP CONSTRAINT \"category$parent$fk\"")
        .expect("no reference");
    grow(&tpg, "acme", &[("orphan", "gone")]);
    tpg.exec(
        "ALTER TABLE category ADD CONSTRAINT \"category$parent$fk\" FOREIGN KEY \
         (\"$space\", parent) REFERENCES category (\"$space\", id) NOT VALID",
    )
    .expect("the reference back");
    let ctx = settings(100, None);
    let run = || evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &ctx);
    let err = run().await.expect_err("not a tree");
    let EvolveRefusal::PreChecks { issues, .. } = &err else {
        panic!("{err:?}")
    };
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].code, "B9");
    let lines = issues[0].lines.join("\n");
    for (row, why) in [
        ("acme/loopa", "cycle"),
        ("acme/loopb", "cycle"),
        ("acme/self", "cycle"),
        ("acme/under", "cycle"),
        ("acme/orphan", "`gone`"),
        ("beta/d65", "64"),
    ] {
        assert!(
            lines.lines().any(|l| l.contains(row) && l.contains(why)),
            "{row} {why}: {lines}"
        );
    }
    assert!(!lines.contains("d64"), "64 levels is a tree: {lines}");
    assert!(issues[0].what.contains("`parent`"), "{}", issues[0].what);
    assert!(issues[0].fix.contains("is a root"), "{}", issues[0].fix);
    assert_eq!(recorded(&tpg), "1.0.0");
    assert_eq!(
        one(
            &tpg,
            "SELECT count(*) FROM information_schema.columns WHERE column_name = '$path'"
        ),
        "0",
        "nothing landed"
    );
    tpg.exec("UPDATE category SET parent = NULL WHERE id IN ('loopa', 'self', 'orphan', 'd65')")
        .expect("fixed");
    run().await.expect("a tree now");
    assert_eq!(one(&tpg, "SELECT max(depth) FROM category"), "64");
}

/// **A cycle written after the pre-check** stops the walk by name, rather
/// than climb for ever or be tried 5 times.
#[tokio::test(flavor = "multi_thread")]
async fn a_cycle_written_during_the_walk_stops_it_by_name() {
    let (_r, registry, tpg, tenant, plan) =
        setup("ordo_tree_late", &flat(), &tree(), &Choices::default()).await;
    grow(&tpg, "acme", &[("a", "-"), ("b", "a"), ("c", "b")]);
    evolve::run_step_with(
        &registry,
        &tenant,
        "db",
        &plan,
        OWNER,
        &settings(1, Some(1)),
    )
    .await
    .expect("one chunk");
    tpg.exec("UPDATE category SET parent = 'c' WHERE id = 'b'")
        .expect("a cycle");
    let ctx = settings(1, None);
    let run = || evolve::run_step_with(&registry, &tenant, "db", &plan, OWNER, &ctx);
    let err = run().await.expect_err("a cycle");
    assert_eq!(err.class(), "tree_rows_broken", "{err}");
    assert!(err.to_string().contains("acme/b"), "{err}");
    assert_eq!(recorded(&tpg), "1.0.0");
    tpg.exec("UPDATE category SET parent = NULL WHERE id = 'b'")
        .expect("fixed");
    run().await.expect("finishes");
    assert_eq!(paths(&tpg, "acme"), "a/0 b/0 b/c/1");
}

/// **No tree without a parent ref before** (ask 5), nor by `ordo apply`: each refusal says what to
/// do instead.
#[tokio::test(flavor = "multi_thread")]
async fn a_tree_needs_its_parent_ref_first() {
    let err = render(
        "ordo_tree_flat",
        &category("1.0.0", ""),
        &tree(),
        &Choices::default(),
    )
    .await
    .expect_err("no parent ref");
    assert!(err.contains("tree_parent_required"), "{err}");
    assert!(err.contains("parent -> category?"), "the remedy: {err}");
    let (pg, pool) = empty("ordo_tree_apply").await;
    let x = Program::compile(&flat()).expect("compiles");
    let (_, made) = sa::apply(&pool, &x, "test", "test").await;
    assert!(matches!(made, Ok(sa::Applied::Created(_))), "{made:?}");
    grow(&pg, "acme", &[("a", "-")]);
    let y = Program::compile(&tree()).expect("compiles");
    let (_, out) = sa::apply(&pool, &y, "test", "test").await;
    let out = format!("{out:?}");
    assert!(out.contains("tree_needs_stored_plan"), "{out}");
}

// ── what a refusal says ─────────────────────────────────────────────────

/// A type change under one name names the way that works, and no refusal
/// tells the developer to wait for an increment.
#[tokio::test(flavor = "multi_thread")]
async fn a_type_change_under_one_name_says_to_rename_with_a_cast() {
    let err = render(
        "ordo_type_change",
        &note("1.0.0", "  qty: text\n"),
        &note("1.1.0", "  qty: int\n"),
        &Choices::default(),
    )
    .await
    .expect_err("another type");
    for says in ["json", "prev(qty)", "--fill note.<new name>=", "int(qty)"] {
        assert!(err.contains(says), "{says}: {err}");
    }
    assert!(!err.contains("ncrement"), "{err}");
}
