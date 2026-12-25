//! The grantee's half of federation through the door
//! (`plan-federation-grants.md` 4, 5 and 7, step G4), against a real
//! identity service and 2 real deployments.
//!
//! `notes` is the granter: a door on a loopback socket over its own
//! database, granting `note_viewer as itself { std.journal.list  addEntry }`
//! and tied to the grantee `viewer` by `ORDO_GRANTEE_NOTE_VIEWER_CLIENT`.
//! `viewer` is the grantee: its own database and deploy door, with the
//! one client ([`ordo_host::peer_client`]) signing with its grantee key.
//!
//! What it proves:
//!
//! - the grantee's key is registered at the service through the
//!   grantee's own door op, with a token for its own admin; before that,
//!   its apply is refused naming the op that registers it;
//! - the grantee's apply passes when the granter grants every op its
//!   `peer` block lists, and keeps what the granter serves; the granter
//!   records nothing about it (owner, 2026-11-30, ask 29);
//! - an op the granter does not grant refuses the grantee's apply by name,
//!   and nothing is stored; so does a deployment the granter grants nothing;
//! - the granter's plan names, from its own grants, the op a change stops
//!   granting and the grantee it was granted to, and warns rather than
//!   refuses;
//! - the grantee follows the granter's grant live: the granter's activation
//!   reaches it with no call from the grantee, and what it breaks is kept;
//!   a dropped stream opens again and reads again (step G10);
//! - a call through the client succeeds end to end, as itself and on
//!   behalf of a person; the granter still refuses what it does not grant,
//!   and a chain passed on that loops back;
//! - the promotion gate holds a promoted version to the same check: an op
//!   the target's granter never granted is refused by name, nothing stored.
//!
//! A regression looks like an apply that stores a version calling an op
//! the granter does not grant, a granter change that breaks a grantee
//! silently, or a client call that drops the person or the chain.
//!
//! Needs the conformance cluster. Its own databases, prefixed `ordo_peerc_`.

include!("peer_support/harness.rs");

#[tokio::test(flavor = "multi_thread")]
async fn the_grantee_registers_its_key_and_its_apply_is_checked_against_the_granter() {
    let (ids, granter, viewer, _cookie) = stage("apply").await;

    // Before its key is registered, the service does not take it: the
    // apply is refused naming the op that registers it.
    let e = viewer
        .apply(&grantee_source("1.0.0", &["std.journal.list"]))
        .await
        .expect_err("no key yet");
    assert!(e.contains("peer_unreachable in `peer notes`"), "{e}");
    assert!(e.contains("std.peer.registerKey"), "{e}");
    // A token for another deployment's admin does not register it.
    let other = ids.admin_token("notes").await;
    let b = BoundParams(json!({ "token": other }).as_object().unwrap().clone());
    let refused = viewer
        .peer
        .execute(peer_ops::REGISTER_KEY, HOME, &b, "ann")
        .await
        .expect_err("not viewer's admin");
    assert!(
        refused.message.contains("did not register the grantee key"),
        "{}",
        refused.message
    );
    register(&ids, &viewer).await;

    // An op the granter does not grant: refused by name, nothing stored.
    let e = viewer
        .apply(&grantee_source(
            "1.0.0",
            &["std.journal.list", "archiveEntry"],
        ))
        .await
        .expect_err("archiveEntry is not granted");
    assert!(e.starts_with("peer_refused: 1 problem"), "{e}");
    assert!(
        e.contains("peer_op_not_granted in `peer notes`: `archiveEntry` is not granted"),
        "{e}"
    );
    assert!(e.contains("remove the line `archiveEntry`"), "{e}");
    assert!(viewer.stored().await.is_empty());

    // Granted: the apply passes, shows how each op is granted and what the
    // granter serves, and keeps it here.
    let report = viewer
        .apply(&grantee_source("1.0.0", &["std.journal.list", "addEntry"]))
        .await
        .expect("granted");
    let notes = report["notes"].to_string();
    assert!(
        notes.contains("peer        notes: 2 op(s) granted: std.journal.list (read"),
        "{notes}"
    );
    assert!(notes.contains("addEntry (write"), "{notes}");
    assert_eq!(viewer.stored().await, ["1.0.0"]);
    use ordo_host::release_check;
    assert!(
        notes.contains(&format!(
            "peer        notes serves 1.0.0 (Ordo {})",
            release_check::release()
        )),
        "{notes}"
    );

    // The grantee keeps the version and release the granter serves, and
    // the release check names it. The granter keeps nothing about the
    // grantee, so its release check names no grantee (ask 29).
    let granters = peer_ops::granters(&viewer.pool).await.unwrap();
    assert_eq!(granters.len(), 1, "{granters:?}");
    assert_eq!(
        (granters[0].peer.as_str(), granters[0].handle.as_str()),
        ("notes", "notes")
    );
    assert_eq!(granters[0].release, release_check::release());
    assert_eq!(granters[0].version, "1.0.0");
    assert!(granters[0].breaks.is_empty(), "{granters:?}");
    let mine = Program::compile(&grantee_source("1.0.0", &["std.journal.list", "addEntry"]))
        .expect("compiles");
    let seen = release_check::neighbours(&viewer.pool, &[mine.schema])
        .await
        .expect("read");
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!((seen[0].kind, seen[0].name.as_str()), ("peer", "notes"));
    assert_eq!(seen[0].release.as_deref(), Some(release_check::release()));
    assert_eq!(seen[0].version.as_deref(), Some("1.0.0"));
    assert!(
        seen[0]
            .line(release_check::release())
            .contains("serves 1.0.0, Ordo"),
        "{}",
        seen[0].line(release_check::release())
    );
    let granter_program =
        Program::compile(&format!("{FIXTURE}\n{GRANTER}")).expect("the granter compiles");
    let seen = release_check::neighbours(&granter.pool, &[granter_program.schema])
        .await
        .expect("read");
    assert!(seen.is_empty(), "the granter names no grantee: {seen:?}");

    // A 0.5.x grantee's apply still calls `std.peer.recordUse`: kept for
    // one release, it answers the shape it had and stores nothing.
    let answer = viewer
        .client
        .call(
            "notes",
            peer_ops::RECORD_USE,
            Method::Write,
            &json!({ "version": "0.9.0", "ops": "[\"addEntry\"]", "release": "0.5.1" }),
            Acting::AsItself,
            &[],
        )
        .await
        .expect("accepted");
    let row = &answer["rows"][0];
    assert_eq!(row["grantee"], "viewer", "{answer}");
    assert_eq!(row["ops"], json!(["addEntry"]), "{answer}");
    assert_eq!(row["granterVersion"], "1.0.0", "{answer}");
    let kept = granter
        .pool
        .rows("SELECT to_regclass('\"$peeruses\"')::text")
        .await
        .expect("read");
    assert_eq!(kept[0][0], None, "nothing is stored: {kept:?}");

    // The granter's plan of a version that stops granting `addEntry` names
    // it and the grantee it was granted to, from its own grants, and
    // warns: nothing is refused.
    let next = Program::compile(&format!("{FIXTURE}\n{GRANTER_NEXT}")).expect("compiles");
    let vars = granter_vars(&ids);
    let plan = cg::plan_with(&granter.pool, &next.schema, &next.doc, &|k| {
        vars.get(k).cloned()
    })
    .await
    .expect("planned");
    assert!(plan.refusals.is_empty(), "{:?}", plan.refusals);
    let warned: Vec<&String> = plan
        .notes
        .iter()
        .filter(|n| n.starts_with("warning     stops granting"))
        .collect();
    assert_eq!(warned.len(), 1, "{:?}", plan.notes);
    assert!(
        warned[0].contains("stops granting addEntry, granted to note_viewer (grantee `viewer`)"),
        "{}",
        warned[0]
    );
    assert!(warned[0].contains("refused by name"), "{}", warned[0]);
    assert!(warned[0].contains("This apply goes on"), "{}", warned[0]);
    assert!(
        warned[0].contains("keep `addEntry` in `grant note_viewer as itself`"),
        "{}",
        warned[0]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deployment_the_granter_grants_nothing_is_refused_by_name() {
    let (ids, granter, _viewer, _cookie) = stage("stranger").await;
    let stranger = Grantee::start("stranger", "stranger", &ids, &granter).await;
    let e = stranger
        .apply(&grantee_source("1.0.0", &["std.journal.list"]))
        .await
        .expect_err("not a grantee of notes");
    assert!(e.contains("peer_unreachable in `peer notes`"), "{e}");
    assert!(
        e.contains("`stranger` is not a grantee of this deployment"),
        "{e}"
    );
    assert!(e.contains("ORDO_GRANTEE_<NAME>_CLIENT=stranger"), "{e}");
    assert!(stranger.stored().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_through_the_client_runs_as_itself_and_on_behalf_of_a_person() {
    let (ids, _granter, viewer, cookie) = stage("calls").await;
    register(&ids, &viewer).await;
    let c = &viewer.client;

    // As itself: a write the grant opens.
    let got = c
        .call(
            "notes",
            "addEntry",
            Method::Write,
            &json!({ "title": "from viewer" }),
            Acting::AsItself,
            &[],
        )
        .await
        .expect("written as itself");
    assert!(got["rows"].is_array(), "{got}");

    // On behalf of Ada: a read, under the granter's own rules for her,
    // seeing the row written above.
    let id_token = ids.id_token("viewer", &cookie).await;
    let got = c
        .call(
            "notes",
            "std.journal.list",
            Method::Read,
            &json!({}),
            Acting::OnBehalf {
                id_token: &id_token,
            },
            &[],
        )
        .await
        .expect("read on behalf of Ada");
    let titles: Vec<&str> = got["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["title"].as_str())
        .collect();
    assert!(
        titles.contains(&"first") && titles.contains(&"from viewer"),
        "{got}"
    );

    // The grant tells the grantee each op's kind, which decides the method.
    let grant = c.grant("notes").await.expect("the grant");
    assert_eq!(grant.grantee, "viewer");
    assert_eq!(grant.kind("std.journal.list"), Some(Method::Read));
    assert_eq!(grant.kind("addEntry"), Some(Method::Write));
    assert_eq!(grant.kind("archiveEntry"), None, "not granted, not shown");

    // The granter still decides: an op its grant does not open.
    let e = c
        .call(
            "notes",
            "archiveEntry",
            Method::Delete,
            &json!({ "id": "j_1" }),
            Acting::OnBehalf {
                id_token: &id_token,
            },
            &[],
        )
        .await
        .expect_err("not granted");
    let PeerClientError::GranterRefused {
        status, message, ..
    } = &e
    else {
        panic!("{e}")
    };
    assert_eq!(*status, 403, "{e}");
    assert!(message.contains("add the line `archiveEntry`"), "{e}");

    // The chain of the call being served is passed on: one that already
    // came through `notes` loops, and `notes` refuses it.
    let e = c
        .call(
            "notes",
            "std.journal.list",
            Method::Read,
            &json!({}),
            Acting::AsItself,
            &["notes".to_string()],
        )
        .await
        .expect_err("a loop");
    assert!(
        e.to_string()
            .contains("already passed through `notes` (chain notes → viewer → notes)"),
        "{e}"
    );
}

/// `std.person.tenants` granted in an `as itself` grant is still shown on
/// behalf of a person in the grantee's plan: the granter refuses it as
/// itself whatever the grant says (`peer_door`). The plan said "as itself
/// or on behalf" before (review of PR 192).
#[tokio::test(flavor = "multi_thread")]
async fn the_plan_shows_a_platform_op_on_behalf_of_a_person_only() {
    let ids = Ids::start("platformplan").await;
    let (_cookie, ada) = ids.sign_up("viewer", "Ada", 83).await;
    let source = GRANTER.replace(
        "grant note_viewer as itself {\n  std.journal.list\n",
        "grant note_viewer as itself {\n  std.journal.list\n  std.person.tenants\n",
    );
    assert_ne!(source, GRANTER, "the grant was found");
    let granter = Granter::start_with("platformplan", &ids, &ada, &source).await;
    let viewer = Grantee::start("platformplan", "viewer", &ids, &granter).await;
    register(&ids, &viewer).await;
    let report = viewer
        .apply(&grantee_source(
            "1.0.0",
            &["std.journal.list", "std.person.tenants"],
        ))
        .await
        .expect("both are granted");
    let notes = report["notes"].to_string();
    assert!(
        notes.contains(
            "std.person.tenants (read, grant note_viewer as itself (on behalf of a person))"
        ),
        "{notes}"
    );
    assert!(
        notes.contains(
            "std.journal.list (read, grant note_viewer as itself (as itself or on behalf))"
        ),
        "{notes}"
    );
}

/// `grant provider ids` (step G6): every deployment the identity service
/// vouches for, on behalf of a person, and never as itself.
fn granter_with_provider() -> String {
    format!("{GRANTER}\ngrant provider ids {{\n  std.journal.list\n}}\n")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_provider_grant_covers_an_unnamed_grantee_for_a_person_and_never_as_itself() {
    let ids = Ids::start("provider").await;
    let (cookie, ada) = ids.sign_up("viewer", "Ada", 82).await;
    ids.join(&cookie, "stranger").await;
    let source = granter_with_provider();
    let granter = Granter::start_with("provider", &ids, &ada, &source).await;
    // `stranger` is registered at the service and named in no grant.
    let stranger = Grantee::start("provider", "stranger", &ids, &granter).await;

    // Its apply reads the provider grant: an op outside it is refused by
    // name, and nothing is stored.
    let e = stranger
        .apply(&grantee_source("1.0.0", &["std.journal.list", "addEntry"]))
        .await
        .expect_err("addEntry is `note_viewer`'s");
    assert!(
        e.contains("peer_op_not_granted in `peer notes`: `addEntry` is not granted"),
        "{e}"
    );
    assert!(e.contains("(`stranger`)"), "{e}");
    assert!(stranger.stored().await.is_empty());

    // What it grants passes, shown as the provider grant.
    let report = stranger
        .apply(&grantee_source("1.0.0", &["std.journal.list"]))
        .await
        .expect("granted by the provider grant");
    let notes = report["notes"].to_string();
    assert!(
        notes.contains("std.journal.list (read, grant provider ids (on behalf of a person))"),
        "{notes}"
    );
    assert_eq!(stranger.stored().await, ["1.0.0"]);

    // On behalf of Ada: the read runs under the granter's own rules for her.
    let c = &stranger.client;
    let id_token = ids.id_token("stranger", &cookie).await;
    let got = c
        .call(
            "notes",
            "std.journal.list",
            Method::Read,
            &json!({}),
            Acting::OnBehalf {
                id_token: &id_token,
            },
            &[],
        )
        .await
        .expect("read on behalf of Ada");
    assert_eq!(got["rows"][0]["title"], "first", "{got}");

    // As itself: refused, naming the setting that would tie a grant.
    let e = c
        .call(
            "notes",
            "std.journal.list",
            Method::Read,
            &json!({}),
            Acting::AsItself,
            &[],
        )
        .await
        .expect_err("a provider grant is never as itself");
    let PeerClientError::GranterRefused {
        status, message, ..
    } = &e
    else {
        panic!("{e}")
    };
    assert_eq!(*status, 403, "{e}");
    assert!(
        message.contains("`stranger` is not a grantee of this deployment"),
        "{message}"
    );
    assert!(
        message.contains("a `grant provider` covers calls on behalf of a person only"),
        "{message}"
    );
    assert!(
        message.contains("ORDO_GRANTEE_<NAME>_CLIENT=stranger"),
        "{message}"
    );

    // The granter's plan shows the provider grant and whom it reaches; one
    // that drops it names each op it took and whom it was granted to, and
    // warns.
    let vars = granter_vars(&ids);
    let program = Program::compile(&format!("{FIXTURE}\n{source}")).expect("compiles");
    let plan = cg::plan_with(&granter.pool, &program.schema, &program.doc, &|k| {
        vars.get(k).cloned()
    })
    .await
    .expect("planned");
    assert!(plan.refusals.is_empty(), "{:?}", plan.refusals);
    assert!(
        plan.notes.iter().any(
            |n| n.starts_with("grant       provider ids: 1 op(s), every deployment registered")
        ),
        "{:#?}",
        plan.notes
    );
    assert!(
        plan.notes
            .iter()
            .any(|n| n.contains("provider ids: any deployment registered at")
                && n.contains("a call as itself needs a grant of its own")),
        "{:#?}",
        plan.notes
    );
    let next = Program::compile(&format!("{FIXTURE}\n{GRANTER}")).expect("compiles");
    let plan = cg::plan_with(&granter.pool, &next.schema, &next.doc, &|k| {
        vars.get(k).cloned()
    })
    .await
    .expect("planned");
    let warned: Vec<&String> = plan
        .notes
        .iter()
        .filter(|n| n.starts_with("warning     stops granting"))
        .collect();
    assert_eq!(warned.len(), 1, "{:?}", plan.notes);
    assert!(
        warned[0].contains(
            "stops granting std.journal.list, granted to every deployment `ids` vouches for"
        ),
        "{}",
        warned[0]
    );
}

// ─────────────────────────── the key's lifecycle (G9) ───────────────────────────

fn empty() -> BoundParams {
    BoundParams(serde_json::Map::new())
}

async fn status(viewer: &Grantee) -> Value {
    viewer
        .peer
        .execute(peer_ops::KEY_STATUS, HOME, &empty(), "ann")
        .await
        .expect("the key's status")
        .rows[0]
        .clone()
}

/// Rotate `viewer`'s key through its own door op. No token: the server
/// signs the rotation with the key registered now.
async fn rotate(viewer: &Grantee, overlap: u64) -> Result<Value, String> {
    let b = BoundParams(
        json!({ "overlapSecs": overlap })
            .as_object()
            .unwrap()
            .clone(),
    );
    viewer
        .peer
        .execute(peer_ops::ROTATE_KEY, HOME, &b, "ann")
        .await
        .map(|r| r.rows[0].clone())
        .map_err(|e| e.message)
}

/// A read as itself through `client`: the grant opens `std.journal.list`.
async fn read_as_itself(client: &PeerClient) -> Result<Value, PeerClientError> {
    client
        .call(
            "notes",
            "std.journal.list",
            Method::Read,
            &json!({}),
            Acting::AsItself,
            &[],
        )
        .await
}

#[tokio::test(flavor = "multi_thread")]
async fn the_key_is_registered_once_and_the_plan_says_so_across_restarts() {
    let (ids, granter, viewer, _cookie) = stage("keyonce").await;
    let source = grantee_source("1.0.0", &["std.journal.list"]);

    // A file with no `peer` block says nothing of the key.
    assert_eq!(
        ordo_host::apply_op::peer_key_note(
            Some(&viewer.client),
            "domain viewer @ 1.0.0\n\nentity bookmark {\n  title: text\n}\n"
        )
        .await,
        None
    );

    // Before: not registered, in the plan and in the status op. What
    // `ordo apply` then does is register it with the token it holds.
    let note = ordo_host::apply_op::peer_key_note(Some(&viewer.client), &source)
        .await
        .expect("a note");
    assert!(note.contains("grantee key v1"), "{note}");
    assert!(note.contains("is not registered"), "{note}");
    assert!(note.contains("ordo apply"), "{note}");
    let before = status(&viewer).await;
    assert_eq!(before["registered"], false, "{before}");
    assert_eq!(before["version"], 1, "{before}");
    register(&ids, &viewer).await;

    // After: registered, the plan says so, and the apply goes through.
    let note = ordo_host::apply_op::peer_key_note(Some(&viewer.client), &source)
        .await
        .expect("a note");
    assert!(
        note.contains("is registered at the identity service"),
        "{note}"
    );
    let after = status(&viewer).await;
    assert_eq!(after["registered"], true, "{after}");
    assert_eq!(after["granteeKey"], viewer.client.public_key());
    viewer.apply(&source).await.expect("applies");

    // A restart: a new node over the same database knows it, and signs
    // with the same key, with nothing registered again.
    let now: Arc<dyn Fn() -> u64 + Send + Sync> = {
        let clock = ids.clock.clone();
        Arc::new(move || clock.now())
    };
    let vars = grantee_vars(&ids, &granter, "viewer");
    let restarted = Arc::new(PeerClient::new(
        key_of("viewer"),
        Arc::new(move |k: &str| vars.get(k).cloned()),
        now,
    ));
    restarted
        .with_custody(
            Arc::new(ordo_host::peer_key::KeyStore::new(viewer.pool.clone())),
            Arc::new(|v| Ok(key_version_of("viewer", v))),
        )
        .await
        .expect("reads the version");
    let state = restarted.key_state().await.expect("the state");
    assert!(state.registered, "{state:?}");
    assert_eq!(state.public, viewer.client.public_key());
    read_as_itself(&restarted).await.expect("signs as before");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rotated_key_signs_the_old_one_works_for_the_overlap_and_is_refused_after() {
    let (ids, granter, viewer, _cookie) = stage("rotate").await;
    register(&ids, &viewer).await;
    let now: Arc<dyn Fn() -> u64 + Send + Sync> = {
        let clock = ids.clock.clone();
        Arc::new(move || clock.now())
    };
    // A second node of the deployment, not yet told of the rotation by
    // anything but the stored version.
    let other = node(&ids, &granter, "viewer", &viewer.pool, &now).await;
    // A node that never looks at the stored version again signs with the
    // key it had: what an old node does.
    let vars = grantee_vars(&ids, &granter, "viewer");
    let stale = PeerClient::new(
        key_of("viewer"),
        Arc::new(move |k: &str| vars.get(k).cloned()),
        now.clone(),
    );
    let v1 = viewer.client.public_key();
    read_as_itself(&stale).await.expect("v1 signs");

    // Rotated with no token: version 2, a new key, the old one named.
    let done = rotate(&viewer, 30).await.expect("rotated");
    assert_eq!(done["version"], 2, "{done}");
    assert_eq!(done["previousGranteeKey"], v1, "{done}");
    assert_ne!(done["granteeKey"], v1, "{done}");
    assert_eq!(done["registered"], true, "{done}");
    let now_key = viewer.client.public_key();
    assert_eq!(done["granteeKey"], now_key);
    let s = status(&viewer).await;
    assert_eq!(
        (s["version"].clone(), s["registered"].clone()),
        (json!(2), json!(true))
    );

    // Inside the overlap both keys are taken: the rotated node, the node
    // that reads the stored version (no further than 15 seconds on), and
    // the node still on v1.
    read_as_itself(&viewer.client).await.expect("v2 signs");
    ids.clock.advance(20);
    read_as_itself(&other)
        .await
        .expect("the other node took v2");
    assert_eq!(other.public_key(), now_key);
    read_as_itself(&stale)
        .await
        .expect("v1 still signs in the overlap");

    // After it, v1 is refused by name, and v2 goes on.
    ids.clock.advance(20);
    let e = read_as_itself(&stale)
        .await
        .expect_err("v1 is dropped after the overlap");
    let PeerClientError::KeyNotRegistered { handle, message } = &e else {
        panic!("{e}")
    };
    assert_eq!(handle, "viewer", "{e}");
    assert!(message.contains("viewer"), "{e}");
    assert!(e.to_string().contains("std.peer.registerKey"), "{e}");
    read_as_itself(&viewer.client).await.expect("v2 goes on");
    read_as_itself(&other).await.expect("v2 goes on");

    // Persisted: a restart derives v2 from the stored version.
    let restarted = node(&ids, &granter, "viewer", &viewer.pool, &now).await;
    assert_eq!(restarted.key_version(), 2);
    assert_eq!(restarted.public_key(), now_key);
}

#[tokio::test(flavor = "multi_thread")]
async fn rotating_with_no_overlap_drops_the_old_key_at_once() {
    let (ids, granter, viewer, _cookie) = stage("rotate0").await;
    register(&ids, &viewer).await;
    let now: Arc<dyn Fn() -> u64 + Send + Sync> = {
        let clock = ids.clock.clone();
        Arc::new(move || clock.now())
    };
    let vars = grantee_vars(&ids, &granter, "viewer");
    let stale = PeerClient::new(
        key_of("viewer"),
        Arc::new(move |k: &str| vars.get(k).cloned()),
        now,
    );
    rotate(&viewer, 0).await.expect("rotated");
    let e = read_as_itself(&stale)
        .await
        .expect_err("no overlap was asked for");
    assert!(matches!(e, PeerClientError::KeyNotRegistered { .. }), "{e}");
    read_as_itself(&viewer.client).await.expect("v2 signs");
}

/// What someone holding a stolen owner token does: post a key of their
/// own for the deployment straight to the identity service.
async fn post_key_with_token(ids: &Ids, token: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri("/deployments/viewer/grantee-key")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = ids.svc.router().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A token for the deployment's own admin registers its first key and
/// never replaces or removes it (G9), so a stolen owner token cannot make
/// the service take a key of the thief's for the deployment. The refusal
/// names the rotation and the home reset. A regression looks like a 200
/// here, and the thief's key signing as `viewer`.
#[tokio::test(flavor = "multi_thread")]
async fn an_owner_token_cannot_replace_a_registered_key() {
    let (ids, granter, viewer, _cookie) = stage("keyheld").await;
    register(&ids, &viewer).await;
    let stolen = ids.admin_token("viewer").await;
    let thief = key_version_of("viewer", 9);
    let thief_public = peer_token::public_text(&thief.verifying_key());
    for body in [
        json!({ "granteeKey": thief_public }),
        json!({ "granteeKey": null }),
    ] {
        let (st, v) = post_key_with_token(&ids, &stolen, body).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
        assert_eq!(v["error"], "consumer_key_held", "{v}");
        let m = v["message"].as_str().unwrap_or_default();
        assert!(m.contains("ordo peers rotate-key"), "{m}");
        assert!(m.contains("deployment grantee-key viewer"), "{m}");
    }

    // The thief's key does not sign as `viewer`; the registered one does.
    let vars = grantee_vars(&ids, &granter, "viewer");
    let now: Arc<dyn Fn() -> u64 + Send + Sync> = {
        let clock = ids.clock.clone();
        Arc::new(move || clock.now())
    };
    let theirs = PeerClient::new(thief, Arc::new(move |k: &str| vars.get(k).cloned()), now);
    let e = read_as_itself(&theirs).await.expect_err("not registered");
    assert!(matches!(e, PeerClientError::KeyNotRegistered { .. }), "{e}");
    read_as_itself(&viewer.client)
        .await
        .expect("the registered key still signs");
    assert_eq!(status(&viewer).await["registered"], true);
}

// ───────────────── the index key rotates (G9, owner 2026-11-28) ─────────────────

/// The grantee key of label version `version` when the home space's index
/// key is generation `index`: generation 0 is `key_version_of`. A node
/// restarted after an index-key rotation derives the new generation.
fn key_under_index(handle: &str, version: u32, index: u8) -> SigningKey {
    let mut seed = MASTER;
    seed[0] = seed[0].wrapping_add(version as u8 - 1);
    seed[1] = seed[1].wrapping_add(index);
    peer_token::grantee_key(&seed, handle)
}

/// A node restarted over `pool` after the index key rotated to `index`.
async fn node_after_index_rotation(
    ids: &Ids,
    granter: &Granter,
    pool: &Pool,
    index: u8,
) -> Arc<PeerClient> {
    let vars = grantee_vars(ids, granter, "viewer");
    let now: Arc<dyn Fn() -> u64 + Send + Sync> = {
        let clock = ids.clock.clone();
        Arc::new(move || clock.now())
    };
    let client = Arc::new(PeerClient::new(
        key_under_index("viewer", 1, index),
        Arc::new(move |k: &str| vars.get(k).cloned()),
        now,
    ));
    client
        .with_custody(
            Arc::new(ordo_host::peer_key::KeyStore::new(pool.clone())),
            Arc::new(move |v| Ok(key_under_index("viewer", v, index))),
        )
        .await
        .expect("the key's version is read");
    client
}

/// A node that never looks at the stored version: what an old node of the
/// deployment, still on the key `key`, does.
fn stale_node(ids: &Ids, granter: &Granter, key: SigningKey) -> PeerClient {
    let vars = grantee_vars(ids, granter, "viewer");
    let clock = ids.clock.clone();
    PeerClient::new(
        key,
        Arc::new(move |k: &str| vars.get(k).cloned()),
        Arc::new(move || clock.now()),
    )
}

/// The command that rotates the index key holds both index keys: it
/// derives the new grantee key and registers it with a statement signed by
/// the old one, then swaps (G9, sign-by-old). No token is involved.
#[tokio::test(flavor = "multi_thread")]
async fn an_index_key_rotation_is_followed_by_one_registration_and_peer_calls_hold() {
    let (ids, granter, viewer, _cookie) = stage("indexrot").await;
    let source = grantee_source("1.0.0", &["std.journal.list"]);
    register(&ids, &viewer).await;
    viewer.apply(&source).await.expect("applies");
    let old = viewer.client.public_key();
    read_as_itself(&viewer.client).await.expect("signs");
    let old_node = stale_node(&ids, &granter, key_of("viewer"));

    // The rotating command derives the next grantee key under the new
    // index key, at the same version, and signs it in with the old one.
    let next = key_under_index("viewer", 1, 1);
    let done = viewer
        .client
        .follow_index_key(next.clone())
        .await
        .expect("signed in by the old key");
    let new = peer_token::public_text(&next.verifying_key());
    assert_ne!(new, old, "the index key moved the grantee key");
    assert_eq!(done.public, new);
    assert_eq!(done.replaced.as_deref(), Some(old.as_str()));
    assert_eq!(viewer.client.public_key(), new, "this node swapped");
    assert_eq!(viewer.client.key_version(), 1);

    // Both nodes restart over the same database on the new index key and
    // find the key registered: nothing to do, and the plan says so.
    let a = node_after_index_rotation(&ids, &granter, &viewer.pool, 1).await;
    let b = node_after_index_rotation(&ids, &granter, &viewer.pool, 1).await;
    assert_eq!(a.public_key(), new);
    let state = a.key_state().await.expect("state");
    assert!(state.registered, "{state:?}");
    assert_eq!(state.replaces, None);

    // Peer calls work on every node, and a node still on the old key keeps
    // working for the overlap, then is refused.
    read_as_itself(&a).await.expect("the new key signs");
    read_as_itself(&b).await.expect("the other node too");
    read_as_itself(&viewer.client)
        .await
        .expect("the swapped node too");
    read_as_itself(&old_node)
        .await
        .expect("the old key works in the overlap");
    ids.clock.advance(3601);
    let e = read_as_itself(&old_node)
        .await
        .expect_err("the old key is dropped after the overlap");
    assert!(matches!(e, PeerClientError::KeyNotRegistered { .. }), "{e}");
    read_as_itself(&a).await.expect("the new key goes on");

    // Asked again, nothing changes.
    let peer = PeerOps::new(viewer.pool.clone(), HOME, {
        let clock = ids.clock.clone();
        Arc::new(move || clock.now())
    });
    let _ = peer.client.set(a.clone());
    let again = peer
        .execute(peer_ops::KEY_STATUS, HOME, &empty(), "ann")
        .await
        .expect("status");
    assert_eq!(again.rows[0]["registered"], true);
    assert_eq!(again.rows[0]["replaces"], Value::Null);
}

/// The index key changed without the old key signing the new one in (it is
/// gone). A token does not replace a held key, so the plan and the door op
/// refuse by name, giving the home reset with the new key to paste. The
/// service still holds the old key, untouched. A regression looks like a
/// token quietly replacing the key, or a refusal that names no fix.
#[tokio::test(flavor = "multi_thread")]
async fn an_index_key_change_without_the_old_key_is_refused_naming_the_home_reset() {
    let (ids, granter, viewer, _cookie) = stage("indexlost").await;
    register(&ids, &viewer).await;
    let old = viewer.client.public_key();

    let a = node_after_index_rotation(&ids, &granter, &viewer.pool, 1).await;
    let new = a.public_key();
    assert_ne!(new, old);
    let state = a.key_state().await.expect("state");
    assert!(!state.registered, "{state:?}");
    assert_eq!(state.replaces.as_deref(), Some(old.as_str()));
    let line = state.line();
    assert!(line.contains("index key changed"), "{line}");
    assert!(
        line.contains(&format!("deployment grantee-key <handle> {new}")),
        "{line}"
    );

    // `ordo apply` and `ordo peers register-key` call this op with the
    // token they hold: refused before asking, naming the reset.
    let peer = PeerOps::new(viewer.pool.clone(), HOME, {
        let clock = ids.clock.clone();
        Arc::new(move || clock.now())
    });
    let _ = peer.client.set(a.clone());
    let token = ids.admin_token("viewer").await;
    let b = BoundParams(json!({ "token": token }).as_object().unwrap().clone());
    let e = peer
        .execute(peer_ops::REGISTER_KEY, HOME, &b, "ann")
        .await
        .expect_err("the old key is gone");
    assert!(
        e.message.contains(&format!(
            "ordo-identity-service deployment grantee-key viewer {new}"
        )),
        "{}",
        e.message
    );
    // Nor does the token take it when sent straight to the service.
    let (st, v) = post_key_with_token(&ids, &token, json!({ "granteeKey": new })).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");

    // The service still holds the old key: it signs, the new one does not.
    read_as_itself(&viewer.client)
        .await
        .expect("the old key still signs");
    let e = read_as_itself(&a).await.expect_err("not registered");
    assert!(matches!(e, PeerClientError::KeyNotRegistered { .. }), "{e}");

    // The home reset: an admin of the service's own deployment replaces
    // it, and the node signs.
    let (code, out) = ordo_identity_service::commands::run(
        &ids.svc,
        &[
            "deployment".into(),
            "grantee-key".into(),
            "viewer".into(),
            new.clone(),
        ],
        "test",
    )
    .await;
    assert_eq!(code, 0, "{out}");
    read_as_itself(&a)
        .await
        .expect("the new key signs after the reset");
}

// ─────────────────────────── the promotion gate ───────────────────────────

/// A step before that answers one version, as `dev`'s door answers
/// `std.deployment.versionSource`: the file, its identity, activated there,
/// read by `ann`. Only the reading is stood in for; the gate, the granter
/// and the identity service are real.
async fn dev_answering(source: &str) -> String {
    let program = Program::compile(source).expect("compiles");
    let row = json!({
        "env": "dev", "version": program.version, "source": source,
        "sourceId": program.source_id, "codeHashes": {}, "activated": true,
        "readBy": "ann",
    });
    let body = json!({ "rows": [row] }).to_string();
    let app = axum::Router::new().route(
        &format!("/op/{}", ordo_host::deploy_ops::VERSION_SOURCE),
        axum::routing::get(move || {
            let body = body.clone();
            async move { (StatusCode::OK, body) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    url
}

fn dev_door(address: String) -> Option<ordo_host::environments::Door> {
    Some(ordo_host::environments::Door {
        address,
        space: HOME.to_string(),
        handle: Some("dev".to_string()),
    })
}

/// Make `viewer` the staging step of a chain whose dev answers at `dev`.
async fn as_staging(viewer: &Grantee, dev: String) {
    let envs = ordo_host::environments::Environments::on(&viewer.pool);
    for (i, name) in ["dev", "staging"].iter().enumerate() {
        envs.register(name, Some(i as u32 + 1), "ann", "the chain", 100)
            .await
            .expect("registered");
    }
    envs.set_own("staging", "this is it").await.expect("own");
    envs.set_door("dev", dev_door(dev), "where dev answers")
        .await
        .expect("door");
}

async fn promote(
    viewer: &Grantee,
    version: &str,
) -> Result<ordo_host::promotion::Promoted, ordo_host::promotion::PromotionRefusal> {
    ordo_host::promotion::promote(
        &viewer.pool,
        &SinglePool::new(viewer.pool.clone()),
        ordo_host::promotion::PromoteRequest {
            version,
            credential: &ordo_host::promotion::SourceCredential::Person {
                token: "dev-token".into(),
            },
            reason: "ready for staging",
            activate: true,
            peers: Some(&viewer.client),
        },
        "ann",
        now0(),
    )
    .await
}

/// A promoted version is held to the target's granters as an apply is: one
/// calling an op the granter never granted is refused by name and nothing is
/// stored; a granted one lands, and what the granter serves is kept here.
#[tokio::test(flavor = "multi_thread")]
async fn a_promotion_calling_an_op_the_granter_never_granted_is_refused_by_name() {
    std::env::set_var(ordo_host::step_door::PLAIN_HTTP_ENV, "on");
    let (ids, granter, viewer, _cookie) = stage("promote").await;
    register(&ids, &viewer).await;

    let bad = grantee_source("1.0.0", &["std.journal.list", "archiveEntry"]);
    as_staging(&viewer, dev_answering(&bad).await).await;
    let e = promote(&viewer, "1.0.0")
        .await
        .expect_err("archiveEntry is not granted");
    let text = e.to_string();
    assert!(text.starts_with("peer_refused: 1 problem"), "{text}");
    assert!(
        text.contains("peer_op_not_granted in `peer notes`: `archiveEntry` is not granted"),
        "{text}"
    );
    assert!(viewer.stored().await.is_empty());
    let promotions = viewer
        .pool
        .rows("SELECT 1 FROM \"$promotions\"")
        .await
        .map(|r| r.len())
        .unwrap_or(0);
    assert_eq!(promotions, 0, "no promotion is recorded");

    // Granted: it lands, and what the granter serves is kept here.
    let good = grantee_source("1.0.1", &["std.journal.list", "addEntry"]);
    let dev = dev_answering(&good).await;
    ordo_host::environments::Environments::on(&viewer.pool)
        .set_door("dev", dev_door(dev), "where dev answers now")
        .await
        .expect("door");
    let done = promote(&viewer, "1.0.1").await.expect("promoted");
    assert!(
        done.report
            .notes
            .iter()
            .any(|n| n.contains("peer        notes: 2 op(s) granted")),
        "{:#?}",
        done.report.notes
    );
    assert_eq!(viewer.stored().await, ["1.0.1"]);
    let seen = peer_ops::granters(&viewer.pool).await.unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].version, "1.0.0", "the granter's version");
    drop(granter);
}

// ─────────────────── the granter's changes reach the grantee (G10) ───────────────────

/// A loopback relay in front of the granter's door, whose connections a test
/// can cut, as a network that drops them would.
struct Relay {
    address: String,
    open: Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>>,
}

impl Relay {
    async fn to(granter: &str) -> Relay {
        let target = granter.trim_start_matches("http://").to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = format!("http://{}", listener.local_addr().expect("addr"));
        let open: Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>> = Arc::default();
        let held = open.clone();
        tokio::spawn(async move {
            while let Ok((mut inbound, _)) = listener.accept().await {
                let target = target.clone();
                let task = tokio::spawn(async move {
                    if let Ok(mut out) = tokio::net::TcpStream::connect(&target).await {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut out).await;
                    }
                });
                held.lock().unwrap().push(task.abort_handle());
            }
        });
        Relay { address, open }
    }

    /// Drop every connection open through it now.
    fn cut(&self) {
        for task in self.open.lock().unwrap().drain(..) {
            task.abort();
        }
    }
}

/// Wait, at most 20 seconds, for the grantee's kept answer from `notes`
/// to satisfy `done`.
async fn heard_until(
    pool: &Pool,
    done: impl Fn(&peer_ops::GranterSeen) -> bool,
) -> peer_ops::GranterSeen {
    for _ in 0..200 {
        if let Some(h) = peer_ops::granters(pool)
            .await
            .unwrap()
            .into_iter()
            .find(|h| h.peer == "notes")
        {
            if done(&h) {
                return h;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!(
        "the grantee never kept the expected answer: {:?}",
        peer_ops::granters(pool).await
    );
}

/// The granter's program with no grant tied to `viewer` any more.
const GRANTER_NONE: &str = r#"
entity journal {
  title: text
}

op addEntry($title: text) =
  set journal { title: $title }

op archiveEntry($id: id) =
  del journal { id: $id }
"#;

/// `viewer`, applied and its key registered, and a node of it following
/// the granter through a relay the test can cut. Returns once the live read
/// has answered: the clock is moved on first, so its answer is the newest.
async fn following(
    name: &str,
) -> (
    Ids,
    Granter,
    Grantee,
    Relay,
    Arc<ordo_host::peer_watch::PeerWatch>,
) {
    let (ids, granter, viewer, _cookie) = stage(name).await;
    register(&ids, &viewer).await;
    viewer
        .apply(&grantee_source("1.0.0", &["std.journal.list", "addEntry"]))
        .await
        .expect("granted");
    // The apply kept its answer at the wall clock's time; the shared clock
    // moves past it, so the live read's answers are the later ones.
    ids.clock.advance(60);
    let relay = Relay::to(&granter.address).await;
    let through = Granter {
        address: relay.address.clone(),
        pool: granter.pool.clone(),
        bus: granter.bus.clone(),
    };
    let now: Arc<dyn Fn() -> u64 + Send + Sync> = {
        let clock = ids.clock.clone();
        Arc::new(move || clock.now())
    };
    let client = node(&ids, &through, "viewer", &viewer.pool, &now).await;
    let watch = ordo_host::peer_watch::PeerWatch::new(client, viewer.pool.clone(), now);
    watch.start();
    let at = ids.clock.now();
    heard_until(&viewer.pool, |h| h.checked_at == at).await;
    assert_eq!(watch.following(), ["notes"]);
    (ids, granter, viewer, relay, watch)
}

/// Owner, 2026-11-30, asks 29, 30 and 31: the granter keeps nothing about
/// its grantees and sends its changes. The grantee follows its grant
/// live. The granter's activation of a version that stops granting an op
/// the grantee's served version calls reaches it with no call from the
/// grantee and no signal from the test: the granter's door finds the new
/// version at its next re-check of the open stream and signals the read
/// (`PeerDoor::on_grants_changed`, as the runtime wires it). The break is
/// kept, named by peer, op and version. A dropped stream opens again and
/// reads again.
#[tokio::test(flavor = "multi_thread")]
async fn the_granters_activation_reaches_the_grantee_and_a_dropped_stream_reads_again() {
    let (_ids, granter, viewer, relay, watch) = following("live").await;

    granter.activate("1.1.0", GRANTER_NEXT).await;
    let seen = heard_until(&viewer.pool, |h| h.version == "1.1.0").await;
    assert_eq!(
        seen.breaks,
        vec![peer_ops::Break {
            op: "addEntry".into(),
            versions: vec!["1.0.0".into()],
        }]
    );
    assert_eq!(seen.granted, ["std.journal.list", "std.space.setGrantee"]);
    assert_eq!(seen.release, ordo_host::release_check::release());
    assert_eq!(seen.refused, None);
    // What the console and `ordo deploys` show.
    let history = ordo_host::apply_op::history(&viewer.pool, 5)
        .await
        .expect("history");
    let lines = history.linked.lines().join("\n");
    assert!(
        lines.contains("peer      notes serves 1.1.0 (Ordo"),
        "{lines}"
    );
    assert!(
        lines.contains("BREAKS addEntry: no longer granted, called by version(s) 1.0.0"),
        "{lines}"
    );
    assert_eq!(
        history.to_json()["linked"]["granters"][0]["breaks"][0]["op"],
        "addEntry"
    );

    // The stream drops while the granter moves again, granting addEntry once
    // more: the grantee opens it again and reads again.
    granter.activate("1.2.0", GRANTER).await;
    relay.cut();
    let seen = heard_until(&viewer.pool, |h| h.version == "1.2.0").await;
    assert!(seen.breaks.is_empty(), "{seen:?}");
    assert_eq!(
        seen.granted,
        ["addEntry", "std.journal.list", "std.space.setGrantee"]
    );
    assert!(watch.lost_count() >= 1, "the cut stream was lost");
}

/// A granter whose new version ties no grant to `viewer` closes its stream
/// with a refusal: the grantee reads that as nothing granted, so every op
/// its served version calls breaks, and keeps the granter's words.
#[tokio::test(flavor = "multi_thread")]
async fn a_grant_removed_by_the_granter_is_kept_as_nothing_granted() {
    let (_ids, granter, viewer, _relay, _watch) = following("removed").await;

    granter.activate("1.1.0", GRANTER_NONE).await;
    let seen = heard_until(&viewer.pool, |h| h.refused.is_some()).await;
    assert_eq!(
        seen.breaks,
        vec![
            peer_ops::Break {
                op: "addEntry".into(),
                versions: vec!["1.0.0".into()],
            },
            peer_ops::Break {
                op: "std.journal.list".into(),
                versions: vec!["1.0.0".into()],
            },
        ]
    );
    assert!(seen.granted.is_empty(), "{seen:?}");
    let why = seen.refused.clone().unwrap();
    assert!(
        why.contains("`viewer` is not a grantee of this deployment"),
        "{why}"
    );
    // The version last heard stays: a refusal names none.
    assert_eq!(seen.version, "1.0.0");
    let lines = ordo_host::apply_op::history(&viewer.pool, 5)
        .await
        .expect("history")
        .linked
        .lines()
        .join("\n");
    assert!(lines.contains("REFUSED: grants nothing here"), "{lines}");

    // Granted again: the grantee, still asking, hears it.
    granter.activate("1.2.0", GRANTER).await;
    let seen = heard_until(&viewer.pool, |h| h.refused.is_none()).await;
    assert!(seen.breaks.is_empty(), "{seen:?}");
}

/// A stream outlives its peer token: the granter's re-check closes it once
/// the token expired on its clock. The grantee reads again with a fresh
/// token and opens it again, and counts nothing lost.
#[tokio::test(flavor = "multi_thread")]
async fn an_expired_token_reopens_the_stream_silently() {
    let (ids, _granter, viewer, _relay, watch) = following("expiry").await;
    let lost = watch.lost_count();

    // Past the token's 300 s on every clock here.
    ids.clock.advance(400);
    let at = ids.clock.now();
    let seen = heard_until(&viewer.pool, |h| h.checked_at == at).await;
    assert!(seen.breaks.is_empty(), "{seen:?}");
    assert_eq!((seen.refused, seen.trouble), (None, None));
    assert_eq!(watch.lost_count(), lost, "an expiry is no failure");
}

/// A grantee version that calls no peer: once it is the only one served,
/// the peer is no longer followed and its row is forgotten.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_no_served_version_calls_is_dropped_and_forgotten() {
    let (_ids, _granter, viewer, _relay, watch) = following("dropped").await;

    viewer
        .apply(
            "domain viewer @ 2.0.0\n\nentity bookmark {\n  title: text\n}\n\n\
             op bookmarks unbounded =\n  bookmark[title]\n",
        )
        .await
        .expect("applied");
    watch.nudge();
    for _ in 0..200 {
        if watch.following().is_empty()
            && peer_ops::granters(&viewer.pool).await.unwrap().is_empty()
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!(
        "still followed: {:?}, kept: {:?}",
        watch.following(),
        peer_ops::granters(&viewer.pool).await
    );
}

/// **A grantee's table under its old name is carried over** (owner,
/// 2026-12-10: the word "holder" is retired). A deployment on an older
/// `bleeding` kept what each granter answered in `"$peerholders"`. The
/// first write after the upgrade renames that table in place, rows and
/// all, and a second ensure changes nothing.
///
/// A regression looks like an upgraded grantee that shows no linked
/// granter until it hears each again, or an ensure that fails because the
/// old table is still there.
#[tokio::test(flavor = "multi_thread")]
async fn a_table_under_the_old_name_is_carried_over_with_its_rows() {
    let pg = Pg::scoped("ordo_peerc_carry_over");
    let pool = Pool::connect(PoolConfig {
        db: pg.db.clone(),
        size: 1,
        ..PoolConfig::from_env()
    })
    .await
    .expect("a pool");
    pool.rows(&format!(
        r#"CREATE TABLE "{}" (
          "peer" text PRIMARY KEY, "handle" text NOT NULL, "version" text NOT NULL,
          "release" text NOT NULL, "recorded_at" bigint NOT NULL)"#,
        peer_ops::OLD_GRANTERS_TABLE
    ))
    .await
    .expect("the old table");
    pool.rows(&format!(
        r#"INSERT INTO "{}" VALUES ('notes', 'notes', '0.2.0', '0.5.1', 7)"#,
        peer_ops::OLD_GRANTERS_TABLE
    ))
    .await
    .expect("its row");

    peer_ops::ensure_granters(&pool)
        .await
        .expect("carried over");
    peer_ops::ensure_granters(&pool)
        .await
        .expect("and again, unchanged");

    let seen = peer_ops::granters(&pool).await.expect("read");
    assert_eq!(seen.len(), 1, "the row came across: {seen:?}");
    assert_eq!(
        (seen[0].peer.as_str(), seen[0].version.as_str()),
        ("notes", "0.2.0")
    );
    let old = pool
        .rows(&format!(
            "SELECT to_regclass('\"{}\"')::text",
            peer_ops::OLD_GRANTERS_TABLE
        ))
        .await
        .expect("asked");
    assert_eq!(old[0][0], None, "the old name is gone");
}

/// A pool on its own scoped database, for the carry-over tests.
async fn carry_pool(name: &str) -> (Pg, Pool) {
    let pg = Pg::scoped(name);
    let pool = Pool::connect(PoolConfig {
        db: pg.db.clone(),
        size: 1,
        ..PoolConfig::from_env()
    })
    .await
    .expect("a pool");
    (pg, pool)
}

/// What the name `name` is now: `r` a table, `v` a view, None nothing.
async fn relkind(pool: &Pool, name: &str) -> Option<String> {
    pool.rows(&format!(
        "SELECT c.relkind::text FROM pg_class c \
         WHERE c.oid = to_regclass('\"{name}\"')"
    ))
    .await
    .expect("asked")
    .into_iter()
    .next()
    .and_then(|r| r.into_iter().next().flatten())
}

/// **The grantee key's table under its old name is carried over** (owner,
/// 2026-12-12: "consumer" became "grantee"). A deployment on the release
/// before kept its key's version in `"$consumerkey"`. The first read after
/// the upgrade renames it in place, rows and all, and leaves a view under
/// the old name, so a node still on the release before reads and writes
/// the same row through it during a rollout. A second carry-over changes
/// nothing.
///
/// A regression looks like an upgraded grantee that signs with key v1
/// after it had rotated to v2 (its calls refused until registered again),
/// or a node on the release before that stops seeing the version.
#[tokio::test(flavor = "multi_thread")]
async fn the_key_table_under_the_old_name_is_carried_over_and_still_read_there() {
    let (_pg, pool) = carry_pool("ordo_peerc_carry_key").await;
    let old = ordo_host::peer_key::RENAMED.old;
    pool.rows(&format!(
        r#"CREATE TABLE "{old}" (
          "id" int PRIMARY KEY CHECK ("id" = 1), "version" int NOT NULL,
          "registered" text, "registered_at" bigint NOT NULL DEFAULT 0)"#
    ))
    .await
    .expect("the old table");
    pool.rows(&format!(
        r#"INSERT INTO "{old}" VALUES (1, 2, 'pub-v2', 7)"#
    ))
    .await
    .expect("its row");

    let keys = ordo_host::peer_key::KeyStore::new(pool.clone());
    let read = keys.load().await.expect("read after the upgrade");
    assert_eq!(
        (read.version, read.registered.as_deref(), read.registered_at),
        (2, Some("pub-v2"), 7),
        "the row came across"
    );
    ordo_host::peer_key::RENAMED
        .carry_over(&pool)
        .await
        .expect("and again, unchanged");
    assert_eq!(
        relkind(&pool, ordo_host::peer_key::TABLE).await.as_deref(),
        Some("r")
    );
    assert_eq!(relkind(&pool, old).await.as_deref(), Some("v"));

    // A node on the release before writes through the old name, as it
    // did: its DDL finds the view and does nothing, its upsert lands.
    pool.rows(&format!(
        r#"CREATE TABLE IF NOT EXISTS "{old}" ("id" int PRIMARY KEY)"#
    ))
    .await
    .expect("the old DDL is harmless");
    pool.rows(&format!(
        r#"INSERT INTO "{old}" ("id", "version", "registered", "registered_at")
           VALUES (1, 3, 'pub-v3', 9)
           ON CONFLICT ("id") DO UPDATE SET "version" = EXCLUDED."version",
             "registered" = EXCLUDED."registered",
             "registered_at" = EXCLUDED."registered_at""#
    ))
    .await
    .expect("the old upsert");
    let read = keys.load().await.expect("read");
    assert_eq!(
        (read.version, read.registered.as_deref()),
        (3, Some("pub-v3"))
    );
    // And what this release writes, the old name reads.
    keys.save(&ordo_host::peer_key::KeyRecord {
        version: 4,
        registered: Some("pub-v4".into()),
        registered_at: 11,
    })
    .await
    .expect("saved");
    let seen = pool
        .rows(&format!(r#"SELECT "version"::text FROM "{old}""#))
        .await
        .expect("read through the old name");
    assert_eq!(seen[0][0].as_deref(), Some("4"));
}

/// **Each version's grants under the old table name are carried over**
/// (owner, 2026-12-12). A granter on the release before kept its expanded
/// grants in `"$consumergrant"`, and its door enforces them. The first read
/// after the upgrade renames the table in place and leaves a view under
/// the old name, so a door still on the release before keeps enforcing the
/// same lists during a rollout. A second carry-over changes nothing.
///
/// A regression looks like an upgraded granter whose door refuses every
/// grantee until the next apply, or a node on the release before whose
/// door does.
#[tokio::test(flavor = "multi_thread")]
async fn the_grants_table_under_the_old_name_is_carried_over_and_still_read_there() {
    use ordo_host::grantee_grants::{store, stored, Expanded, RENAMED};
    let (_pg, pool) = carry_pool("ordo_peerc_carry_grant").await;
    let old = RENAMED.old;
    pool.rows(&format!(
        r#"CREATE TABLE "{old}" (
          "version" text NOT NULL, "grant" text NOT NULL, "provider" boolean NOT NULL,
          "as_itself" boolean NOT NULL, "ops" text NOT NULL,
          PRIMARY KEY ("version", "grant", "provider"))"#
    ))
    .await
    .expect("the old table");
    pool.rows(&format!(
        r#"INSERT INTO "{old}" VALUES ('1.0.0', 'note_viewer', false, true, '["myNotes"]')"#
    ))
    .await
    .expect("its row");

    let read = stored(&pool, "1.0.0")
        .await
        .expect("read after the upgrade");
    assert_eq!(
        read,
        vec![Expanded {
            name: "note_viewer".into(),
            provider: false,
            as_itself: true,
            ops: vec!["myNotes".into()],
        }],
        "the row came across"
    );
    RENAMED
        .carry_over(&pool)
        .await
        .expect("and again, unchanged");
    assert_eq!(relkind(&pool, RENAMED.new).await.as_deref(), Some("r"));
    assert_eq!(relkind(&pool, old).await.as_deref(), Some("v"));

    // What this release stores, a door on the release before reads under
    // the old name.
    store(
        &pool,
        "1.1.0",
        &[Expanded {
            name: "note_viewer".into(),
            provider: false,
            as_itself: false,
            ops: vec!["myNotes".into(), "publicNotes".into()],
        }],
    )
    .await
    .expect("stored");
    let seen = pool
        .rows(&format!(
            r#"SELECT "ops" FROM "{old}" WHERE "version" = '1.1.0'"#
        ))
        .await
        .expect("read through the old name");
    assert_eq!(seen[0][0].as_deref(), Some(r#"["myNotes","publicNotes"]"#));
}
