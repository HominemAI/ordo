//! A change to the token keys reaches every running replica of the identity
//! service. Each test runs 2 services on one database: the one that serves,
//! and a second replica or a host command, which is a process of its own.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use ordo_door_client::DoorUrl;
use ordo_identity::clock::Clock;
use ordo_identity::deployment_token::{self, Expect, JWKS_PATH, KEY_SET_MARK_HEADER};
use ordo_identity_keys::{KeySetClient, KeySetLimits, TRIES};
use ordo_identity_service::audit;
use ordo_identity_service::commands;
use ordo_identity_service::config::*;
use ordo_identity_service::keys::{
    all_token_kids, KeyRing, ACTIVATE_AFTER_SECS, RETIRE_AFTER_SECS,
};
use ordo_identity_service::Service;
use serde_json::Value;
use support::*;

/// Far over a notice, and far under [`RARELY`]: what arrives in it was heard.
const SOON: Duration = Duration::from_secs(20);

/// The longest time between two periodic reads.
const RARELY: (&str, &str) = (KEY_REREAD_SECS_ENV, "300");

/// The key ids a service publishes now, sorted.
fn published(svc: &Service) -> Vec<String> {
    let mut kids: Vec<String> = svc.keys().jwks().unwrap()["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k["kid"].as_str().unwrap().to_string())
        .collect();
    kids.sort();
    kids
}

/// The live key ids in the database, sorted.
async fn live(svc: &Service) -> Vec<String> {
    let mut kids: Vec<String> = all_token_kids(svc.store().pool(), "main")
        .await
        .unwrap()
        .into_iter()
        .filter(|(_, retired)| !retired)
        .map(|(kid, _)| kid)
        .collect();
    kids.sort();
    kids
}

/// Wait until `svc` publishes exactly the live keys of the database.
async fn caught_up(svc: &Service) {
    let begun = Instant::now();
    loop {
        let (held, live) = (published(svc), live(svc).await);
        if held == live {
            return;
        }
        assert!(
            begun.elapsed() < SOON,
            "the running service publishes {held:?}, the database has {live:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A task that ends when dropped.
struct Serving(tokio::task::JoinHandle<()>);

impl Drop for Serving {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn serve(svc: &Service) -> Serving {
    let svc = svc.clone();
    Serving(tokio::spawn(async move {
        svc.serve().await.expect("serves");
    }))
}

/// Following the keys alone, without the rest of serving.
fn follow(svc: &Service) -> Serving {
    let svc = svc.clone();
    Serving(tokio::spawn(async move { svc.follow_keys().await }))
}

/// The shortest a door of these tests takes a restored set after.
const RESTORED_AFTER: u64 = 1;

/// A service's mark: its count of changes, and as of when.
fn mark(svc: &Service) -> (u64, u64) {
    let (_, mark) = svc.keys().published().unwrap();
    let (changes, as_of) = mark.split_once(' ').unwrap();
    (changes.parse().unwrap(), as_of.parse().unwrap())
}

/// A door's client, which checks every `check`.
fn door_at(url: &str, check: Duration) -> KeySetClient {
    KeySetClient::new(
        "door",
        DoorUrl::parse(url).unwrap(),
        KeySetLimits {
            refresh: Duration::from_secs(600),
            check,
            check_setting: "",
            unknown_kid_gap_secs: 60,
            restored_after_secs: RESTORED_AFTER,
            tries: TRIES,
            age_warn_secs: 60,
            age_warn_setting: "",
            timeout: Duration::from_secs(5),
            timeout_setting: "",
            max_bytes: 64 * 1024,
            max_bytes_setting: "",
        },
        // The marks are by the database's clock, and the door bounds how far
        // ahead of its own they may be.
        Arc::new(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        }),
    )
}

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

#[tokio::test]
async fn rotate_now_from_a_host_command_reaches_the_running_service() {
    let h = boot_with("rotate-reaches", &[(LISTEN_ENV, "127.0.0.1:0"), RARELY]).await;
    let (_, s) = h.person("Dana").await;
    let _serving = serve(&h.svc);
    let before = h.svc.token(&s.secret, AUD).await.unwrap();

    let command = reboot(&h.vars, &h.clock).await.expect("the command boots");
    let (code, out) = commands::run(&command, &args(&["rotate-keys", "--now"]), "tester").await;
    assert_eq!(code, 0, "{out}");
    // What it says is what the settings make true: a limit of 3 times 300,
    // the 10 between 2 checks of a door, and the 5 one may take.
    assert!(out.contains("again within 600 seconds"), "{out}");
    assert!(out.contains("routed on GET /health/ready"), "{out}");
    assert!(out.contains("publishing within 900 seconds"), "{out}");
    assert!(out.contains("accepted 915 seconds from now"), "{out}");
    assert!(out.contains("With every replica told, it is 17."), "{out}");

    caught_up(&h.svc).await;
    let after = h.svc.token(&s.secret, AUD).await.unwrap();
    assert_ne!(after.kid, before.kid, "it signs with the new key");
    let jwks = h.jwks().await;
    assert!(deployment_token::verify(&after.token, &jwks, &h.expect()).is_ok());
    assert_eq!(
        deployment_token::verify(&before.token, &jwks, &h.expect())
            .unwrap_err()
            .word(),
        "kid-unknown",
        "the retired key verifies nothing"
    );
}

/// The whole path of a breach: a host command retires the key, the replica
/// hears of it, and a door's client, which checks it, refuses the key. No
/// full read is due for 10 minutes.
#[tokio::test]
async fn a_key_retired_by_rotate_now_is_refused_by_a_doors_client_at_its_next_check() {
    let h = boot_with("rotate-door", &[RARELY]).await;
    let _following = follow(&h.svc);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = h.svc.router();
    let _serving = Serving(tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serves");
    }));
    let door = Arc::new(door_at(&url, Duration::from_millis(200)));
    door.refresh().await.expect("the boot's read");
    let stolen = published(&h.svc);
    assert!(door.held().unwrap().has(&stolen[0]));
    let checks = door.clone();
    let _checking = Serving(tokio::spawn(async move { checks.follow().await }));

    let command = reboot(&h.vars, &h.clock).await.expect("the command boots");
    let (code, out) = commands::run(&command, &args(&["rotate-keys", "--now"]), "tester").await;
    assert_eq!(code, 0, "{out}");
    let begun = Instant::now();
    while door.held().unwrap().has(&stolen[0]) {
        assert!(
            begun.elapsed() < SOON,
            "the door goes on with the stolen key"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(door.held().unwrap().has(&published(&h.svc)[0]));
}

/// Two replicas behind one address, taking turns. One is cut off and goes on
/// publishing the retired key. A door that saw the new set never goes back,
/// and never refuses the new key after that.
#[tokio::test]
async fn a_door_settles_on_the_new_key_while_one_replica_is_behind() {
    const CHECK: Duration = Duration::from_millis(200);
    let a = boot_with("rotate-behind", &[RARELY]).await;
    let behind = reboot(&a.vars, &a.clock).await.expect("a second replica");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (turn, both) = (
        Arc::new(AtomicUsize::new(0)),
        [behind.router(), a.svc.router()],
    );
    let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
        let to = both[turn.fetch_add(1, Ordering::SeqCst) % 2].clone();
        async move { tower::ServiceExt::oneshot(to, req).await.unwrap() }
    });
    let _serving = Serving(tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serves");
    }));
    let door = Arc::new(door_at(&url, CHECK));
    door.refresh().await.expect("the boot's read");
    let stolen = published(&a.svc)[0].clone();
    let checks = door.clone();
    let _checking = Serving(tokio::spawn(async move { checks.follow().await }));

    let pool = a.svc.store().pool();
    let new = a
        .svc
        .keys()
        .rotate(pool, a.now(), true, "t")
        .await
        .unwrap()
        .kid;
    let begun = Instant::now();
    let holds = |kid: &str| door.held().unwrap().has(kid);
    while !holds(&new) {
        assert!(begun.elapsed() < SOON, "it never learned of the new key");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // One check, whichever replica it reached first, and far under a second.
    let settled = begun.elapsed();
    eprintln!("settled in {settled:?} with a check every {CHECK:?}");
    assert!(settled < CHECK + Duration::from_secs(1), "{settled:?}");
    assert_eq!(published(&behind), vec![stolen.clone()], "still behind");
    while begun.elapsed() < CHECK * 15 {
        assert!(holds(&new) && !holds(&stolen), "it went back");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// What the exception for a restored database rests on: a replica that reads
/// nothing says the same time for good, so it never looks restored.
#[tokio::test]
async fn a_cut_off_replica_never_looks_restored() {
    let a = boot_with("rotate-frozen", &[RARELY]).await;
    let cut_off = reboot(&a.vars, &a.clock).await.expect("a second replica");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    // `a` answers until the door has its set, then the other alone.
    let turned = Arc::new(AtomicUsize::new(0));
    let (turn, both) = (turned.clone(), [a.svc.router(), cut_off.router()]);
    let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
        let to = both[turn.load(Ordering::SeqCst)].clone();
        async move { tower::ServiceExt::oneshot(to, req).await.unwrap() }
    });
    let _serving = Serving(tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serves");
    }));
    let pool = a.svc.store().pool();
    let stolen = published(&a.svc)[0].clone();
    let said = mark(&cut_off);
    a.svc.keys().rotate(pool, a.now(), true, "t").await.unwrap();
    let door = door_at(&url, Duration::from_secs(600));
    door.refresh().await.expect("the new set");
    turned.store(1, Ordering::SeqCst);

    tokio::time::sleep(Duration::from_secs(RESTORED_AFTER + 3)).await;
    assert_eq!(mark(&cut_off), said);
    door.check().await.expect_err("an older set");
    door.refresh().await.expect_err("an older set");
    assert!(!door.held().unwrap().has(&stolen));
    // One that reads the same database says a time past the period.
    a.svc.keys().reload(pool).await.unwrap();
    assert!(mark(&a.svc).1 > said.1 + RESTORED_AFTER);
}

/// A replica that reads while another's change is not yet committed has the
/// old keys, and must not look later than that change.
#[tokio::test]
async fn a_change_is_as_of_its_commit() {
    let a = boot_with("rotate-slow-commit", &[RARELY]).await;
    let b = reboot(&a.vars, &a.clock).await.expect("a second replica");
    let pool = b.store().pool();
    // Reads go on and the change waits.
    let held = pool.begin().await.unwrap();
    held.rows("LOCK TABLE signing_keys IN SHARE MODE")
        .await
        .unwrap();
    let (svc, now) = (a.svc.clone(), a.now());
    let change = tokio::spawn(async move {
        let pool = svc.store().pool().clone();
        svc.keys().rotate(&pool, now, true, "t").await.unwrap();
    });
    tokio::time::sleep(Duration::from_secs(3)).await;
    b.keys().reload(pool).await.unwrap();
    assert!(!change.is_finished(), "the change was held back");
    held.commit().await.unwrap();
    change.await.unwrap();
    let (new, old) = (mark(&a.svc), mark(&b));
    assert!(old.0 < new.0 && old.1 <= new.1, "{old:?} {new:?}");
}

/// The mark verifiers compare replicas by: one more for each key made or
/// retired, whoever did it, and the same wherever the same rows were read.
#[tokio::test]
async fn the_mark_counts_every_change_and_agrees_across_replicas() {
    let a = boot_with("rotate-mark", &[]).await;
    let b = reboot(&a.vars, &a.clock).await.expect("a second replica");
    let changes = |s: &Service| mark(s).0;
    let pool = a.svc.store().pool();
    assert_eq!((changes(&a.svc), changes(&b)), (1, 1), "the first key");
    a.svc
        .keys()
        .rotate(pool, a.now(), false, "t")
        .await
        .unwrap();
    assert_eq!((changes(&a.svc), changes(&b)), (2, 1));
    // One made, two retired.
    b.keys().rotate(pool, a.now(), true, "t").await.unwrap();
    assert_eq!(changes(&b), 5);
    a.svc.keys().reload(pool).await.unwrap();
    assert_eq!(changes(&a.svc), 5);
    let (_, _, headers) = a.call("GET", JWKS_PATH, &[], Value::Null).await;
    assert_eq!(
        headers[KEY_SET_MARK_HEADER],
        a.svc.keys().published().unwrap().1.as_str()
    );
}

#[tokio::test]
async fn the_key_set_answers_304_to_its_own_tag_until_a_key_changes() {
    let h = boot_with("rotate-etag", &[]).await;
    let ask = |tag: String| {
        let h = &h;
        async move {
            let named = [("if-none-match", tag.as_str())];
            let (status, v, headers) = h.call("GET", JWKS_PATH, &named, Value::Null).await;
            // Or a cache on the way keeps a retired key.
            assert_eq!(headers["cache-control"], "no-cache");
            let tag = headers["etag"].to_str().unwrap().to_string();
            (status, v.is_null(), tag)
        }
    };
    let (status, _, tag) = ask("\"other\"".into()).await;
    assert_eq!(status, StatusCode::OK);
    for named in [
        tag.clone(),
        format!("W/{tag}"),
        format!("\"a\", {tag}"),
        "*".into(),
    ] {
        let (status, empty, again) = ask(named.clone()).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED, "{named}");
        assert!(empty && again == tag);
    }
    // Every replica says the same, or a door behind several reads for nothing.
    let b = reboot(&h.vars, &h.clock).await.expect("a second replica");
    let of = |s: &Service| KeyRing::revision(&s.keys().jwks().unwrap());
    assert_eq!(of(&b), tag);

    let pool = h.svc.store().pool();
    h.svc
        .keys()
        .rotate(pool, h.now(), false, "t")
        .await
        .unwrap();
    let (status, empty, new) = ask(tag.clone()).await;
    assert!(status == StatusCode::OK && !empty && new != tag);
    b.keys().reload(pool).await.unwrap();
    assert_eq!(of(&b), new);
}

#[tokio::test]
async fn rotate_now_promises_no_time_while_the_age_limit_is_off() {
    let h = boot_with("rotate-no-limit", &[(KEY_MAX_AGE_SECS_ENV, "0")]).await;
    let (code, out) = commands::run(&h.svc, &args(&["rotate-keys", "--now"]), "tester").await;
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains(
            "cut off from its database is not covered while ORDO_IDENTITY_KEY_MAX_AGE_SECS is 0"
        ),
        "{out}"
    );
    assert!(!out.contains("seconds from now"), "{out}");
}

#[tokio::test]
async fn two_replicas_at_the_rotation_day_make_one_key() {
    let a = boot_with("rotate-two", &[(KEY_ROTATE_DAYS_ENV, "5")]).await;
    let b = reboot(&a.vars, &a.clock).await.expect("a second replica");
    let (_, s) = a.person("Dana").await;
    // Under the 7 days a session may sit unused.
    a.clock.advance(5 * 86_400);
    let before = a.svc.token(&s.secret, AUD).await.unwrap();
    let (x, y) = tokio::join!(a.svc.tick(), b.tick());
    x.unwrap();
    y.unwrap();
    let kids = all_token_kids(b.store().pool(), "main").await.unwrap();
    assert_eq!(kids.len(), 2, "the first key and one new one: {kids:?}");
    // Each publishes both, so a token of either verifies at a door that read
    // the other's set, the overlapped key's included.
    assert_eq!(published(&a.svc), live(&a.svc).await);
    assert_eq!(published(&b), live(&b).await);
    a.clock.advance(ACTIVATE_AFTER_SECS);
    let after = b.token(&s.secret, AUD).await.unwrap();
    assert_ne!(after.kid, before.kid);
    let jwks = a.jwks().await;
    let then = Expect {
        now: before.claims.iat,
        ..a.expect()
    };
    assert!(deployment_token::verify(&before.token, &jwks, &then).is_ok());
    assert!(deployment_token::verify(&after.token, &jwks, &a.expect()).is_ok());

    // And they retire the old one once, a day after its last token expired.
    a.clock.advance(600 + RETIRE_AFTER_SECS);
    let (x, y) = tokio::join!(a.svc.tick(), b.tick());
    x.unwrap();
    y.unwrap();
    assert_eq!(published(&a.svc), vec![after.kid.clone()]);
    assert_eq!(published(&b), vec![after.kid]);
    let retired = audit::rows(b.store().pool(), "main")
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.action == "key.retired")
        .count();
    assert_eq!(retired, 1);
}

#[tokio::test]
async fn replicas_that_boot_together_on_an_empty_database_make_one_key_of_each_kind() {
    let h = boot_with("rotate-first-boot", &[]).await;
    let pool = h.svc.store().pool();
    pool.rows("DELETE FROM signing_keys").await.unwrap();
    let (a, b) = tokio::join!(reboot(&h.vars, &h.clock), reboot(&h.vars, &h.clock));
    let (a, b) = (a.expect("boots"), b.expect("boots"));
    assert_eq!(live(&a).await.len(), 1);
    assert_eq!(published(&a), published(&b));
    assert_eq!(a.keys().audit_keys(), b.keys().audit_keys());
}

#[tokio::test]
async fn rotate_now_retires_a_key_another_replica_made_that_this_one_has_not_read() {
    let a = boot_with("rotate-unseen", &[]).await;
    let b = reboot(&a.vars, &a.clock).await.expect("a second replica");
    let pool = a.svc.store().pool();
    let unseen = b.keys().rotate(pool, a.now(), false, "b").await.unwrap();
    let r = a.svc.keys().rotate(pool, a.now(), true, "a").await.unwrap();
    assert_eq!(r.retired.len(), 2);
    assert!(r.retired.contains(&unseen.kid));
    assert_eq!(live(&a.svc).await, vec![r.kid]);
}

#[tokio::test]
async fn a_missed_notice_heals_and_a_failed_read_keeps_what_is_held() {
    let h = boot_with("rotate-missed", &[(KEY_REREAD_SECS_ENV, "1")]).await;
    let (_, s) = h.person("Dana").await;
    let _following = follow(&h.svc);
    let pool = h.svc.store().pool();
    let first = published(&h.svc);

    // The keys cannot be read: it signs and publishes as before.
    pool.rows("ALTER TABLE signing_keys RENAME TO away")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(published(&h.svc), first);
    assert_eq!(h.svc.token(&s.secret, AUD).await.unwrap().kid, first[0]);

    pool.rows("ALTER TABLE away RENAME TO signing_keys")
        .await
        .unwrap();
    // Then it can again, and takes up a rotation.
    let command = reboot(&h.vars, &h.clock).await.expect("boots");
    let r = command
        .keys()
        .rotate(pool, h.now(), false, "tester")
        .await
        .unwrap();
    caught_up(&h.svc).await;

    // A change nobody announced.
    pool.rows(&format!(
        "UPDATE signing_keys SET retired_at = 1 WHERE kid = '{}'",
        r.kid
    ))
    .await
    .unwrap();
    caught_up(&h.svc).await;
    assert_eq!(published(&h.svc), first, "read again with no notice");
}

#[tokio::test]
async fn a_replica_whose_clock_is_behind_signs_with_the_only_key_left() {
    let h = boot_with("rotate-clock", &[RARELY]).await;
    let (_, s) = h.person("Dana").await;
    let _following = follow(&h.svc);
    let ahead = Clock::manual(START + 30);
    let command = reboot(&h.vars, &ahead).await.expect("boots");
    let (code, out) = commands::run(&command, &args(&["rotate-keys", "--now"]), "tester").await;
    assert_eq!(code, 0, "{out}");
    caught_up(&h.svc).await;
    let issued = h.svc.token(&s.secret, AUD).await.unwrap();
    assert_eq!(vec![issued.kid.clone()], published(&h.svc));
    assert!(deployment_token::verify(&issued.token, &h.jwks().await, &h.expect()).is_ok());
}

/// The database password is changed in its file and then in Postgres, and
/// every connection is closed. The running service opens its listener again
/// with the new one, so a rotation by another process still reaches it. The
/// server has to ask for passwords to prove it: CI's does, and a local
/// `trust` socket admits every connection.
#[tokio::test]
async fn a_rotated_database_password_reaches_the_service_and_its_listener() {
    const ROLE: &str = "ordo_identity_t_rotated";
    let url = fresh_db("password-rotated").await;
    let db = "ordo_identity_t_password_rotated";
    let admin = ordo_pool::Pool::connect_own(cluster(), ordo_pool::PoolLimits::default())
        .await
        .expect("the cluster");
    let _ = admin.rows(&format!("CREATE ROLE {ROLE} LOGIN")).await;
    let set = |p: &'static str| {
        let admin = admin.clone();
        async move {
            admin
                .rows(&format!("ALTER ROLE {ROLE} PASSWORD '{p}'"))
                .await
                .expect("the role's password");
        }
    };
    admin
        .rows(&format!("ALTER DATABASE {db} OWNER TO {ROLE}"))
        .await
        .expect("the role owns its database");
    let host = url.split(" user=").next().unwrap();
    let dir = temp("password-rotated");
    let file = dir.join("url");
    let put = |p: &str| {
        let text = format!("{host} user={ROLE} dbname={db} password={p}");
        std::fs::write(&file, text).expect("write");
    };
    set("first").await;
    put("first");
    let vars = [
        (DATABASE_URL_FILE_ENV, file.display().to_string()),
        (ORIGIN_ENV, ORIGIN.to_string()),
        (DATA_DIR_ENV, dir.display().to_string()),
        (RARELY.0, RARELY.1.to_string()),
    ]
    .map(|(k, v)| (k.to_string(), v))
    .into();
    let clock = Clock::manual(START);
    let svc = reboot(&vars, &clock).await.expect("boots");
    let _following = follow(&svc);

    put("second");
    set("second").await;
    admin
        .rows(&format!(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = '{ROLE}'"
        ))
        .await
        .expect("closes them");

    let command = reboot(&vars, &clock).await.expect("the command boots");
    let (code, out) = commands::run(&command, &args(&["rotate-keys", "--now"]), "tester").await;
    assert_eq!(code, 0, "{out}");
    let begun = Instant::now();
    while published(&svc) != live(&command).await {
        assert!(begun.elapsed() < SOON, "the running service never heard");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    svc.store()
        .pool()
        .rows("SELECT 1")
        .await
        .expect("its pool follows too");
}

#[tokio::test]
async fn a_replica_that_cannot_read_its_keys_stops_publishing_a_retired_one_and_comes_back() {
    let h = boot_with(
        "rotate-cut-off",
        &[(KEY_REREAD_SECS_ENV, "1"), (KEY_MAX_AGE_SECS_ENV, "2")],
    )
    .await;
    let (_, s) = h.person("Dana").await;
    let _following = follow(&h.svc);
    let pool = h.svc.store().pool();
    let stolen = published(&h.svc);
    let command = reboot(&h.vars, &h.clock).await.expect("boots");

    // The replica cannot read its keys, and the stolen one is retired.
    pool.rows("ALTER TABLE signing_keys RENAME TO away")
        .await
        .unwrap();
    pool.rows("UPDATE away SET retired_at = 1 WHERE purpose = 'token'")
        .await
        .unwrap();
    let begun = Instant::now();
    while h.svc.keys().fresh().is_ok() {
        assert!(begun.elapsed() < SOON, "it goes on with the retired key");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for path in ["/.well-known/jwks.json", "/health/ready"] {
        let (status, v, _) = h.call("GET", path, &[], Value::Null).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {v}");
        assert_eq!(v["setting"], KEY_MAX_AGE_SECS_ENV);
        assert_eq!(v["retry"], true);
    }
    let e = h.svc.token(&s.secret, AUD).await.unwrap_err();
    assert_eq!(e.code(), "signing_keys_not_read", "{e}");

    // It can again.
    pool.rows("ALTER TABLE away RENAME TO signing_keys")
        .await
        .unwrap();
    let r = command
        .keys()
        .rotate(pool, h.now(), true, "tester")
        .await
        .unwrap();
    let begun = Instant::now();
    while h.svc.keys().fresh().is_err() || published(&h.svc) != vec![r.kid.clone()] {
        assert!(begun.elapsed() < SOON, "it does not come back");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!h.jwks().await.has(&stolen[0]));
    let (status, _, _) = h.call("GET", "/health/ready", &[], Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h.svc.token(&s.secret, AUD).await.unwrap().kid, r.kid);
}

#[tokio::test]
async fn rotate_now_racing_the_scheduled_rotation_leaves_one_key() {
    let a = boot_with("rotate-race", &[(KEY_ROTATE_DAYS_ENV, "5")]).await;
    let b = reboot(&a.vars, &a.clock).await.expect("a second replica");
    a.clock.advance(5 * 86_400);
    let (r, t) = tokio::join!(
        a.svc
            .keys()
            .rotate(a.svc.store().pool(), a.now(), true, "a"),
        b.tick()
    );
    let r = r.unwrap();
    t.unwrap();
    // Whoever was first, the day's key is not left beside the new one.
    assert_eq!(live(&b).await, vec![r.kid.clone()]);
    b.keys().reload(b.store().pool()).await.unwrap();
    assert_eq!(published(&b), vec![r.kid]);
}
