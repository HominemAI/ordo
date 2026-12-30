//! Stored plans (`plan-versions.md` §2.3, increment 8), against real
//! Postgres:
//!
//! - a plan rendered in dev renders to the same digest in another
//!   environment, whose live rows differ; a different option there refuses;
//! - a plan with errors is refused and never stored, naming the fix;
//! - the receipt lists each change, its class, its option, forward and
//!   reverse, and carries no statement on Ordo's own tables;
//! - a tenant 3 behind replays 3 stored steps, each recorded, and never a
//!   diff of its version against the last;
//! - the stale check: a database at another version than a step's from, a
//!   database that lacks part of it, a stored digest that no longer renders;
//! - a missing step refuses naming the command that renders it;
//! - the door: `std.deployment.evolve` stores and records, `plans` lists,
//!   `replay` moves a tenant's database and its pin;
//! - F1: a removed field of a table on a `reader` line lists the reader.
//!
//! A regression looks like a digest that moves between environments, a
//! plan with errors in `$plans`, a replay that skips a step, or a step run
//! on a database at another version.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use std::sync::Arc;

use ordo_api::{BoundParams, ErrorCode};
use ordo_conformance::Pg;
use ordo_crypto::SpaceId;
use ordo_exec::route::{PoolResolver, SinglePool, Target, Targets};
use ordo_exec::{Pool, PoolConfig};
use ordo_host::apply_op;
use ordo_host::deploy_ops;
use ordo_host::evolve::{self, EvolveRefusal, Plans, StepRun};
use ordo_host::schema_apply::{self as sa, Choices, Program};
use ordo_host::tenants;
use ordo_host::versions::Versions;

const OWNER: &str = "deployment-owner:ada";

/// The notes program at `version`, with `extra` declared after `body`.
fn notes(version: &str, extra: &str) -> String {
    format!(
        "domain notes @ {version}\n\nentity note {{\n  title: text\n  body: text?\n{extra}}}\n\n\
         op allNotes unbounded =\n  note[title]\n"
    )
}

/// 4 versions, each adding one optional field.
fn chain() -> Vec<String> {
    vec![
        notes("1.0.0", ""),
        notes("1.1.0", "  pinned: bool?\n"),
        notes("1.2.0", "  pinned: bool?\n  colour: text?\n"),
        notes("1.3.0", "  pinned: bool?\n  colour: text?\n  rank: int?\n"),
    ]
}

fn cfg(db: &str) -> PoolConfig {
    PoolConfig {
        db: db.into(),
        size: 3,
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
/// it, without touching the app's tables.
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

/// How many plans are stored: none when `$plans` was never made.
fn plans_count(pg: &Pg) -> String {
    if one(pg, "SELECT to_regclass('\"$plans\"') IS NULL") == "t" {
        return "0".into();
    }
    one(pg, "SELECT count(*) FROM \"$plans\"")
}

fn places(p: &str) -> Choices {
    evolve::parse_options(p).expect("options parse")
}

/// **A plan re-rendered in another environment matches dev's digest.**
/// Staging's live tables hold rows dev has never seen, and its versions
/// arrived in another order; only the two stored sources and the options
/// decide the digest.
#[tokio::test(flavor = "multi_thread")]
async fn a_plan_re_rendered_in_staging_matches_devs_digest() {
    let (_dev_pg, dev) = empty("ordo_plans_dev").await;
    let (staging_pg, staging) = empty("ordo_plans_staging").await;
    let c = chain();
    for s in &c[..2] {
        store(&dev, s).await;
    }
    // Staging holds the live table, with rows, and stored the versions the
    // other way round.
    let v1 = store(&staging, &c[1]).await;
    store(&staging, &c[0]).await;
    let (_, created) = sa::apply(&staging, &v1, "test", "test").await;
    assert!(
        matches!(created, Ok(sa::Applied::Created(_))),
        "{created:?}"
    );
    staging_pg
        .exec("INSERT INTO note (\"$space\", id, rev, title) VALUES ('s1', 'n1', 1, 'kept')")
        .expect("a row");

    let at = 1_800_000_000;
    let in_dev = evolve::evolve(&dev, "1.0.0", "1.1.0", &Choices::default(), None, OWNER, at)
        .await
        .expect("dev renders and stores");
    assert!(in_dev.stored);
    assert!(in_dev.rendered.digest.starts_with("sha256:"));

    let in_staging = evolve::evolve(
        &staging,
        "1.0.0",
        "1.1.0",
        &Choices::default(),
        Some(&in_dev.rendered.digest),
        OWNER,
        at + 3_600,
    )
    .await
    .expect("staging renders the same plan");
    assert_eq!(in_staging.rendered.digest, in_dev.rendered.digest);
    assert_eq!(in_staging.rendered.receipt, in_dev.rendered.receipt);

    // The same step again stores nothing new.
    let again = evolve::evolve(&dev, "1.0.0", "1.1.0", &Choices::default(), None, OWNER, at)
        .await
        .expect("renders again");
    assert!(!again.stored, "the same plan was stored twice");
}

/// **A digest that does not match refuses, and stores nothing.** The
/// refusal names both digests and the command that renders the step.
#[tokio::test(flavor = "multi_thread")]
async fn a_digest_that_does_not_match_is_refused() {
    let (pg, pool) = empty("ordo_plans_mismatch").await;
    let c = chain();
    store(&pool, &c[0]).await;
    store(&pool, &c[1]).await;
    let err = evolve::evolve(
        &pool,
        "1.0.0",
        "1.1.0",
        &Choices::default(),
        Some("sha256:00"),
        OWNER,
        1,
    )
    .await
    .expect_err("a digest from elsewhere is refused");
    assert!(
        matches!(err, EvolveRefusal::DigestMismatch { .. }),
        "{err:?}"
    );
    let text = err.to_string();
    assert!(text.contains("sha256:00"), "{text}");
    assert!(
        text.contains("ordo evolve --from 1.0.0 --to 1.1.0"),
        "{text}"
    );
    assert_eq!(plans_count(&pg), "0", "a refused plan was stored");
    assert_eq!(
        err.to_exec_error("the plan was not stored").code,
        ErrorCode::ApplyRefused
    );
}

/// **A plan with errors is refused and never stored**: a retype the menu
/// does not offer, and a change of places with no choice. Each names its
/// fix. With the choice stated, the plan is stored and its receipt records
/// the option.
#[tokio::test(flavor = "multi_thread")]
async fn a_plan_with_errors_is_never_stored() {
    let (pg, pool) = empty("ordo_plans_errors").await;
    let money = |v: &str, p: &str| {
        format!(
            "domain shop @ {v}\n\nentity invoice {{\n  label: text\n  total: money({p})\n}}\n\n\
             op allInvoices unbounded =\n  invoice[label, total]\n"
        )
    };
    store(&pool, &money("1.0.0", "0")).await;
    store(&pool, &money("1.1.0", "2")).await;
    store(
        &pool,
        "domain shop @ 1.2.0\n\nentity invoice {\n  label: int\n  total: money(2)\n}\n\n\
         op allInvoices unbounded =\n  invoice[label, total]\n",
    )
    .await;

    let unstated = evolve::evolve(&pool, "1.0.0", "1.1.0", &Choices::default(), None, OWNER, 1)
        .await
        .expect_err("a change of places needs a choice");
    let text = unstated.to_string();
    assert!(text.contains("plan_has_errors"), "{text}");
    assert!(text.contains("--places invoice.total=rescale"), "{text}");

    let retype = evolve::evolve(&pool, "1.1.0", "1.2.0", &Choices::default(), None, OWNER, 1)
        .await
        .expect_err("a retype is not on the menu yet");
    assert!(matches!(retype, EvolveRefusal::Errors { .. }), "{retype:?}");
    assert_eq!(plans_count(&pg), "0", "a plan with errors was stored");

    // An option for a change the step lacks is refused too.
    let stray = evolve::evolve(
        &pool,
        "1.0.0",
        "1.1.0",
        &places("invoice.total=rescale,invoice.label=keep"),
        None,
        OWNER,
        1,
    )
    .await
    .expect_err("an option naming no change is refused");
    assert!(stray.to_string().contains("invoice.label"), "{stray}");

    let stated = evolve::evolve(
        &pool,
        "1.0.0",
        "1.1.0",
        &places("invoice.total=rescale"),
        None,
        OWNER,
        1,
    )
    .await
    .expect("stated, it stores");
    let change = &stated.rendered.receipt["changes"][0];
    assert_eq!(change["option"], "rescale", "{change}");
    assert_eq!(change["class"], "B", "{change}");
    // Ordo's own tables are written at run time, never stored.
    let receipt = ordo_plan::artifact::to_bytes(&stated.rendered.receipt);
    assert!(!receipt.contains("$places"), "{receipt}");
    assert!(
        receipt.contains("UPDATE"),
        "the rescale is in the receipt: {receipt}"
    );
    // A different option is a different plan.
    let keep = evolve::render(&pool, "1.0.0", "1.1.0", &places("invoice.total=keep"))
        .await
        .expect("renders");
    assert_ne!(keep.digest, stated.rendered.digest);
}

/// **The receipt lists forward and reverse.** An added field's reverse
/// drops its column; a removed field is orphaned, with no statement.
#[tokio::test(flavor = "multi_thread")]
async fn the_receipt_lists_forward_and_reverse() {
    let (_pg, pool) = empty("ordo_plans_receipt").await;
    let c = chain();
    store(&pool, &c[0]).await;
    store(&pool, &c[1]).await;
    store(&pool, &notes("1.4.0", "")).await;
    let r = evolve::render(&pool, "1.0.0", "1.1.0", &Choices::default())
        .await
        .expect("renders");
    let lines = evolve::receipt_lines(&r.receipt).join("\n");
    assert!(lines.contains("A2"), "{lines}");
    assert!(
        lines.contains("reverse: ALTER TABLE \"note\" DROP COLUMN \"pinned\";"),
        "{lines}"
    );
    assert!(
        lines.contains("forward: ALTER TABLE \"note\" ADD COLUMN \"pinned\""),
        "{lines}"
    );

    let removed = evolve::render(&pool, "1.1.0", "1.4.0", &Choices::default())
        .await
        .expect("a removed field renders");
    let change = &removed.receipt["changes"][0];
    assert_eq!(change["orphaned"], true, "{change}");
    assert_eq!(removed.receipt["forward"], serde_json::json!([]));
}

/// The registry, holding the 4 versions of [`chain`] and the 3 stored
/// steps between them; and a tenant's database created at the first.
async fn registry_and_tenant(stem: &str) -> (Pg, Pool, Pg, Pool) {
    let (reg_pg, registry) = empty(&format!("{stem}_reg")).await;
    let (tenant_pg, tenant) = empty(&format!("{stem}_tenant")).await;
    let c = chain();
    let mut programs = Vec::new();
    for s in &c {
        programs.push(store(&registry, s).await);
    }
    for w in ["1.0.0", "1.1.0", "1.2.0", "1.3.0"].windows(2) {
        evolve::evolve(&registry, w[0], w[1], &Choices::default(), None, OWNER, 1)
            .await
            .expect("each step stores");
    }
    let (_, created) = sa::apply(&tenant, &programs[0], "test", "test").await;
    assert!(
        matches!(created, Ok(sa::Applied::Created(_))),
        "{created:?}"
    );
    tenant_pg
        .exec("INSERT INTO note (\"$space\", id, rev, title) VALUES ('acme', 'n1', 1, 'first')")
        .expect("a row");
    (reg_pg, registry, tenant_pg, tenant)
}

/// **A tenant 3 behind replays 3 steps**, each its own stored plan, each
/// recorded in the tenant's `$migrations` with its from and to. The row
/// written at 1.0.0 is still there.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_three_behind_replays_three_steps() {
    let (_reg_pg, registry, tenant_pg, tenant) = registry_and_tenant("ordo_plans_replay").await;
    let done = evolve::replay(&registry, &tenant, "acme", "1.3.0", OWNER)
        .await
        .expect("replays");
    assert_eq!(done.from, "1.0.0");
    let walked: Vec<(String, String)> = done
        .steps
        .iter()
        .map(|(p, _)| (p.from.clone(), p.to.clone()))
        .collect();
    assert_eq!(
        walked,
        vec![
            ("1.0.0".into(), "1.1.0".into()),
            ("1.1.0".into(), "1.2.0".into()),
            ("1.2.0".into(), "1.3.0".into()),
        ]
    );
    assert!(done
        .steps
        .iter()
        .all(|(_, r)| matches!(r, StepRun::Ran { statements, .. } if *statements > 0)));
    let recorded = tenant_pg
        .query(
            "SELECT from_version, to_version FROM \"$migrations\" \
             WHERE phase <> 'failed' ORDER BY seq",
        )
        .expect("the record");
    let pairs: Vec<(String, String)> = recorded
        .iter()
        .map(|r| {
            (
                r[0].clone().unwrap_or_default(),
                r[1].clone().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        &pairs[pairs.len() - 3..],
        &[
            ("1.0.0".to_string(), "1.1.0".to_string()),
            ("1.1.0".to_string(), "1.2.0".to_string()),
            ("1.2.0".to_string(), "1.3.0".to_string()),
        ],
        "{pairs:?}"
    );
    assert_eq!(
        one(&tenant_pg, "SELECT title FROM note WHERE id = 'n1'"),
        "first"
    );
    assert_eq!(
        one(
            &tenant_pg,
            "SELECT count(*) FROM information_schema.columns \
             WHERE table_name = 'note' AND column_name IN ('pinned', 'colour', 'rank')"
        ),
        "3"
    );
    // Replaying again finds nothing to do.
    let again = evolve::replay(&registry, &tenant, "acme", "1.3.0", OWNER)
        .await
        .expect("replays again");
    assert!(again.steps.is_empty(), "{:?}", again.steps);
}

/// **The stale check runs per database, at run time.** A step whose
/// from-version the database does not record is refused naming both; a
/// database that lacks part of the from-version is refused as drifted;
/// nothing runs in either.
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_or_drifted_database_is_refused() {
    let (_reg_pg, registry, tenant_pg, tenant) = registry_and_tenant("ordo_plans_stale").await;
    let second = Plans::on(&registry)
        .latest("1.1.0", "1.2.0")
        .await
        .expect("reads")
        .expect("stored");
    let err = evolve::run_step(&registry, &tenant, "acme", &second, OWNER)
        .await
        .expect_err("the tenant is at 1.0.0");
    assert!(matches!(err, EvolveRefusal::Stale { .. }), "{err:?}");
    let text = err.to_string();
    assert!(text.contains("records version `1.0.0`"), "{text}");
    assert!(text.contains("starts from `1.1.0`"), "{text}");
    assert!(text.contains("ordo evolve --tenant"), "{text}");

    // Drift: the tenant records 1.0.0 and lacks its `body` column.
    tenant_pg
        .exec("ALTER TABLE note DROP COLUMN body")
        .expect("drift");
    let first = Plans::on(&registry)
        .latest("1.0.0", "1.1.0")
        .await
        .expect("reads")
        .expect("stored");
    let err = evolve::run_step(&registry, &tenant, "acme", &first, OWNER)
        .await
        .expect_err("a drifted database is refused");
    assert!(matches!(err, EvolveRefusal::Drifted { .. }), "{err:?}");
    assert!(err.to_string().contains("body"), "{err}");
    assert_eq!(
        one(
            &tenant_pg,
            "SELECT count(*) FROM information_schema.columns \
             WHERE table_name = 'note' AND column_name = 'pinned'"
        ),
        "0",
        "a refused step ran"
    );
}

/// **A stored digest this release does not render is refused at run
/// time**, and a missing step refuses the replay naming the command that
/// renders it.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_digest_or_a_missing_step_is_refused() {
    let (reg_pg, registry, _tenant_pg, tenant) = registry_and_tenant("ordo_plans_digest").await;
    reg_pg
        .exec(
            "UPDATE \"$plans\" SET digest = 'sha256:feed' \
             WHERE from_version = '1.0.0' AND to_version = '1.1.0'",
        )
        .expect("tampered");
    let err = evolve::replay(&registry, &tenant, "acme", "1.3.0", OWNER)
        .await
        .expect_err("the stored digest does not render");
    assert!(
        matches!(err, EvolveRefusal::DigestMismatch { .. }),
        "{err:?}"
    );

    reg_pg
        .exec("DELETE FROM \"$plans\" WHERE from_version = '1.1.0'")
        .expect("a step removed");
    let err = evolve::path(&registry, "1.0.0", "1.3.0")
        .await
        .expect_err("no path");
    assert!(matches!(err, EvolveRefusal::NoPath { .. }), "{err:?}");
    assert!(err.to_string().contains("ordo evolve --from"), "{err}");
}

/// A resolver that routes the tenant `acme` to its own database and
/// everything else to the control database.
struct Routed {
    control: Pool,
    acme: Pool,
}

impl PoolResolver for Routed {
    fn resolve<'a>(&'a self, space: &'a SpaceId) -> ordo_exec::route::Resolving<'a> {
        Box::pin(async move {
            Ok(if space.0 == "acme" {
                self.acme.clone()
            } else {
                self.control.clone()
            })
        })
    }

    fn targets<'a>(&'a self) -> Targets<'a> {
        Box::pin(async move {
            Ok(vec![
                Target {
                    label: "default".into(),
                    pool: Ok(self.control.clone()),
                },
                Target {
                    label: "acme".into(),
                    pool: Ok(self.acme.clone()),
                },
            ])
        })
    }
}

async fn run(
    ops: &apply_op::DeploymentOps,
    name: &str,
    v: serde_json::Value,
) -> Result<ordo_api::ExecResult, ordo_api::ExecError> {
    let b = BoundParams(v.as_object().unwrap().clone());
    deploy_ops::execute(ops, None, name, "home", &b, OWNER).await
}

fn row(r: &ordo_api::ExecResult) -> serde_json::Value {
    r.rows[0].clone()
}

/// **Through the door**: `evolve` stores and records the act, `plans`
/// lists it, `replay` brings the tenant's own database through 3 steps and
/// pins the tenant.
#[tokio::test(flavor = "multi_thread")]
async fn the_door_stores_lists_and_replays() {
    let (_reg_pg, registry) = empty("ordo_plans_door_reg").await;
    let (tenant_pg, tenant_db) = empty("ordo_plans_door_tenant").await;
    tenants::ensure_table(&registry).await.expect("$spaces");
    let c = chain();
    let v1 = Program::compile(&c[0]).expect("compiles");
    // The deployment applies and activates 1.0.0, so its tenant is pinned
    // there; the rest are stored.
    apply_op::run_program(
        &registry,
        &SinglePool::new(registry.clone()),
        &v1,
        vec![],
        "dev:ada",
        "t",
        true,
    )
    .await
    .expect("applies");
    for s in &c[1..] {
        store(&registry, s).await;
    }
    assert!(
        tenants::reserve(&registry, "acme", "acme", "dev:ada", 10, None)
            .await
            .expect("reserved")
    );
    tenants::activate(&registry, "acme", 11)
        .await
        .expect("active");
    Versions::on(&registry)
        .pin("acme", "1.0.0", "dev:ada", 12)
        .await
        .expect("pinned");
    let (_, created) = sa::apply(&tenant_db, &v1, "test", "test").await;
    assert!(
        matches!(created, Ok(sa::Applied::Created(_))),
        "{created:?}"
    );

    let stream = Arc::new(ordo_secevent::Recorder::default());
    let ops = apply_op::DeploymentOps::recording(
        registry.clone(),
        Arc::new(Routed {
            control: registry.clone(),
            acme: tenant_db.clone(),
        }),
        "home",
        Some(stream.clone()),
    );
    let mut digests = Vec::new();
    for w in ["1.0.0", "1.1.0", "1.2.0", "1.3.0"].windows(2) {
        let r = run(
            &ops,
            deploy_ops::EVOLVE,
            serde_json::json!({ "from": w[0], "to": w[1] }),
        )
        .await
        .expect("stores");
        let r = row(&r);
        assert_eq!(r["stored"], true, "{r}");
        assert!(r["ran"].is_null(), "{r}");
        digests.push(r["digest"].as_str().unwrap().to_string());
    }
    let listed = run(&ops, deploy_ops::PLANS, serde_json::json!({}))
        .await
        .expect("lists");
    assert_eq!(row(&listed)["plans"].as_array().unwrap().len(), 3);
    let one_edge = run(
        &ops,
        deploy_ops::PLANS,
        serde_json::json!({ "from": "1.1.0" }),
    )
    .await
    .expect("lists one");
    assert_eq!(row(&one_edge)["plans"][0]["digest"], digests[1].as_str());

    let replayed = run(
        &ops,
        deploy_ops::REPLAY,
        serde_json::json!({ "tenant": "acme", "to": "1.3.0" }),
    )
    .await
    .expect("replays");
    let r = row(&replayed);
    assert_eq!(r["steps"].as_array().unwrap().len(), 3, "{r}");
    assert_eq!(r["pinned"]["to"], "1.3.0", "{r}");
    assert_eq!(
        Versions::on(&registry)
            .pin_of("acme")
            .await
            .expect("reads")
            .and_then(|p| p.version)
            .as_deref(),
        Some("1.3.0")
    );
    assert_eq!(
        one(
            &tenant_pg,
            "SELECT to_version FROM \"$migrations\" WHERE phase <> 'failed' ORDER BY seq DESC LIMIT 1"
        ),
        "1.3.0"
    );

    let acts: Vec<String> = stream
        .drain_all(ordo_commandlog::Timestamp(u64::MAX / 2))
        .into_iter()
        .filter_map(|e| match e.kind {
            ordo_secevent::EventKind::Deploy { act, .. } => Some(act),
            _ => None,
        })
        .collect();
    assert_eq!(
        acts.iter().filter(|a| *a == "plan-stored").count(),
        3,
        "{acts:?}"
    );
    assert!(acts.iter().any(|a| a == "replayed"), "{acts:?}");

    // Refusals at the door: an unknown tenant, and a step from a version
    // that is not stored.
    let err = run(
        &ops,
        deploy_ops::REPLAY,
        serde_json::json!({ "tenant": "nobody" }),
    )
    .await
    .expect_err("no such tenant");
    assert_eq!(err.code, ErrorCode::NotFound, "{err:?}");
    let err = run(
        &ops,
        deploy_ops::EVOLVE,
        serde_json::json!({ "from": "9.9.9", "to": "1.3.0" }),
    )
    .await
    .expect_err("not stored");
    assert_eq!(err.code, ErrorCode::NotFound, "{err:?}");
}

/// **F1: a grant that opens a changed table is listed**, outside the digest:
/// another deployment reads it through this one's door
/// (`grantee_grants::tables_read`).
#[tokio::test(flavor = "multi_thread")]
async fn a_removed_field_lists_the_grants_that_open_its_table() {
    let (_pg, pool) = empty("ordo_plans_readers").await;
    let with = |v: &str, fields: &str| {
        format!(
            "domain notes @ {v}\n\ngrant viewer {{\n  std.note.list\n}}\n\n\
             entity note {{\n{fields}}}\n\n\
             op allNotes unbounded =\n  note[title]\n"
        )
    };
    store(&pool, &with("1.0.0", "  title: text\n  body: text?\n")).await;
    store(&pool, &with("1.1.0", "  title: text\n")).await;
    let a = evolve::render(&pool, "1.0.0", "1.1.0", &Choices::default())
        .await
        .expect("renders");
    assert_eq!(a.readers.len(), 1, "{:?}", a.readers);
    let n = &a.readers[0];
    assert_eq!(n.grant, "grant viewer");
    assert_eq!(n.table, "note");
    assert_eq!(n.field.as_deref(), Some("body"));
    assert!(
        n.line()
            .contains("`grant viewer` opens `note` to another deployment"),
        "{}",
        n.line()
    );
    assert!(
        n.line()
            .contains("the grantee changes its `external` first"),
        "{}",
        n.line()
    );
}

/// **F4: `ordo rollback --dry-run` checks the version it would return to**
/// against the external tables as they are now. A pin does not cover a
/// foreign table, so a column renamed since is named, and nothing changes.
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_dry_run_names_an_external_the_version_can_no_longer_read() {
    let (pg, pool) = empty("ordo_plans_rollback_check").await;
    pg.exec(
        "DROP SCHEMA IF EXISTS crm CASCADE; CREATE SCHEMA crm; \
         CREATE TABLE crm.customers (customer_id bigint PRIMARY KEY, full_name text NOT NULL)",
    )
    .expect("the foreign table");
    let reads = "domain desk @ 1.0.0\n\n\
         external patrons (key: pat) from crm.customers shared {\n  id <- \"customer_id\"\n  \
         name: text <- \"full_name\"\n}\n\n\
         entity ticket {\n  subject: text\n}\n\n\
         op patronNames unbounded =\n  patrons[name]\n";
    store(&pool, reads).await;
    let ok = evolve::rollback_check(&pool, None, "1.0.0")
        .await
        .expect("checks");
    assert!(ok.refusals.is_empty(), "{:?}", ok.refusals);

    pg.exec("ALTER TABLE crm.customers RENAME COLUMN full_name TO display_name")
        .expect("renamed outside Ordo");
    let found = evolve::rollback_check(&pool, None, "1.0.0")
        .await
        .expect("checks");
    assert_eq!(found.refusals.len(), 1, "{:?}", found.refusals);
    assert!(
        found.refusals[0].contains("full_name"),
        "{:?}",
        found.refusals
    );
    assert_eq!(found.active, None, "the dry run activated something");
}

/// The digest the step from 1.0.0 to 1.1.0 of [`chain`] rendered to before
/// op changes were listed (base `a7ff7af2`). Pinned: a stored plan the
/// release check re-renders must keep it.
const PLAIN_STEP_DIGEST: &str =
    "sha256:2dbc3a700097919265b7566ba2eca906df68fe1e1706bfdb23bdff389ec7f2b6";

/// **Op changes are listed, outside the digest.** 1.2.0 renames the
/// hand-written op `allNotes` to `latestNotes`; with no `prev` for ops it
/// is a removal and an addition, each listed. The live guest share over
/// `allNotes` in `acme` is counted, never read. The receipt names neither
/// op, so its digest is its own; a step with no op change keeps the digest
/// it rendered to before (pinned).
///
/// A regression looks like a moved pinned digest (every stored plan would
/// fail the release check), an op change in the receipt, or a renamed op
/// the plan says nothing about.
#[tokio::test(flavor = "multi_thread")]
async fn op_changes_are_listed_and_leave_the_digest_as_it_was() {
    use ordo_identity::grants::{GrantRegistry, NewGrant};
    use ordo_identity::principal::{GrantId, PrincipalId, SpaceId, Timestamp};

    let (pg, pool) = empty("ordo_plans_op_changes").await;
    let c = chain();
    store(&pool, &c[0]).await;
    store(&pool, &c[1]).await;
    let renamed = c[1]
        .replace("@ 1.1.0", "@ 1.2.0")
        .replace("op allNotes", "op latestNotes");
    store(&pool, &renamed).await;

    let plain = evolve::render(&pool, "1.0.0", "1.1.0", &Choices::default())
        .await
        .expect("renders");
    assert!(plain.ops.is_empty(), "{:?}", plain.ops);
    assert_eq!(plain.digest, PLAIN_STEP_DIGEST);

    // A live guest share over `allNotes`, and a revoked one, not counted.
    let grants = ordo_host::grants::PgGrantRegistry::new(pool.clone());
    grants.ensure_table().await.expect("registry");
    let fixture = ordo_conformance::Fixture::from_source(&c[1], "").expect("compiles");
    let pin = ordo_host::op_catalog::op_pin(&fixture, "allNotes").expect("a pin");
    // An agent's approval over it too, counted beside the share.
    for id in ["shr_gil", "shr_old", "gr_dlg_ann"] {
        grants
            .record(&NewGrant {
                id: GrantId(id.into()),
                space: SpaceId("acme".into()),
                principal: PrincipalId(format!("p_{id}")),
                client: None,
                pins: [("allNotes".to_string(), pin.clone())].into(),
                granted_at: Timestamp(1),
                expires: Timestamp(4_000_000_000),
            })
            .await
            .expect("recorded");
    }
    pg.exec("UPDATE \"$capabilitygrant\" SET revoked_at = 2 WHERE grant_id = 'shr_old'")
        .expect("revoked");

    let done = evolve::evolve(
        &pool,
        "1.1.0",
        "1.2.0",
        &Choices::default(),
        None,
        OWNER,
        10,
    )
    .await
    .expect("the step stores");
    assert_eq!(
        done.rendered.ops.lines(),
        [
            "op `allNotes` removed: a call to it is refused once this version serves",
            "    1 live guest share(s) and 1 live approval(s) for an agent or integration in \
             space `acme` name `allNotes`: their calls to it are refused once the space serves \
             this version",
            "op `latestNotes` added",
        ]
    );
    let receipt = ordo_plan::artifact::to_bytes(&done.rendered.receipt);
    assert!(
        !receipt.contains("allNotes") && !receipt.contains("latestNotes"),
        "{receipt}"
    );
    assert_eq!(
        done.rendered.digest,
        evolve::digest_of(&done.rendered.receipt)
    );
    assert_eq!(done.to_json()["ops"]["shares"][0]["shares"], 1);
    assert_eq!(done.to_json()["ops"]["shares"][0]["approvals"], 1);
}

/// **A tree run through the door, then activated** (`forward-gaps` ask 5):
/// the run pins the deployment's own space where it is, so the activation
/// can fence it, and a row 1.0.0 moves in between is placed with its
/// subtree. A regression leaves the own space unfenced, or `b` and `c`
/// under the parent they left.
#[tokio::test(flavor = "multi_thread")]
async fn the_door_activates_a_tree_with_every_row_in_its_place() {
    let (pg, registry) = empty("ordo_plans_door_tree").await;
    let shop = |version: &str, tree: &str| {
        format!(
            "domain shop @ {version}\n\nentity category {{\n  name: text\n  parent -> \
             category?{tree}\n}}\n\nop all unbounded =\n  category[id]\n"
        )
    };
    let flat = Program::compile(&shop("1.0.0", "")).expect("compiles");
    let pools = SinglePool::new(registry.clone());
    apply_op::run_program(&registry, &pools, &flat, vec![], "dev:ada", "t", true)
        .await
        .expect("applies");
    store(&registry, &shop("1.1.0", " tree")).await;
    for (id, parent) in [("a", "NULL"), ("b", "'a'"), ("c", "'b'"), ("d", "NULL")] {
        pg.exec(&format!(
            "INSERT INTO category (\"$space\", id, rev, name, parent) \
             VALUES ('home', '{id}', 1, '{id}', {parent})"
        ))
        .expect("a row");
    }
    let ops = apply_op::DeploymentOps::recording(registry.clone(), Arc::new(pools), "home", None);
    let ran = run(
        &ops,
        deploy_ops::EVOLVE,
        serde_json::json!({ "from": "1.0.0", "to": "1.1.0", "run": true }),
    )
    .await
    .expect("the step runs");
    assert!(row(&ran)["ran"]["ownSpace"].is_null(), "{:?}", row(&ran));
    let v = Versions::on(&registry);
    assert_eq!(
        v.own_pin().await.expect("read"),
        Some(("home".into(), "1.0.0".into(), 0)),
        "the own space stays where it is, under a pin"
    );
    // What 1.0.0 writes: the parent, and nothing else.
    pg.exec("UPDATE category SET parent = 'd' WHERE id = 'b'")
        .expect("1.0.0 moves b");
    run(
        &ops,
        deploy_ops::ACTIVATE,
        serde_json::json!({ "version": "1.1.0" }),
    )
    .await
    .expect("activates");
    assert_eq!(
        one(
            &pg,
            "SELECT string_agg(\"$path\" || depth, ' ' ORDER BY id) FROM category"
        ),
        "a/0 d/b/1 d/b/c/2 d/0"
    );
    assert_eq!(
        one(&pg, "SELECT epoch FROM \"$pin_fence\" WHERE space = 'home'"),
        "1",
        "1.0.0 writes the own space no more"
    );
}

// ── amounts converted in place, and what the version before writes ──────

/// `invoice.total` as `ty`, and an op that adds an invoice.
fn invoices(version: &str, ty: &str) -> String {
    format!(
        "domain shop @ {version}\n\nentity invoice {{\n  label: text\n  total: {ty}\n}}\n\n\
         op all unbounded =\n  invoice[label, total]\n\n\
         op add($label: text, $total: {ty}) =\n  \
         set invoice {{ label: $label, total: $total }}\n"
    )
}

/// A write node of `space` over `db` serving `source` under pin `epoch`.
/// `None`: the node has read no pin of the space.
struct Writer {
    exec: ordo_exec::Executor,
    fixture: Arc<ordo_conformance::Fixture>,
    log: Arc<std::sync::Mutex<ordo_conformance::WriteLog>>,
}

async fn writer(db: &str, source: &str, space: &str, epoch: impl Into<Option<i64>>) -> Writer {
    let epoch = epoch.into();
    let f = ordo_conformance::Fixture::from_source(source, "")
        .expect("compiles")
        .in_space(space);
    let id = SpaceId(space.to_string());
    let pool = Pool::connect(cfg(db)).await.expect("a pool");
    Writer {
        exec: ordo_exec::Executor {
            pool: match epoch {
                Some(e) => pool.for_space(&id).with_pin_epoch(e),
                None => pool.for_space(&id),
            },
            schema: f.schema.clone(),
            registry: f.registry.clone(),
            keys: f.keys.clone(),
            space: id,
        },
        fixture: Arc::new(f),
        log: Arc::new(std::sync::Mutex::new(ordo_conformance::WriteLog::serving(
            format!("{space}{}_", epoch.unwrap_or(-1)),
            Arc::new(|| 1),
        ))),
    }
}

impl Writer {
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

    /// Every amount, as a request reads them.
    async fn read(&self) -> Result<Vec<String>, String> {
        let page = self
            .exec
            .read_page_as("all", Some("p_ada"), 50, None)
            .await
            .map_err(|e| e.to_string())?;
        Ok(page
            .rows
            .iter()
            .map(|r| match &r["total"] {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect())
    }

    /// Add 29.99 again and again until a write is refused. Answers how
    /// many landed, and the refusal.
    async fn until_refused(self) -> (usize, String) {
        for n in 0..5_000 {
            if let Err(e) = self
                .write(&format!(r#"add($label: "w{n}", $total: 29.99)"#))
                .await
            {
                return (n, e);
            }
        }
        (5_000, "never refused".into())
    }
}

/// 1.0.0 applied and active with `x`, 1.1.0 stored with `y`, and the door.
async fn shop_deployment(stem: &str, x: &str, y: &str) -> (Pg, Pool, Arc<apply_op::DeploymentOps>) {
    let (pg, registry) = empty(stem).await;
    tenants::ensure_table(&registry).await.expect("$spaces");
    let first = Program::compile(&invoices("1.0.0", x)).expect("compiles");
    let pools = SinglePool::new(registry.clone());
    apply_op::run_program(&registry, &pools, &first, vec![], "dev:ada", "t", true)
        .await
        .expect("applies");
    store(&registry, &invoices("1.1.0", y)).await;
    let ops = apply_op::DeploymentOps::recording(registry.clone(), Arc::new(pools), "home", None);
    (pg, registry, ops)
}

/// **An amount the version before writes is never read at the wrong
/// places** (board task `direct-evolve-run-leaves-old-writes-unfenced`).
/// 1.0.0 writes 29.99 at 2 places while `ordo evolve --run` rescales the
/// field to 4, and after. A regression is 29.99 stored as 2999 beside
/// amounts at 4 places, which 1.1.0 reads as 0.2999.
#[tokio::test(flavor = "multi_thread")]
async fn a_rescale_run_directly_leaves_no_amount_at_the_old_places() {
    let (pg, registry, ops) = shop_deployment("ordo_plans_rescale", "money(2)", "money(4)").await;
    let old = writer(&pg.db, &invoices("1.0.0", "money(2)"), "home", 0).await;
    old.write(r#"add($label: "before", $total: 29.99)"#)
        .await
        .expect("1.0.0 writes");
    let writing = tokio::spawn(old.until_refused());
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let ran = run(
        &ops,
        deploy_ops::EVOLVE,
        serde_json::json!({
            "from": "1.0.0", "to": "1.1.0", "run": true, "places": "invoice.total=rescale",
        }),
    )
    .await
    .expect("the step runs");
    let (landed, why) = writing.await.expect("joins");
    assert_eq!(
        one(
            &pg,
            "SELECT string_agg(DISTINCT total::text, ' ') FROM invoice"
        ),
        "299900",
        "every amount is 29.99 at 4 places; {landed} landed, then: {why}"
    );
    assert!(landed > 0, "1.0.0 wrote while the step began");
    assert!(why.contains("pin_moved"), "{why}");

    // The own space serves the version its amounts are at. "Active" waits.
    assert_eq!(row(&ran)["ran"]["ownSpace"]["version"], "1.1.0");
    let v = Versions::on(&registry);
    assert_eq!(
        v.own_pin().await.expect("read"),
        Some(("home".into(), "1.1.0".into(), 1))
    );
    assert_eq!(v.active_version().await.unwrap().as_deref(), Some("1.0.0"));
    let new = writer(&pg.db, &invoices("1.1.0", "money(4)"), "home", 1).await;
    new.write(r#"add($label: "after", $total: 29.99)"#)
        .await
        .expect("1.1.0 writes");
    assert_eq!(
        one(&pg, "SELECT total FROM invoice WHERE label = 'after'"),
        "299900"
    );
}

/// **The same on a tenant's own database**, where the pin follows the step.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenants_rescale_leaves_no_amount_at_the_old_places() {
    let (_pg, registry, _) =
        shop_deployment("ordo_plans_rescale_reg", "money(2)", "money(4)").await;
    let (tpg, tenant) = empty("ordo_plans_rescale_tenant").await;
    let x = invoices("1.0.0", "money(2)");
    let first = Program::compile(&x).expect("compiles");
    let (_, made) = sa::apply(&tenant, &first, "test", "test").await;
    made.expect("the tenant's tables");
    tenants::reserve(&registry, "acme", "acme", "dev:ada", 10, None)
        .await
        .expect("reserved");
    tenants::activate(&registry, "acme", 11)
        .await
        .expect("active");
    let v = Versions::on(&registry);
    v.pin("acme", "1.0.0", "dev:ada", 12).await.expect("pinned");
    let (pins, _) = v.all_pins().await.expect("the pins");
    let epoch = pins
        .iter()
        .find(|(s, _, _)| s == "acme")
        .map(|(_, _, e)| *e)
        .expect("acme has a pin");
    let ops = apply_op::DeploymentOps::recording(
        registry.clone(),
        Arc::new(Routed {
            control: registry.clone(),
            acme: tenant.clone(),
        }),
        "home",
        None,
    );
    run(
        &ops,
        deploy_ops::EVOLVE,
        serde_json::json!({ "from": "1.0.0", "to": "1.1.0", "places": "invoice.total=rescale" }),
    )
    .await
    .expect("stores");
    let writing = tokio::spawn(writer(&tpg.db, &x, "acme", epoch).await.until_refused());
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    run(
        &ops,
        deploy_ops::REPLAY,
        serde_json::json!({ "tenant": "acme", "to": "1.1.0" }),
    )
    .await
    .expect("replays");
    let (landed, why) = writing.await.expect("joins");
    assert_eq!(
        one(
            &tpg,
            "SELECT string_agg(DISTINCT total::text, ' ') FROM invoice"
        ),
        "299900",
        "every amount is 29.99 at 4 places; {landed} landed, then: {why}"
    );
    assert!(landed > 0 && why.contains("pin_moved"), "{landed}: {why}");
}

/// **A decimal at fewer places**: 1.0.0's third digit would be rounded
/// away by the column, with nothing said.
#[tokio::test(flavor = "multi_thread")]
async fn a_decimal_at_fewer_places_rounds_nothing_the_version_before_writes() {
    let (pg, _registry, ops) =
        shop_deployment("ordo_plans_narrow", "decimal(3)", "decimal(2)").await;
    let old = writer(&pg.db, &invoices("1.0.0", "decimal(3)"), "home", 0).await;
    run(
        &ops,
        deploy_ops::EVOLVE,
        serde_json::json!({
            "from": "1.0.0", "to": "1.1.0", "run": true, "places": "invoice.total=rescale",
        }),
    )
    .await
    .expect("the step runs");
    let wrote = old.write(r#"add($label: "after", $total: 1.239)"#).await;
    assert!(
        wrote.as_ref().is_err_and(|e| e.contains("pin_moved")),
        "{wrote:?}: stored {}",
        one(&pg, "SELECT total FROM invoice")
    );
}

/// **A node that never read the own space's pin** (2 replicas): the first
/// direct run makes that pin, so the other node holds no epoch. It writes
/// before the run, as on a deployment that never evolved, and after the
/// conversion it is refused like any older node.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_with_no_pin_writes_no_amount_after_a_direct_rescale() {
    let (pg, _registry, ops) = shop_deployment("ordo_plans_no_epoch", "money(2)", "money(4)").await;
    let x = invoices("1.0.0", "money(2)");
    let old = writer(&pg.db, &x, "home", None).await;
    old.write(r#"add($label: "before", $total: 29.99)"#)
        .await
        .expect("a deployment that never evolved writes with no pin");
    let writing = tokio::spawn(old.until_refused());
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    run(
        &ops,
        deploy_ops::EVOLVE,
        serde_json::json!({
            "from": "1.0.0", "to": "1.1.0", "run": true, "places": "invoice.total=rescale",
        }),
    )
    .await
    .expect("the step runs");
    let (landed, why) = writing.await.expect("joins");
    assert_eq!(amounts(&pg), "299900", "{landed} landed, then: {why}");
    assert!(landed > 0 && why.contains("pin_moved"), "{landed}: {why}");
}

/// Every distinct stored amount.
fn amounts(pg: &Pg) -> String {
    one(
        pg,
        "SELECT string_agg(DISTINCT total::text, ' ' ORDER BY total::text) FROM invoice",
    )
}

/// `invoice` at `version`: `total` as `ty`, `label` as `label`, `more`
/// fields after it.
fn invoice_with(version: &str, ty: &str, label: &str, more: &str) -> String {
    invoices(version, ty).replace("label: text\n", &format!("label: {label}\n{more}"))
}

/// A shop at 1.0.0 (`money(2)`) with the tenant `acme` pinned there on its
/// own database, 1.1.0 (`money(4)`) and `last` stored, and both steps.
struct Path {
    tpg: Pg,
    registry: Pool,
    tenant: Pool,
    ops: Arc<apply_op::DeploymentOps>,
}

async fn a_path(stem: &str, last: &str) -> Path {
    let (_pg, registry, _) = shop_deployment(&format!("{stem}_reg"), "money(2)", "money(4)").await;
    store(&registry, last).await;
    let (tpg, tenant) = empty(&format!("{stem}_t")).await;
    let first = Program::compile(&invoices("1.0.0", "money(2)")).expect("compiles");
    let (_, made) = sa::apply(&tenant, &first, "test", "test").await;
    made.expect("the tenant's tables");
    tenants::reserve(&registry, "acme", "acme", "dev:ada", 10, None)
        .await
        .expect("reserved");
    tenants::activate(&registry, "acme", 11)
        .await
        .expect("active");
    Versions::on(&registry)
        .pin("acme", "1.0.0", "dev:ada", 12)
        .await
        .expect("pinned");
    let ops = apply_op::DeploymentOps::recording(
        registry.clone(),
        Arc::new(Routed {
            control: registry.clone(),
            acme: tenant.clone(),
        }),
        "home",
        None,
    );
    let to = Program::compile(last).expect("compiles").version;
    for step in [
        serde_json::json!({ "from": "1.0.0", "to": "1.1.0", "places": "invoice.total=rescale" }),
        serde_json::json!({
            "from": "1.1.0", "to": to,
            "places": if last.contains("money(6)") { "invoice.total=rescale" } else { "" },
            "fill": if last.contains("code: text") { "invoice.code=label" } else { "" },
        }),
    ] {
        run(&ops, deploy_ops::EVOLVE, step).await.expect("stores");
    }
    Path {
        tpg,
        registry,
        tenant,
        ops,
    }
}

/// `label` made unique by the step to 1.2.0, which 2 rows with one label
/// refuse ([`Path::two_the_same`]).
fn with_unique() -> String {
    invoice_with("1.2.0", "money(4)", "text unique", "")
}

impl Path {
    /// 2 rows with one label, as 1.0.0 writes them.
    async fn two_the_same(&self) {
        let (_, epoch) = self.pin().await;
        let old = writer(&self.tpg.db, &invoices("1.0.0", "money(2)"), "acme", epoch).await;
        for _ in 0..2 {
            old.write(r#"add($label: "same", $total: 29.99)"#)
                .await
                .expect("1.0.0 writes");
        }
    }

    /// The first step ran, and the process went away before it did anything
    /// more: the amounts are converted and `acme` is still pinned to 1.0.0.
    async fn crash_after_the_first_step(&self) {
        let (_, epoch) = self.pin().await;
        let steps = evolve::path(&self.registry, "1.0.0", "1.1.0")
            .await
            .expect("a stored step");
        let ctx = evolve::StepContext {
            fence: Some(("acme".into(), epoch + 1)),
            ..Default::default()
        };
        evolve::run_step_with(&self.registry, &self.tenant, "acme", &steps[0], OWNER, &ctx)
            .await
            .expect("the step runs");
    }

    async fn replay(&self, to: &str) -> Result<serde_json::Value, String> {
        self.replay_with(serde_json::json!({ "tenant": "acme", "to": to }))
            .await
    }

    async fn replay_with(&self, body: serde_json::Value) -> Result<serde_json::Value, String> {
        run(&self.ops, deploy_ops::REPLAY, body)
            .await
            .map(|r| row(&r))
            .map_err(|e| e.message)
    }

    /// `versions.served`, or none: a version it leaves out takes no pin.
    async fn served(&self, list: Option<&str>) {
        Versions::on(&self.registry)
            .set_setting(
                ordo_host::versions::VersionSetting::Served,
                list,
                OWNER,
                "the test's",
                20,
            )
            .await
            .expect("set");
    }

    /// `acme` is pinned to `source`'s version, writes there, and every
    /// amount is 29.99 at 4 places.
    async fn serves(&self, source: &str) {
        let (version, epoch) = self.pin().await;
        assert_eq!(version, Program::compile(source).expect("compiles").version);
        writer(&self.tpg.db, source, "acme", epoch)
            .await
            .write(r#"add($label: "after", $total: 29.99)"#)
            .await
            .expect("the version it is pinned to writes");
        assert_eq!(amounts(&self.tpg), "299900");
    }

    async fn pin(&self) -> (String, i64) {
        let p = Versions::on(&self.registry)
            .pin_of("acme")
            .await
            .expect("reads")
            .expect("a tenant");
        (p.version.expect("a pin"), p.epoch)
    }

    /// `acme` writes as 1.0.0 until it is refused.
    async fn writing(&self) -> tokio::task::JoinHandle<(usize, String)> {
        let (_, epoch) = self.pin().await;
        let x = invoices("1.0.0", "money(2)");
        let w = writer(&self.tpg.db, &x, "acme", epoch).await;
        w.write(r#"add($label: "before", $total: 29.99)"#)
            .await
            .expect("1.0.0 writes");
        let task = tokio::spawn(w.until_refused());
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        task
    }

    /// No amount is at the old places, and `acme` writes as `source`.
    async fn holds(&self, writing: tokio::task::JoinHandle<(usize, String)>, source: &str) {
        let (landed, why) = writing.await.expect("joins");
        assert_eq!(amounts(&self.tpg), "299900", "{landed} landed, then: {why}");
        assert!(why.contains("pin_moved"), "{landed}: {why}");
        let (version, epoch) = self.pin().await;
        assert_eq!(version, Program::compile(source).expect("compiles").version);
        writer(&self.tpg.db, source, "acme", epoch)
            .await
            .write(r#"add($label: "after", $total: 29.99)"#)
            .await
            .expect("the version it is pinned to writes");
        assert_eq!(amounts(&self.tpg), "299900");
    }
}

fn with_memo() -> String {
    invoice_with("1.2.0", "money(4)", "text", "  memo: text?\n")
}

/// **A rescale in the middle of a path** is walked in one replay: the
/// conversion fences the version before, and the pin follows the last step.
#[tokio::test(flavor = "multi_thread")]
async fn a_replay_walks_a_path_with_a_rescale_in_the_middle() {
    let p = a_path("ordo_plans_mid", &with_memo()).await;
    let writing = p.writing().await;
    let r = run(
        &p.ops,
        deploy_ops::REPLAY,
        serde_json::json!({ "tenant": "acme", "to": "1.2.0" }),
    )
    .await
    .expect("replays");
    assert_eq!(row(&r)["steps"].as_array().unwrap().len(), 2);
    p.holds(writing, &with_memo()).await;
}

/// **A rollout moves a tenant through the same path**, with no command run
/// by hand for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_rollout_moves_a_tenant_through_a_rescale_in_the_middle() {
    use ordo_host::rollouts::{self, Rollouts, StartOptions, Strategy};
    let p = a_path("ordo_plans_roll", &with_memo()).await;
    for step in [
        serde_json::json!({
            "from": "1.0.0", "to": "1.1.0", "run": true, "places": "invoice.total=rescale",
        }),
        serde_json::json!({ "from": "1.1.0", "to": "1.2.0", "run": true }),
    ] {
        run(&p.ops, deploy_ops::EVOLVE, step)
            .await
            .expect("the deployment's own database");
    }
    let writing = p.writing().await;
    let now = 1_762_344_000;
    Rollouts::on(&p.registry)
        .start(
            "1.2.0",
            &StartOptions {
                strategy: Some(Strategy::All),
                ..Default::default()
            },
            OWNER,
            now,
        )
        .await
        .expect("starts");
    let t = rollouts::tick(&p.ops, "node-a", now).await.expect("tick");
    assert_eq!(t.moved, ["acme"], "{t:?}");
    p.holds(writing, &with_memo()).await;
}

/// **The catch-up brings a tenant's database through the same path**: one
/// that is moving, and one already pinned to the serving version, whose
/// fence is its own pin's epoch.
#[tokio::test(flavor = "multi_thread")]
async fn the_catch_up_walks_a_rescale_in_the_middle() {
    for pinned_ahead in [false, true] {
        let p = a_path(
            &format!("ordo_plans_catch{}", pinned_ahead as u8),
            &with_memo(),
        )
        .await;
        let writing = p.writing().await;
        let v = Versions::on(&p.registry);
        if pinned_ahead {
            v.pin("acme", "1.2.0", "dev:ada", 13).await.expect("pinned");
        }
        let program = Program::compile(&with_memo()).expect("compiles");
        ordo_host::every_tenant::forward_database(
            &p.registry,
            &p.tenant,
            "acme",
            &["acme".to_string()],
            &program,
            "test",
            &Default::default(),
        )
        .await
        .expect("a stored path")
        .expect("walked");
        if !pinned_ahead {
            v.pin("acme", "1.2.0", "dev:ada", 13).await.expect("pinned");
        }
        p.holds(writing, &with_memo()).await;
    }
}

/// **A path that stops after the conversion** leaves the tenant on the
/// version its amounts are at, serving, and not on one that reads them
/// wrong. The step after it is refused here: 2 rows share a label.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_that_stops_after_a_rescale_leaves_the_tenant_where_its_amounts_are() {
    let last = invoice_with("1.2.0", "money(4)", "text unique", "");
    let p = a_path("ordo_plans_stops", &last).await;
    let (_, epoch) = p.pin().await;
    let old = writer(&p.tpg.db, &invoices("1.0.0", "money(2)"), "acme", epoch).await;
    for _ in 0..2 {
        old.write(r#"add($label: "same", $total: 29.99)"#)
            .await
            .expect("1.0.0 writes");
    }
    let writing = p.writing().await;
    let e = run(
        &p.ops,
        deploy_ops::REPLAY,
        serde_json::json!({ "tenant": "acme", "to": "1.2.0" }),
    )
    .await
    .expect_err("2 rows share a label");
    assert!(
        e.message.contains("`acme` is served `1.1.0`"),
        "{}",
        e.message
    );
    p.holds(writing, &invoices("1.1.0", "money(4)")).await;
}

/// **Back from a rescale** by a stored reverse step: the newer version is
/// fenced the same way, and every amount is at the older places.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_back_from_a_rescale_leaves_no_amount_at_the_newer_places() {
    let p = a_path("ordo_plans_back", &with_memo()).await;
    let replay = |to: &str| {
        let (ops, body) = (
            p.ops.clone(),
            serde_json::json!({ "tenant": "acme", "to": to }),
        );
        async move { run(&ops, deploy_ops::REPLAY, body).await.expect("replays") }
    };
    replay("1.1.0").await;
    let (_, epoch) = p.pin().await;
    let new = writer(&p.tpg.db, &invoices("1.1.0", "money(4)"), "acme", epoch).await;
    new.write(r#"add($label: "before", $total: 29.99)"#)
        .await
        .expect("1.1.0 writes");
    run(
        &p.ops,
        deploy_ops::EVOLVE,
        serde_json::json!({ "from": "1.1.0", "to": "1.0.0", "places": "invoice.total=rescale" }),
    )
    .await
    .expect("the reverse step stores");
    let writing = tokio::spawn(new.until_refused());
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    replay("1.0.0").await;
    let (landed, why) = writing.await.expect("joins");
    assert_eq!(amounts(&p.tpg), "2999", "{landed} landed, then: {why}");
    assert!(why.contains("pin_moved"), "{landed}: {why}");
    let (_, epoch) = p.pin().await;
    writer(&p.tpg.db, &invoices("1.0.0", "money(2)"), "acme", epoch)
        .await
        .write(r#"add($label: "after", $total: 29.99)"#)
        .await
        .expect("1.0.0 writes again");
    assert_eq!(amounts(&p.tpg), "2999");
}

/// **A restart between the run and the activation** boots: the active
/// version is at other places than the deployment's own database, which
/// holds the version the own space is pinned to. A database that fits
/// neither is still refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_boots_between_a_direct_rescale_and_its_activation() {
    let (pg, registry, ops) = shop_deployment("ordo_plans_boot", "money(2)", "money(4)").await;
    run(
        &ops,
        deploy_ops::EVOLVE,
        serde_json::json!({
            "from": "1.0.0", "to": "1.1.0", "run": true, "places": "invoice.total=rescale",
        }),
    )
    .await
    .expect("the step runs");
    let f = ordo_conformance::Fixture::from_source(&invoices("1.0.0", "money(2)"), "")
        .expect("compiles");
    // The shape gate dials its own connections.
    let gate = cfg(&pg.db);
    let boot = || {
        ordo_host::deploy::load_active(
            &registry,
            &gate,
            f.keys.clone(),
            ordo_conformance::fixture_space(),
        )
    };
    let up = boot().await.expect("the host boots");
    assert_eq!(up.version(), "1.0.0", "active waits for the activation");

    pg.exec("UPDATE \"$places\" SET places = 3")
        .expect("amounts at places no version declares");
    let why = boot().await.expect_err("refused").to_string();
    assert!(why.contains("money(3)"), "{why}");
}

/// **A direct step stored before it was refused** still is the shortest
/// path. The refusal names the commands that go round it, and they work.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_step_that_needs_its_own_step_names_the_way_round() {
    let p = a_path(
        "ordo_plans_round",
        &invoice_with("1.2.0", "money(4)", "text", "  code: text\n")
            .replace("total: $total }", "total: $total, code: $label }"),
    )
    .await;
    p.registry
        .rows(
            "INSERT INTO \"$plans\" (from_version, to_version, digest, options, receipt, \
             actor, at) SELECT a.from_version, b.to_version, a.digest, a.options || b.options, \
             a.receipt, a.actor, a.at FROM \"$plans\" a, \"$plans\" b \
             WHERE a.to_version = '1.1.0' AND b.to_version = '1.2.0'",
        )
        .await
        .expect("the direct step, as an older Ordo stored it");
    let e = run(
        &p.ops,
        deploy_ops::REPLAY,
        serde_json::json!({ "tenant": "acme", "to": "1.2.0" }),
    )
    .await
    .expect_err("the direct step");
    for said in [
        "places_need_own_step",
        "`ordo evolve --tenant acme --to 1.1.0`, then `ordo evolve --tenant acme --to 1.2.0`",
    ] {
        assert!(e.message.contains(said), "{}", e.message);
    }
    for to in ["1.1.0", "1.2.0"] {
        run(
            &p.ops,
            deploy_ops::REPLAY,
            serde_json::json!({ "tenant": "acme", "to": to }),
        )
        .await
        .unwrap_or_else(|e| panic!("--to {to}: {}", e.message));
    }
}

/// **The conversion landed and the step did not end**: here a table holds
/// the new index's name. The refusal says the amounts are converted and
/// writes wait, and the command it names finishes the step.
#[tokio::test(flavor = "multi_thread")]
async fn a_rescale_whose_step_did_not_end_says_so_and_runs_again() {
    let (pg, registry, ops) = shop_deployment("ordo_plans_half", "money(2)", "money(4)").await;
    store(
        &registry,
        &invoice_with("1.2.0", "money(4)", "text index", ""),
    )
    .await;
    let old = writer(&pg.db, &invoices("1.0.0", "money(2)"), "home", 0).await;
    old.write(r#"add($label: "before", $total: 29.99)"#)
        .await
        .expect("1.0.0 writes");
    let mut step = serde_json::json!({
        "from": "1.0.0", "to": "1.2.0", "places": "invoice.total=rescale",
    });
    let stored = row(&run(&ops, deploy_ops::EVOLVE, step.clone())
        .await
        .expect("stores"));
    let sql = stored["receipt"].to_string();
    let at = sql.find("CREATE INDEX").expect("an index in the step");
    let name = sql[at..]
        .split("invoice")
        .nth(1)
        .map(|rest| format!("invoice{}", rest.split(['\\', ' ']).next().unwrap()))
        .unwrap();
    pg.exec(&format!("CREATE TABLE \"{name}\" (x int)"))
        .expect("in the way");
    step["run"] = true.into();
    let e = run(&ops, deploy_ops::EVOLVE, step.clone())
        .await
        .expect_err("the index is not made");
    assert_eq!(amounts(&pg), "299900", "{}", e.message);
    for said in [
        "The stored values are converted",
        "`ordo evolve --from 1.0.0 --to 1.2.0 --places invoice.total=rescale --run`",
    ] {
        assert!(e.message.contains(said), "{}", e.message);
    }
    assert!(!e.message.contains("not run"), "{}", e.message);
    pg.exec(&format!("DROP TABLE \"{name}\""))
        .expect("out of the way");
    run(&ops, deploy_ops::EVOLVE, step).await.expect("ends");
    assert_eq!(
        Versions::on(&registry).own_pin().await.expect("read"),
        Some(("home".into(), "1.2.0".into(), 1))
    );
    assert_eq!(amounts(&pg), "299900");
    assert_eq!(
        one(
            &pg,
            &format!("SELECT count(*) FROM pg_class WHERE relname = '{name}' AND relkind = 'i'")
        ),
        "1",
        "and the index it stopped at is there"
    );
}

/// **The process went away between the conversion and the next step**, and
/// the run the refusal names stops again. That run starts past the
/// conversion, and still puts the tenant on the version its amounts are at.
/// A regression is a tenant left on 1.0.0 with every write refused and
/// nothing said.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_after_a_crash_opens_the_tenant_even_when_it_stops_again() {
    let p = a_path("ordo_plans_crash", &with_unique()).await;
    p.two_the_same().await;
    p.crash_after_the_first_step().await;
    let why = p.replay("1.2.0").await.expect_err("2 rows share a label");
    assert!(why.contains("`acme` is served `1.1.0`"), "{why}");
    p.serves(&invoices("1.1.0", "money(4)")).await;
}

/// **The version in the middle may not be served** (`versions.served`).
/// The tenant stays closed, and the refusal says so with the commands that
/// open it. The first one works once the setting allows it.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_middle_pin_names_the_commands_that_open_the_tenant() {
    for crashed in [false, true] {
        let p = a_path(
            &format!("ordo_plans_midpin{}", crashed as u8),
            &with_unique(),
        )
        .await;
        p.two_the_same().await;
        p.served(Some("1.0.0,1.2.0")).await;
        if crashed {
            p.crash_after_the_first_step().await;
        }
        for _ in 0..2 {
            let why = p.replay("1.2.0").await.expect_err("2 rows share a label");
            for said in [
                "every read and write of `acme` is refused",
                "versions.served",
                "`ordo evolve --tenant acme --to 1.1.0` opens it on `1.1.0`",
                "`ordo evolve --tenant acme --to 1.2.0`",
            ] {
                assert!(why.contains(said), "{said}: {why}");
            }
            assert_eq!(p.pin().await.0, "1.0.0");
        }
        p.served(None).await;
        p.replay("1.1.0").await.expect("opens it");
        p.serves(&invoices("1.1.0", "money(4)")).await;
    }
}

/// **A version that takes no pin** is refused while nothing has moved: the
/// tenant writes on, and its amounts stay where they are.
#[tokio::test(flavor = "multi_thread")]
async fn a_version_that_may_not_be_served_is_refused_before_anything_is_converted() {
    let p = a_path("ordo_plans_lastpin", &with_memo()).await;
    let (_, epoch) = p.pin().await;
    let old = writer(&p.tpg.db, &invoices("1.0.0", "money(2)"), "acme", epoch).await;
    old.write(r#"add($label: "before", $total: 29.99)"#)
        .await
        .expect("1.0.0 writes");
    p.served(Some("1.0.0,1.2.0")).await;
    let why = p.replay("1.1.0").await.expect_err("not served");
    assert!(why.contains("versions.served"), "{why}");
    old.write(r#"add($label: "still", $total: 29.99)"#)
        .await
        .expect("nothing was converted");
    assert_eq!(amounts(&p.tpg), "2999", "{why}");
}

/// **A backfill after the conversion stops at its budget** while the
/// version in the middle may not be served: the answer is no refusal, and
/// says the tenant is closed and what opens it.
#[tokio::test(flavor = "multi_thread")]
async fn a_backfill_stopped_at_its_budget_says_the_tenant_is_closed() {
    let last = invoice_with("1.2.0", "money(4)", "text  sealed", "");
    let p = a_path("ordo_plans_budget", &last).await;
    p.ops
        .backfill_keys
        .set(Arc::new(ordo_crypto::TestProvider::with_space("acme")))
        .ok()
        .expect("the keys");
    p.two_the_same().await;
    p.served(Some("1.0.0,1.2.0")).await;
    let short = serde_json::json!({
        "tenant": "acme", "to": "1.2.0", "budget": "1", "chunkRows": "1",
    });
    let r = p.replay_with(short.clone()).await.expect("no refusal");
    assert!(r["pinned"].is_null(), "{r}");
    let note = r["note"].as_str().unwrap_or_default();
    assert!(
        note.contains("every read and write of `acme` is refused")
            && note.contains("`ordo evolve --tenant acme --to 1.2.0`"),
        "{r}"
    );
    p.replay("1.2.0").await.expect("resumes and ends");
    p.serves(&last).await;
}

/// **A second conversion that did not end** past its amounts: the tenant
/// is on the version whose places they are at, never on the one between,
/// which would write 29.99 at 4 places beside amounts at 6.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_that_stops_after_2_rescales_opens_where_the_amounts_are() {
    let last = invoice_with("1.2.0", "money(6)", "text index", "");
    let p = a_path("ordo_plans_twice", &last).await;
    p.two_the_same().await;
    let name = {
        let rows = p
            .registry
            .rows("SELECT receipt FROM \"$plans\" WHERE to_version = '1.2.0'")
            .await
            .expect("the step");
        let sql = rows[0][0].clone().unwrap();
        let at = sql.find("CREATE INDEX").expect("an index in the step");
        let rest = sql[at..].split("invoice").nth(1).unwrap();
        format!("invoice{}", rest.split(['\\', ' ']).next().unwrap())
    };
    p.tpg
        .exec(&format!("CREATE TABLE \"{name}\" (x int)"))
        .expect("in the way");
    let why = p.replay("1.2.0").await.expect_err("the index is not made");
    assert_eq!(amounts(&p.tpg), "29990000", "{why}");
    let (version, epoch) = p.pin().await;
    assert_eq!(version, "1.2.0", "{why}");
    writer(&p.tpg.db, &last, "acme", epoch)
        .await
        .write(r#"add($label: "after", $total: 29.99)"#)
        .await
        .expect("writes");
    assert_eq!(amounts(&p.tpg), "29990000");

    // The run it names builds the index and ends.
    let index = || {
        one(
            &p.tpg,
            &format!("SELECT count(*) FROM pg_class WHERE relname = '{name}' AND relkind = 'i'"),
        )
    };
    p.tpg
        .exec(&format!("DROP TABLE \"{name}\""))
        .expect("out of the way");
    assert_eq!(index(), "0");
    p.replay("1.2.0").await.expect("ends");
    assert_eq!(index(), "1", "the step that stopped is finished");
    assert_eq!(p.pin().await.0, "1.2.0");
}

/// **An import as 1.0.0 after the conversion** writes nothing: its handle
/// is fenced as a request's is. A regression is 29.99 stored as 2999 beside
/// amounts at 4 places.
#[tokio::test(flavor = "multi_thread")]
async fn an_import_across_a_rescale_writes_no_amount_at_the_old_places() {
    let p = a_path("ordo_plans_import", &with_memo()).await;
    p.two_the_same().await;
    let dir = std::env::temp_dir().join(format!("ordo-plans-import-{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    let (exports, staging) = (dir.join("exports"), dir.join("staging"));
    std::fs::create_dir_all(staging.join("acme")).expect("a directory");
    let ops = exits(
        &p.registry,
        Arc::new(Routed {
            control: p.registry.clone(),
            acme: p.tenant.clone(),
        }),
        "acme",
        &exports,
        &staging,
    );
    let bound = |v: serde_json::Value| BoundParams(v.as_object().unwrap().clone());
    let out = ops
        .export("acme", &bound(serde_json::json!({})), "mem_a")
        .await
        .expect("exports");
    std::fs::rename(
        row(&out)["bundle"].as_str().expect("a directory"),
        staging.join("acme").join("b"),
    )
    .expect("staged");
    p.tpg.exec("DELETE FROM invoice").expect("an empty tenant");
    let import = || async {
        ops.import(
            "acme",
            &bound(serde_json::json!({ "bundle": "b", "name": "one" })),
            "mem_a",
        )
        .await
    };
    p.crash_after_the_first_step().await;
    let e = import().await.expect_err("1.0.0 may write no more");
    assert_eq!(e.code, ErrorCode::SpaceUnavailable, "{}", e.message);
    assert!(
        e.message.contains("`ordo evolve --tenant acme --to 1.0.0`"),
        "{}",
        e.message
    );
    assert_eq!(one(&p.tpg, "SELECT count(*) FROM invoice"), "0");
    // An export as 1.0.0 would record 29.99 as 2999.00.
    let e = ops
        .export("acme", &bound(serde_json::json!({})), "mem_a")
        .await
        .expect_err("1.0.0 reads these amounts wrong");
    assert_eq!(e.code, ErrorCode::SpaceUnavailable, "{}", e.message);

    // Back on 1.0.0, as the refusal says, the same import lands.
    p.replay("1.1.0").await.expect("the move ends");
    run(
        &p.ops,
        deploy_ops::EVOLVE,
        serde_json::json!({ "from": "1.1.0", "to": "1.0.0", "places": "invoice.total=rescale" }),
    )
    .await
    .expect("the reverse step stores");
    p.replay("1.0.0").await.expect("back");
    import().await.expect("lands");
    assert_eq!(amounts(&p.tpg), "2999");
    std::fs::remove_dir_all(&dir).ok();
}

/// **A read as 1.0.0 after the conversion** answers nothing rather than
/// 2999.00: the read's own snapshot holds the fence and the places. A read
/// under an older pin whose amounts did not move is served.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_under_a_moved_pin_never_answers_converted_amounts() {
    let p = a_path("ordo_plans_read", &with_memo()).await;
    p.two_the_same().await;
    let (_, epoch) = p.pin().await;
    let x = invoices("1.0.0", "money(2)");
    let old = writer(&p.tpg.db, &x, "acme", epoch).await;
    let unread = writer(&p.tpg.db, &x, "acme", None).await;
    for w in [&old, &unread] {
        assert_eq!(w.read().await.expect("reads"), ["29.99", "29.99"]);
    }
    p.crash_after_the_first_step().await;
    for w in [&old, &unread] {
        let why = w.read().await.expect_err("converted");
        assert!(why.contains("pin_moved"), "{why}");
    }
    // 1.1.0 and 1.2.0 hold the amounts at the same places, so a node a pin
    // behind still answers.
    let (_, before) = p.pin().await;
    let y = writer(
        &p.tpg.db,
        &invoices("1.1.0", "money(4)"),
        "acme",
        before + 1,
    )
    .await;
    assert_eq!(y.read().await.expect("reads"), ["29.9900", "29.9900"]);
    p.replay("1.2.0").await.expect("ends");
    p.tpg
        .exec("UPDATE \"$pin_fence\" SET epoch = epoch + 5")
        .expect("another node wrote under a newer pin");
    assert_eq!(y.read().await.expect("reads"), ["29.9900", "29.9900"]);
}

/// The exit ops over `registry`, bundles written under `exports` and read
/// from `staging`.
fn exits(
    registry: &Pool,
    pools: Arc<dyn PoolResolver>,
    space: &str,
    exports: &std::path::Path,
    staging: &std::path::Path,
) -> ordo_host::exit_ops::ExitOps {
    ordo_host::exit_ops::ExitOps {
        pool: registry.clone(),
        pools,
        keys: Arc::new(ordo_crypto::TestProvider::with_space(space)),
        policy: ordo_exec::cadence::LogPolicy::DEFAULT,
        bundles: exports.to_path_buf(),
        imports: Some(staging.to_path_buf()),
        door: None,
        stream: None,
        blobs: None,
        stores: None,
        finish: None,
        now: Arc::new(|| 1_700_000_000),
    }
}

/// **An import stopped by a move that converts nothing** says what it wrote
/// and ends when it is sent again: the rows in the space are its own, and
/// the space goes back to the bundle's version.
#[tokio::test(flavor = "multi_thread")]
async fn an_import_stopped_by_an_additive_move_goes_on_when_sent_again() {
    let p = a_path("ordo_plans_import_add", &with_memo()).await;
    let memo = invoice_with("1.0.1", "money(2)", "text", "  memo: text?\n");
    store(&p.registry, &memo).await;
    p.two_the_same().await;
    // More rows than one batch holds.
    p.tpg
        .exec(
            "INSERT INTO invoice SELECT (jsonb_populate_record(NULL::invoice, \
             to_jsonb(i) || jsonb_build_object( \
             'id', left(i.id, length(i.id) - 6) || lpad((n + 1000)::text, 6, '0'), \
             'label', 'n' || n))).* \
             FROM (SELECT * FROM invoice ORDER BY id LIMIT 1) i, generate_series(1, 1500) n",
        )
        .expect("1500 more rows");
    let dir = std::env::temp_dir().join(format!("ordo-plans-additive-{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    let (exports, staging) = (dir.join("exports"), dir.join("staging"));
    std::fs::create_dir_all(staging.join("acme")).expect("a directory");
    let ops = exits(
        &p.registry,
        Arc::new(Routed {
            control: p.registry.clone(),
            acme: p.tenant.clone(),
        }),
        "acme",
        &exports,
        &staging,
    );
    let bound = |v: serde_json::Value| BoundParams(v.as_object().unwrap().clone());
    let out = ops
        .export("acme", &bound(serde_json::json!({})), "mem_a")
        .await
        .expect("exports");
    let bundle = row(&out)["bundle"]
        .as_str()
        .expect("a directory")
        .to_string();
    std::fs::rename(bundle, staging.join("acme").join("b")).expect("staged");
    // Another node writes under a newer pin while the first batch lands.
    p.tpg
        .exec(
            "DELETE FROM invoice; \
             CREATE FUNCTION moved() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
             INSERT INTO \"$pin_fence\" VALUES ('acme', 99) \
             ON CONFLICT (\"space\") DO UPDATE SET \"epoch\" = 99; RETURN NULL; END $$; \
             CREATE TRIGGER moved AFTER INSERT ON invoice FOR EACH STATEMENT \
             EXECUTE FUNCTION moved()",
        )
        .expect("a move in the middle");
    let import = || async {
        ops.import(
            "acme",
            &bound(serde_json::json!({ "bundle": "b", "name": "one" })),
            "mem_a",
        )
        .await
    };
    let e = import().await.expect_err("fenced");
    assert_eq!(e.code, ErrorCode::SpaceUnavailable, "{}", e.message);
    assert!(
        e.message.contains("It wrote 1000 row(s), which stay")
            && e.message
                .contains("send the same bundle under the same name"),
        "{}",
        e.message
    );
    p.tpg
        .exec("DROP FUNCTION moved() CASCADE; DELETE FROM \"$pin_fence\"")
        .expect("the move goes on");
    let step = serde_json::json!({ "from": "1.0.0", "to": "1.0.1" });
    run(&p.ops, deploy_ops::EVOLVE, step).await.expect("stores");
    p.replay("1.0.1").await.expect("the move ends");
    assert_eq!(p.pin().await.0, "1.0.1");

    // Somebody else's row is still refused.
    p.tpg
        .exec(
            "INSERT INTO invoice SELECT (jsonb_populate_record(NULL::invoice, \
             to_jsonb(i) || '{\"id\": \"invo_x\"}')).* FROM (SELECT * FROM invoice LIMIT 1) i",
        )
        .expect("a row of another's");
    let e = import().await.expect_err("not empty");
    assert!(e.message.contains("space_not_empty"), "{}", e.message);
    p.tpg
        .exec("DELETE FROM invoice WHERE id = 'invo_x'")
        .expect("gone");

    import().await.expect("goes on");
    assert_eq!(
        one(&p.tpg, "SELECT count(DISTINCT id) FROM invoice"),
        "1502"
    );
    assert_eq!(p.pin().await.0, "1.0.0");
    p.replay("1.0.1").await.expect("forward again");
    assert_eq!(amounts(&p.tpg), "2999");
    std::fs::remove_dir_all(&dir).ok();
}

/// **The deployment's own space after a direct rescale** is exported and
/// imported on the version its own pin names, before the activation. A
/// bundle of the version before is refused with a command that works there.
#[tokio::test(flavor = "multi_thread")]
async fn the_own_space_is_exported_on_the_version_its_pin_names() {
    let (pg, registry, evolve) =
        shop_deployment("ordo_plans_own_exit", "money(2)", "money(4)").await;
    let old = writer(&pg.db, &invoices("1.0.0", "money(2)"), "home", 0).await;
    old.write(r#"add($label: "a", $total: 29.99)"#)
        .await
        .expect("1.0.0 writes");
    let dir = std::env::temp_dir().join(format!("ordo-plans-own-{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    let (exports, staging) = (dir.join("exports"), dir.join("staging"));
    std::fs::create_dir_all(staging.join("home")).expect("a directory");
    let ops = exits(
        &registry,
        Arc::new(SinglePool::new(registry.clone())),
        "home",
        &exports,
        &staging,
    );
    let bound = |v: serde_json::Value| BoundParams(v.as_object().unwrap().clone());
    let export = |to: &'static str| {
        let (ops, staging) = (&ops, &staging);
        async move {
            let out = ops
                .export("home", &bound(serde_json::json!({})), "mem_a")
                .await
                .unwrap_or_else(|e| panic!("{to}: {}", e.message));
            let from = row(&out)["bundle"].as_str().unwrap().to_string();
            std::fs::rename(from, staging.join("home").join(to)).expect("staged");
        }
    };
    let import = |bundle: &'static str| {
        let ops = &ops;
        async move {
            let b = serde_json::json!({ "bundle": bundle, "name": bundle });
            ops.import("home", &bound(b), "mem_a").await
        }
    };
    export("before").await;
    run(
        &evolve,
        deploy_ops::EVOLVE,
        serde_json::json!({
            "from": "1.0.0", "to": "1.1.0", "run": true, "places": "invoice.total=rescale",
        }),
    )
    .await
    .expect("the step runs");
    export("after").await;
    pg.exec("DELETE FROM invoice").expect("empty");
    import("after").await.expect("lands on 1.1.0");
    assert_eq!(amounts(&pg), "299900");

    pg.exec("DELETE FROM invoice").expect("empty");
    let e = import("before").await.expect_err("1.0.0's amounts");
    let command = "`ordo evolve --from 1.1.0 --to 1.0.0 --places invoice.total=rescale --run`";
    assert!(e.message.contains(command), "{}", e.message);
    run(
        &evolve,
        deploy_ops::EVOLVE,
        serde_json::json!({
            "from": "1.1.0", "to": "1.0.0", "run": true, "places": "invoice.total=rescale",
        }),
    )
    .await
    .expect("as the refusal says");
    import("before").await.expect("lands");
    assert_eq!(amounts(&pg), "2999");
    std::fs::remove_dir_all(&dir).ok();
}
