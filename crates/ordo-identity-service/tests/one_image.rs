//! The service in the one image, beside the console: its own database made
//! on the console's server when the deployment owner opts in, and the
//! settings the supervisor fills from the console's.

mod support;

use std::collections::HashMap;

use axum::http::StatusCode;
use ordo_identity::software_authenticator::TestAuthenticator;
use ordo_identity_service::config::{CONSOLE_DATABASE_URL_ENV, ORIGIN_ENV, RP_ID_ENV};
use serde_json::json;
use support::*;

const CONSOLE_ORIGIN: &str = "http://localhost:8081";

/// The opt-in (owner, 2026-10-30): with no database named and
/// `ORDO_IDENTITY_SHARE_CONSOLE_DB_SERVER=true`, the service makes
/// `ordo_identity` on the console's server with the console's role at its
/// first start; a second start finds it made.
/// Unset, the default, it refuses instead, naming both settings: it never
/// makes a database by itself.
#[tokio::test(flavor = "multi_thread")]
async fn with_no_database_named_the_service_makes_its_own_beside_the_consoles() {
    use ordo_identity_service::config::{
        BESIDE_CONSOLE_DB, DATABASE_BESIDE_CONSOLE_ENV, DATABASE_URL_ENV,
    };
    let console = fresh_db("beside_console").await;
    ordo_pool::drop_database(&cluster(), BESIDE_CONSOLE_DB)
        .await
        .unwrap();
    let mut h = boot_with("beside", &[(CONSOLE_DATABASE_URL_ENV, &console)]).await;
    h.vars.remove(DATABASE_URL_ENV);
    // The default: refused, naming both settings, and no database made.
    let e = reboot(&h.vars, &h.clock)
        .await
        .err()
        .expect("refused by default");
    assert_eq!(e.setting_name(), Some(DATABASE_URL_ENV), "{e}");
    assert!(e.to_string().contains(DATABASE_BESIDE_CONSOLE_ENV), "{e}");
    assert!(
        !ordo_pool::drop_database(&cluster(), BESIDE_CONSOLE_DB)
            .await
            .unwrap(),
        "no database was made without the opt-in"
    );
    h.vars
        .insert(DATABASE_BESIDE_CONSOLE_ENV.to_string(), "true".to_string());
    let svc = reboot(&h.vars, &h.clock)
        .await
        .expect("boots with no database named");
    assert_eq!(svc.config().database.db, BESIDE_CONSOLE_DB);
    let first = svc.first_start().await.unwrap();
    assert!(first.first_invite.is_some(), "nobody is in yet");
    drop(svc);
    let again = reboot(&h.vars, &h.clock).await.expect("a second start");
    let second = again.first_start().await.unwrap();
    assert!(second.first_invite.is_none(), "the same database");
    drop(again);

    h.vars
        .insert(DATABASE_BESIDE_CONSOLE_ENV.to_string(), "false".to_string());
    let e = reboot(&h.vars, &h.clock).await.err().expect("refused");
    assert_eq!(e.setting_name(), Some(DATABASE_URL_ENV), "{e}");
    assert!(e.to_string().contains(DATABASE_BESIDE_CONSOLE_ENV), "{e}");
    ordo_pool::drop_database(&cluster(), BESIDE_CONSOLE_DB)
        .await
        .unwrap();
}

/// As the one image runs it (3.1): the deployment owner's compose file
/// names only the console's settings and the service's own database. The
/// supervisor fills the service's origin (the console's own, with the base
/// path `/identity` the console passes through) and its RP ID from the
/// console's, and hands it its secrets as files. The first admin signs up
/// and signs in on the console's origin, under the base path.
#[tokio::test(flavor = "multi_thread")]
async fn the_supervisors_defaults_alone_sign_the_first_admin_in_under_the_consoles_path() {
    let console = fresh_db("supervised_console").await;
    let own = fresh_db("supervised").await;
    let dir = temp("supervised");
    let url_file = dir.join("console-database-url");
    std::fs::write(&url_file, format!("{console}\n")).unwrap();
    // The container's variables, as compose.one.yml sets them.
    let container: Vec<(String, String)> = [
        ("ORDO_CONSOLE_ORIGIN", CONSOLE_ORIGIN.to_string()),
        (
            "ORDO_CONSOLE_DATABASE_URL_FILE",
            url_file.display().to_string(),
        ),
        ("ORDO_IDENTITY_DATABASE_URL", own),
        (
            "ORDO_IDENTITY_DATA_DIR",
            dir.join("data").display().to_string(),
        ),
        ("ORDO_PG_DB", "ordo".to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    let split = ordo_supervisor::children::split(
        &container,
        &|p: &std::path::Path| std::fs::read_to_string(p),
        START,
    );
    assert!(split.notes.is_empty(), "{:?}", split.notes);
    let vars: HashMap<String, String> =
        ordo_supervisor::children::write_env(&split.identity, &dir.join("run"), None)
            .unwrap()
            .into_iter()
            .collect();
    assert_eq!(
        vars[ORIGIN_ENV], CONSOLE_ORIGIN,
        "the console's own origin: no new port"
    );
    assert_eq!(vars["ORDO_IDENTITY_BASE_PATH"], "/identity");
    assert_eq!(vars[RP_ID_ENV], "localhost");
    assert!(
        !vars.contains_key(CONSOLE_DATABASE_URL_ENV),
        "never a value"
    );
    assert!(vars.contains_key(&format!("{CONSOLE_DATABASE_URL_ENV}_FILE")));

    let clock = ordo_identity::clock::Clock::manual(START);
    let svc = reboot(&vars, &clock).await.expect("boot");
    let first = svc.first_start().await.unwrap();
    let invite = first.first_invite.expect("nobody is in yet");
    assert!(
        invite
            .link
            .starts_with(&format!("{CONSOLE_ORIGIN}/identity/")),
        "{}",
        invite.link
    );
    let h = H { svc, clock, vars };
    // As the browser does through the console: the console's origin, the
    // service's routes under the base path.
    let page = [("origin", CONSOLE_ORIGIN)];
    let auth = TestAuthenticator {
        origin: CONSOLE_ORIGIN.to_string(),
        ..authenticator(41, b"first-admin")
    };
    let secret = secret_of(&invite.link);
    let (s, opts, _) = h
        .call(
            "POST",
            "/identity/join/begin",
            &page,
            json!({ "secret": secret }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{opts}");
    let mut body = registration(&auth, &challenge(&opts));
    body["secret"] = json!(secret);
    body["displayName"] = json!("Adam");
    let (s, v, _) = h.call("POST", "/identity/join/finish", &page, body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (_, opts, _) = h
        .call("POST", "/identity/sign-in/begin", &page, json!({}))
        .await;
    let (s, v, headers) = h
        .call(
            "POST",
            "/identity/sign-in/finish",
            &page,
            assertion(&auth, &challenge(&opts)),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let set = headers["set-cookie"].to_str().unwrap();
    assert!(set.contains("Path=/identity;"), "{set}");
}
