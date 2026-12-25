//! **An approval follows a rename when only the name changed** (owner,
//! board, 2026-12-24; `ordo_evolution::grant_names`).
//!
//! A person approves an agent to call a list of ops for them: a delegation,
//! its request row listing the approved ops, and a capability grant pinning
//! each op. The agent holds a token minted from that grant. 1.1.0 renames
//! `projects`, which has `acl`, to `workstreams`, so its derived ops are
//! renamed with it. The stored names follow the switch and come back on a
//! revert, and the agent's token, minted before, still calls the renamed
//! op. A rename that also widens the op ends the approval until the person
//! approves again, and a revert does not bring it back.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use ordo_conformance::{Fixture, Pg};
use ordo_exec::{Pool, PoolConfig};
use ordo_host::evolve::{self, StepContext};
use ordo_host::grants::PgGrantRegistry;
use ordo_host::schema_apply::{Choices, Program};
use ordo_host::versions::{MovePhase, Versions};
use ordo_host::Served;
use ordo_identity::delegation::DelegationClaim;
use ordo_identity::grants::{GrantRegistry, NewGrant};
use ordo_identity::principal::{DelegationId, GrantId, PrincipalId, SpaceId, Timestamp};
use ordo_identity::{AccessEngine, CapabilityGrant, Decision, DenyReason, TokenClaims};

const OWNER: &str = "deployment-owner:ada";
const SPACE: &str = "acme";
const AGENT: &str = "agt_assistant";
const GRANT: &str = "gr_dlg_1";
/// Far past the suite's clock, within a `bigint`.
const ENDS: u64 = 4_000_000_000;

/// `projects` on 1.0.0; renamed `workstreams` on 1.1.0, with `extra`
/// fields when the rename also widens the op.
fn work(version: &str, root: &str, extra: &str) -> String {
    let header = if root == "projects" {
        root.to_string()
    } else {
        format!("{root} (prev: projects)")
    };
    format!(
        "domain work @ {version}\n\n\
         entity {header} {{\n  name: text\n{extra}  acl (read, admin)\n}}\n\n\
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

/// Ada owns `acme` and approved the agent.
const CREW: &str = "INSERT INTO members (\"$space\", id, rev, principal, \"displayName\", kind, \
     \"memberCount\", role, status, joined) VALUES \
     ('acme', 'mem_ada', 1, 'p_ada', 'Ada', 'principal', 1, 'owner', 'active', '2024-03-01'); \
     INSERT INTO projects (\"$space\", id, rev, name) VALUES ('acme', 'p1', 1, 'One')";

type Pins = Arc<Mutex<String>>;

/// The door's engine serving both versions, the tenant's version read from
/// `pin`.
fn engine(x: &str, y: &str, pin: &Pins) -> AccessEngine {
    let fx = Fixture::from_source(x, "").expect("1.0.0 compiles");
    let fy = Arc::new(Fixture::from_source(y, "").expect("1.1.0 compiles"));
    let served = Served {
        active: Some("1.0.0".into()),
        others: vec![("1.1.0".into(), fy)],
    };
    let seat = vec![
        Some(SPACE.into()),
        Some("mem_ada".into()),
        Some("owner".into()),
        Some("active".into()),
        Some("p_ada".into()),
        Some("principal".into()),
    ];
    let e = ordo_host::engine_from_directory_served(
        &fx,
        &served,
        &[seat],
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
    e
}

/// Ada's approval as the consent ceremony leaves it: the grant pinned as
/// the tenant's version pins it, recorded, and the request row naming the
/// approved ops. Answers the token the agent redeemed.
async fn approve(pg: &Pg, e: &AccessEngine, grants: &PgGrantRegistry, id: &str) -> TokenClaims {
    let ops = BTreeSet::from(["std.memos.get".to_string(), "std.projects.get".to_string()]);
    let g = e
        .grant_for(
            GrantId(id.into()),
            &SpaceId(SPACE.into()),
            ops.clone(),
            Timestamp(ENDS),
        )
        .expect("deployed");
    grants
        .record(&NewGrant {
            id: GrantId(id.into()),
            space: SpaceId(SPACE.into()),
            principal: PrincipalId(AGENT.into()),
            client: None,
            pins: g.pins().clone(),
            granted_at: Timestamp(1),
            expires: Timestamp(ENDS),
        })
        .await
        .expect("recorded");
    let list = ops.into_iter().collect::<Vec<_>>().join(",");
    pg.exec(&format!(
        "INSERT INTO \"$delegation_request\" (\"request_id\", \"$space\", \"agent\", \"person\", \
         \"ops\", \"term_secs\", \"binder\", \"created_at\", \"expires_at\", \"status\", \
         \"delegation_id\", \"grant_id\", \"granted_ops\", \"delegation_expires\") VALUES \
         ('req_{id}', 'acme', '{AGENT}', 'mem_ada', '{list}', 3600, 'h', 1, {ENDS}, 'redeemed', \
         'dlg_{id}', '{id}', '{list}', {ENDS})"
    ))
    .expect("the request row");
    token(g)
}

/// The agent's token: its own grant, acting for Ada.
fn token(grant: CapabilityGrant) -> TokenClaims {
    TokenClaims {
        principal: PrincipalId(AGENT.into()),
        capability: Some(grant),
        client: None,
        user_presence_at: None,
        delegation: Some(DelegationClaim {
            id: DelegationId("dlg_1".into()),
            space: SpaceId(SPACE.into()),
            delegator: PrincipalId("p_ada".into()),
            expires: Timestamp(ENDS),
        }),
        session: None,
    }
}

fn calls(e: &AccessEngine, claims: &TokenClaims, op: &str) -> Decision {
    e.check(claims, &SpaceId(SPACE.into()), op, Timestamp(2))
}

fn rows(pg: &Pg) -> String {
    one(
        pg,
        &format!(
            "SELECT string_agg(op || ' ' || pin, ' | ' ORDER BY op) FROM \"$capabilitygrant\" \
             WHERE grant_id = '{GRANT}'"
        ),
    )
}

fn listed(pg: &Pg) -> String {
    one(
        pg,
        &format!("SELECT granted_ops FROM \"$delegation_request\" WHERE grant_id = '{GRANT}'"),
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
}

/// `acme` on 1.0.0 with `y` stored beside it.
async fn world(stem: &str, y: &str) -> World {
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
    apply_source(&pool, &work("1.0.0", "projects", "")).await;
    store(&pool, y).await;
    pg.exec(CREW).expect("rows");
    pg.exec(ordo_host::grant_kills::DDL).expect("$grant_kills");
    pg.exec(ordo_host::consent::REQUEST_DDL)
        .expect("$delegation_request");
    let grants = Arc::new(PgGrantRegistry::new(pool.clone()));
    grants.ensure_table().await.expect("registry");
    World {
        pg,
        pool,
        grants,
        pin: Arc::new(Mutex::new("1.0.0".into())),
    }
}

/// **An agent's approval follows a tenant move and its revert, and the
/// token the agent already holds still calls the renamed op.** Both stores
/// follow: the grant's rows and the delegation request's list of approved
/// ops.
///
/// A regression looks like the switch recording the approval killed, a
/// row or list left under `projects`, the old token refused on
/// `std.workstreams.get`, or a revert that does not give back the
/// consented rows byte for byte.
#[tokio::test(flavor = "multi_thread")]
async fn an_approval_follows_a_tenant_move_and_its_revert() {
    use ordo_host::dual_writes::{self, MoveContext};
    let (x, y) = (
        work("1.0.0", "projects", ""),
        work("1.1.0", "workstreams", ""),
    );
    let w = world("ordo_approval_renames_move", &y).await;
    let e = engine(&x, &y, &w.pin);
    let agent = approve(&w.pg, &e, &w.grants, GRANT).await;
    let (before, list) = (rows(&w.pg), listed(&w.pg));
    assert_eq!(list, "std.memos.get,std.projects.get");
    assert!(calls(&e, &agent, "std.projects.get").is_allow());

    let plan = evolve::evolve(
        &w.pool,
        "1.0.0",
        "1.1.0",
        &Choices::default(),
        None,
        OWNER,
        1,
    )
    .await
    .expect("the step stores")
    .plan;
    let single = ordo_exec::route::SinglePool::new(w.pool.clone());
    let cx = MoveContext {
        control: &w.pool,
        pools: &single,
        spaces: None,
    };
    let week = 7 * 86_400;
    let moved = dual_writes::run(&cx, SPACE, &plan, &step_context(), week, OWNER)
        .await
        .expect("acme moves");
    assert_eq!(moved.phase, MovePhase::Soaking, "{moved:?}");
    *w.pin.lock().unwrap() = "1.1.0".into();
    assert_eq!(
        one(&w.pg, "SELECT count(*) FROM \"$grant_kills\""),
        "0",
        "a rename alone ends no approval"
    );
    let after = rows(&w.pg);
    assert!(after.contains("std.workstreams.get "), "{after}");
    assert!(!after.contains("projects"), "{after}");
    assert_eq!(listed(&w.pg), "std.memos.get,std.workstreams.get");
    // The token minted on 1.0.0, read in 1.1.0's names.
    assert!(
        calls(&e, &agent, "std.workstreams.get").is_allow(),
        "{:?}",
        calls(&e, &agent, "std.workstreams.get")
    );
    assert!(calls(&e, &agent, "std.memos.get").is_allow());
    // So is a token redeemed from the followed rows.
    let followed = w
        .grants
        .grants_of(&SpaceId(SPACE.into()), &PrincipalId(AGENT.into()))
        .await
        .expect("read")
        .into_iter()
        .filter_map(|g| ordo_identity::decode_pins(&g.pin))
        .flatten()
        .collect();
    let redeemed = token(CapabilityGrant::new(
        GrantId(GRANT.into()),
        SpaceId(SPACE.into()),
        followed,
        Timestamp(ENDS),
    ));
    assert!(calls(&e, &redeemed, "std.workstreams.get").is_allow());

    // A revert inside the soak gives back the names Ada approved.
    dual_writes::revert(&cx, SPACE, OWNER)
        .await
        .expect("acme reverts");
    *w.pin.lock().unwrap() = "1.0.0".into();
    assert_eq!(rows(&w.pg), before, "the consented rows, byte for byte");
    assert_eq!(listed(&w.pg), list);
    assert!(calls(&e, &agent, "std.projects.get").is_allow());
}

/// **A rename that also widens the op ends the approval, and it stays
/// ended until the person approves again.** 1.1.0 renames `projects` and
/// adds `budget`, so `std.workstreams.get` reads a field Ada never saw.
/// The switch records the grant killed; the token is refused on 1.1.0 and,
/// after the move back, on 1.0.0 too. A grant approved on 1.1.0 calls.
///
/// A regression looks like the widened op allowed, or the approval alive
/// again after the revert.
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_that_also_widens_the_op_ends_the_approval_until_consent_again() {
    let (x, y) = (
        work("1.0.0", "projects", ""),
        work("1.1.0", "workstreams", "  budget: text?\n"),
    );
    let w = world("ordo_approval_renames_wider", &y).await;
    let e = engine(&x, &y, &w.pin);
    let agent = approve(&w.pg, &e, &w.grants, GRANT).await;

    // The switch: the names follow first, then the grants 1.1.0 refuses
    // are recorded, as a move with dual writes does.
    let killed = ordo_host::grant_kills::record_at_switch(&w.pool, SPACE, "1.0.0", "1.1.0", 10)
        .await
        .expect("judged");
    assert_eq!(killed, [GRANT.to_string()]);
    *w.pin.lock().unwrap() = "1.1.0".into();
    assert!(rows(&w.pg).contains("std.workstreams.get "));
    match calls(&e, &agent, "std.workstreams.get") {
        Decision::Deny {
            reason: DenyReason::ManifestChanged,
            ..
        } => {}
        other => panic!("a widened op refuses the old approval: {other:?}"),
    }

    // Back on 1.0.0 the pins agree again; the kill holds.
    let kills = ordo_host::grant_kills::read_all(&w.pool)
        .await
        .expect("kills");
    e.set_killed_grants(Arc::new(move |s: &SpaceId, g: &GrantId| {
        kills.get(&(s.0.clone(), g.0.clone())).cloned()
    }));
    ordo_host::grant_names::follow(&w.pool, &[(SPACE.into(), "1.0.0".into())], 10)
        .await
        .expect("back");
    *w.pin.lock().unwrap() = "1.0.0".into();
    match calls(&e, &agent, "std.projects.get") {
        Decision::Deny {
            reason: DenyReason::GrantKilledByMove { .. },
            ..
        } => {}
        other => panic!("the approval stays ended: {other:?}"),
    }

    // Ada approves again on 1.1.0: a new grant, which calls.
    *w.pin.lock().unwrap() = "1.1.0".into();
    let again = e
        .grant_for(
            GrantId("gr_dlg_2".into()),
            &SpaceId(SPACE.into()),
            BTreeSet::from(["std.workstreams.get".to_string()]),
            Timestamp(ENDS),
        )
        .expect("deployed");
    assert!(calls(&e, &token(again), "std.workstreams.get").is_allow());
}

/// A node serving `source` alone, the tenant on its version: one that
/// never served the version before, as after a restart or on another
/// replica.
fn node(source: &str, version: &str) -> Arc<AccessEngine> {
    let f = Fixture::from_source(source, "").expect("compiles");
    let served = Served {
        active: Some(version.into()),
        others: vec![],
    };
    let seat = vec![
        Some(SPACE.into()),
        Some("mem_ada".into()),
        Some("owner".into()),
        Some("active".into()),
        Some("p_ada".into()),
        Some("principal".into()),
    ];
    let e = ordo_host::engine_from_directory_served(
        &f,
        &served,
        &[seat],
        &Default::default(),
        &Default::default(),
        &Default::default(),
        &ordo_host::delegable::DelegablePolicy::closed(),
        &ordo_host::access_template::AccessTemplate::none(),
    )
    .expect("engine");
    let v = version.to_string();
    e.set_tenant_versions(Arc::new(move |_: &SpaceId| Some(v.clone())));
    Arc::new(e)
}

/// The door of a node over `engine`, reading stored versions from `pool`.
fn door(engine: Arc<AccessEngine>, pool: &Pool) -> ordo_host::IdentityAccess {
    ordo_host::IdentityAccess::sharing(
        engine,
        ordo_identity::TokenKey::from_secret(b"approval-renames"),
        Box::new(|| 2),
        Arc::new(ordo_host::metrics::Metrics::new()),
    )
    .with_names(pool.clone())
}

/// **A token minted before a rename calls after a restart, and on a second
/// replica, and not only on the node that saw the move.** Each node here
/// never served 2.0.0, and the node's maps are forgotten between them as a
/// restart forgets them. The door reads the renames from the stored
/// versions when the token names one it has not read. Once 2.0.0 is no
/// longer stored, the token is refused as `versions_disagree`, naming the
/// fix (approve again).
///
/// A regression looks like the call allowed only where the node served
/// both versions, or a pruned version answered as anything but the typed
/// refusal.
#[tokio::test(flavor = "multi_thread")]
async fn a_token_from_before_the_rename_calls_after_a_restart_and_on_2_replicas() {
    use ordo_api::{AccessChecker, AccessDecision, TokenGate};
    // Versions of their own, so no other test here reads this map.
    let (x, y) = (
        work("2.0.0", "projects", ""),
        work("2.1.0", "workstreams", ""),
    );
    let (_pg, pool) = empty("ordo_approval_renames_restart").await;
    store(&pool, &x).await;
    store(&pool, &y).await;

    // The integration's token, minted while the tenant was on 2.0.0.
    let old = node(&x, "2.0.0");
    let g = old
        .grant_for(
            GrantId("gr_sync".into()),
            &SpaceId(SPACE.into()),
            BTreeSet::from(["std.projects.get".to_string()]),
            Timestamp(ENDS),
        )
        .expect("deployed");
    let token = ordo_identity::token::mint(
        &ordo_identity::TokenKey::from_secret(b"approval-renames"),
        &ordo_identity::TokenSpec {
            principal: PrincipalId(AGENT.into()),
            expires: Timestamp(ENDS),
            client: None,
            user_presence_at: None,
            capability: Some(g),
            delegation: None,
            session: None,
        },
    );
    let op = "std.workstreams.get";
    let allowed = |d: AccessDecision| matches!(d, AccessDecision::Allow { .. });

    for replica in ["after a restart", "a second replica"] {
        ordo_host::grant_names::forget_maps();
        let a = door(node(&y, "2.1.0"), &pool);
        assert!(
            !allowed(a.check(&token, SPACE, op)),
            "{replica}: nothing read yet"
        );
        assert_eq!(a.token_gate(&token, op).await, TokenGate::Pass, "{replica}");
        assert!(allowed(a.check(&token, SPACE, op)), "{replica}");
    }

    // 2.0.0 pruned: no map can be read, and the refusal is the typed one.
    pool.rows(
        "DELETE FROM \"$builds\" WHERE version = '2.0.0'; \
         DELETE FROM \"$artifacts\" WHERE version = '2.0.0'",
    )
    .await
    .expect("pruned");
    ordo_host::grant_names::forget_maps();
    let c = door(node(&y, "2.1.0"), &pool);
    assert_eq!(c.token_gate(&token, op).await, TokenGate::Pass);
    assert!(!allowed(c.check(&token, SPACE, op)));
    let said = c
        .versions_disagree(&token, SPACE, op)
        .expect("versions_disagree");
    assert!(said.contains("approve it again"), "{said}");
}

/// **A full pool during the follow is busy** (AGENTS.md rule 9): the
/// approvals are read through the pool, and a busy one keeps its class, so
/// the caller is told to retry rather than shown a broken registry.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_pool_during_the_follow_is_busy() {
    let pg = Pg::scoped("ordo_approval_follow_busy");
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
        .expect_err("no connection to read the approvals on");
    assert!(e.is_busy(), "{e}");

    // The door reading a token's renames on the same pool: told to retry.
    let g = node(&work("3.0.0", "projects", ""), "3.0.0")
        .grant_for(
            GrantId("gr_busy".into()),
            &SpaceId(SPACE.into()),
            BTreeSet::from(["std.projects.get".to_string()]),
            Timestamp(ENDS),
        )
        .expect("deployed");
    let token = ordo_identity::token::mint(
        &ordo_identity::TokenKey::from_secret(b"approval-renames"),
        &ordo_identity::TokenSpec {
            principal: PrincipalId(AGENT.into()),
            expires: Timestamp(ENDS),
            client: None,
            user_presence_at: None,
            capability: Some(g),
            delegation: None,
            session: None,
        },
    );
    let d = door(node(&work("3.1.0", "workstreams", ""), "3.1.0"), &pool);
    let gate = ordo_api::AccessChecker::token_gate(&d, &token, "std.workstreams.get").await;
    assert_eq!(gate, ordo_api::TokenGate::Busy);
    drop(held);
}
