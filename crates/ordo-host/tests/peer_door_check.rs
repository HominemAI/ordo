//! The granter's door check for a grantee's call as itself into a tenant
//! (`plan-federation-service-spaces.md` increment I3), against a real
//! identity service and a real granter door over Postgres, served as a
//! node serves it (`SwappableAccess`).
//!
//! `notes` is the granter (`peer_support/list_granter.rs`). The grantee
//! `stranger` calls as itself, from calling space X or Y in its own
//! deployment, under `grant note_viewer as itself`.
//!
//! What it proves:
//!
//! - the granter's own space answers as before, and needs no row;
//! - a tenant with no row refuses; X's row does not admit Y; a token with
//!   no calling space is refused naming the upgrade;
//! - no row, another calling space's row, an erased space and no such space
//!   answer alike, recorded `GranteeNotLetIn`; the admitted call is
//!   recorded with its calling space, and `callersOf` shows it;
//! - a row turned off on one replica refuses on a second once that replica
//!   reads the list again, as it does with the memberships on
//!   `ordo.members`;
//! - an op that asks for a reauth is refused to a let-in service by name; a
//!   tenant requiring a second sign-in step still answers it other ops;
//! - a call for a person is unchanged: a row lets no person in;
//! - the served door passes a peer call's chain and calling space to the
//!   executor (PR 209's fix of `SwappableAccess::peer_chain`).
//!
//! A regression looks like a call reaching a tenant with no row, the own
//! space starting to need a row, or a replica admitting a row turned off.
//!
//! Needs the conformance cluster. Its own databases, prefixed `ordo_peerc_`
//! (the harness's) and `ordo_peerg_`.

#![allow(dead_code, unused_imports)]

include!("peer_support/harness.rs");
include!("peer_support/list_granter.rs");

use ordo_secevent::RecordedDecision;

/// The granter's program: a read, a write, and the opt-in line, all granted
/// as itself.
const CHECKED: &str = r#"
entity journal {
  title: text
}

op addEntry($title: text) =
  set journal { title: $title }

grant note_viewer as itself {
  std.journal.list
  addEntry
  std.space.setGrantee
}
"#;

const LIST: &str = "std.journal.list";
/// A tenant that was never made.
const NOWHERE: &str = "spc_nowhere";

/// A token for the grantee as itself, from calling space `from`, or with
/// none.
async fn as_itself(ids: &Ids, address: &str, from: Option<&str>) -> String {
    let client = grantee_client_at(ids, address, DEFAULT_SPACE);
    let granter = client.granter("notes").unwrap();
    match from {
        Some(from) => client
            .token_from(&granter.handle, Acting::AsItself, &[], from)
            .await
            .unwrap(),
        None => client
            .token(&granter.handle, Acting::AsItself, &[])
            .await
            .unwrap(),
    }
}

/// A call to `app` with `token`, in `space`: a read with no body, a write
/// with one.
async fn call(
    app: &axum::Router,
    token: &str,
    space: &str,
    op: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(if body.is_some() { "POST" } else { "GET" })
        .uri(format!("/op/{op}"))
        .header("x-ordo-space", space)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json");
    let req = match body {
        Some(v) => req.body(Body::from(v.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The security record since the last read: (decision or `None` for an
/// admitted call, the calling space on the subject).
fn records(door: &IdentityAccess) -> Vec<(Option<RecordedDecision>, Option<String>)> {
    door.take_events()
        .into_iter()
        .flat_map(|e| {
            let from = e.subject.token().and_then(|t| t.from.clone());
            match e.kind {
                EventKind::Denied(ds) => ds.into_iter().map(|d| (Some(d), from.clone())).collect(),
                EventKind::Authenticated => vec![(None, from)],
                _ => Vec::new(),
            }
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_own_space_needs_no_row_and_a_tenant_admits_only_the_calling_space_it_let_in() {
    let ids = Ids::start("c_rows").await;
    let (ada, _) = ada_at_the_grantee(&ids, 71).await;
    let g = ListGranter::start("rows", &ids, &ada, CHECKED, SecurityLevel::Standard).await;
    let from_x = as_itself(&ids, &g.address, Some(X)).await;
    let from_y = as_itself(&ids, &g.address, Some(Y)).await;
    let from_none = as_itself(&ids, &g.address, None).await;

    // The own space: as before, with no row anywhere, with or without `from`.
    for t in [&from_x, &from_none] {
        let (s, v) = call(&g.app, t, DEFAULT_SPACE, LIST, None).await;
        assert_eq!(s, StatusCode::OK, "{v}");
    }
    records(&g.door());

    // A tenant with no row: refused, recorded `GranteeNotLetIn`, and
    // answered as its own class (owner, 2026-12-24).
    let (s, v) = call(&g.app, &from_x, ACME, LIST, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["error"]["code"], "tenant_not_let_in", "{v}");
    assert!(
        v.to_string()
            .contains("has not let in calling space `spc_x`"),
        "{v}"
    );
    assert_eq!(
        records(&g.door()),
        [(Some(RecordedDecision::GranteeNotLetIn), Some(X.to_string()))]
    );

    // Let in: X's calls answer, recorded with the calling space.
    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);
    records(&g.door());
    let (s, v) = call(&g.app, &from_x, ACME, LIST, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(records(&g.door()), [(None, Some(X.to_string()))]);
    let (s, v) = call(
        &g.app,
        &from_x,
        ACME,
        "addEntry",
        Some(json!({"title": "t"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");

    // X's row does not admit Y, nor X in another tenant.
    let (s, v) = call(&g.app, &from_y, ACME, LIST, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert!(v.to_string().contains("calling space `spc_y`"), "{v}");
    let (s, v) = call(&g.app, &from_x, BETA, LIST, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");

    // A token with no calling space: refused, naming the upgrade.
    let (s, v) = call(&g.app, &from_none, ACME, LIST, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert!(
        v.to_string().contains("upgrade the identity service"),
        "{v}"
    );

    // `callersOf` in acme shows the let-in service beside the members.
    let (s, v) = g
        .direct(
            &g.ada,
            false,
            ACME,
            &format!("{}?op={LIST}", ordo_host::platform_ops::CALLERS_OF),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let rows = v["rows"].as_array().unwrap();
    assert!(
        rows.iter().any(|r| r["principal"] == "grantee:stranger"
            && r["via"] == "let-in"
            && r["detail"] == "calling space spc_x"),
        "{v}"
    );
    // Beta let nobody in.
    let (_, v) = g
        .direct(
            &g.ada,
            false,
            BETA,
            &format!("{}?op={LIST}", ordo_host::platform_ops::CALLERS_OF),
            None,
        )
        .await;
    assert!(!v.to_string().contains("let-in"), "{v}");

    // Turned off: refused again at once on this replica.
    assert_eq!(g.ada_sets(ACME, X, false).await.0, StatusCode::OK);
    let (s, v) = call(&g.app, &from_x, ACME, LIST, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn no_row_another_calling_space_an_erased_space_and_no_such_space_answer_alike() {
    let ids = Ids::start("c_alike").await;
    let (ada, _) = ada_at_the_grantee(&ids, 72).await;
    let g = ListGranter::start("alike", &ids, &ada, CHECKED, SecurityLevel::Standard).await;
    let gone: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let held = gone.clone();
    g.door().wire_custody(Arc::new(move |s: &str| {
        !held.lock().unwrap().iter().any(|g| g == s)
    }));
    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);
    assert_eq!(g.ada_sets(BETA, Y, true).await.0, StatusCode::OK);
    let from_x = as_itself(&ids, &g.address, Some(X)).await;
    assert_eq!(
        call(&g.app, &from_x, ACME, LIST, None).await.0,
        StatusCode::OK
    );

    // Beta let Y in, not X; gray let nobody in; nowhere does not exist;
    // acme is erased with its row still held on this replica.
    gone.lock().unwrap().push(ACME.into());
    let mut answers = Vec::new();
    for space in [BETA, GRAY, NOWHERE, ACME] {
        answers.push(call(&g.app, &from_x, space, LIST, None).await);
    }
    for a in &answers {
        assert_eq!(a, &answers[0], "{answers:?}");
    }
    assert_eq!(answers[0].0, StatusCode::FORBIDDEN);
    assert_eq!(
        answers[0].1["error"]["code"], "tenant_not_let_in",
        "{answers:?}"
    );
    let recorded = records(&g.door());
    assert_eq!(
        recorded
            .iter()
            .filter(|r| r.0 == Some(RecordedDecision::GranteeNotLetIn))
            .count(),
        4,
        "{recorded:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_row_turned_off_refuses_on_a_second_replica() {
    let ids = Ids::start("c_replica").await;
    let (ada, _) = ada_at_the_grantee(&ids, 73).await;
    let g = ListGranter::start("replica", &ids, &ada, CHECKED, SecurityLevel::Standard).await;
    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);

    // A second replica reads the list as it boots, and admits X.
    let second = g.replica().await;
    let from_x = as_itself(&ids, &second.address, Some(X)).await;
    let (s, v) = call(&second.app, &from_x, ACME, LIST, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");

    // Turned off on the first. The second reads the list again with the
    // memberships, which `ordo.members` (announced by the change) and the
    // access refresh tick both run: refused there too.
    assert_eq!(g.ada_sets(ACME, X, false).await.0, StatusCode::OK);
    second.peer.reload_let_in().await;
    let (s, v) = call(&second.app, &from_x, ACME, LIST, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert!(
        v.to_string()
            .contains("has not let in calling space `spc_x`"),
        "{v}"
    );

    // And let in again on the first: admitted on the second once it reads.
    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);
    second.peer.reload_let_in().await;
    assert_eq!(
        call(&second.app, &from_x, ACME, LIST, None).await.0,
        StatusCode::OK
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_op_that_asks_for_a_reauth_is_refused_to_a_let_in_service_by_name() {
    use ordo_host::second_factors::SecondStepLevels;
    use ordo_identity::second_step::{DeploymentMode, TenantMode};
    let ids = Ids::start("c_reauth").await;
    let (ada, _) = ada_at_the_grantee(&ids, 74).await;
    // No op reachable as itself asks a reauth today: the setting names
    // platform ops only. The engine is told `addEntry` asks one, as it is
    // told for a platform op the setting names.
    let g = ListGranter::start_asking("reauth", &ids, &ada, CHECKED, &["addEntry"]).await;
    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);
    let from_x = as_itself(&ids, &g.address, Some(X)).await;

    // The write asks for a reauth: refused, by name.
    let (s, v) = call(
        &g.app,
        &from_x,
        ACME,
        "addEntry",
        Some(json!({"title": "t"})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let why = v.to_string();
    assert!(why.contains("reauth"), "{why}");
    assert!(why.contains("ORDO_STEP_UP_REQUIRED_OPS"), "{why}");
    assert!(records(&g.door()).contains(&(Some(RecordedDecision::StepUpRequired), Some(X.into()))),);
    // The read asks none, and answers.
    assert_eq!(
        call(&g.app, &from_x, ACME, LIST, None).await.0,
        StatusCode::OK
    );

    // Acme requires a second sign-in step of its members: the let-in
    // service still reads.
    let levels = Arc::new(SecondStepLevels::new(DeploymentMode::Enabled));
    g.door().wire_second_step(levels.clone());
    levels.set(ACME, TenantMode::Required);
    let (s, v) = call(&g.app, &from_x, ACME, LIST, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_for_a_person_is_unchanged_and_a_row_lets_no_person_in() {
    let ids = Ids::start("c_person").await;
    let (ada, ada_token) = ada_at_the_grantee(&ids, 75).await;
    let g = ListGranter::start("person", &ids, &ada, CHECKED, SecurityLevel::Standard).await;
    // Gray let X in, and Ada has no seat in gray.
    let (s, v) = g
        .direct(&g.bob, true, GRAY, SET_GRANTEE, Some(set(X, true)))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");

    let read_for_ada = |space: &'static str| {
        let client = grantee_client(&ids, &g, space);
        let id_token = ada_token.clone();
        async move {
            let granter = client.granter("notes").unwrap();
            let token = client
                .token_from(
                    &granter.handle,
                    Acting::OnBehalf {
                        id_token: &id_token,
                    },
                    &[],
                    X,
                )
                .await
                .unwrap();
            client
                .call_with(&granter, &token, LIST, Method::Read, &json!({}))
                .await
        }
    };
    // In her own tenant: answered, for her.
    read_for_ada(ACME).await.expect("Ada reads acme");
    // In gray, which let X in: the row is for calls as itself, and Ada is
    // refused there as a stranger, as before.
    read_for_ada(GRAY).await.expect_err("no seat in gray");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_served_door_passes_a_peer_calls_chain_and_calling_space_to_the_executor() {
    let ids = Ids::start("c_chain").await;
    let (ada, _) = ada_at_the_grantee(&ids, 76).await;
    let g = ListGranter::start("chain", &ids, &ada, CHECKED, SecurityLevel::Standard).await;
    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);
    let from_x = as_itself(&ids, &g.address, Some(X)).await;
    g.seen.lock().unwrap().clear();
    for space in [DEFAULT_SPACE, ACME] {
        let (s, v) = call(&g.app, &from_x, space, LIST, None).await;
        assert_eq!(s, StatusCode::OK, "{v}");
    }
    let seen = g.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "{seen:?}");
    for (op, _, bound) in &seen {
        assert_eq!(op, LIST);
        assert_eq!(
            bound.0.get(ordo_api::CHAIN_PARAM),
            Some(&json!([GRANTEE])),
            "{bound:?}"
        );
        assert_eq!(
            bound.0.get(ordo_api::PEER_FROM_PARAM),
            Some(&json!(X)),
            "{bound:?}"
        );
        assert_eq!(
            bound.0.get("$caller"),
            Some(&json!("grantee:stranger")),
            "{bound:?}"
        );
    }
    assert_eq!(
        seen.iter().map(|(_, s, _)| s.as_str()).collect::<Vec<_>>(),
        [DEFAULT_SPACE, ACME]
    );
}
