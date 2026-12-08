//! **A person may see the list of their own tenants** (owner, 2026-09-29),
//! and nobody else may.
//!
//! `std.person.tenants` is a platform op with no parameter. The principal is
//! the one the door proved, so no call can name another person, and a tenant
//! is never shown which other tenants a person belongs to except to that
//! person. No database is needed: the engine is built from `members` rows as
//! the door builds it.

use std::sync::Arc;

use async_trait::async_trait;
use ordo_api::{AccessChecker, AccessDecision, BoundParams};
use ordo_conformance::Fixture;
use ordo_host::platform_ops::{self, PlatformOps, MY_TENANTS};
use ordo_host::quotas::{ExemptingGate, QuotaExemption};
use ordo_host::IdentityAccess;
use ordo_identity::grants::{GrantError, GrantRecord, GrantRegistry, NewGrant};
use ordo_identity::principal::{GrantId, PrincipalId, SpaceId, Timestamp};
use ordo_identity::{TokenKey, TokenSpec};

const PROGRAM: &str = "\
entity notes (key: nte) {
  title: text
}

op listNotes =
  notes[id, title]
";
const SECRET: &[u8] = b"my-tenants-secret";
const NOW: u64 = 1_000;

fn row(space: &str, id: &str, role: &str, status: &str, principal: &str) -> Vec<Option<String>> {
    [space, id, role, status, principal]
        .into_iter()
        .map(|s| Some(s.to_string()))
        .collect()
}

/// Ana: editor in A, viewer in B, suspended in D. Bo: viewer in A, owner in
/// C. Cy: nowhere.
fn members() -> Vec<Vec<Option<String>>> {
    vec![
        row("spc_a", "mem_a_ana", "editor", "active", "usr_ana"),
        row("spc_b", "mem_b_ana", "viewer", "active", "usr_ana"),
        row("spc_d", "mem_d_ana", "manager", "suspended", "usr_ana"),
        row("spc_a", "mem_a_bo", "viewer", "active", "usr_bo"),
        row("spc_c", "mem_c_bo", "owner", "active", "usr_bo"),
    ]
}

fn engine() -> ordo_identity::AccessEngine {
    let f = Fixture::from_source(PROGRAM, "").expect("the program compiles");
    ordo_host::engine_from_members(&f, &members()).expect("the engine builds")
}

struct NoGrants;

#[async_trait]
impl GrantRegistry for NoGrants {
    async fn record(&self, _: &NewGrant) -> Result<(), GrantError> {
        Ok(())
    }
    async fn revoke(&self, _: &SpaceId, _: &GrantId, _: Timestamp) -> Result<(), GrantError> {
        Ok(())
    }
    async fn callers_of(
        &self,
        _: &SpaceId,
        _: &str,
        _: Timestamp,
    ) -> Result<Vec<GrantRecord>, GrantError> {
        Ok(Vec::new())
    }
    async fn grants_of(
        &self,
        _: &SpaceId,
        _: &PrincipalId,
    ) -> Result<Vec<GrantRecord>, GrantError> {
        Ok(Vec::new())
    }
    async fn is_live(&self, _: &SpaceId, _: &GrantId, _: Timestamp) -> Result<bool, GrantError> {
        Ok(true)
    }
}

/// What the op answers for `caller` (a member id) bound to `space`.
async fn tenants_as(space: &str, caller: &str) -> Vec<(String, String, String)> {
    let ops = PlatformOps::new(Arc::new(engine()), Arc::new(NoGrants), Arc::new(|| NOW));
    let spec = platform_ops::specs()
        .into_iter()
        .find(|s| s.name == MY_TENANTS)
        .expect("the op is defined");
    let out = ops
        .execute(&spec, space, &BoundParams::default(), caller)
        .await
        .expect("it answers");
    out.rows
        .iter()
        .map(|r| {
            (
                r["space"].as_str().unwrap().to_string(),
                r["role"].as_str().unwrap().to_string(),
                r["status"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn t(space: &str, role: &str, status: &str) -> (String, String, String) {
    (space.into(), role.into(), status.into())
}

/// A person sees every tenant they belong to, with the role held in each,
/// whichever of them the call was made in.
#[tokio::test]
async fn a_person_sees_their_own_tenants_with_their_role_in_each() {
    let ana = vec![
        t("spc_a", "editor", "active"),
        t("spc_b", "viewer", "active"),
        t("spc_d", "manager", "suspended"),
    ];
    assert_eq!(tenants_as("spc_a", "mem_a_ana").await, ana);
    assert_eq!(tenants_as("spc_b", "mem_b_ana").await, ana);
}

/// Nobody else sees it: another person's call names only that person's
/// tenants, so a tenant both belong to (A) never reveals the rest of either.
#[tokio::test]
async fn nobody_sees_anybody_elses_tenants() {
    let bo = tenants_as("spc_a", "mem_a_bo").await;
    assert_eq!(
        bo,
        vec![
            t("spc_a", "viewer", "active"),
            t("spc_c", "owner", "active")
        ]
    );
    for (space, _, _) in &bo {
        assert_ne!(space, "spc_b", "Bo is not shown Ana's tenants");
        assert_ne!(space, "spc_d", "Bo is not shown Ana's tenants");
    }
}

fn token(principal: &str, presence: bool) -> String {
    ordo_identity::mint(
        &TokenKey::from_secret(SECRET),
        &TokenSpec {
            principal: PrincipalId(principal.into()),
            expires: Timestamp(NOW + 3_600),
            client: None,
            user_presence_at: presence.then_some(Timestamp(NOW)),
            capability: None,
            delegation: None,
            session: None,
        },
    )
}

fn door() -> IdentityAccess {
    IdentityAccess::new(
        engine(),
        TokenKey::from_secret(SECRET),
        Box::new(|| NOW),
        Arc::new(ordo_host::metrics::Metrics::new()),
    )
}

fn allowed(d: &IdentityAccess, who: &str, presence: bool, space: &str, op: &str) -> bool {
    matches!(
        d.check(&token(who, presence), space, op),
        AccessDecision::Allow { .. }
    )
}

/// The door lets a viewer call it with no presence at all (a password
/// session), refuses a person who is not a member of the tenant the call
/// names, and still keeps `callersOf` to managers behind step-up.
#[test]
fn the_door_serves_every_role_without_presence_and_refuses_strangers() {
    let d = door();
    assert!(
        allowed(&d, "usr_ana", false, "spc_b", MY_TENANTS),
        "a viewer, a password session"
    );
    assert!(
        allowed(&d, "usr_ana", false, "spc_a", MY_TENANTS),
        "an editor"
    );
    assert!(
        allowed(&d, "usr_bo", false, "spc_c", MY_TENANTS),
        "an owner"
    );
    assert!(
        !allowed(&d, "usr_cy", false, "spc_a", MY_TENANTS),
        "not a member there"
    );
    assert!(
        !allowed(&d, "usr_bo", false, "spc_b", MY_TENANTS),
        "not a member of that tenant"
    );
    assert!(!allowed(
        &d,
        "usr_ana",
        false,
        "spc_b",
        platform_ops::CALLERS_OF
    ));
}

/// **G6** (`plan-sharing.md`). A seat with no role is a guest, and the list
/// says so: `role` is null, where a member's is the word for their role. Dee
/// owns a tenant of her own (spc_own) and is a guest in Eli's (spc_eli).
#[tokio::test]
async fn a_guest_seat_is_listed_with_no_role_and_a_member_is_not_listed_as_a_guest() {
    let rows = vec![
        row("spc_own", "mem_own_dee", "owner", "active", "usr_dee"),
        // The guest seat: no role. `row` cannot say null, so it is spelt out.
        vec![
            Some("spc_eli".to_string()),
            Some("mem_eli_dee".to_string()),
            None,
            Some("active".to_string()),
            Some("usr_dee".to_string()),
        ],
        row("spc_eli", "mem_eli_eli", "owner", "active", "usr_eli"),
    ];
    let f = Fixture::from_source(PROGRAM, "").expect("the program compiles");
    let engine = ordo_host::engine_from_members(&f, &rows).expect("the engine builds");
    let ops = PlatformOps::new(Arc::new(engine), Arc::new(NoGrants), Arc::new(|| NOW));
    let spec = platform_ops::specs()
        .into_iter()
        .find(|s| s.name == MY_TENANTS)
        .expect("the op is defined");
    let out = ops
        .execute(&spec, "spc_own", &BoundParams::default(), "mem_own_dee")
        .await
        .expect("it answers");
    let listed: Vec<(String, Option<String>)> = out
        .rows
        .iter()
        .map(|r| {
            (
                r["space"].as_str().unwrap().to_string(),
                r["role"].as_str().map(str::to_string),
            )
        })
        .collect();
    assert_eq!(
        listed,
        vec![
            ("spc_eli".to_string(), None),
            ("spc_own".to_string(), Some("owner".to_string())),
        ],
        "the guest seat has a null role and the owned tenant names its role"
    );
    assert!(
        out.rows[0]["role"].is_null(),
        "null on the wire, not a word"
    );

    // Eli, who owns spc_eli, is not listed anywhere as a guest.
    let out = ops
        .execute(&spec, "spc_eli", &BoundParams::default(), "mem_eli_eli")
        .await
        .expect("it answers");
    assert_eq!(out.rows.len(), 1);
    assert_eq!(out.rows[0]["role"], "owner");
}

// ───── the deployment's own space answers any signed-in person (ask 37) ─────
//
// Owner, 2026-12-08: in the own space the op answers any signed-in person,
// seat or none, with their own seats. A regression looks like a person
// whose seats are all in tenants refused at home, a stranger answered in a
// tenant, an agent or a window answered, or a caller read as somebody
// else's member.

/// The deployment's own space.
const HOME: &str = "spc_home";

/// Bo owns the home. Ty holds seats in A and B and none at home. Gus is a
/// guest at home. Sue is suspended at home. Hal's member id at home is
/// `usr_ty`, Ty's principal id: the collision the opening refuses.
fn home_members() -> Vec<Vec<Option<String>>> {
    vec![
        row(HOME, "mem_home_bo", "owner", "active", "usr_bo"),
        row("spc_a", "mem_a_ty", "editor", "active", "usr_ty"),
        row("spc_b", "mem_b_ty", "viewer", "suspended", "usr_ty"),
        vec![
            Some(HOME.to_string()),
            Some("mem_home_gus".to_string()),
            None,
            Some("active".to_string()),
            Some("usr_gus".to_string()),
        ],
        row("spc_a", "mem_a_gus", "viewer", "active", "usr_gus"),
        row(HOME, "mem_home_sue", "viewer", "suspended", "usr_sue"),
        row("spc_c", "mem_c_sue", "owner", "active", "usr_sue"),
    ]
}

fn home_engine(rows: &[Vec<Option<String>>]) -> ordo_identity::AccessEngine {
    let f = Fixture::from_source(PROGRAM, "").expect("the program compiles");
    ordo_host::engine_from_members(&f, rows).expect("the engine builds")
}

/// A door over `rows` that knows `HOME` is the deployment's own space,
/// and the op over the same engine.
fn home_door(rows: &[Vec<Option<String>>]) -> (Arc<IdentityAccess>, Arc<PlatformOps>) {
    let engine = Arc::new(home_engine(rows));
    let door = Arc::new(
        IdentityAccess::sharing(
            engine.clone(),
            TokenKey::from_secret(SECRET),
            Box::new(|| NOW),
            Arc::new(ordo_host::metrics::Metrics::new()),
        )
        .with_console_home(HOME),
    );
    let ops = Arc::new(PlatformOps::new(
        engine,
        Arc::new(NoGrants),
        Arc::new(|| NOW),
    ));
    (door, ops)
}

fn spec() -> ordo_api::OpSpec {
    platform_ops::specs()
        .into_iter()
        .find(|s| s.name == MY_TENANTS)
        .expect("the op is defined")
}

/// Through the door, then the op as the door named the caller: the rows'
/// `(space, role, status)`, or `None` when the door refused.
async fn listed_through(
    door: &IdentityAccess,
    ops: &PlatformOps,
    token: &str,
    space: &str,
) -> Option<Vec<(String, Option<String>, String)>> {
    let AccessDecision::Allow { principal, .. } = door.check(token, space, MY_TENANTS) else {
        return None;
    };
    let out = ops
        .execute(&spec(), space, &BoundParams::default(), &principal)
        .await
        .expect("it answers");
    Some(
        out.rows
            .iter()
            .map(|r| {
                (
                    r["space"].as_str().unwrap().to_string(),
                    r["role"].as_str().map(str::to_string),
                    r["status"].as_str().unwrap().to_string(),
                )
            })
            .collect(),
    )
}

/// Ty has no seat at home and lists her own seats there, the suspended
/// one with its status, and only hers.
#[tokio::test]
async fn a_person_with_seats_only_in_tenants_lists_them_in_the_own_space() {
    let (door, ops) = home_door(&home_members());
    let rows = listed_through(&door, &ops, &token("usr_ty", false), HOME)
        .await
        .expect("answered at home");
    assert_eq!(
        rows,
        vec![
            ("spc_a".into(), Some("editor".into()), "active".into()),
            ("spc_b".into(), Some("viewer".into()), "suspended".into()),
        ]
    );
}

/// The opening is the own space's alone: Ty is still refused in a tenant
/// she is not in.
#[test]
fn a_person_is_still_refused_in_a_tenant_they_are_not_in() {
    let (door, _) = home_door(&home_members());
    assert!(!allowed(&door, "usr_ty", false, "spc_c", MY_TENANTS));
    assert!(allowed(&door, "usr_ty", false, "spc_a", MY_TENANTS));
    // Nor does the opening reach any other op at home.
    assert!(!allowed(&door, "usr_ty", false, HOME, "listNotes"));
}

/// A guest seat at home is answered; a suspended home seat is refused, as
/// it is for every op, because a suspension is somebody's act.
#[tokio::test]
async fn a_guest_at_home_is_answered_and_a_suspended_home_seat_is_refused() {
    let (door, ops) = home_door(&home_members());
    let gus = listed_through(&door, &ops, &token("usr_gus", false), HOME)
        .await
        .expect("a guest is answered");
    assert_eq!(
        gus,
        vec![
            ("spc_a".into(), Some("viewer".into()), "active".into()),
            (HOME.into(), None, "active".into()),
        ]
    );
    assert!(
        listed_through(&door, &ops, &token("usr_sue", false), HOME)
            .await
            .is_none(),
        "suspended at home"
    );
    assert!(allowed(&door, "usr_sue", false, "spc_c", MY_TENANTS));
}

/// Nobody's seats anywhere: an empty list, not a refusal.
#[tokio::test]
async fn a_person_with_no_seats_anywhere_gets_an_empty_list() {
    let (door, ops) = home_door(&home_members());
    let rows = listed_through(&door, &ops, &token("usr_nobody", false), HOME)
        .await
        .expect("answered");
    assert!(rows.is_empty(), "{rows:?}");
}

/// A door that does not know its own space opens nothing.
#[test]
fn without_the_own_space_named_nothing_is_opened() {
    let d = IdentityAccess::new(
        home_engine(&home_members()),
        TokenKey::from_secret(SECRET),
        Box::new(|| NOW),
        Arc::new(ordo_host::metrics::Metrics::new()),
    );
    assert!(!allowed(&d, "usr_ty", false, HOME, MY_TENANTS));
}

/// A capability token and a delegated token are not the person asking
/// (owner, 2026-10-25): neither is answered through the opening. The
/// grant here lists another op; a grant that lists this one is the grant's
/// own reach, unchanged ([`a_members_capability_token_reaches_it_as_before`]).
#[test]
fn capability_and_delegated_tokens_are_not_answered_at_home() {
    let (door, _) = home_door(&home_members());
    let grant = door
        .engine
        .grant_for(
            GrantId("gr_list".into()),
            &SpaceId(HOME.into()),
            ["listNotes".to_string()].into_iter().collect(),
            Timestamp(NOW + 3_600),
        )
        .expect("the op is deployed");
    let mint = |capability, delegation| {
        ordo_identity::mint(
            &TokenKey::from_secret(SECRET),
            &TokenSpec {
                principal: PrincipalId("usr_ty".into()),
                expires: Timestamp(NOW + 3_600),
                client: None,
                user_presence_at: None,
                capability,
                delegation,
                session: None,
            },
        )
    };
    let cap = mint(Some(grant), None);
    assert!(matches!(
        door.check(&cap, HOME, MY_TENANTS),
        AccessDecision::Deny
    ));
    let delegated = mint(
        None,
        Some(ordo_identity::delegation::DelegationClaim {
            id: ordo_identity::principal::DelegationId("dlg_1".into()),
            space: SpaceId(HOME.into()),
            delegator: PrincipalId("usr_bo".into()),
            expires: Timestamp(NOW + 3_600),
        }),
    );
    assert!(matches!(
        door.check(&delegated, HOME, MY_TENANTS),
        AccessDecision::Deny
    ));
}

/// **What a capability token reaches, unchanged.** A grant that lists the
/// op opens it in the grant's space, as before ask 37: the op is never
/// closed to grants or delegations (`grant_person_scoped` skips the
/// platform op guards), where `GET /auth/spaces` refuses both. Pinned so a
/// change either way is a decision someone makes.
#[test]
fn a_members_capability_token_reaches_it_as_before() {
    let (door, _) = home_door(&home_members());
    let grant = door
        .engine
        .grant_for(
            GrantId("gr_list".into()),
            &SpaceId("spc_a".into()),
            [MY_TENANTS.to_string()].into_iter().collect(),
            Timestamp(NOW + 3_600),
        )
        .expect("the op is deployed");
    let cap = ordo_identity::mint(
        &TokenKey::from_secret(SECRET),
        &TokenSpec {
            principal: PrincipalId("usr_ty".into()),
            expires: Timestamp(NOW + 3_600),
            client: None,
            user_presence_at: None,
            capability: Some(grant),
            delegation: None,
            session: None,
        },
    );
    assert!(matches!(
        door.check(&cap, "spc_a", MY_TENANTS),
        AccessDecision::Allow { .. }
    ));
}

/// **Caller identity** (condition 5). The door hands the op a member id,
/// or the principal id of a person with no seat. Hal's member id at home is
/// `usr_ty`, so Ty's principal id would be read as Hal: the opening refuses
/// that call rather than answer Hal's seats to Ty. Without the collision
/// she is answered with her own seats and nothing of Hal's.
#[tokio::test]
async fn a_person_without_a_seat_is_never_read_as_another_member() {
    let mut rows = home_members();
    rows.push(row(HOME, "usr_ty", "viewer", "active", "usr_hal"));
    rows.push(row("spc_d", "mem_d_hal", "owner", "active", "usr_hal"));
    let (door, ops) = home_door(&rows);
    assert!(
        listed_through(&door, &ops, &token("usr_ty", false), HOME)
            .await
            .is_none(),
        "refused, never answered with Hal's seats"
    );
    let (door, ops) = home_door(&home_members());
    let ty = listed_through(&door, &ops, &token("usr_ty", false), HOME)
        .await
        .expect("answered");
    assert!(ty.iter().all(|(s, _, _)| s != "spc_d"), "{ty:?}");
}

// ───────────────────────── the quota (ask 38) ─────────────────────────

/// Every space over its quota.
struct Exceeded;

impl ordo_api::QuotaGate for Exceeded {
    fn check(&self, _: &str, _: &ordo_api::OpSpec) -> ordo_api::QuotaDecision {
        ordo_api::QuotaDecision::Exceeded {
            quantity: "requests",
            used: 10,
            limit: 1,
            grace: 0,
        }
    }
}

/// Runs nothing: every op here is a platform op.
struct Nothing;

impl ordo_api::OpExecutor for Nothing {
    fn execute<'a>(
        &'a self,
        op: &'a ordo_api::OpSpec,
        _: &'a str,
        _: BoundParams,
        _: Option<ordo_api::Refinement>,
        _: Option<ordo_api::PageCursor>,
        _: Option<ordo_api::ReplayLease>,
    ) -> futures::future::BoxFuture<'a, Result<ordo_api::ExecOutcome, ordo_api::ExecError>> {
        Box::pin(async move { Err(ordo_api::ExecError::internal(format!("{} ran", op.name))) })
    }
}

/// The router over the home door, with the deployment's quota wiring: the
/// gate is [`ExemptingGate`] over a gate that refuses every space, and the
/// executor meters usage with the same exemption.
fn routed(
    door: Arc<IdentityAccess>,
    ops: Arc<PlatformOps>,
    metrics: Arc<ordo_host::metrics::Metrics>,
) -> axum::Router {
    let exempt = QuotaExemption::at_home(HOME);
    let state = ordo_api::ApiState {
        registry: Arc::new(ordo_api::RegistryHandle::new(Arc::new(
            ordo_api::MapRegistry::new(platform_ops::specs()).expect("the specs register"),
        ))),
        executor: Arc::new(
            ordo_host::metrics::MeteredExecutor::new(
                Arc::new(platform_ops::PlatformExecutor::new(Arc::new(Nothing), ops)),
                metrics,
            )
            .exempting(exempt.as_usage()),
        ),
        access: door,
        quota: Arc::new(ExemptingGate {
            inner: Arc::new(Exceeded),
            exempt,
        }),
        bus: Arc::new(ordo_api::MemoryBus::new()),
        replay: Arc::new(ordo_api::MemoryReplayCache::new()),
        attest: Arc::new(ordo_api::attest::NoAttestation),
        page_key: ordo_api::PageKey::from_secret(b"my-tenants"),
        sync: Default::default(),
        live_streams: Default::default(),
        refine_limits: Default::default(),
        public: Default::default(),
    };
    ordo_api::router(state)
}

/// `GET /op/std.person.tenants` through `router` with `bearer`, bound to
/// `space`: the status.
async fn call_with(router: axum::Router, bearer: &str, space: &str) -> u16 {
    use tower::ServiceExt;
    let res = router
        .oneshot(
            axum::http::Request::get(format!("/op/{MY_TENANTS}"))
                .header("x-ordo-space", space)
                .header("authorization", format!("Bearer {bearer}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    res.status().as_u16()
}

fn usage_metrics() -> Arc<ordo_host::metrics::Metrics> {
    Arc::new(ordo_host::metrics::Metrics::new().with_usage_ledger(true))
}

/// What the ledger holds for `space`: requests of every class, and rows.
fn used(m: &ordo_host::metrics::Metrics, space: &str) -> (u64, u64) {
    let u = m.usage_peek(space);
    (u.requests.values().sum(), u.rows_returned)
}

/// **Ask 38, ruled 2026-12-08: the op is exempt from the own space's
/// quota.** In the own space it is never refused for the quota, for a
/// person with no seat and for a member alike. In a tenant it meets the
/// gate as every op does. Turning `PERSON_OPS_EXEMPT_AT_HOME` off fails
/// this test.
#[tokio::test]
async fn the_op_is_exempt_from_the_own_spaces_quota_gate() {
    let (door, ops) = home_door(&home_members());
    let m = usage_metrics();
    let r = || routed(door.clone(), ops.clone(), m.clone());
    assert_eq!(
        call_with(r(), &token("usr_ty", false), HOME).await,
        200,
        "no seat at home"
    );
    assert_eq!(
        call_with(r(), &token("usr_bo", false), HOME).await,
        200,
        "the home's owner"
    );
    assert_eq!(
        call_with(r(), &token("usr_ty", false), "spc_a").await,
        429,
        "a tenant's quota"
    );
}

/// **Nor is it counted** in the own space's usage: no request and no row,
/// however often it is called. In a tenant it is counted as before.
#[tokio::test]
async fn the_op_is_not_counted_in_the_own_space_and_is_counted_in_a_tenant() {
    let (door, ops) = home_door(&home_members());
    let m = usage_metrics();
    for _ in 0..3 {
        let r = routed(door.clone(), ops.clone(), m.clone());
        assert_eq!(call_with(r, &token("usr_ty", false), HOME).await, 200);
    }
    assert_eq!(used(&m, HOME), (0, 0), "nothing counted at home");
    // In a tenant the gate refuses first, so the call is run through the
    // metered executor directly, as the door runs it after a pass.
    let metered = ordo_host::metrics::MeteredExecutor::new(
        Arc::new(platform_ops::PlatformExecutor::new(Arc::new(Nothing), ops)),
        m.clone(),
    )
    .exempting(QuotaExemption::at_home(HOME).as_usage());
    let mut bound = BoundParams::default();
    bound
        .0
        .insert("$caller".into(), serde_json::json!("mem_a_ty"));
    ordo_api::OpExecutor::execute(&metered, &spec(), "spc_a", bound, None, None, None)
        .await
        .expect("it answers");
    assert_eq!(used(&m, "spc_a"), (1, 2), "1 request, Ty's 2 seats");
}

/// The exemption reads the space and the op and nothing about the caller,
/// so a call another deployment makes for a person is exempt in the own
/// space as a direct one is (`peer_reads.rs` runs one through a holder
/// whose quota refuses everything else).
#[test]
fn the_exemption_reads_the_space_and_the_op_only() {
    let e = QuotaExemption::at_home(HOME);
    assert!(e.covers(HOME, MY_TENANTS));
    assert!(!e.covers("spc_a", MY_TENANTS));
    assert!(!e.covers(HOME, "listNotes"));
}

/// **A member's delegated token reaches the op, unchanged by ask 37**, and
/// reads the delegator's seats: under a delegation `$caller` is the
/// delegator. Pinned as it is; whether tokens may reach the op is a
/// separate question for the owner.
#[tokio::test]
async fn a_members_delegated_token_reaches_it_and_reads_the_delegators_seats() {
    let mut rows = home_members();
    rows.push(row(
        "spc_a",
        "mem_a_agent",
        "viewer",
        "active",
        "agt_helper",
    ));
    let (door, ops) = home_door(&rows);
    let delegated = ordo_identity::mint(
        &TokenKey::from_secret(SECRET),
        &TokenSpec {
            principal: PrincipalId("agt_helper".into()),
            expires: Timestamp(NOW + 3_600),
            client: None,
            user_presence_at: None,
            capability: None,
            delegation: Some(ordo_identity::delegation::DelegationClaim {
                id: ordo_identity::principal::DelegationId("dlg_ty".into()),
                space: SpaceId("spc_a".into()),
                delegator: PrincipalId("usr_ty".into()),
                expires: Timestamp(NOW + 3_600),
            }),
            session: None,
        },
    );
    let rows = listed_through(&door, &ops, &delegated, "spc_a")
        .await
        .expect("a member's delegated token reaches it");
    assert_eq!(
        rows,
        vec![
            ("spc_a".into(), Some("editor".into()), "active".into()),
            ("spc_b".into(), Some("viewer".into()), "suspended".into()),
        ],
        "Ty's seats, not the agent's"
    );
}

/// A session token for `principal` that took no second step.
fn session_token(principal: &str) -> String {
    ordo_identity::mint(
        &TokenKey::from_secret(SECRET),
        &TokenSpec {
            principal: PrincipalId(principal.into()),
            expires: Timestamp(NOW + 3_600),
            client: None,
            user_presence_at: None,
            capability: None,
            delegation: None,
            session: Some(ordo_identity::session::SessionClaim::starting_at(
                Timestamp(NOW),
            )),
        },
    )
}

/// **A second step required at home** refuses a person with no seat there
/// exactly as it refuses a member: the requirement reads the session and
/// the space, never the seat.
#[test]
fn a_second_step_required_at_home_treats_a_seatless_person_as_a_member() {
    let (door, _) = home_door(&home_members());
    let levels = Arc::new(ordo_host::second_factors::SecondStepLevels::new(
        ordo_identity::second_step::DeploymentMode::Enabled,
    ));
    levels.set(HOME, ordo_identity::second_step::TenantMode::Required);
    door.wire_second_step(levels);
    for who in ["usr_ty", "usr_bo"] {
        assert!(
            matches!(
                door.check(&session_token(who), HOME, MY_TENANTS),
                AccessDecision::Deny
            ),
            "{who} took no second step"
        );
    }
    assert!(matches!(
        door.check(&session_token("usr_ty"), "spc_a", MY_TENANTS),
        AccessDecision::Allow { .. }
    ));
}
