//! A tenant deleted on one replica, read on both (PR 59 findings).
//!
//! Two real `ordo-host` processes on one control database. The access
//! refresh is set to an hour, so nothing here passes by waiting for it:
//! what each replica answers comes from the deletion itself.
//!
//! - Before: the replica that deleted answered `500 internal` ("no key
//!   custody") until its access refresh, and the other replica went on
//!   serving the tenant from the keys it held in memory.
//! - Now: the deleting replica answers the uniform denial at once, and the
//!   other replica hears the deletion (`std.space.delete` announces it as a
//!   pause is announced), forgets the keys and answers the same.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

mod authz_support;

use std::time::{Duration, Instant};

use authz_support::actors;
use authz_support::{Answer, Deployment};
use serde_json::{json, Value};

/// How long the other replica may take to hear the deletion: a `NOTIFY`
/// and one door rebuild, far below the hour-long refresh set here.
const HEARD_WITHIN: Duration = Duration::from_secs(5);

fn read(d: &Deployment, space: &str, token: &str) -> Answer {
    actors::op(d, space, token, "GET", "myNotes", &json!({}))
}

fn shape(a: &Answer) -> (u16, Value) {
    (a.status, a.json())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_tenant_is_refused_on_every_replica_as_one_that_never_existed() {
    // `std.space.delete` is served only with a bundle directory set.
    let bundles = std::env::temp_dir().join("ordo-delete-replicas-bundles");
    std::fs::create_dir_all(&bundles).expect("bundle dir");
    let bundles = bundles.to_str().expect("utf-8 path").to_string();
    let settings = [
        ("ORDO_ACCESS_REFRESH_SECS", "3600"),
        ("ORDO_EXIT_BUNDLE_DIR", bundles.as_str()),
        // The drop waits for the other replica to hear, then the leader
        // finds it on its next sweep.
        ("ORDO_ERASED_DROP_AFTER_SECS", "8"),
        ("ORDO_ERASED_FINISH_SECS", "1"),
    ];
    let a = Deployment::boot_with(
        "ordo_delete_replicas",
        &[
            settings[0],
            settings[1],
            settings[2],
            settings[3],
            ("ORDO_REPLICA_ID", "rep-a"),
        ],
    )
    .await;
    let olga = actors::found(&a, 2, "Olga");
    let space = olga.space.clone();
    // A tenant that stays. It is a real one: the finisher takes a space with
    // a destination and no keys for an erased one, and clears it too.
    let other = actors::found(&a, 3, "Omar").space;
    let b = a
        .replica(&[
            settings[0],
            settings[1],
            settings[2],
            settings[3],
            ("ORDO_REPLICA_ID", "rep-b"),
        ])
        .await;
    let on_b = {
        let s = actors::sign_in(&b, &olga.device, json!({"space": space}));
        assert_eq!(s.status, 200, "sign-in on B: {}", s.text());
        s.json()["token"].as_str().expect("token").to_string()
    };

    // Both serve the tenant, and both refuse a space that never existed.
    let served = read(&a, &space, &olga.token);
    assert_eq!(served.status, 200, "A serves it: {}", served.text());
    let served = read(&b, &space, &on_b);
    assert_eq!(served.status, 200, "B serves it: {}", served.text());
    let unknown_a = shape(&read(&a, "nosuchspace", &olga.token));
    let unknown_b = shape(&read(&b, "nosuchspace", &on_b));
    assert_eq!(unknown_a.0, 403, "{}", unknown_a.1);
    assert_eq!(unknown_b, unknown_a, "both replicas refuse alike");

    // Olga's tenant has a database of its own.
    let control = ordo_exec::Pool::connect(authz_support::cfg(&a.db))
        .await
        .expect("control pool");
    let own_db = ordo_exec::spacedb::lookup(&control, &ordo_crypto::SpaceId(space.clone()))
        .await
        .expect("attachment read")
        .expect("a tenant made by sign-up has a database of its own")
        .db;
    let exists = |name: String| {
        let control = control.clone();
        async move {
            !control
                .rows(&format!(
                    "SELECT 1 FROM pg_database WHERE datname = {}",
                    ordo_exec::sql_lit(&name)
                ))
                .await
                .expect("pg_database")
                .is_empty()
        }
    };
    assert!(exists(own_db.clone()).await, "{own_db} should exist");

    // Where its attestations go is in the control database, which erasing the
    // tenant's own does not reach. So is another tenant's, which stays.
    ordo_exec::webhook::ensure_tables(&control)
        .await
        .expect("the attestation tables");
    for s in [space.as_str(), other.as_str()] {
        let s = ordo_exec::sql_lit(s);
        control
            .rows(&format!(
                "INSERT INTO \"$attestsinks\" (\"space\", \"destination\", \"owner_key_id\", \
                 \"owner_key\", \"destination_sig\", \"secret\", \"created_at\") \
                 VALUES ({s}, 'https://hooks.example.invalid/', 'k', '', '', '', 1)"
            ))
            .await
            .expect("a destination");
    }

    // Olga deletes her tenant on A.
    let present = actors::step_up(&a, &olga.device, &olga.token);
    let gone = actors::op(
        &a,
        &space,
        &present,
        "DELETE",
        "std.space.delete",
        &json!({"confirm": space}),
    );
    assert_eq!(gone.status, 200, "std.space.delete: {}", gone.text());

    let sinks = ordo_exec::webhook::sink_spaces(&control).await;
    let sinks: Vec<String> = sinks.expect("read").into_iter().map(|s| s.0).collect();
    assert_eq!(sinks, [other.as_str()], "the destinations left");

    // The registry says `deleted`, not `active`, and keeps the row: the id
    // stays taken, and Olga's own-tenant latch no longer holds it.
    let row = ordo_host::tenants::lookup(&control, &space)
        .await
        .expect("registry read")
        .expect("the row stays");
    assert_eq!(row.state, ordo_host::tenants::State::Deleted, "{row:?}");
    // The name is cleared (owner, 2026-11-30). The database is still there:
    // it is dropped after the replicas have heard, checked at the end.
    assert_eq!(row.name, "", "{row:?}");
    assert!(exists(own_db.clone()).await, "dropped before the grace");
    let principal = actors::principal_of(&olga.token);
    assert!(
        ordo_host::tenants::own_of(&control, &principal)
            .await
            .expect("latch read")
            .is_none(),
        "a deleted tenant still holds its person's latch"
    );

    // A: at once.
    assert_eq!(
        shape(&read(&a, &space, &olga.token)),
        unknown_a,
        "the replica that deleted answered a deleted tenant unlike an unknown one"
    );

    // B: as soon as it hears, and never by serving it meanwhile with a 500.
    let started = Instant::now();
    loop {
        let got = shape(&read(&b, &space, &on_b));
        if got == unknown_b {
            break;
        }
        assert_ne!(got.0, 500, "B answered a deleted tenant 500: {}", got.1);
        assert!(
            started.elapsed() < HEARD_WITHIN,
            "B still answers the deleted tenant after {:?}: {} {}\nB's log:\n{}",
            started.elapsed(),
            got.0,
            got.1,
            b.log()
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // Both replicas have stopped serving it. The tenant's own database is
    // then dropped, since nothing in it can be read (owner, 2026-11-30),
    // and the attachment to it released. The release is the finisher's
    // last step, after the drop (`tenant_erased::Finisher`), so the wait is
    // on the release. Waiting on the drop and then reading the attachment
    // read it between the two steps once, under load.
    let attached = || {
        let control = control.clone();
        let space = ordo_crypto::SpaceId(space.clone());
        async move {
            ordo_exec::spacedb::lookup(&control, &space)
                .await
                .expect("attachment read")
                .is_some()
        }
    };
    let started = Instant::now();
    while attached().await {
        assert!(
            started.elapsed() < Duration::from_secs(40),
            "the attachment to {own_db} is still held {:?} after the delete; A's log:\n{}",
            started.elapsed(),
            a.log()
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    assert!(
        !exists(own_db.clone()).await,
        "the attachment was released and {own_db} was not dropped"
    );
}

/// A deletion on A destroys the tenant's keys and then cannot delete its rows:
/// a write is in the way until `ORDO_ERASE_WAIT_SECS`. B is told as soon as
/// the keys are gone, while A still waits, and refuses the tenant. It went on
/// serving it from the keys it held in memory. The owner then sends the
/// deletion again, to B, and it finishes.
#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_that_stops_halfway_is_refused_on_every_replica_and_can_be_finished() {
    let bundles = std::env::temp_dir().join("ordo-delete-half-bundles");
    std::fs::create_dir_all(&bundles).expect("bundle dir");
    let settings = [
        ("ORDO_ACCESS_REFRESH_SECS", "3600"),
        (
            "ORDO_EXIT_BUNDLE_DIR",
            bundles.to_str().expect("utf-8 path"),
        ),
        ("ORDO_ERASE_WAIT_SECS", "6"),
    ];
    let on = |id: &'static str| -> Vec<(&str, &str)> {
        settings
            .into_iter()
            .chain([("ORDO_REPLICA_ID", id)])
            .collect()
    };
    let a = Deployment::boot_with("ordo_delete_half", &on("rep-a")).await;
    let olga = actors::found(&a, 2, "Olga");
    let space = olga.space.clone();
    let b = a.replica(&on("rep-b")).await;
    let s = actors::sign_in(&b, &olga.device, json!({"space": space}));
    assert_eq!(s.status, 200, "sign-in on B: {}", s.text());
    let on_b = s.json()["token"].as_str().expect("token").to_string();
    let served = read(&b, &space, &on_b);
    assert_eq!(served.status, 200, "B serves it: {}", served.text());
    let unknown = shape(&read(&b, "nosuchspace", &on_b));
    let present = actors::step_up(&a, &olga.device, &olga.token);
    let present_b = actors::step_up(&b, &olga.device, &on_b);

    let connect = |db: String| async move {
        ordo_exec::Pool::connect(authz_support::cfg(&db))
            .await
            .expect("a pool")
    };
    let control = connect(a.db.clone()).await;
    let id = ordo_crypto::SpaceId(space.clone());
    let own = ordo_exec::spacedb::lookup(&control, &id)
        .await
        .expect("attachment read")
        .expect("a database of its own");
    let own = connect(own.db).await;

    // The deletion is stopped where it destroys the keys, which is after it
    // waited for the tenant's writes. Then a write gets in its way.
    let keys = control.begin().await.unwrap();
    keys.rows(&format!(
        "SELECT 1 FROM \"$keycustody\" WHERE \"space\" = {} FOR UPDATE",
        ordo_exec::sql_lit(&space)
    ))
    .await
    .unwrap();
    let delete = |d: &Deployment, token: &str| {
        let confirm = json!({"confirm": space});
        actors::op(d, &space, token, "DELETE", "std.space.delete", &confirm)
    };
    let write = own.begin().await.unwrap();
    let handle = tokio::runtime::Handle::current();
    tokio::task::block_in_place(|| {
        std::thread::scope(|threads| {
            let first = threads.spawn(|| delete(&a, &present));
            let started = Instant::now();
            let waiting = "SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock' \
                       AND query LIKE '%DELETE FROM \"$keycustody\"%' \
                       AND datname = current_database()";
            while handle.block_on(control.rows(waiting)).unwrap().is_empty() {
                assert!(started.elapsed() < Duration::from_secs(5), "{}", a.log());
                std::thread::sleep(Duration::from_millis(20));
            }
            handle.block_on(async {
                write
                    .rows(&format!(
                        "SELECT pg_advisory_xact_lock_shared({}, {})",
                        ordo_exec::turn::GATE_LOCK_NS,
                        ordo_exec::commandlog::space_lock_key(&ordo_commandlog::SpaceId(
                            space.clone()
                        ))
                    ))
                    .await
                    .unwrap();
                keys.rollback().await.unwrap();
            });

            let started = Instant::now();
            while shape(&read(&b, &space, &on_b)) != unknown {
                assert!(
                    started.elapsed() < HEARD_WITHIN,
                    "B still serves the tenant; its log:\n{}",
                    b.log()
                );
                std::thread::sleep(Duration::from_millis(50));
            }
            assert!(!first.is_finished(), "B heard only once A had given up");
            let first = first.join().expect("the first deletion");
            assert_eq!(first.status, 503, "{}", first.text());
            assert!(first.text().contains("Send the same"), "{}", first.text());
        })
    });
    assert_eq!(shape(&read(&b, &space, &on_b)), unknown, "and it stays so");

    write.rollback().await.unwrap();
    let again = delete(&b, &present_b);
    assert_eq!(again.status, 200, "{}\n{}", again.text(), b.log());
}
