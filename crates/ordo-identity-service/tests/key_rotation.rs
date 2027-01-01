//! A change to the token keys reaches every running replica of the identity
//! service. Each test runs 2 services on one database: the one that serves,
//! and a second replica or a host command, which is a process of its own.

mod support;

use std::time::{Duration, Instant};

use ordo_identity::deployment_token;
use ordo_identity_service::commands;
use ordo_identity_service::config::*;
use ordo_identity_service::keys::all_token_kids;
use ordo_identity_service::Service;
use support::*;

/// Far under every periodic read, far over a notice.
const SOON: Duration = Duration::from_secs(20);

/// The key ids a service publishes now, sorted.
fn published(svc: &Service) -> Vec<String> {
    let mut kids: Vec<String> = svc.keys().jwks()["keys"]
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

/// Serving as the binary does, until dropped.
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

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

#[tokio::test]
async fn rotate_now_from_a_host_command_reaches_the_running_service() {
    let h = boot_with("rotate-reaches", &[(LISTEN_ENV, "127.0.0.1:0")]).await;
    let (_, s) = h.person("Dana").await;
    let _serving = serve(&h.svc);
    let before = h.svc.token(&s.secret, AUD).await.unwrap();

    let command = reboot(&h.vars, &h.clock).await.expect("the command boots");
    let (code, out) = commands::run(&command, &args(&["rotate-keys", "--now"]), "tester").await;
    assert_eq!(code, 0, "{out}");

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

#[tokio::test]
async fn two_replicas_at_the_rotation_day_make_one_key() {
    let a = boot_with("rotate-two", &[(KEY_ROTATE_DAYS_ENV, "30")]).await;
    let b = reboot(&a.vars, &a.clock).await.expect("a second replica");
    a.clock.advance(30 * 86_400);
    let (x, y) = tokio::join!(a.svc.tick(), b.tick());
    x.unwrap();
    y.unwrap();
    let kids = all_token_kids(b.store().pool(), "main").await.unwrap();
    assert_eq!(kids.len(), 2, "the first key and one new one: {kids:?}");
}
