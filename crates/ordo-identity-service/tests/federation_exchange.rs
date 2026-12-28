//! Tokens for one Ordo deployment to call another
//! (`plan-federation-grants.md` 5, step G2; `crate::exchange`).
//!
//! `notes` is the grantee: its grantee key is derived from a master key
//! and its public half registered. `viewer` is the granter. `hal` is
//! registered with no grantee key.
//!
//! What it proves, against a real service and database:
//!
//! - on behalf of a person (RFC 8693): `notes` trades the person's ID
//!   token and its client assertion for a token with `sub` the person,
//!   `aud` the granter, `act.sub` `notes`; it is audited;
//! - as itself (`client_credentials`): `sub` `notes`, `kind` `client`, a
//!   `typ` of its own;
//! - neither is ever a deployment token, an ID token, or a bearer the
//!   service's admin routes take;
//! - each refusal: no assertion, another key, no key registered, a spent
//!   `jti`, an expired or too long-lived assertion, another audience, an
//!   ended grantee; an audience not registered or the grantee itself; a
//!   subject token expired, foreign, not an ID token, issued to another
//!   client, or for a person no longer a member;
//! - a call for a person needs their own sign-in to the grantee (owner,
//!   2026-12-09): an admin-added member, a sign-up that never completed a
//!   sign-in, and a membership ended and made again are refused until the
//!   person signs in, by either kind of subject token;
//! - lifetimes are the settings', and a token on behalf of a person never
//!   outlives the person's own;
//! - the grantee key is set at registration, by the route, by the
//!   deployment's own admin while it holds none, never by another
//!   deployment's; once held, only the service's own admin or a rotation
//!   signed with the key registered now replaces it (G9), and registering
//!   the deployment again keeps it;
//! - a program that runs no Ordo deployment registers its own key and no
//!   web address, gets a token as itself, rotates and ends, and no person
//!   can sign in to it.
//!
//! A regression looks like a token for a grantee that did not sign, an
//! assertion that works twice, a token that names a person the grantee
//! never signed in, or a client token a granter could read as a person.
//!
//! Needs the conformance cluster.

mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ed25519_dalek::SigningKey;
use ordo_identity::deployment_token::{self, Expect};
use ordo_identity::federation::{form_encode, percent_decode};
use ordo_identity::jose::{self, Alg};
use ordo_identity::oidc::{check_id_token, IdTokenRules};
use ordo_identity::peer_token::{
    self, ASSERTION_TYPE, GRANT_CLIENT_CREDENTIALS, GRANT_TOKEN_EXCHANGE, TOKEN_TYPE_ID_TOKEN,
    TOKEN_TYPE_JWT,
};
use ordo_identity::software_authenticator::TestAuthenticator;
use ordo_identity::webauthn::b64url_encode;
use ordo_identity::Timestamp;
use ordo_identity_service::audit;
use ordo_identity_service::commands;
use ordo_identity_service::config::{CLIENT_ASSERTION_SECS_ENV, PEER_TOKEN_SECS_ENV};
use ordo_identity_service::deployments::{Registration, SignUp};
use ordo_identity_service::people::Actor;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use support::*;
use tower::ServiceExt;

const NOTES: &str = "http://localhost:9301";
const VIEWER: &str = "http://localhost:9302";
const HAL: &str = "http://localhost:9303";
const VERIFIER: &str = "a-verifier-of-at-least-forty-three-characters-0123456789";
const MASTER: [u8; 32] = [9; 32];
const ENDPOINT: &str = "http://localhost:8082/oidc/token";

const HOST: Actor<'static> = Actor {
    id: "unix:test",
    client: "host",
};

fn callback(origin: &str) -> String {
    format!("{origin}/auth/callback/ids")
}

fn key_of(handle: &str) -> SigningKey {
    peer_token::grantee_key(&MASTER, handle)
}

/// `notes` with its grantee key, `viewer` and `hal` without; all open.
async fn three(name: &str, extra: &[(&str, &str)]) -> H {
    let h = boot_with(name, extra).await;
    for (handle, origin, key) in [
        ("notes", NOTES, true),
        ("viewer", VIEWER, false),
        ("hal", HAL, false),
    ] {
        h.svc
            .register_deployment(
                HOST,
                &Registration {
                    handle: handle.into(),
                    client_origins: vec![origin.into()],
                    return_urls: vec![callback(origin)],
                    sign_up: SignUp::Open,
                    grantee_key: key
                        .then(|| peer_token::public_text(&key_of(handle).verifying_key())),
                },
            )
            .await
            .unwrap();
    }
    h
}

/// Open sign-up into `deployment`; the session cookie and the person.
async fn sign_up(
    h: &H,
    deployment: &str,
    name: &str,
    auth: &TestAuthenticator,
) -> (String, String) {
    let (s, opts, _) = h
        .post_from(
            "198.51.100.9",
            "/sign-up/begin",
            json!({ "deployment": deployment }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{opts}");
    let mut body = registration(auth, &challenge(&opts));
    body["deployment"] = json!(deployment);
    body["displayName"] = json!(name);
    let (s, done, headers) = h.post_from("198.51.100.9", "/sign-up/finish", body).await;
    assert_eq!(s, StatusCode::OK, "{done}");
    (
        cookie_of(&headers),
        done["person"].as_str().unwrap().to_string(),
    )
}

fn param(url: &str, key: &str) -> Option<String> {
    url.split_once('?')?
        .1
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == key)
        .and_then(|(_, v)| percent_decode(v))
}

/// The ID token `client` gets for the signed-in browser `cookie`, through
/// the real authorization code flow.
async fn id_token(h: &H, client: &str, origin: &str, cookie: &str) -> String {
    let challenge = b64url_encode(&Sha256::digest(VERIFIER.as_bytes()));
    let query = form_encode(&[
        ("response_type", "code"),
        ("client_id", client),
        ("redirect_uri", &callback(origin)),
        ("scope", "openid"),
        ("nonce", "n-1"),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
    ]);
    let req = Request::builder()
        .method("GET")
        .uri(format!("/oidc/authorize?{query}"))
        .header("cookie", cookie)
        .body(Body::empty())
        .unwrap();
    let res = h.svc.router().oneshot(req).await.unwrap();
    let location = res.headers()["location"].to_str().unwrap().to_string();
    let code = param(&location, "code").expect("a code");
    let (s, v) = token(
        h,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", &callback(origin)),
            ("client_id", client),
            ("code_verifier", VERIFIER),
        ],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v["id_token"].as_str().unwrap().to_string()
}

/// `POST /oidc/token` with a form body.
async fn token(h: &H, pairs: &[(&str, &str)]) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri("/oidc/token")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form_encode(pairs)))
        .unwrap();
    let res = h.svc.router().oneshot(req).await.unwrap();
    let status = res.status();
    assert_eq!(res.headers()["cache-control"], "no-store");
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A fresh assertion for `client`, signed with `key`, living 60 seconds.
fn assertion(h: &H, client: &str, key: &SigningKey, jti: &str) -> String {
    peer_token::client_assertion(client, ENDPOINT, key, h.now(), h.now() + 60, jti)
}

async fn exchange(h: &H, assertion: &str, subject: &str, audience: &str) -> (StatusCode, Value) {
    token(
        h,
        &[
            ("grant_type", GRANT_TOKEN_EXCHANGE),
            ("client_assertion_type", ASSERTION_TYPE),
            ("client_assertion", assertion),
            ("subject_token", subject),
            ("subject_token_type", TOKEN_TYPE_ID_TOKEN),
            ("audience", audience),
        ],
    )
    .await
}

async fn as_itself(h: &H, assertion: &str, audience: &str) -> (StatusCode, Value) {
    token(
        h,
        &[
            ("grant_type", GRANT_CLIENT_CREDENTIALS),
            ("client_assertion_type", ASSERTION_TYPE),
            ("client_assertion", assertion),
            ("audience", audience),
        ],
    )
    .await
}

fn header_of(token: &str) -> Value {
    serde_json::from_str(&segments(token).0).unwrap()
}

async fn verified(h: &H, token: &str) -> serde_json::Map<String, Value> {
    let jwks = h.jwks().await;
    jose::verify_with_jwks(token, &jwks, &[Alg::EdDSA])
        .expect("signed by the service")
        .claims()
        .unwrap()
}

async fn log(h: &H) -> Vec<(String, String, String, String, String)> {
    audit::page(h.svc.store().pool(), h.svc.handle(), None, 500)
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.action, r.actor, r.subject, r.outcome, r.detail))
        .collect()
}

fn refused(got: (StatusCode, Value), status: StatusCode, error: &str) {
    assert_eq!(
        (got.0, got.1["error"].as_str()),
        (status, Some(error)),
        "{}",
        got.1
    );
    if error != "bad_request" {
        assert!(got.1["error_description"].is_string(), "{}", got.1);
    }
}

/// A person signed up to `notes`, and the ID token `notes` holds for them.
async fn dana(h: &H) -> (String, String, String) {
    let auth = authenticator(61, b"fed-dana");
    let (cookie, dana) = sign_up(h, "notes", "Dana", &auth).await;
    let t = id_token(h, "notes", NOTES, &cookie).await;
    (cookie, dana, t)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grantee_gets_a_token_for_the_granter_on_behalf_of_a_person() {
    let h = three("fed-on-behalf", &[]).await;
    let (_, dana, subject) = dana(&h).await;
    let (s, v) = exchange(
        &h,
        &assertion(&h, "notes", &key_of("notes"), "j-1"),
        &subject,
        "viewer",
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v["issued_token_type"],
        "urn:ietf:params:oauth:token-type:access_token"
    );
    assert_eq!(v["token_type"], "Bearer");
    assert_eq!(
        v["expires_in"], 300,
        "the default of ORDO_IDENTITY_PEER_TOKEN_SECS"
    );
    let t = v["access_token"].as_str().unwrap();
    assert_eq!(header_of(t)["typ"], "ordo-peer+jwt");
    let c = verified(&h, t).await;
    assert_eq!(c["iss"], ORIGIN);
    assert_eq!(c["sub"], dana.as_str(), "the person");
    assert_eq!(c["aud"], "ordo-peer:viewer", "the granter");
    assert_eq!(
        c["act"],
        json!({ "sub": "notes" }),
        "acting through the grantee"
    );
    assert_eq!(c["client_id"], "notes");
    assert_eq!(c["kind"], "person");
    assert_eq!(c["exp"], h.now() + 300);
    assert!(c["jti"].is_string());

    // Audited, with the person as actor and the granter named.
    assert!(log(&h)
        .await
        .iter()
        .any(|(a, actor, subject, outcome, detail)| a == "oidc.exchange"
            && *actor == dana
            && subject == "notes"
            && outcome == "ok"
            && detail == "aud=viewer"));

    // It is no deployment token, no ID token, and no bearer for the
    // service's routes.
    let jwks = h.jwks().await;
    for audience in ["ordo-deployment:viewer", "ordo-peer:viewer", AUD] {
        let expect = Expect {
            issuer: ORIGIN,
            audience,
            now: h.now(),
            leeway_secs: 0,
        };
        assert!(deployment_token::verify(t, &jwks, &expect).is_err());
    }
    for client in ["viewer", "notes"] {
        let rules = IdTokenRules {
            issuer: ORIGIN,
            client_id: client,
            nonce: "n-1",
            skew_secs: 0,
        };
        assert!(check_id_token(&c, &rules, Timestamp(h.now())).is_err());
    }
    let (s, _) = h
        .bearer("GET", "/deployments/viewer/members", t, Value::Null)
        .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // The exchanged token is not a subject token in turn.
    let (s, v) = exchange(
        &h,
        &assertion(&h, "notes", &key_of("notes"), "j-2"),
        t,
        "viewer",
    )
    .await;
    refused((s, v), StatusCode::BAD_REQUEST, "invalid_grant");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grantee_gets_a_token_as_itself_that_never_reads_as_a_person() {
    let h = three("fed-as-itself", &[]).await;
    let (s, v) = as_itself(
        &h,
        &assertion(&h, "notes", &key_of("notes"), "c-1"),
        "viewer",
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let t = v["access_token"].as_str().unwrap();
    assert_eq!(header_of(t)["typ"], "ordo-client+jwt");
    let c = verified(&h, t).await;
    assert_eq!(c["sub"], "notes");
    assert_eq!(c["aud"], "ordo-peer:viewer");
    assert_eq!(c["kind"], "client");
    assert_eq!(c["client_id"], "notes");
    assert!(c.get("act").is_none(), "no person behind it");
    assert!(log(&h)
        .await
        .iter()
        .any(|(a, actor, _, outcome, detail)| a == "oidc.client-token"
            && actor == "notes"
            && outcome == "ok"
            && detail == "aud=viewer"));
    // Never a subject token: it is not an ID token.
    let (s, v) = exchange(
        &h,
        &assertion(&h, "notes", &key_of("notes"), "c-2"),
        t,
        "viewer",
    )
    .await;
    refused((s, v), StatusCode::BAD_REQUEST, "invalid_grant");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grantee_that_does_not_prove_itself_is_refused_and_writes_nothing() {
    let h = three("fed-client-refused", &[]).await;
    let (_, _, subject) = dana(&h).await;
    let before = log(&h).await.len();
    let notes = key_of("notes");
    let unauth = StatusCode::UNAUTHORIZED;

    // No assertion at all.
    let got = token(
        &h,
        &[
            ("grant_type", GRANT_CLIENT_CREDENTIALS),
            ("client_id", "notes"),
            ("audience", "viewer"),
        ],
    )
    .await;
    refused(got, unauth, "invalid_client");
    // The wrong assertion type.
    let got = token(
        &h,
        &[
            ("grant_type", GRANT_CLIENT_CREDENTIALS),
            ("client_assertion_type", "urn:other"),
            ("client_assertion", &assertion(&h, "notes", &notes, "a-0")),
            ("audience", "viewer"),
        ],
    )
    .await;
    refused(got, unauth, "invalid_client");
    // Signed with another key: another master key's.
    let other = peer_token::grantee_key(&[1; 32], "notes");
    refused(
        as_itself(&h, &assertion(&h, "notes", &other, "a-1"), "viewer").await,
        unauth,
        "invalid_client",
    );
    // A deployment with no grantee key registered.
    refused(
        as_itself(&h, &assertion(&h, "hal", &key_of("hal"), "a-2"), "viewer").await,
        unauth,
        "invalid_client",
    );
    // A client nobody registered.
    refused(
        as_itself(&h, &assertion(&h, "nobody", &notes, "a-3"), "viewer").await,
        unauth,
        "invalid_client",
    );
    // Expired, and living longer than ORDO_IDENTITY_CLIENT_ASSERTION_SECS
    // plus ORDO_IDENTITY_CLOCK_LEEWAY_SECS (120 + 30).
    let old =
        peer_token::client_assertion("notes", ENDPOINT, &notes, h.now() - 120, h.now() - 1, "a-4");
    refused(
        as_itself(&h, &old, "viewer").await,
        unauth,
        "invalid_client",
    );
    let long =
        peer_token::client_assertion("notes", ENDPOINT, &notes, h.now(), h.now() + 200, "a-5");
    refused(
        as_itself(&h, &long, "viewer").await,
        unauth,
        "invalid_client",
    );
    // For another token endpoint.
    let elsewhere = peer_token::client_assertion(
        "notes",
        "https://other.example.com/oidc/token",
        &notes,
        h.now(),
        h.now() + 60,
        "a-6",
    );
    refused(
        as_itself(&h, &elsewhere, "viewer").await,
        unauth,
        "invalid_client",
    );
    // `client_id` naming another deployment than the assertion.
    let got = token(
        &h,
        &[
            ("grant_type", GRANT_CLIENT_CREDENTIALS),
            ("client_id", "hal"),
            ("client_assertion_type", ASSERTION_TYPE),
            ("client_assertion", &assertion(&h, "notes", &notes, "a-7")),
            ("audience", "viewer"),
        ],
    )
    .await;
    refused(got, unauth, "invalid_client");
    // Nothing above wrote an audit row.
    assert_eq!(log(&h).await.len(), before);

    // A `jti` works once, on either grant.
    let once = assertion(&h, "notes", &notes, "a-8");
    assert_eq!(as_itself(&h, &once, "viewer").await.0, StatusCode::OK);
    refused(
        as_itself(&h, &once, "viewer").await,
        unauth,
        "invalid_client",
    );
    refused(
        exchange(&h, &once, &subject, "viewer").await,
        unauth,
        "invalid_client",
    );

    // An ended grantee proves nothing.
    h.svc.end_deployment(HOST, "notes").await.unwrap();
    refused(
        as_itself(&h, &assertion(&h, "notes", &notes, "a-9"), "viewer").await,
        unauth,
        "invalid_client",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_audience_that_is_not_a_registered_deployment_is_refused() {
    let h = three("fed-target", &[]).await;
    let (_, _, subject) = dana(&h).await;
    let notes = key_of("notes");
    let bad = StatusCode::BAD_REQUEST;
    for (jti, aud) in [("t-1", "nobody"), ("t-2", "notes"), ("t-3", "main")] {
        refused(
            exchange(&h, &assertion(&h, "notes", &notes, jti), &subject, aud).await,
            bad,
            "invalid_target",
        );
    }
    refused(
        as_itself(&h, &assertion(&h, "notes", &notes, "t-4"), "nobody").await,
        bad,
        "invalid_target",
    );
    // An ended granter is no longer an audience.
    h.svc.end_deployment(HOST, "viewer").await.unwrap();
    refused(
        as_itself(&h, &assertion(&h, "notes", &notes, "t-5"), "viewer").await,
        bad,
        "invalid_target",
    );
    let rows = log(&h).await;
    assert!(rows
        .iter()
        .any(|(a, _, _, o, d)| a == "oidc.exchange" && o == "refused" && d == "audience nobody"));
    assert!(rows.iter().any(|(a, _, _, o, d)| a == "oidc.client-token"
        && o == "refused"
        && d == "audience viewer"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subject_token_the_grantee_may_not_exchange_is_refused() {
    let h = three("fed-subject", &[]).await;
    let (cookie, dana, subject) = dana(&h).await;
    let notes = key_of("notes");
    let bad = StatusCode::BAD_REQUEST;

    // Foreign: the same claims signed by a key that is not the service's.
    let mut claims = serde_json::Map::new();
    for (k, v) in verified(&h, &subject).await {
        claims.insert(k, v);
    }
    let forged = peer_token::sign_jwt(
        &json!({ "alg": "EdDSA", "typ": "JWT" }),
        &Value::Object(claims),
        &SigningKey::from_bytes(&[3; 32]),
    );
    refused(
        exchange(
            &h,
            &assertion(&h, "notes", &notes, "s-1"),
            &forged,
            "viewer",
        )
        .await,
        bad,
        "invalid_grant",
    );

    // Issued to another client: `viewer`'s ID token, presented by `notes`.
    let (s, v, _) = h
        .post(
            "/sign-up/join",
            Some(&cookie),
            json!({ "deployment": "viewer" }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let viewers = id_token(&h, "viewer", VIEWER, &cookie).await;
    refused(
        exchange(&h, &assertion(&h, "notes", &notes, "s-2"), &viewers, "hal").await,
        bad,
        "invalid_grant",
    );

    // Not an ID token: a deployment token for the person.
    let (_, s) = h.person("Ola").await;
    let (st, v, _) = h
        .call(
            "POST",
            "/token",
            &[
                ("origin", CONSOLE),
                ("cookie", &format!("ordo-identity={}", s.secret)),
            ],
            json!({ "aud": AUD }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let deployment = v["token"].as_str().unwrap();
    refused(
        exchange(
            &h,
            &assertion(&h, "notes", &notes, "s-3"),
            deployment,
            "viewer",
        )
        .await,
        bad,
        "invalid_grant",
    );

    // A wrong subject token type.
    let got = token(
        &h,
        &[
            ("grant_type", GRANT_TOKEN_EXCHANGE),
            ("client_assertion_type", ASSERTION_TYPE),
            ("client_assertion", &assertion(&h, "notes", &notes, "s-4")),
            ("subject_token", &subject),
            (
                "subject_token_type",
                "urn:ietf:params:oauth:token-type:access_token",
            ),
            ("audience", "viewer"),
        ],
    )
    .await;
    refused(got, bad, "bad_request");

    // A person no longer a member of the grantee.
    h.svc.end_member(HOST, "notes", &dana).await.unwrap();
    refused(
        exchange(
            &h,
            &assertion(&h, "notes", &notes, "s-5"),
            &subject,
            "viewer",
        )
        .await,
        bad,
        "invalid_grant",
    );

    // Expired: the ID token lives ORDO_IDENTITY_TOKEN_SECS, 600.
    h.clock.advance(601);
    refused(
        exchange(
            &h,
            &assertion(&h, "notes", &notes, "s-6"),
            &subject,
            "viewer",
        )
        .await,
        bad,
        "invalid_grant",
    );

    let rows = log(&h).await;
    for why in [
        "not signed by this service",
        "issued to another client",
        "not an ID token",
        "not a member",
        "expired",
    ] {
        assert!(
            rows.iter().any(|(a, _, _, o, d)| a == "oidc.exchange"
                && o == "refused"
                && d.starts_with(why)),
            "{why}: {rows:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn lifetimes_are_settings_and_a_person_s_token_bounds_its_exchange() {
    let h = three(
        "fed-lifetimes",
        &[
            (PEER_TOKEN_SECS_ENV, "3600"),
            (CLIENT_ASSERTION_SECS_ENV, "600"),
        ],
    )
    .await;
    let (_, _, subject) = dana(&h).await;
    let notes = key_of("notes");
    // An assertion living 10 minutes is taken under the raised setting.
    let long =
        peer_token::client_assertion("notes", ENDPOINT, &notes, h.now(), h.now() + 600, "l-1");
    let (s, v) = as_itself(&h, &long, "viewer").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["expires_in"], 3600);
    // On behalf of a person, never past the ID token's own `exp`.
    h.clock.advance(100);
    let (s, v) = exchange(
        &h,
        &assertion(&h, "notes", &notes, "l-2"),
        &subject,
        "viewer",
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v["expires_in"], 500,
        "600 the ID token lived, less the 100 gone"
    );
    let c = verified(&h, v["access_token"].as_str().unwrap()).await;
    assert_eq!(c["exp"], h.now() + 500);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_grantee_key_is_set_by_the_registry_or_the_deployment_itself() {
    let h = three("fed-key-route", &[]).await;
    let viewer = key_of("viewer");
    let public = peer_token::public_text(&viewer.verifying_key());
    let listed = |v: &Value, handle: &str| {
        v["deployments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["handle"] == handle)
            .unwrap()["granteeKey"]
            .clone()
    };

    // An admin of `viewer` registers its key with the token they hold.
    let (ann, s) = h.person("Ann").await;
    h.svc.add_member(HOST, "viewer", &ann).await.unwrap();
    h.svc.add_member(HOST, "hal", &ann).await.unwrap();
    let cookie = format!("ordo-identity={}", s.secret);
    let token_for = |origin: &'static str, aud: &'static str| {
        let cookie = cookie.clone();
        let h = &h;
        async move {
            let (st, v, _) = h
                .call(
                    "POST",
                    "/token",
                    &[("origin", origin), ("cookie", &cookie)],
                    json!({ "aud": aud }),
                )
                .await;
            assert_eq!(st, StatusCode::OK, "{v}");
            v["token"].as_str().unwrap().to_string()
        }
    };
    let viewer_admin = token_for(VIEWER, "ordo-deployment:viewer").await;
    let hal_admin = token_for(HAL, "ordo-deployment:hal").await;

    // Another deployment's admin cannot set it.
    let (st, v) = h
        .bearer(
            "POST",
            "/deployments/viewer/grantee-key",
            &hal_admin,
            json!({ "granteeKey": public }),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{v}");
    // A key that is not one.
    let (st, v) = h
        .bearer(
            "POST",
            "/deployments/viewer/grantee-key",
            &viewer_admin,
            json!({ "granteeKey": "abc" }),
        )
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("bad_request")),
        "{v}"
    );
    // Before: `viewer` cannot call anyone.
    refused(
        as_itself(&h, &assertion(&h, "viewer", &viewer, "k-1"), "notes").await,
        StatusCode::UNAUTHORIZED,
        "invalid_client",
    );
    let (st, v) = h
        .bearer(
            "POST",
            "/deployments/viewer/grantee-key",
            &viewer_admin,
            json!({ "granteeKey": public }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["granteeKey"], public.as_str());
    let (st, _) = as_itself(&h, &assertion(&h, "viewer", &viewer, "k-2"), "notes").await;
    assert_eq!(st, StatusCode::OK);
    // The same key again changes nothing and is not refused.
    let (st, v) = h
        .bearer(
            "POST",
            "/deployments/viewer/grantee-key",
            &viewer_admin,
            json!({ "granteeKey": public }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");

    // Once it holds a key, the deployment's own token neither replaces nor
    // removes it: a stolen token cannot swap in a key of its own. The
    // refusal names the rotation and the home reset.
    let thief =
        peer_token::public_text(&peer_token::grantee_key(&[3; 32], "viewer").verifying_key());
    for body in [
        json!({ "granteeKey": thief }),
        json!({ "granteeKey": null }),
    ] {
        let (st, v) = h
            .bearer(
                "POST",
                "/deployments/viewer/grantee-key",
                &viewer_admin,
                body,
            )
            .await;
        assert_eq!(
            (st, v["error"].as_str()),
            (StatusCode::FORBIDDEN, Some("consumer_key_held")),
            "{v}"
        );
        let m = v["message"].as_str().unwrap();
        assert!(m.contains("ordo peers rotate-key"), "{m}");
        assert!(m.contains("deployment grantee-key viewer"), "{m}");
    }
    let (st, _) = as_itself(&h, &assertion(&h, "viewer", &viewer, "k-2b"), "notes").await;
    assert_eq!(st, StatusCode::OK, "the key it held still signs");

    // An admin of the service's own deployment replaces it: the recovery
    // for a lost key. Then back again, for what follows.
    let home = token_for(CONSOLE, AUD).await;
    let lost = peer_token::grantee_key(&[4; 32], "viewer");
    let lost_public = peer_token::public_text(&lost.verifying_key());
    let (st, v) = h
        .bearer(
            "POST",
            "/deployments/viewer/grantee-key",
            &home,
            json!({ "granteeKey": lost_public, "overlapSecs": 0 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (st, _) = as_itself(&h, &assertion(&h, "viewer", &lost, "k-2c"), "notes").await;
    assert_eq!(st, StatusCode::OK, "the replaced key signs");
    let (st, v) = h
        .bearer(
            "POST",
            "/deployments/viewer/grantee-key",
            &home,
            json!({ "granteeKey": public }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    // A home reset asks for no overlap and the key it replaced stops at
    // once: it is the act for a stolen key (owner, 2026-11-30, ask 23).
    refused(
        as_itself(&h, &assertion(&h, "viewer", &lost, "k-2d"), "notes").await,
        StatusCode::UNAUTHORIZED,
        "invalid_client",
    );
    // The host command refuses an overlap that is not a number, by name.
    let (code, out) = ordo_identity_service::commands::run(
        &h.svc,
        &[
            "deployment".into(),
            "grantee-key".into(),
            "viewer".into(),
            public.clone(),
            "--overlap-secs".into(),
            "soon".into(),
        ],
        "test",
    )
    .await;
    assert_ne!(code, 0, "{out}");
    assert!(out.contains("--overlap-secs"), "{out}");

    // The registry shows it; the host command removes it, and the next
    // assertion is refused.
    let (st, v) = h.bearer("GET", "/deployments", &home, Value::Null).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(listed(&v, "viewer"), json!(public));
    assert_eq!(listed(&v, "hal"), Value::Null);
    let (code, out) = ordo_identity_service::commands::run(
        &h.svc,
        &[
            "deployment".into(),
            "grantee-key".into(),
            "viewer".into(),
            "--none".into(),
        ],
        "test",
    )
    .await;
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("no grantee key"), "{out}");
    refused(
        as_itself(&h, &assertion(&h, "viewer", &viewer, "k-3"), "notes").await,
        StatusCode::UNAUTHORIZED,
        "invalid_client",
    );
    assert!(log(&h)
        .await
        .iter()
        .any(|(a, _, s, o, _)| a == "deployment.grantee-key" && s == "viewer" && o == "ok"));
}

/// A key rotation statement for `handle`, signed with `signer`, naming
/// `next`.
fn rotation(h: &H, handle: &str, signer: &SigningKey, next: &SigningKey, jti: &str) -> String {
    peer_token::key_rotation(
        handle,
        &h.svc.oidc_issuer(),
        &peer_token::public_text(&next.verifying_key()),
        Some(30),
        signer,
        h.now(),
        h.now() + 60,
        jti,
    )
}

async fn rotate(h: &H, handle: &str, body: Value) -> (StatusCode, Value) {
    let (st, v, _) = h
        .call(
            "POST",
            &format!("/deployments/{handle}/grantee-key"),
            &[],
            body,
        )
        .await;
    (st, v)
}

fn rotation_refused(got: (StatusCode, Value), why: &str) {
    assert_eq!(
        (got.0, got.1["error"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("key_rotation_refused")),
        "{}",
        got.1
    );
    let m = got.1["message"].as_str().unwrap();
    assert!(m.contains(why), "{m}");
    assert!(
        m.contains("deployment grantee-key"),
        "names the home reset: {m}"
    );
}

/// A deployment rotates its own grantee key with a statement signed by
/// the key registered now, with no token (G9). The key it replaces signs
/// assertions for the overlap and never another rotation; a stranger's
/// key, a statement for another key than the body's, another deployment,
/// and a spent `jti` are refused by name. Registering a deployment again
/// keeps its key.
#[tokio::test(flavor = "multi_thread")]
async fn a_deployment_rotates_its_key_with_a_statement_signed_by_the_current_one() {
    let h = three("fed-key-rotate", &[]).await;
    let v1 = key_of("notes");
    let v2 = peer_token::grantee_key(&[5; 32], "notes");
    let v3 = peer_token::grantee_key(&[6; 32], "notes");
    let stranger = peer_token::grantee_key(&[7; 32], "notes");
    let v2_public = peer_token::public_text(&v2.verifying_key());

    // A stranger's key does not sign one.
    rotation_refused(
        rotate(
            &h,
            "notes",
            json!({ "rotation": rotation(&h, "notes", &stranger, &stranger, "r-0") }),
        )
        .await,
        "not signed by the grantee key registered",
    );
    // The body names another key than the statement signs for.
    rotation_refused(
        rotate(
            &h,
            "notes",
            json!({
                "rotation": rotation(&h, "notes", &v1, &v2, "r-1"),
                "granteeKey": peer_token::public_text(&v3.verifying_key()),
            }),
        )
        .await,
        "not the key it signs for",
    );
    // Issued for another deployment, sent to this one's route.
    rotation_refused(
        rotate(
            &h,
            "notes",
            json!({ "rotation": rotation(&h, "viewer", &v1, &v2, "r-2") }),
        )
        .await,
        "issued by another deployment",
    );

    // Rotated: v2 signs, v1 still signs assertions for the overlap.
    let statement = rotation(&h, "notes", &v1, &v2, "r-3");
    let (st, v) = rotate(
        &h,
        "notes",
        json!({ "rotation": statement, "granteeKey": v2_public }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["granteeKey"], v2_public.as_str());
    assert_eq!(
        v["previousGranteeKey"],
        peer_token::public_text(&v1.verifying_key()).as_str()
    );
    assert_eq!(v["previousGranteeKeyUntil"], h.now() + 30);
    let (st, _) = as_itself(&h, &assertion(&h, "notes", &v2, "a-1"), "viewer").await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = as_itself(&h, &assertion(&h, "notes", &v1, "a-2"), "viewer").await;
    assert_eq!(st, StatusCode::OK, "v1 in the overlap");
    assert!(log(&h)
        .await
        .iter()
        .any(|(a, actor, s, o, _)| a == "deployment.grantee-key"
            && actor == "notes"
            && s == "notes"
            && o == "ok"));

    // The same statement again is spent.
    rotation_refused(
        rotate(&h, "notes", json!({ "rotation": statement })).await,
        "used before",
    );
    // The key on its way out cannot pick the next one, though it still
    // signs assertions.
    rotation_refused(
        rotate(
            &h,
            "notes",
            json!({ "rotation": rotation(&h, "notes", &v1, &v3, "r-4") }),
        )
        .await,
        "a key a rotation replaced",
    );
    // A retry naming the key already registered changes nothing.
    let (st, v) = rotate(
        &h,
        "notes",
        json!({ "rotation": rotation(&h, "notes", &v1, &v2, "r-5") }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["granteeKey"], v2_public.as_str());
    let (st, _) = as_itself(&h, &assertion(&h, "notes", &v1, "a-3"), "viewer").await;
    assert_eq!(st, StatusCode::OK, "the overlap is not cut short");

    // A deployment with no key has nothing to sign one with.
    rotation_refused(
        rotate(
            &h,
            "hal",
            json!({ "rotation": rotation(&h, "hal", &v1, &v2, "r-6") }),
        )
        .await,
        "no grantee key registered",
    );

    // Registering it again, after it ended, keeps the key it held.
    h.svc.end_deployment(HOST, "notes").await.unwrap();
    h.svc
        .register_deployment(
            HOST,
            &Registration {
                handle: "notes".into(),
                client_origins: vec![NOTES.into()],
                return_urls: vec![callback(NOTES)],
                sign_up: SignUp::Open,
                grantee_key: None,
            },
        )
        .await
        .unwrap();
    let kept = h.svc.deployment("notes").await.unwrap().unwrap();
    assert_eq!(kept.grantee_key, Some(v2.verifying_key().to_bytes()));
}

/// The call chain (`plan-federation-grants.md` 7, step G3): the service
/// writes the grantee's incoming `ordo_chain` with the grantee added last
/// into the token, under its signature, so a granter can refuse a loop.
#[tokio::test(flavor = "multi_thread")]
async fn the_call_chain_is_carried_in_the_token_with_the_grantee_last() {
    let h = three("fed-chain", &[]).await;
    let t = |v: &Value| v["access_token"].as_str().unwrap().to_string();

    // A call that starts at the grantee: the grantee alone.
    let (s, v) = as_itself(
        &h,
        &assertion(&h, "notes", &key_of("notes"), "ch-1"),
        "viewer",
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(verified(&h, &t(&v)).await["chain"], json!(["notes"]));

    // A call that came to the grantee through `hal`.
    let (s, v) = token(
        &h,
        &[
            ("grant_type", GRANT_CLIENT_CREDENTIALS),
            ("client_assertion_type", ASSERTION_TYPE),
            (
                "client_assertion",
                &assertion(&h, "notes", &key_of("notes"), "ch-2"),
            ),
            ("audience", "viewer"),
            (peer_token::CHAIN_PARAM, "hal"),
        ],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(verified(&h, &t(&v)).await["chain"], json!(["hal", "notes"]));

    // A chain that is not handles is refused, naming the field.
    let (s, v) = token(
        &h,
        &[
            ("grant_type", GRANT_CLIENT_CREDENTIALS),
            ("client_assertion_type", ASSERTION_TYPE),
            (
                "client_assertion",
                &assertion(&h, "notes", &key_of("notes"), "ch-3"),
            ),
            ("audience", "viewer"),
            (peer_token::CHAIN_PARAM, "Not A Handle!"),
        ],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v.to_string().contains("ordo_chain"), "{v}");
}

/// The calling space (`plan-federation-service-spaces.md` I1): the service
/// writes the grantee's `ordo_space` into the token as `from`, under its
/// signature, for a call as itself and on behalf of a person alike. A value
/// that is not a space id is refused, naming the field, and no token is
/// made. A grantee that sends none (an older release) gets a token with no
/// `from`, as before.
#[tokio::test(flavor = "multi_thread")]
async fn the_calling_space_is_written_as_from_under_the_signature() {
    let h = three("fed-from", &[]).await;
    let t = |v: &Value| v["access_token"].as_str().unwrap().to_string();
    let hr = &h;
    let itself = |jti: &str, space: Option<&'static str>| {
        let a = assertion(hr, "notes", &key_of("notes"), jti);
        let h = hr;
        async move {
            let mut form = vec![
                ("grant_type", GRANT_CLIENT_CREDENTIALS),
                ("client_assertion_type", ASSERTION_TYPE),
                ("client_assertion", a.as_str()),
                ("audience", "viewer"),
            ];
            if let Some(s) = space {
                form.push((peer_token::SPACE_PARAM, s));
            }
            token(h, &form).await
        }
    };

    // As itself, from a named space.
    let (s, v) = itself("from-1", Some("spc_red")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let c = verified(&h, &t(&v)).await;
    assert_eq!(c["from"], "spc_red");
    assert_eq!(c["chain"], json!(["notes"]), "the chain is unchanged");

    // None sent: none written.
    let (s, v) = itself("from-2", None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(!verified(&h, &t(&v)).await.contains_key("from"));

    // Not a space id: refused by name, no token.
    for (jti, bad) in [
        ("from-3", ""),
        ("from-4", "spc red"),
        ("from-5", "spc/../x"),
        ("from-6", "spc_\u{e9}"),
    ] {
        let (s, v) = itself(jti, Some(bad)).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}: {v}");
        assert!(v.to_string().contains("ordo_space"), "{v}");
        assert!(v.get("access_token").is_none(), "{v}");
    }

    // On behalf of a person: the same claim, under the same signature.
    let (_, dana, subject) = dana(&h).await;
    let (s, v) = token(
        &h,
        &[
            ("grant_type", GRANT_TOKEN_EXCHANGE),
            ("client_assertion_type", ASSERTION_TYPE),
            (
                "client_assertion",
                &assertion(&h, "notes", &key_of("notes"), "from-7"),
            ),
            ("subject_token", &subject),
            ("subject_token_type", TOKEN_TYPE_ID_TOKEN),
            ("audience", "viewer"),
            (peer_token::SPACE_PARAM, "spc_blue"),
        ],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let token_text = t(&v);
    let c = verified(&h, &token_text).await;
    assert_eq!(
        (c["sub"].as_str(), c["from"].as_str()),
        (Some(dana.as_str()), Some("spc_blue"))
    );

    // The granter's parse reads it (`PeerClaims::from`); a token whose
    // `from` was changed on the way no longer verifies.
    let jwks = h.jwks().await;
    let claims = peer_token::verify(
        &token_text,
        &jwks,
        &peer_token::Expect {
            issuer: ORIGIN,
            audience: "ordo-peer:viewer",
            now: h.now(),
            leeway_secs: 0,
            max_chain: peer_token::DEFAULT_MAX_CHAIN,
        },
    )
    .expect("verifies at the granter");
    assert_eq!(claims.from.as_deref(), Some("spc_blue"));
    let parts: Vec<&str> = token_text.split('.').collect();
    let mut body: Value =
        serde_json::from_slice(&ordo_identity::webauthn::b64url_decode(parts[1]).unwrap()).unwrap();
    body["from"] = json!("spc_other");
    let forged = format!(
        "{}.{}.{}",
        parts[0],
        ordo_identity::webauthn::b64url_encode(body.to_string().as_bytes()),
        parts[2]
    );
    assert!(jose::verify_with_jwks(&forged, &jwks, &[Alg::EdDSA]).is_err());
}

async fn session_exchange(
    h: &H,
    assertion: &str,
    statement: &str,
    audience: &str,
) -> (StatusCode, Value) {
    token(
        h,
        &[
            ("grant_type", GRANT_TOKEN_EXCHANGE),
            ("client_assertion_type", ASSERTION_TYPE),
            ("client_assertion", assertion),
            ("subject_token", statement),
            ("subject_token_type", TOKEN_TYPE_JWT),
            ("audience", audience),
        ],
    )
    .await
}

/// Step G5, board `federation-build-5-choices-from-steps` ask 2: past the
/// person's 10-minute ID token, the grantee exchanges its own session
/// statement about them, signed with its grantee key.
#[tokio::test(flavor = "multi_thread")]
async fn a_grantee_keeps_acting_for_a_person_with_its_own_session_statement() {
    let h = three("fed-session", &[]).await;
    let (_, dana, id_token) = dana(&h).await;

    // 20 minutes on, the ID token is spent.
    h.clock.advance(20 * 60);
    refused(
        exchange(
            &h,
            &assertion(&h, "notes", &key_of("notes"), "s-0"),
            &id_token,
            "viewer",
        )
        .await,
        StatusCode::BAD_REQUEST,
        "invalid_grant",
    );

    // The session statement still buys a token for her.
    let now = h.now();
    let statement = |iss: &str, sub: &str, key: &SigningKey, exp: u64| {
        peer_token::session_subject(iss, ORIGIN, sub, key, now, exp)
    };
    let (s, v) = session_exchange(
        &h,
        &assertion(&h, "notes", &key_of("notes"), "s-1"),
        &statement("notes", &dana, &key_of("notes"), now + 60),
        "viewer",
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let t = v["access_token"].as_str().unwrap();
    assert_eq!(header_of(t)["typ"], "ordo-peer+jwt");
    let c = verified(&h, t).await;
    assert_eq!(c["sub"], dana.as_str());
    assert_eq!(c["act"], json!({ "sub": "notes" }));
    assert_eq!(c["kind"], "person");
    assert_eq!(c["exp"], now + 300, "its own span, not the statement's");

    // Each one that is not the grantee's own, live, for its own member is
    // refused.
    let cases = [
        (
            "signed with another key",
            statement("notes", &dana, &key_of("viewer"), now + 60),
        ),
        (
            "issued by another deployment",
            statement("viewer", &dana, &key_of("notes"), now + 60),
        ),
        ("expired", statement("notes", &dana, &key_of("notes"), now)),
        (
            "living too long",
            statement("notes", &dana, &key_of("notes"), now + 3600),
        ),
        (
            "not a member",
            statement("notes", "p_nobody", &key_of("notes"), now + 60),
        ),
        ("an ID token is not a statement", id_token.clone()),
    ];
    for (i, (why, st)) in cases.iter().enumerate() {
        let got = session_exchange(
            &h,
            &assertion(&h, "notes", &key_of("notes"), &format!("s-x{i}")),
            st,
            "viewer",
        )
        .await;
        assert_eq!(got.0, StatusCode::BAD_REQUEST, "{why}: {}", got.1);
        assert_eq!(got.1["error"], "invalid_grant", "{why}: {}", got.1);
    }
}

/// The audit reason when the person has not signed in to the grantee
/// themselves on their live membership.
const NOT_SIGNED_IN: &str = "never signed in to the grantee on this membership";

/// `notes` asks for a token to call `viewer` for `person`, with its own
/// session statement about them.
async fn for_person(h: &H, person: &str, jti: &str) -> (StatusCode, Value) {
    let now = h.now();
    let notes = key_of("notes");
    session_exchange(
        h,
        &assertion(h, "notes", &notes, jti),
        &peer_token::session_subject("notes", ORIGIN, person, &notes, now, now + 60),
        "viewer",
    )
    .await
}

/// Refused as `invalid_grant`, and audited for `person` as not signed in,
/// naming the fix.
async fn refused_not_signed_in(h: &H, got: (StatusCode, Value), person: &str) {
    refused(got, StatusCode::BAD_REQUEST, "invalid_grant");
    let rows = log(h).await;
    // Newest first: this refusal's row.
    let (_, _, _, outcome, detail) = rows
        .iter()
        .find(|(a, actor, _, _, _)| a == "oidc.exchange" && actor == person)
        .expect("an exchange row");
    assert_eq!(outcome, "refused", "{detail}");
    assert!(detail.starts_with(NOT_SIGNED_IN), "{detail}");
    assert!(
        detail.contains("sign in to it once"),
        "names the fix: {detail}"
    );
}

/// Owner, 2026-12-09: an admin may add anyone to the grantee, and the
/// grantee acts for them only once they have signed in to it themselves.
#[tokio::test(flavor = "multi_thread")]
async fn an_admin_added_member_is_acted_for_only_after_signing_in_themselves() {
    let h = three("fed-admin-added", &[]).await;
    let (ola, s) = h.person("Ola").await;
    h.svc.add_member(HOST, "notes", &ola).await.unwrap();

    // Added, never signed in to `notes`: refused, naming why.
    refused_not_signed_in(&h, for_person(&h, &ola, "a-1").await, &ola).await;

    // She signs in to `notes` herself: both subject kinds now work.
    let cookie = format!("ordo-identity={}", s.secret);
    let t = id_token(&h, "notes", NOTES, &cookie).await;
    let (st, v) = for_person(&h, &ola, "a-2").await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let c = verified(&h, v["access_token"].as_str().unwrap()).await;
    assert_eq!(c["sub"], ola.as_str());
    let (st, v) = exchange(
        &h,
        &assertion(&h, "notes", &key_of("notes"), "a-3"),
        &t,
        "viewer",
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
}

/// Open sign-up makes the membership; the sign-in completing after it
/// marks it, by the same token step as any sign-in.
#[tokio::test(flavor = "multi_thread")]
async fn a_self_sign_up_is_acted_for_once_the_sign_in_completes() {
    let h = three("fed-self-sign-up", &[]).await;
    let auth = authenticator(62, b"fed-eve");
    let (cookie, eve) = sign_up(&h, "notes", "Eve", &auth).await;

    // Signed up, the sign-in to `notes` not yet complete.
    refused_not_signed_in(&h, for_person(&h, &eve, "u-1").await, &eve).await;

    id_token(&h, "notes", NOTES, &cookie).await;
    let (st, v) = for_person(&h, &eve, "u-2").await;
    assert_eq!(st, StatusCode::OK, "{v}");
}

/// A membership ended and made again by an admin starts unmarked: the
/// earlier sign-in, and an ID token still live from it, do not carry over.
#[tokio::test(flavor = "multi_thread")]
async fn a_member_removed_and_added_again_is_refused_until_they_sign_in_again() {
    let h = three("fed-readded", &[]).await;
    let (cookie, dana, t) = dana(&h).await;
    let (st, v) = for_person(&h, &dana, "r-1").await;
    assert_eq!(st, StatusCode::OK, "{v}");

    h.svc.end_member(HOST, "notes", &dana).await.unwrap();
    h.svc.add_member(HOST, "notes", &dana).await.unwrap();
    refused_not_signed_in(&h, for_person(&h, &dana, "r-2").await, &dana).await;
    refused_not_signed_in(
        &h,
        exchange(
            &h,
            &assertion(&h, "notes", &key_of("notes"), "r-3"),
            &t,
            "viewer",
        )
        .await,
        &dana,
    )
    .await;

    // Her own sign-in again.
    id_token(&h, "notes", NOTES, &cookie).await;
    let (st, v) = for_person(&h, &dana, "r-4").await;
    assert_eq!(st, StatusCode::OK, "{v}");
}

/// A grantee whose clock runs ahead of the service's still gets in, up to
/// `ORDO_IDENTITY_CLOCK_LEEWAY_SECS` (30 by default). Past it, the call is
/// refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_assertion_from_a_clock_a_little_ahead_is_taken_within_the_leeway() {
    let h = three("fed-leeway-assertion", &[]).await;
    let notes = key_of("notes");
    let now = h.now();
    let ahead = peer_token::client_assertion("notes", ENDPOINT, &notes, now + 10, now + 70, "lw-1");
    let (s, v) = as_itself(&h, &ahead, "viewer").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    // At the edge of the leeway, with the longest life: `exp` is 120 + 30.
    let edge = peer_token::client_assertion("notes", ENDPOINT, &notes, now + 30, now + 150, "lw-2");
    let (s, v) = as_itself(&h, &edge, "viewer").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    // Past it: `iat` 31 s ahead, and `exp` 151 s ahead.
    let far = peer_token::client_assertion("notes", ENDPOINT, &notes, now + 31, now + 90, "lw-3");
    refused(
        as_itself(&h, &far, "viewer").await,
        StatusCode::UNAUTHORIZED,
        "invalid_client",
    );
    let long = peer_token::client_assertion("notes", ENDPOINT, &notes, now, now + 151, "lw-4");
    refused(
        as_itself(&h, &long, "viewer").await,
        StatusCode::UNAUTHORIZED,
        "invalid_client",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leeway_of_zero_refuses_a_clock_even_one_second_ahead() {
    let h = three(
        "fed-leeway-zero",
        &[("ORDO_IDENTITY_CLOCK_LEEWAY_SECS", "0")],
    )
    .await;
    let notes = key_of("notes");
    let now = h.now();
    let ahead = peer_token::client_assertion("notes", ENDPOINT, &notes, now + 1, now + 60, "z-1");
    refused(
        as_itself(&h, &ahead, "viewer").await,
        StatusCode::UNAUTHORIZED,
        "invalid_client",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_rotation_statement_from_a_clock_a_little_ahead_is_taken_within_the_leeway() {
    let h = three("fed-leeway-rotation", &[]).await;
    let v1 = key_of("notes");
    let v2 = peer_token::grantee_key(&[5; 32], "notes");
    let at = |next: &SigningKey, signer: &SigningKey, ahead: u64, jti: &str| {
        peer_token::key_rotation(
            "notes",
            &h.svc.oidc_issuer(),
            &peer_token::public_text(&next.verifying_key()),
            Some(30),
            signer,
            h.now() + ahead,
            h.now() + ahead + 60,
            jti,
        )
    };
    // Past the leeway: refused.
    rotation_refused(
        rotate(&h, "notes", json!({ "rotation": at(&v2, &v1, 31, "lr-0") })).await,
        "expired, or lives too long",
    );
    // 10 s ahead: taken.
    let (st, v) = rotate(&h, "notes", json!({ "rotation": at(&v2, &v1, 10, "lr-1") })).await;
    assert_eq!(st, StatusCode::OK, "{v}");
}

/// A client assertion with the claims of a good one and the header `header`.
fn assertion_with_header(h: &H, header: Value, key: &SigningKey, jti: &str) -> String {
    let claims = json!({
        "iss": "notes",
        "sub": "notes",
        "aud": ENDPOINT,
        "iat": h.now(),
        "exp": h.now() + 60,
        "jti": jti,
    });
    peer_token::sign_jwt(&header, &claims, key)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_assertion_is_taken_only_with_its_own_header_type() {
    let h = three("fed-assertion-typ", &[]).await;
    let notes = key_of("notes");
    let unauth = StatusCode::UNAUTHORIZED;

    // Right type: taken.
    let right = json!({ "alg": "EdDSA", "typ": peer_token::TYP_CLIENT_ASSERTION });
    let (s, v) = as_itself(
        &h,
        &assertion_with_header(&h, right, &notes, "t-1"),
        "viewer",
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");

    // Wrong types: a plain JWT, and another statement's type.
    for (jti, typ) in [
        ("t-2", "JWT"),
        ("t-3", peer_token::TYP_KEY_ROTATION),
        ("t-4", peer_token::TYP_SESSION),
    ] {
        let header = json!({ "alg": "EdDSA", "typ": typ });
        refused(
            as_itself(
                &h,
                &assertion_with_header(&h, header, &notes, jti),
                "viewer",
            )
            .await,
            unauth,
            "invalid_client",
        );
    }

    // No type at all.
    let bare = json!({ "alg": "EdDSA" });
    let got = as_itself(
        &h,
        &assertion_with_header(&h, bare, &notes, "t-5"),
        "viewer",
    )
    .await;
    assert_eq!(got.0, unauth, "{}", got.1);
    let why = got.1["error_description"].as_str().unwrap_or_default();
    assert!(
        why.contains("ordo-client-assertion+jwt"),
        "names the type: {why}"
    );
}

/// **A grantee on the release before "consumer" became "grantee" still
/// registers its key** (owner, 2026-12-12). It posts `consumerKey` to
/// `/deployments/<handle>/consumer-key` and reads `consumerKey` back; the
/// service takes both, answers both names, and refuses a body whose 2
/// names disagree.
///
/// A regression looks like a grantee on the older release whose key
/// registration is refused, or which reads no key in the answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_grantee_on_the_release_before_registers_under_the_old_names() {
    let h = three("fed-key-old-names", &[]).await;
    let public = peer_token::public_text(&key_of("viewer").verifying_key());
    let other = peer_token::public_text(&key_of("hal").verifying_key());
    let (ann, s) = h.person("Ann").await;
    h.svc.add_member(HOST, "viewer", &ann).await.unwrap();
    let cookie = format!("ordo-identity={}", s.secret);
    let (st, v, _) = h
        .call(
            "POST",
            "/token",
            &[("origin", VIEWER), ("cookie", &cookie)],
            json!({ "aud": "ordo-deployment:viewer" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let admin = v["token"].as_str().unwrap().to_string();

    // Both names, different keys: refused, naming both.
    let (st, v) = h
        .bearer(
            "POST",
            "/deployments/viewer/grantee-key",
            &admin,
            json!({ "granteeKey": public, "consumerKey": other }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    assert!(v.to_string().contains("consumerKey"), "{v}");

    // The old path and the old field register it.
    let (st, v) = h
        .bearer(
            "POST",
            "/deployments/viewer/consumer-key",
            &admin,
            json!({ "consumerKey": public }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["granteeKey"], json!(public), "{v}");
    assert_eq!(v["consumerKey"], json!(public), "the old name too: {v}");
}

/// A client assertion as a program with no Ordo code builds it: a compact
/// JWS over its own claims, signed with its own Ed25519 key.
fn hand_made_assertion(typ: &str, client: &str, key: &SigningKey, now: u64, jti: &str) -> String {
    use ed25519_dalek::Signer;
    let part = |v: Value| b64url_encode(v.to_string().as_bytes());
    let input = format!(
        "{}.{}",
        part(json!({ "alg": "EdDSA", "typ": typ })),
        part(json!({
            "iss": client,
            "sub": client,
            "aud": ENDPOINT,
            "iat": now,
            "exp": now + 60,
            "jti": jti,
        }))
    );
    let sig = key.sign(input.as_bytes());
    format!("{input}.{}", b64url_encode(&sig.to_bytes()))
}

const PROGRAM: &str = "nightly-report";

/// [`three`], a token for the service's own admin, and `nightly-report`: a
/// program that runs no Ordo deployment, registered over HTTP with its own
/// key and no web address.
async fn with_program(name: &str) -> (H, String, SigningKey) {
    let h = three(name, &[]).await;
    let (_, s) = h.person("Adam").await;
    let own = h.svc.token(&s.secret, AUD).await.unwrap().token;
    let key = SigningKey::from_bytes(&[77; 32]);
    let (st, v) = h
        .bearer(
            "POST",
            "/deployments",
            &own,
            json!({
                "handle": PROGRAM,
                "granteeKey": peer_token::public_text(&key.verifying_key()),
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["clientOrigins"], json!([]), "{v}");
    assert_eq!(v["returnUrls"], json!([]), "{v}");
    (h, own, key)
}

/// `nightly-report`'s assertion, built with no Ordo code.
fn program_assertion(h: &H, key: &SigningKey, jti: &str) -> String {
    hand_made_assertion("ordo-client-assertion+jwt", PROGRAM, key, h.now(), jti)
}

/// A program that runs no Ordo deployment and has no page registers its
/// name and its own key (owner, 2026-12-27: "Having a non public system
/// calling ordo ops behind closed doors is valid"). What a granter's door
/// does with its token is `ordo-host/tests/peer_door.rs`.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_with_a_key_and_no_web_address_registers_and_gets_a_token_as_itself() {
    let (h, own, key) = with_program("fed-outside-program").await;

    // The `typ` a JWT library writes by default is refused, and the
    // refusal names the one to set.
    let got = as_itself(
        &h,
        &hand_made_assertion("JWT", PROGRAM, &key, h.now(), "p-1"),
        "viewer",
    )
    .await;
    assert!(got.1.to_string().contains("ordo-client-assertion+jwt"));
    refused(got, StatusCode::UNAUTHORIZED, "invalid_client");

    let (st, v) = as_itself(&h, &program_assertion(&h, &key, "p-2"), "viewer").await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let t = v["access_token"].as_str().unwrap();
    assert_eq!(header_of(t)["typ"], "ordo-client+jwt");
    let c = verified(&h, t).await;
    assert_eq!(c["sub"], PROGRAM);
    assert_eq!(c["client_id"], PROGRAM);
    assert_eq!(c["aud"], "ordo-peer:viewer");
    assert_eq!(c["kind"], "client");

    // Listed as what it is: over HTTP by its empty lists and its key, on
    // the command line in words.
    let (st, v) = h.bearer("GET", "/deployments", &own, Value::Null).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let row = v["deployments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["handle"] == PROGRAM)
        .expect("listed");
    assert_eq!(row["clientOrigins"], json!([]));
    assert_eq!(row["returnUrls"], json!([]));
    assert!(row["granteeKey"].is_string(), "{row}");
    let args = ["deployment".to_string(), "list".to_string()];
    let (code, out) = commands::run(&h.svc, &args, "test").await;
    assert_eq!(code, 0, "{out}");
    let line = |handle: &str| {
        out.lines()
            .find(|l| l.starts_with(handle))
            .unwrap_or_else(|| panic!("no {handle} in {out}"))
            .to_string()
    };
    assert!(line(PROGRAM).contains("external service"), "{out}");
    assert!(line(PROGRAM).contains("grantee key: set"), "{out}");
    assert!(!line("viewer").contains("external service"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_registration_with_neither_a_key_nor_a_web_address_is_refused_naming_both() {
    let h = three("fed-neither", &[]).await;
    let (_, s) = h.person("Adam").await;
    let own = h.svc.token(&s.secret, AUD).await.unwrap().token;
    let (st, v) = h
        .bearer("POST", "/deployments", &own, json!({ "handle": PROGRAM }))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    let why = v["message"].as_str().unwrap_or_default();
    for way in ["clientOrigins", "returnUrls", "granteeKey"] {
        assert!(why.contains(way), "names `{way}`: {why}");
    }
    assert!(h.svc.deployment(PROGRAM).await.unwrap().is_none());
}

/// An empty list of addresses means none, never any: no member, no invite,
/// no open sign-up, no browser origin, no sign-in return.
#[tokio::test(flavor = "multi_thread")]
async fn no_person_can_sign_in_to_a_program_with_no_web_address() {
    let (h, own, _) = with_program("fed-program-no-people").await;
    let (ann, s) = h.person("Ann").await;
    let says_why = |got: (StatusCode, Value)| {
        assert_eq!(got.0, StatusCode::BAD_REQUEST, "{}", got.1);
        assert!(got.1.to_string().contains("nobody signs in"), "{}", got.1);
    };

    // No way in: a member, an invite, open sign-up.
    says_why(
        h.bearer(
            "POST",
            &format!("/deployments/{PROGRAM}/members"),
            &own,
            json!({ "person": ann }),
        )
        .await,
    );
    assert!(h.svc.invite_into(HOST, "Ann", Some(PROGRAM)).await.is_err());
    says_why(
        h.bearer(
            "POST",
            &format!("/deployments/{PROGRAM}/sign-up"),
            &own,
            json!({ "signUp": "open" }),
        )
        .await,
    );
    let (st, v, _) = h
        .post_from(
            "198.51.100.9",
            "/sign-up/begin",
            json!({ "deployment": PROGRAM }),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");

    // No token for it, from the service's own page or from any other.
    let cookie = format!("ordo-identity={}", s.secret);
    for origin in [ORIGIN, "https://nightly-report.invalid"] {
        let (st, v, _) = h
            .call(
                "POST",
                "/token",
                &[("origin", origin), ("cookie", &cookie)],
                json!({ "aud": format!("ordo-deployment:{PROGRAM}") }),
            )
            .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{origin}: {v}");
    }

    // Sign-in sends no browser anywhere for it.
    let there = "https://nightly-report.invalid/";
    assert!(h.svc.return_to(Some(PROGRAM), there).is_err());
    let query = form_encode(&[
        ("response_type", "code"),
        ("client_id", PROGRAM),
        ("redirect_uri", there),
        ("scope", "openid"),
    ]);
    let (st, _, headers) = h
        .call(
            "GET",
            &format!("/oidc/authorize?{query}"),
            &[("cookie", &cookie)],
            Value::Null,
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert!(headers.get("location").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_with_no_web_address_rotates_its_key_and_ends() {
    let (h, own, v1) = with_program("fed-program-rotate").await;
    let v2 = SigningKey::from_bytes(&[78; 32]);

    // It rotates with a statement signed by its key, and no token.
    let statement = rotation(&h, PROGRAM, &v1, &v2, "pr-1");
    let (st, v) = rotate(&h, PROGRAM, json!({ "rotation": statement })).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (st, v) = as_itself(&h, &program_assertion(&h, &v2, "pr-2"), "viewer").await;
    assert_eq!(st, StatusCode::OK, "{v}");

    let (st, v) = h
        .bearer(
            "POST",
            &format!("/deployments/{PROGRAM}/end"),
            &own,
            json!({}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    refused(
        as_itself(&h, &program_assertion(&h, &v2, "pr-3"), "viewer").await,
        StatusCode::UNAUTHORIZED,
        "invalid_client",
    );
}

/// Why `JWT` is not taken as an assertion's `typ`: a rotation statement
/// carries the same `iss`, `sub` and `aud` under the same key, so only the
/// `typ` tells the 2 apart. A regression looks like a rotation statement
/// that buys a token.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_rotation_statement_never_buys_a_token_though_every_other_check_passes() {
    let (h, _, key) = with_program("fed-rotation-no-assertion").await;
    let next = SigningKey::from_bytes(&[78; 32]);
    let statement = rotation(&h, PROGRAM, &key, &next, "rs-1");
    refused(
        as_itself(&h, &statement, "viewer").await,
        StatusCode::UNAUTHORIZED,
        "invalid_client",
    );
    // The same claims under the assertion's own type are taken.
    let claims: Value = serde_json::from_str(&segments(&statement).1).unwrap();
    let typed = peer_token::sign_jwt(
        &json!({ "alg": "EdDSA", "typ": peer_token::TYP_CLIENT_ASSERTION }),
        &claims,
        &key,
    );
    let (st, v) = as_itself(&h, &typed, "viewer").await;
    assert_eq!(st, StatusCode::OK, "{v}");
}
