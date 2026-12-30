//! **A required field becomes optional, and the way back** (B6; owner
//! rulings `evolution-the-4-schema-changes-still` ask 2 and `forward-gaps`
//! ask 12), against real Postgres:
//!
//! - the change applies: the `NOT NULL` goes, and what the column gave up
//!   is recorded in the database (`$held`), so the version before still
//!   loads, and is still held to its own rule;
//! - a rollback is refused while a row holds no value, naming the tenant,
//!   the count, the query that lists the rows and the fix;
//! - after an aborted rollout each tenant is asked for its own rows: one
//!   goes back, the one with an empty row stays;
//! - a tenant with a database of its own is asked there;
//! - a later version that requires the field again is the optional to
//!   required change (B5), with its own pre-check and `--fill`.
//!
//! A regression looks like the version before failing to load over the
//! relaxed column, a rollback that serves an empty row under a version that
//! requires one, or one tenant's rows holding back another.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use std::sync::Arc;

use ordo_api::BoundParams;
use ordo_conformance::Pg;
use ordo_exec::overlay::{self, MoveOverlay};
use ordo_exec::route::SinglePool;
use ordo_exec::{Pool, PoolConfig};
use ordo_host::apply_op::{self, DeploymentOps};
use ordo_host::evolve;
use ordo_host::rollouts::{Rollouts, StartOptions, Strategy};
use ordo_host::schema_apply::{self as sa, Choices, Program};
use ordo_host::versions::Versions;
use ordo_host::{deploy_ops, every_tenant, tenants};

const OWNER: &str = "deployment-owner:ada";
const NOW: u64 = 1_762_344_000;

fn notes(version: &str, title: &str) -> String {
    format!(
        "domain notes @ {version}\n\nentity note {{\n  title: text{title}\n  body: text\n}}\n\n\
         op allNotes unbounded =\n  note[title, body]\n"
    )
}

fn x() -> String {
    notes("1.0.0", "")
}

fn y() -> String {
    notes("1.1.0", "?")
}

fn cfg(db: &str) -> PoolConfig {
    PoolConfig {
        db: db.into(),
        size: 6,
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

/// `ordo apply`, with or without activating.
async fn apply(pool: &Pool, source: &str, activate: bool) -> apply_op::Report {
    apply_op::run_program(
        pool,
        &SinglePool::new(pool.clone()),
        &Program::compile(source).expect("compiles"),
        vec![],
        OWNER,
        "t",
        activate,
    )
    .await
    .expect("applies")
}

fn one(pg: &Pg, sql: &str) -> String {
    pg.query(sql)
        .expect("query")
        .first()
        .and_then(|r| r.first().cloned().flatten())
        .unwrap_or_default()
}

fn nullable(pg: &Pg) -> String {
    one(
        pg,
        "SELECT is_nullable FROM information_schema.columns WHERE table_name = 'note' \
         AND column_name = 'title'",
    )
}

/// A note of `space`; `title` `None` holds no value.
fn note(pg: &Pg, space: &str, id: &str, title: Option<&str>) {
    let title = title.map_or("NULL".to_string(), |t| format!("'{t}'"));
    pg.exec(&format!(
        "INSERT INTO note (\"$space\", id, rev, title, body) \
         VALUES ('{space}', '{id}', 1, {title}, 'b')"
    ))
    .expect("a row");
}

/// Load the active version through a node's gate.
async fn loads(pg: &Pg, pool: &Pool, source: &str) -> Result<String, String> {
    let f = ordo_conformance::Fixture::from_source(source, "").expect("compiles");
    ordo_host::deploy::load_active(
        pool,
        &cfg(&pg.db),
        f.keys.clone(),
        ordo_conformance::fixture_space(),
    )
    .await
    .map(|v| v.version().to_string())
    .map_err(|e| e.to_string())
}

/// The refusal's words for `n` empty rows of `tenant`.
fn words(tenant: &str, n: u32) -> String {
    format!(
        "`note.title` is required in `1.0.0`, and {n} row(s) of tenant `{tenant}` hold no \
         value. To list them: `SELECT \"id\" FROM \"note\" WHERE \"$space\" = '{tenant}' AND \
         \"title\" IS NULL`. Fix: give every listed `note` row a `title`, or keep `title` \
         optional in `1.0.0`"
    )
}

/// **The whole life on one database.** The step runs, 1.0.0 still loads
/// while it serves, 1.1.0 writes an empty title, and the rollback is
/// refused until that row has one.
#[tokio::test(flavor = "multi_thread")]
async fn a_required_field_becomes_optional_and_goes_back_only_with_every_value() {
    let (pg, pool) = empty("ordo_relax").await;
    apply(&pool, &x(), true).await;
    note(&pg, "acme", "n1", Some("t"));
    apply(&pool, &y(), false).await;
    assert_eq!(nullable(&pg), "YES");
    // 1.0.0 serves on, over a column it declares required.
    assert_eq!(loads(&pg, &pool, &x()).await, Ok("1.0.0".into()));

    // The stored step says what the way back asks.
    let r = evolve::render(&pool, "1.0.0", "1.1.0", &Choices::default())
        .await
        .expect("renders");
    let lines = evolve::receipt_lines(&r.receipt).join("\n");
    for want in [
        "forward: ALTER TABLE \"note\" ALTER COLUMN \"title\" DROP NOT NULL;",
        "reverse: ALTER TABLE \"note\" ALTER COLUMN \"title\" SET NOT NULL;",
        "reverse note: going back is refused while a `note` row holds no `title`: give each \
         one a value first. It is asked of each tenant for its own rows",
    ] {
        assert!(lines.contains(want), "{want}\n{lines}");
    }

    let v = Versions::on(&pool);
    v.activate("1.1.0", OWNER, ordo_commandlog::Timestamp(NOW))
        .await
        .expect("active");
    note(&pg, "acme", "n2", None);
    assert_eq!(loads(&pg, &pool, &y()).await, Ok("1.1.0".into()));

    let dry = evolve::rollback_check(&pool, None, "1.0.0")
        .await
        .expect("a dry run");
    assert_eq!(dry.refusals, [words("acme", 1)]);
    let refused = apply_op::activate(&pool, "1.0.0", OWNER)
        .await
        .expect_err("an empty title");
    assert!(refused.to_string().contains(&words("acme", 1)), "{refused}");
    assert_eq!(
        v.active_version().await.expect("read").as_deref(),
        Some("1.1.0")
    );

    pg.exec("UPDATE note SET title = 'given' WHERE title IS NULL")
        .expect("given");
    let dry = evolve::rollback_check(&pool, None, "1.0.0")
        .await
        .expect("a dry run");
    assert!(dry.refusals.is_empty(), "{:?}", dry.refusals);
    apply_op::activate(&pool, "1.0.0", OWNER)
        .await
        .expect("every row holds a title");
    assert_eq!(loads(&pg, &pool, &x()).await, Ok("1.0.0".into()));
}

/// **The version before is held to its own rule by the host**, now that
/// the column is not; the version after is not.
#[tokio::test(flavor = "multi_thread")]
async fn the_version_before_still_writes_its_required_field() {
    let (pg, pool) = empty("ordo_relax_held").await;
    apply(&pool, &x(), true).await;
    apply(&pool, &y(), false).await;
    note(&pg, "acme", "n1", None);
    let tx = pool.begin().await.expect("a transaction");
    tx.rows(overlay::RENAMES_DDL).await.expect("$renames");
    let held = overlay::held_in(&tx).await.expect("$held");
    assert_eq!(held.len(), 1, "{held:?}");
    assert!(held[0].relaxed());
    let before = Program::compile(&x()).expect("1.0.0");
    let after = Program::compile(&y()).expect("1.1.0");
    assert_eq!(
        MoveOverlay::for_database(&after.schema, &[], &[], &held),
        None,
        "1.1.0 may leave it empty"
    );
    let o = MoveOverlay::for_database(&before.schema, &[], &[], &held).expect("held to it");
    let e = o
        .apply(
            &tx,
            "acme",
            &[("note".to_string(), "n1".to_string())],
            &mut Default::default(),
        )
        .await
        .expect_err("a row with no title");
    let overlay::OverlayError::Refused(e) = e else {
        panic!("{e:?}")
    };
    assert_eq!(
        e.to_string(),
        "check_violation: `note.title` is required in the version this space serves, and this \
         write leaves row `n1` without it. Nothing was written. Give `title` a value, or move \
         this space to `1.1.0`, which makes it optional (`ordo evolve --tenant <id>`, or a \
         rollout)"
    );
    tx.rollback().await.expect("rolled back");
}

async fn two_tenants(pool: &Pool) {
    tenants::ensure_table(pool).await.expect("$spaces");
    for t in ["acme", "beta"] {
        assert!(tenants::reserve(pool, t, t, "dev:ada", 10, None)
            .await
            .expect("reserved"));
        tenants::activate(pool, t, 11).await.expect("active");
    }
}

async fn on(pool: &Pool, t: &str) -> String {
    Versions::on(pool)
        .pin_of(t)
        .await
        .expect("read")
        .and_then(|p| p.version)
        .unwrap_or_default()
}

/// **Each tenant is asked for its own rows.** A rollout moved `acme` and
/// `beta` and was aborted. `beta` wrote an empty title: `acme` goes back,
/// `beta` stays, and neither the door nor a second rollback moves it until
/// the row has a title.
#[tokio::test(flavor = "multi_thread")]
async fn one_tenants_empty_rows_do_not_hold_back_another() {
    let (pg, pool) = empty("ordo_relax_two").await;
    two_tenants(&pool).await;
    apply(&pool, &x(), true).await;
    note(&pg, "acme", "a1", Some("t"));
    apply(&pool, &y(), false).await;
    let r = Rollouts::on(&pool);
    let opts = StartOptions {
        strategy: Some(Strategy::Rolling),
        batch_interval: Some(60),
        batch_size: Some(1),
        ..Default::default()
    };
    let started = r.start("1.1.0", &opts, OWNER, NOW).await.expect("starts");
    let v = Versions::on(&pool);
    for t in ["acme", "beta"] {
        v.pin_in_rollout(t, "1.1.0", started.id, OWNER, NOW)
            .await
            .expect("moved");
    }
    r.abort("wrong build", NOW + 1).await.expect("aborted");
    note(&pg, "beta", "b1", None);
    note(&pg, "beta", "b2", None);

    let pools = SinglePool::new(pool.clone());
    let dry = every_tenant::rollback_tenants(&pool, Some(&pools), "1.0.0")
        .await
        .expect("a dry run");
    let of = |t: &str| {
        dry.iter()
            .find(|r| r["tenant"] == t)
            .unwrap_or_else(|| panic!("{t}: {dry:?}"))
    };
    assert_eq!(of("acme")["back"], true, "{dry:?}");
    assert_eq!(of("beta")["back"], false, "{dry:?}");
    assert_eq!(
        of("beta")["note"],
        format!("stays on 1.1.0: {}", words("beta", 2))
    );
    let (_, back) = apply_op::activate_reverting(&pool, Some(&pools), None, None, "1.0.0", OWNER)
        .await
        .expect("1.0.0 is active already, and is not held back by beta");
    assert_eq!(back.pins, ["acme".to_string()]);
    assert_eq!(on(&pool, "acme").await, "1.0.0");
    assert_eq!(on(&pool, "beta").await, "1.1.0");

    let ops = DeploymentOps::recording(
        pool.clone(),
        Arc::new(SinglePool::new(pool.clone())),
        "home",
        None,
    );
    let to_x = BoundParams(
        serde_json::json!({ "tenant": "beta", "version": "1.0.0" })
            .as_object()
            .unwrap()
            .clone(),
    );
    let e = deploy_ops::execute(&ops, None, deploy_ops::PIN, "home", &to_x, OWNER)
        .await
        .expect_err("beta holds empty titles");
    assert_eq!(e.code, ordo_api::ErrorCode::ApplyRefused);
    assert!(e.to_string().contains(&words("beta", 2)), "{e}");
    assert_eq!(on(&pool, "beta").await, "1.1.0");
    pg.exec("UPDATE note SET title = 'given' WHERE title IS NULL")
        .expect("given");
    deploy_ops::execute(&ops, None, deploy_ops::PIN, "home", &to_x, OWNER)
        .await
        .expect("beta goes back");
    assert_eq!(on(&pool, "beta").await, "1.0.0");
}

/// **A tenant with a database of its own** runs the stored step there, and
/// is asked there before it goes back.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenants_own_database_is_asked_before_it_goes_back() {
    let (_cpg, control) = empty("ordo_relax_ctl").await;
    let (tpg, solo) = empty("ordo_relax_solo").await;
    apply(&control, &x(), true).await;
    apply(&control, &y(), false).await;
    evolve::evolve(
        &control,
        "1.0.0",
        "1.1.0",
        &Choices::default(),
        None,
        OWNER,
        1,
    )
    .await
    .expect("the step stores");
    let before = Program::compile(&x()).expect("1.0.0");
    let (_, created) = sa::apply(&solo, &before, "test", "test").await;
    assert!(
        matches!(created, Ok(sa::Applied::Created(_))),
        "{created:?}"
    );
    evolve::replay(&control, &solo, "solo", "1.1.0", OWNER)
        .await
        .expect("the step runs there");
    assert_eq!(nullable(&tpg), "YES");
    note(&tpg, "solo", "s1", None);
    let e = sa::bring_forward_from(&solo, Some(&control), &before, OWNER, "t")
        .await
        .expect_err("an empty title");
    assert_eq!(e.class, "rows_without_a_value");
    assert_eq!(e.why, words("solo", 1));
    assert!(!e.transient);
    tpg.exec("UPDATE note SET title = 'given'").expect("given");
    sa::bring_forward_from(&solo, Some(&control), &before, OWNER, "t")
        .await
        .expect("back on 1.0.0");
}

/// **A later version that requires the field again** is the optional to
/// required change: refused with no value stated, filled with one, and
/// then nothing of the relaxation is left.
#[tokio::test(flavor = "multi_thread")]
async fn a_later_version_requires_it_again_through_its_own_change() {
    let (pg, pool) = empty("ordo_relax_again").await;
    apply(&pool, &x(), true).await;
    apply(&pool, &y(), true).await;
    note(&pg, "acme", "n1", None);
    let z = notes("1.2.0", "");
    let report = apply(&pool, &z, false).await;
    assert!(
        matches!(report.schema, apply_op::SchemaOutcome::Behind { .. }),
        "{:?}",
        report.schema
    );
    let refused = evolve::render(&pool, "1.1.0", "1.2.0", &Choices::default())
        .await
        .expect_err("nothing says what the empty row gets")
        .to_string();
    assert!(
        refused.contains("B5") && refused.contains("--fill note.title="),
        "{refused}"
    );
    let fill = evolve::typed_options("", "note.title=\"none\"", "", "").expect("parses");
    let done = evolve::evolve(&pool, "1.1.0", "1.2.0", &fill, None, OWNER, 1)
        .await
        .expect("the step stores");
    let ran = evolve::run_step(&pool, &pool, "default", &done.plan, OWNER)
        .await
        .expect("the step runs");
    assert!(matches!(ran, evolve::StepRun::Ran { .. }), "{ran:?}");
    assert_eq!(nullable(&pg), "NO");
    assert_eq!(one(&pg, "SELECT title FROM note WHERE id = 'n1'"), "none");
    assert_eq!(one(&pg, "SELECT count(*) FROM \"$held\""), "0");
}

/// Tenant `solo` in a database of its own, attached as in production, on
/// `1.1.0`: its rows may hold no title. `1.0.0` is active.
async fn solo_on_the_later_version(stem: &str) -> (Pool, Pg, Pool, Arc<DeploymentOps>) {
    let (_cpg, control) = empty(&format!("{stem}_ctl")).await;
    let (tpg, solo) = empty(&format!("{stem}_own")).await;
    tenants::ensure_table(&control).await.expect("$spaces");
    assert!(
        tenants::reserve(&control, "solo", "solo", "dev:ada", 10, None)
            .await
            .expect("reserved")
    );
    tenants::activate(&control, "solo", 11)
        .await
        .expect("active");
    apply(&control, &x(), true).await;
    let before = Program::compile(&x()).expect("1.0.0");
    let (_, created) = sa::apply(&solo, &before, "test", "test").await;
    created.expect("the tenant's tables");
    ordo_exec::spacedb::ensure_table(&control).await.unwrap();
    let c = solo.config();
    control
        .rows(&format!(
            "INSERT INTO \"$spacedb\" (\"$space\", \"host\", \"port\", \"db\", \"user\", \
             \"credential\", \"custody\", \"attached_at\", \"attached_by\") \
             VALUES ('solo', '{}', {}, '{}', 'u', 'none', 'own-perimeter', 1, 'dev:ada')",
            c.host, c.port, c.db
        ))
        .await
        .expect("attached");
    apply(&control, &y(), false).await;
    evolve::evolve(
        &control,
        "1.0.0",
        "1.1.0",
        &Choices::default(),
        None,
        OWNER,
        1,
    )
    .await
    .expect("the step stores");
    evolve::replay(&control, &solo, "solo", "1.1.0", OWNER)
        .await
        .expect("the step runs there");
    let ops = DeploymentOps::recording(
        control.clone(),
        Arc::new(SinglePool::new(solo.clone())),
        "home",
        None,
    );
    let b = ordo_host::tenant_builds::TenantBuilds::on(&ops);
    b.set("beta", "1.1.0", "beta", OWNER, NOW).await.unwrap();
    b.join("beta", "solo", OWNER, NOW).await.expect("joins");
    assert_eq!(on(&control, "solo").await, "1.1.0");
    (control, tpg, solo, ops)
}

/// **Leaving a tenant build asks the tenant's own rows.** A regression pins
/// it back to a version its database cannot serve, and the tenant is down.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_leaves_a_build_only_when_its_rows_have_a_value() {
    let (control, tpg, _solo, ops) = solo_on_the_later_version("ordo_relax_build").await;
    note(&tpg, "solo", "s1", None);
    let b = ordo_host::tenant_builds::TenantBuilds::on(&ops);
    let e = b
        .leave("solo", OWNER, NOW + 1)
        .await
        .expect_err("an empty title");
    assert!(e.to_string().contains(&words("solo", 1)), "{e}");
    assert_eq!(on(&control, "solo").await, "1.1.0");
    tpg.exec("UPDATE note SET title = 'given'").expect("given");
    b.leave("solo", OWNER, NOW + 2).await.expect("it leaves");
    assert_eq!(on(&control, "solo").await, "1.0.0");
}

/// **A row written while the pin moves is seen.** The later version's write
/// is open when the rows are first asked, and commits before the pin moves:
/// the pin waits for it, asks again, and stays. A regression moves the pin
/// over the row, and the tenant is down.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_written_as_the_pin_moves_keeps_the_tenant() {
    let (control, tpg, solo, ops) = solo_on_the_later_version("ordo_relax_gap").await;
    solo.rows(ordo_exec::overlay::RENAMES_DDL).await.unwrap();
    let write = solo.begin().await.expect("a write begins");
    overlay::renames_in(&write).await.expect("as every write");
    write
        .rows(
            "INSERT INTO note (\"$space\", id, rev, title, body) \
             VALUES ('solo', 's1', 1, NULL, 'b')",
        )
        .await
        .expect("written");
    let b = ordo_host::tenant_builds::TenantBuilds::on(&ops);
    let pin = b.leave("solo", OWNER, NOW + 1);
    let commit = async {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        write.commit().await.expect("committed");
    };
    let (moved, ()) = tokio::join!(pin, commit);
    let e = moved.expect_err("the row holds no title").to_string();
    assert!(e.contains("rows_without_a_value"), "{e}");
    assert!(e.contains(&words("solo", 1)), "{e}");
    assert_eq!(on(&control, "solo").await, "1.1.0");
    // The writes were released.
    tpg.exec("UPDATE note SET title = 'given'").expect("given");
    // The build kept it, so it can leave again.
    b.leave("solo", OWNER, NOW + 2)
        .await
        .expect("back on 1.0.0");
    assert_eq!(on(&control, "solo").await, "1.0.0");
}
