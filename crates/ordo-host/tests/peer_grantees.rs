//! A tenant's list of the calling spaces it lets in
//! (`plan-federation-service-spaces.md` increment I2; owner, 2026-12-15,
//! board `federation-service-calls-past-own-space` asks 1, 2 and 7),
//! against a real identity service and a real granter door over Postgres.
//!
//! `notes` is the granter. Ada owns its tenants `spc_acme` and `spc_beta`
//! and is a manager of its own space; Bob owns `spc_gray`. The grantee is
//! `stranger` (the harness gives it a key), tied to `grant note_viewer as
//! itself`, which in [`LISTED`] names `std.space.setGrantee` and in the
//! harness's own program does not: the op comes with `as itself` either
//! way (owner, 2026-12-24, ask 13).
//!
//! What it proves:
//!
//! - only a space's owner writes its list; its owners and managers read it;
//! - an owner lets a calling space in, reads it back, turns it off and on,
//!   and each act is recorded on the deployment's stream and the tenant's;
//! - through the grantee, for the person: a grant without `as itself` that
//!   names the op is refused, naming the mark; with `as itself`, named or
//!   not, the row's grantee and `from` are the token's, and another `$from`
//!   is refused;
//! - no reauth is asked at the default level; at High one is, directly, and
//!   through the grantee the call is refused by name;
//! - on a paused space a row is turned off and not let in;
//! - a second tenant's list is never seen;
//! - and a call as the grantee itself with no calling space is refused
//!   outside the granter's own space, even with a row on. What a row
//!   admits is `peer_door_check.rs` (I3).
//!
//! A regression looks like a row written for a person who is not the
//! space's owner, a reauth asked at the default level, a row whose `from`
//! is not the caller's, or a call with no person and no calling space
//! reaching a tenant.
//!
//! Erasing a space deletes its rows: `exit_ops.rs`
//! `deletion_needs_the_spaces_own_id_and_then_ends_the_space`.
//!
//! Needs the conformance cluster. Its own databases, prefixed `ordo_peerc_`
//! (the harness's) and `ordo_peerg_`.

#![allow(dead_code, unused_imports)]

include!("peer_support/harness.rs");
include!("peer_support/list_granter.rs");

#[tokio::test(flavor = "multi_thread")]
async fn an_owner_lets_a_calling_space_in_turns_it_off_and_on_and_each_act_is_recorded() {
    // The record's words, as the console's G12 guard places them.
    assert_eq!(LET_IN, "grantee-let-in");
    assert_eq!(TURNED_OFF, "grantee-turned-off");
    let ids = Ids::start("g_owner").await;
    let (ada, _) = ada_at_the_grantee(&ids, 61).await;
    let g = ListGranter::start("owner", &ids, &ada, LISTED, SecurityLevel::Standard).await;

    // Let in, and read back.
    let (s, v) = g.ada_sets(ACME, X, true).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["rows"][0]["outcome"], "let in", "{v}");
    assert_eq!(v["rows"][0]["by"], "mem_ada_acme", "{v}");
    assert_eq!(g.listed(ACME).await, [(X.to_string(), true)]);

    // Off, then on again. The same twice is unchanged and recorded once.
    let (s, v) = g.ada_sets(ACME, X, false).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["rows"][0]["outcome"], "turned off", "{v}");
    assert_eq!(g.listed(ACME).await, [(X.to_string(), false)]);
    let (_, v) = g.ada_sets(ACME, X, false).await;
    assert_eq!(v["rows"][0]["outcome"], "unchanged", "{v}");
    let (_, v) = g.ada_sets(ACME, X, true).await;
    assert_eq!(v["rows"][0]["outcome"], "let in", "{v}");
    assert_eq!(g.listed(ACME).await, [(X.to_string(), true)]);

    // Turning off a calling space never let in writes nothing.
    let (_, v) = g.ada_sets(ACME, Y, false).await;
    assert_eq!(v["rows"][0]["outcome"], "unchanged", "{v}");
    assert_eq!(g.listed(ACME).await.len(), 1);

    // 3 acts, each on the deployment's stream and the tenant's.
    let acts = g.acts();
    let mut kinds: Vec<(&str, &str)> = acts
        .iter()
        .map(|(a, s, _)| (a.as_str(), s.as_str()))
        .collect();
    kinds.sort();
    assert_eq!(
        kinds,
        [
            (LET_IN, "<deployment>"),
            (LET_IN, "<deployment>"),
            (LET_IN, ACME),
            (LET_IN, ACME),
            (TURNED_OFF, "<deployment>"),
            (TURNED_OFF, ACME),
        ],
        "{acts:?}"
    );
    assert!(
        acts.iter()
            .all(|(_, _, d)| d.contains("grantee=stranger from=spc_x")
                && d.contains("through=this-deployment")),
        "{acts:?}"
    );

    // A name of the wrong shape is refused by name.
    let (s, v) = g
        .direct(
            &g.ada,
            true,
            ACME,
            SET_GRANTEE,
            Some(json!({ "grantee": GRANTEE, "from": "spc x;", "on": true })),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v.to_string().contains("`$from`"), "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_owner_writes_the_list_and_another_tenants_list_is_never_seen() {
    let ids = Ids::start("g_who").await;
    let (ada, _) = ada_at_the_grantee(&ids, 62).await;
    let g = ListGranter::start("who", &ids, &ada, LISTED, SecurityLevel::Standard).await;
    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);

    // Ada is a manager of the own space, not its owner: she reads its list
    // and does not write it.
    let (s, v) = g
        .direct(&g.ada, true, DEFAULT_SPACE, SET_GRANTEE, Some(set(X, true)))
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert!(g.listed(DEFAULT_SPACE).await.is_empty());

    // Bob owns gray, and nothing of acme's.
    let (s, v) = g
        .direct(&g.bob, true, ACME, SET_GRANTEE, Some(set(Y, true)))
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, v) = g.direct(&g.bob, false, ACME, GRANTEES, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, v) = g.direct(&g.bob, false, GRAY, GRANTEES, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["rows"], json!([]), "gray's list is its own: {v}");

    // Ada's other tenant has its own list.
    assert!(g.listed(BETA).await.is_empty());
    assert_eq!(g.listed(ACME).await, [(X.to_string(), true)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_reauth_is_asked_at_the_default_level_and_one_is_at_high() {
    let ids = Ids::start("g_levels").await;
    let (ada, id_token) = ada_at_the_grantee(&ids, 63).await;

    // Standard: no reauth, directly or through the grantee.
    let g = ListGranter::start("standard", &ids, &ada, LISTED, SecurityLevel::Standard).await;
    let (s, v) = g
        .direct(&g.ada, false, ACME, SET_GRANTEE, Some(set(X, true)))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let client = grantee_client(&ids, &g, BETA);
    through(&client, &id_token, X, set(X, true))
        .await
        .expect("let in through the grantee at the default level");
    assert_eq!(g.listed(BETA).await, [(X.to_string(), true)]);

    // High: directly, refused without a reauth and done with one. (The
    // door names `presence_required` for a session it can ask a touch of;
    // this bare test token has none, so it gets the door's one denial.)
    let g = ListGranter::start("high", &ids, &ada, LISTED, SecurityLevel::High).await;
    let (s, v) = g
        .direct(&g.ada, false, ACME, SET_GRANTEE, Some(set(X, true)))
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);
    // The list is a read, and asks none.
    assert_eq!(g.listed(ACME).await.len(), 1);
    // Through the grantee it cannot be asked: refused, by name.
    let client = grantee_client(&ids, &g, BETA);
    let why = through(&client, &id_token, X, set(X, true))
        .await
        .expect_err("refused at High");
    assert!(why.contains("reauth"), "{why}");
    assert!(why.contains("ORDO_SECURITY_LEVEL"), "{why}");
    assert!(g.listed(BETA).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn through_the_grantee_a_person_lets_in_only_the_space_they_call_from() {
    let ids = Ids::start("g_through").await;
    let (ada, id_token) = ada_at_the_grantee(&ids, 64).await;

    // A grant for a person only that names the op: refused, naming the
    // mark to add.
    let person_only = LISTED.replace("grant note_viewer as itself {", "grant note_viewer {");
    assert_ne!(person_only, LISTED, "the header was found");
    let g = ListGranter::start("person", &ids, &ada, &person_only, SecurityLevel::Standard).await;
    let client = grantee_client(&ids, &g, ACME);
    let why = through(&client, &id_token, X, set(X, true))
        .await
        .expect_err("no `as itself`");
    assert!(why.contains("mark the grant `as itself`"), "{why}");
    assert!(g.listed(ACME).await.is_empty());

    // `as itself` and no line naming the op: it comes with the mark.
    let g = ListGranter::start("unlisted", &ids, &ada, GRANTER, SecurityLevel::Standard).await;
    let client = grantee_client(&ids, &g, ACME);
    through(&client, &id_token, X, set(X, true))
        .await
        .expect("let in with no line");
    assert_eq!(g.listed(ACME).await, [(X.to_string(), true)]);

    // With it: the row is the token's grantee and calling space, written
    // as Ada's member in acme.
    let g = ListGranter::start("listed", &ids, &ada, LISTED, SecurityLevel::Standard).await;
    let client = grantee_client(&ids, &g, ACME);
    let out = through(&client, &id_token, X, set(X, true))
        .await
        .expect("let in");
    assert_eq!(out["rows"][0]["from"], X, "{out}");
    assert_eq!(out["rows"][0]["by"], "mem_ada_acme", "{out}");
    let acts = g.acts();
    assert!(
        acts.iter()
            .any(|(a, _, d)| a == LET_IN && d.contains("through=stranger")),
        "{acts:?}"
    );

    // Another calling space than the one she calls from: refused.
    let why = through(&client, &id_token, X, set(Y, true))
        .await
        .expect_err("another `from`");
    assert!(why.contains("set `$from` to `spc_x`"), "{why}");
    // Another grantee's: refused.
    let why = through(
        &client,
        &id_token,
        X,
        json!({ "grantee": "viewer", "from": X, "on": true }),
    )
    .await
    .expect_err("another grantee");
    assert!(why.contains("set `$grantee` to `stranger`"), "{why}");
    assert_eq!(g.listed(ACME).await, [(X.to_string(), true)]);

    // In the own space, where she is a manager and not the owner: refused.
    let own = grantee_client(&ids, &g, DEFAULT_SPACE);
    through(&own, &id_token, X, set(X, true))
        .await
        .expect_err("not the owner");
    assert!(g.listed(DEFAULT_SPACE).await.is_empty());

    // The grantee as itself lets nothing in.
    let granter = client.granter("notes").unwrap();
    let token = client
        .token(&granter.handle, Acting::AsItself, &[])
        .await
        .unwrap();
    let why = client
        .call_with(&granter, &token, SET_GRANTEE, Method::Write, &set(Y, true))
        .await
        .expect_err("as itself")
        .to_string();
    assert!(why.contains("made for nobody"), "{why}");

    // A row is on for X in acme, and a call as itself whose token names no
    // calling space is refused there, naming the upgrade. What the row
    // admits is `peer_door_check.rs` (I3).
    let read = client
        .call_with(
            &granter,
            &token,
            "std.journal.list",
            Method::Read,
            &json!({}),
        )
        .await
        .expect_err("as itself in a tenant")
        .to_string();
    assert!(read.contains("upgrade the identity service"), "{read}");
}

#[tokio::test(flavor = "multi_thread")]
async fn on_a_paused_space_a_row_is_turned_off_and_none_is_let_in() {
    let ids = Ids::start("g_paused").await;
    let (ada, _) = ada_at_the_grantee(&ids, 65).await;
    let g = ListGranter::start("paused", &ids, &ada, LISTED, SecurityLevel::Standard).await;
    assert_eq!(g.ada_sets(ACME, X, true).await.0, StatusCode::OK);

    g.spaces.hold_paused(ordo_host::pause::PauseRecord {
        space: ACME.into(),
        at: now0(),
        by: "deployment".into(),
        note: "billing".into(),
    });
    let (s, v) = g.ada_sets(ACME, Y, true).await;
    assert_eq!(v["error"]["code"], "space_paused", "{s} {v}");
    let (s, v) = g.ada_sets(ACME, X, false).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(g.listed(ACME).await, [(X.to_string(), false)]);
}
