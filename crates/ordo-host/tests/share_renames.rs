//! **A guest share's names follow a rename** (owner, 2026-12-22; board task
//! `renames-a-guest-share-stops-working`; `ordo_evolution::grant_names`).
//!
//! A share grant stores the ops it opens and pins the entities, fields and
//! guard walks they reach. 1.1.0 renames `projects`, which has `acl`, to
//! `workstreams`: its link `projectsAccess` and its derived ops are renamed
//! with it. A share made on 1.0.0 must still open after the rename, on a
//! tenant move with dual writes, after a revert inside the soak, and on a
//! stored step activated for the deployment (`ordo evolve --run`, the path
//! an entity rename takes instead of `ordo apply`). Closing it after the
//! rename takes back its rows under both names. A share the rename does not
//! touch is left byte for byte.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use ordo_conformance::{Fixture, Pg};
use ordo_exec::{Pool, PoolConfig};
use ordo_host::evolve::{self, StepContext};
use ordo_host::grants::PgGrantRegistry;
use ordo_host::member_ops::MemberOps;
use ordo_host::schema_apply::{Choices, Program};
use ordo_host::share_ops::ShareOps;
use ordo_host::tickets::{MemoryTicketStore, Tickets};
use ordo_host::versions::{MovePhase, Versions};
use ordo_host::Served;
use ordo_identity::grants::{GrantRegistry, NewGrant};
use ordo_identity::principal::{GrantId, PrincipalId, SpaceId, Timestamp};
use ordo_identity::AccessEngine;

const OWNER: &str = "deployment-owner:ada";
const SPACE: &str = "acme";
/// Far past the suite's clock, within a `bigint`.
const ENDS: u64 = 4_000_000_000;

fn work(version: &str, root: &str) -> String {
    let header = if root == "projects" {
        root.to_string()
    } else {
        format!("{root} (prev: projects)")
    };
    format!(
        "domain work @ {version}\n\n\
         entity {header} {{\n  name: text\n  acl (read, admin)\n}}\n\n\
         entity memos {{\n  body: text\n  acl (read, admin)\n}}\n"
    )
}

async fn empty(stem: &str) -> (Pg, Pool) {
    let pg = Pg::scoped(stem);
    pg.exec("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .expect("reset");
    let pool = Pool::connect(PoolConfig {
        db: pg.db.clone(),
        size: 3,
        ..PoolConfig::from_env()
    })
    .await
    .expect("a pool");
    (pg, pool)
}

async fn apply_source(pool: &Pool, source: &str) {
    let program = Program::compile(source).expect("compiles");
    ordo_host::apply_op::run_program(
        pool,
        &ordo_exec::route::SinglePool::new(pool.clone()),
        &program,
        vec![],
        OWNER,
        "t",
        true,
    )
    .await
    .expect("applies");
}

async fn store(pool: &Pool, source: &str) {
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
}

fn one(pg: &Pg, sql: &str) -> String {
    pg.query(sql)
        .expect("query")
        .first()
        .and_then(|r| r.first().cloned().flatten())
        .unwrap_or_default()
}

/// Ada owns `acme`. Gil is a guest reading `p1`; Mo is a guest reading the
/// memo `m1`, which no rename touches.
const CREW: &str = "INSERT INTO members (\"$space\", id, rev, principal, \"displayName\", kind, \
     \"memberCount\", role, status, joined) VALUES \
     ('acme', 'mem_ada', 1, 'p_ada', 'Ada', 'principal', 1, 'owner', 'active', '2024-03-01'), \
     ('acme', 'mem_g', 1, 'p_g', 'Gil', 'principal', 1, NULL, 'active', '2024-03-01'), \
     ('acme', 'mem_m', 1, 'p_m', 'Mo', 'principal', 1, NULL, 'active', '2024-03-01'); \
     INSERT INTO projects (\"$space\", id, rev, name) VALUES ('acme', 'p1', 1, 'One'); \
     INSERT INTO \"projectsAccess\" (\"$space\", id, rev, project, member, level) VALUES \
     ('acme', 'pa_1', 1, 'p1', 'mem_ada', 'admin'), ('acme', 'pa_2', 1, 'p1', 'mem_g', 'read'); \
     INSERT INTO memos (\"$space\", id, rev, body) VALUES ('acme', 'm1', 1, 'Hi'); \
     INSERT INTO \"memosAccess\" (\"$space\", id, rev, memo, member, level) VALUES \
     ('acme', 'ma_1', 1, 'm1', 'mem_m', 'read')";

fn seat(id: &str, role: Option<&str>, principal: &str) -> Vec<Option<String>> {
    vec![
        Some(SPACE.into()),
        Some(id.into()),
        role.map(String::from),
        Some("active".into()),
        Some(principal.into()),
        Some("principal".into()),
    ]
}

type Pins = Arc<Mutex<String>>;

/// The door's engine serving both versions, the tenant's version read from
/// `pin`.
fn engine(x: &str, y: &str, pin: &Pins) -> Arc<AccessEngine> {
    let fx = Fixture::from_source(x, "").expect("1.0.0 compiles");
    let fy = Arc::new(Fixture::from_source(y, "").expect("1.1.0 compiles"));
    let served = Served {
        active: Some("1.0.0".into()),
        others: vec![("1.1.0".into(), fy)],
    };
    let e = ordo_host::engine_from_directory_served(
        &fx,
        &served,
        &[
            seat("mem_ada", Some("owner"), "p_ada"),
            seat("mem_g", None, "p_g"),
            seat("mem_m", None, "p_m"),
        ],
        &Default::default(),
        &Default::default(),
        &Default::default(),
        &ordo_host::delegable::DelegablePolicy::closed(),
        &ordo_host::access_template::AccessTemplate::none(),
    )
    .expect("engine");
    let read = pin.clone();
    e.set_tenant_versions(Arc::new(move |_: &SpaceId| {
        Some(read.lock().unwrap().clone())
    }));
    Arc::new(e)
}

/// No acl row is written by these tests: the shares are made already.
struct NoAcl;

impl ordo_host::share_accept::AclRunner for NoAcl {
    fn grant<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<(), ordo_api::ExecError>> {
        Box::pin(async { Err(ordo_api::ExecError::internal("not in this test")) })
    }
    fn revoke<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<(), ordo_api::ExecError>> {
        Box::pin(async { Err(ordo_api::ExecError::internal("not in this test")) })
    }
}

fn share_ops(pool: &Pool, grants: Arc<PgGrantRegistry>, engine: Arc<AccessEngine>) -> ShareOps {
    let now: Arc<dyn Fn() -> u64 + Send + Sync> = Arc::new(ordo_exec::clock::now_secs);
    ShareOps {
        tickets: Arc::new(Tickets::new(Arc::new(MemoryTicketStore::new()))),
        stream: None,
        now: now.clone(),
        max_secs: None,
        grants,
        members: Arc::new(MemberOps {
            control: pool.clone(),
            pools: Arc::new(ordo_exec::route::SinglePool::new(pool.clone())),
            directory: None,
            stream: None,
            refresh: None,
            now,
            managed: None,
        }),
        accept: Some(ordo_host::share_accept::AcceptWiring {
            engine: Arc::new(move || engine.clone()),
            acl: Arc::new(NoAcl),
        }),
    }
}

/// A share grant to `principal` over `op`, pinned as the tenant's version
/// pins it, recorded as an accept records it.
async fn share(e: &AccessEngine, grants: &PgGrantRegistry, id: &str, principal: &str, op: &str) {
    let g = e
        .grant_for(
            GrantId(id.into()),
            &SpaceId(SPACE.into()),
            BTreeSet::from([op.to_string()]),
            Timestamp(ENDS),
        )
        .expect("deployed");
    grants
        .record(&NewGrant {
            id: GrantId(id.into()),
            space: SpaceId(SPACE.into()),
            principal: PrincipalId(principal.into()),
            client: None,
            pins: g.pins().clone(),
            granted_at: Timestamp(1),
            expires: Timestamp(ENDS),
        })
        .await
        .expect("recorded");
}

/// The guest opens the window, and the door decides one call with it: the
/// ops the window holds, and whether `op` is allowed.
async fn opens(ops: &ShareOps, e: &AccessEngine, principal: &str, op: &str) -> (Vec<String>, bool) {
    let w = ops
        .window(SPACE, principal)
        .await
        .unwrap_or_else(|f| panic!("{principal}'s window: {f:?}"));
    let held: Vec<String> = w.pins.keys().cloned().collect();
    let claims = ordo_identity::TokenClaims {
        principal: PrincipalId(principal.into()),
        capability: Some(ordo_identity::CapabilityGrant::new(
            w.grant,
            SpaceId(SPACE.into()),
            w.pins,
            Timestamp(ENDS),
        )),
        client: None,
        user_presence_at: None,
        delegation: None,
        session: None,
    };
    let d = e.check(&claims, &SpaceId(SPACE.into()), op, Timestamp(2));
    (held, d.is_allow())
}

fn row(pg: &Pg, grant: &str) -> String {
    one(
        pg,
        &format!("SELECT op || ' ' || pin FROM \"$capabilitygrant\" WHERE grant_id = '{grant}'"),
    )
}

fn step_context() -> StepContext {
    StepContext {
        settings: ordo_host::backfill::BackfillSettings {
            chunk_rows: 25,
            ..Default::default()
        },
        ..Default::default()
    }
}

struct World {
    pg: Pg,
    pool: Pool,
    grants: Arc<PgGrantRegistry>,
    pin: Pins,
    engine: Arc<AccessEngine>,
    plan: evolve::StoredPlan,
}

async fn world(stem: &str) -> World {
    let (pg, pool) = empty(stem).await;
    ordo_host::tenants::ensure_table(&pool)
        .await
        .expect("$spaces");
    assert!(
        ordo_host::tenants::reserve(&pool, SPACE, SPACE, "dev:ada", 10, None)
            .await
            .expect("reserved")
    );
    ordo_host::tenants::activate(&pool, SPACE, 11)
        .await
        .expect("active");
    let (x, y) = (work("1.0.0", "projects"), work("1.1.0", "workstreams"));
    apply_source(&pool, &x).await;
    store(&pool, &y).await;
    pg.exec(CREW).expect("rows");
    pg.exec(ordo_host::grant_kills::DDL).expect("$grant_kills");
    let grants = Arc::new(PgGrantRegistry::new(pool.clone()));
    grants.ensure_table().await.expect("registry");
    let pin: Pins = Arc::new(Mutex::new("1.0.0".into()));
    let engine = engine(&x, &y, &pin);
    share(&engine, &grants, "shr_gil", "p_g", "std.projects.get").await;
    share(&engine, &grants, "shr_mo", "p_m", "std.memos.get").await;
    let plan = evolve::evolve(&pool, "1.0.0", "1.1.0", &Choices::default(), None, OWNER, 1)
        .await
        .expect("the step stores")
        .plan;
    World {
        pg,
        pool,
        grants,
        pin,
        engine,
        plan,
    }
}

/// **A share follows a tenant move, a revert inside the soak and a second
/// move, and closing it then takes back its rows under both names.**
///
/// A regression looks like the switch recording the share killed
/// (`$grant_kills`), a window refused on 1.1.0 or after the revert, a revert
/// that does not give back the consented row byte for byte, Mo's share
/// rewritten, or Gil's acl row left under one of the two names.
#[tokio::test(flavor = "multi_thread")]
async fn a_share_follows_a_tenant_move_and_its_revert_and_closes_under_both_names() {
    use ordo_host::dual_writes::{self, MoveContext};
    let w = world("ordo_share_renames_move").await;
    let ops = share_ops(&w.pool, w.grants.clone(), w.engine.clone());
    let (gil, mo) = (row(&w.pg, "shr_gil"), row(&w.pg, "shr_mo"));
    assert!(gil.starts_with("std.projects.get "), "{gil}");
    assert_eq!(
        opens(&ops, &w.engine, "p_g", "std.projects.get").await,
        (vec!["std.projects.get".to_string()], true)
    );

    let single = ordo_exec::route::SinglePool::new(w.pool.clone());
    let cx = MoveContext {
        control: &w.pool,
        pools: &single,
        spaces: None,
    };
    let week = 7 * 86_400;
    let moved = dual_writes::run(&cx, SPACE, &w.plan, &step_context(), week, OWNER)
        .await
        .expect("acme moves");
    assert_eq!(moved.phase, MovePhase::Soaking, "{moved:?}");
    *w.pin.lock().unwrap() = "1.1.0".into();
    // The switch rewrote the share before judging it: not killed.
    assert_eq!(
        one(&w.pg, "SELECT count(*) FROM \"$grant_kills\""),
        "0",
        "a rename alone kills no share"
    );
    let after = row(&w.pg, "shr_gil");
    assert!(after.starts_with("std.workstreams.get "), "{after}");
    assert!(after.contains("workstreamsAccess"), "{after}");
    assert!(!after.contains("projects"), "{after}");
    assert_eq!(
        row(&w.pg, "shr_mo"),
        mo,
        "a share the rename does not touch"
    );
    assert_eq!(
        opens(&ops, &w.engine, "p_g", "std.workstreams.get").await,
        (vec!["std.workstreams.get".to_string()], true)
    );
    assert!(opens(&ops, &w.engine, "p_m", "std.memos.get").await.1);

    // A revert inside the soak gives back the names the guest consented to.
    dual_writes::revert(&cx, SPACE, OWNER)
        .await
        .expect("acme reverts");
    *w.pin.lock().unwrap() = "1.0.0".into();
    assert_eq!(
        row(&w.pg, "shr_gil"),
        gil,
        "the consented row, byte for byte"
    );
    assert_eq!(
        opens(&ops, &w.engine, "p_g", "std.projects.get").await,
        (vec!["std.projects.get".to_string()], true)
    );

    // Moved again, then closed: the rows go under both names, once each.
    dual_writes::run(&cx, SPACE, &w.plan, &step_context(), week, OWNER)
        .await
        .expect("acme moves again");
    *w.pin.lock().unwrap() = "1.1.0".into();
    let held = |t: &str| {
        one(
            &w.pg,
            &format!("SELECT count(*) FROM \"{t}\" WHERE member = 'mem_g'"),
        )
    };
    assert_eq!(
        (held("projectsAccess"), held("workstreamsAccess")),
        ("1".into(), "1".into())
    );
    let left = ops.leave(SPACE, "p_g").await.expect("Gil leaves");
    assert_eq!(left.rows[0]["aclRows"], 1, "{:?}", left.rows);
    assert_eq!(left.rows[0]["suspended"], true, "{:?}", left.rows);
    assert_eq!(
        (held("projectsAccess"), held("workstreamsAccess")),
        ("0".into(), "0".into())
    );
    assert!(!w
        .grants
        .is_live(
            &SpaceId(SPACE.into()),
            &GrantId("shr_gil".into()),
            Timestamp(2)
        )
        .await
        .expect("read"));
    assert_eq!(
        one(&w.pg, "SELECT status FROM members WHERE id = 'mem_g'"),
        "suspended"
    );
    assert_eq!(
        one(
            &w.pg,
            "SELECT count(*) FROM \"memosAccess\" WHERE member = 'mem_m'"
        ),
        "1",
        "Mo keeps his row"
    );
}

/// **A share follows a stored step activated for the deployment**
/// (`ordo evolve --run`, then the activation): `acme` is on the
/// deployment's own database and moves with the activation, and no switch
/// of its own runs. The guest's next window restates the share; so would
/// any node that read the pin move.
///
/// A regression looks like the window refused after the activation, or
/// Mo's share rewritten.
#[tokio::test(flavor = "multi_thread")]
async fn a_share_follows_a_stored_step_and_its_activation() {
    let w = world("ordo_share_renames_run").await;
    let ops = share_ops(&w.pool, w.grants.clone(), w.engine.clone());
    let mo = row(&w.pg, "shr_mo");
    let ran = evolve::run_step(&w.pool, &w.pool, "deployment", &w.plan, OWNER).await;
    assert!(ran.is_ok(), "the step runs: {ran:?}");
    Versions::on(&w.pool)
        .activate("1.1.0", OWNER, ordo_commandlog::Timestamp(5))
        .await
        .expect("1.1.0 is active");
    let pinned = Versions::on(&w.pool).pin_of(SPACE).await.expect("pin");
    assert_eq!(pinned.and_then(|p| p.version).as_deref(), Some("1.1.0"));
    *w.pin.lock().unwrap() = "1.1.0".into();
    assert_eq!(
        opens(&ops, &w.engine, "p_g", "std.workstreams.get").await,
        (vec!["std.workstreams.get".to_string()], true)
    );
    assert!(row(&w.pg, "shr_gil").starts_with("std.workstreams.get "));
    assert_eq!(
        row(&w.pg, "shr_mo"),
        mo,
        "a share the rename does not touch"
    );
    assert!(opens(&ops, &w.engine, "p_m", "std.memos.get").await.1);
}

/// **A full pool at a move's switch is busy** (AGENTS.md rule 9): the
/// shares' names and the grants the new version refuses are read through
/// the pool, and a busy one keeps its class, so the move's switch answers
/// `server_busy` rather than a broken registry.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_pool_at_the_switch_is_busy() {
    let pg = Pg::scoped("ordo_share_switch_busy");
    pg.exec("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .expect("reset");
    let pool = Pool::connect(PoolConfig {
        db: pg.db.clone(),
        size: 1,
        acquire_timeout: std::time::Duration::from_millis(200),
        ..PoolConfig::from_env()
    })
    .await
    .expect("a pool");
    let held = pool.begin().await.expect("the one connection");
    let e = ordo_host::grant_names::follow(&pool, &[(SPACE.into(), "1.1.0".into())], 10)
        .await
        .expect_err("no connection to read the shares on");
    assert!(e.is_busy(), "{e}");
    let e = ordo_host::grant_kills::record_at_switch(&pool, SPACE, "1.0.0", "1.1.0", 10)
        .await
        .expect_err("no connection to read the grants on");
    assert!(e.is_busy(), "{e}");
    drop(held);
}
