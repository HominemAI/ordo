// A person's own sign-in to a deployment at the identity service, the one
// way the peer tests make it: the browser `cookie` asks `/oidc/authorize`
// for `client` and the client spends the code at `/oidc/token`. Only this
// lets the deployment later act for the person (owner, 2026-12-09); an
// admin adding them does not. Included with `include!` by every peer test
// that has the service act for a person.

/// The ID token `client` gets when the person at `cookie` signs in to it
/// themselves, through the authorization code flow, back to `redirect`.
async fn sign_in_to(
    svc: &ordo_identity_service::Service,
    client: &str,
    redirect: &str,
    cookie: &str,
) -> String {
    use sha2::Digest as _;
    use tower::ServiceExt as _;
    const VERIFIER_OF_SIGN_IN: &str = "a-verifier-of-at-least-forty-three-characters-sign-in";
    let challenge = ordo_identity::webauthn::b64url_encode(&sha2::Sha256::digest(
        VERIFIER_OF_SIGN_IN.as_bytes(),
    ));
    let query = ordo_identity::federation::form_encode(&[
        ("response_type", "code"),
        ("client_id", client),
        ("redirect_uri", redirect),
        ("scope", "openid"),
        ("nonce", "n-1"),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
    ]);
    let req = axum::http::Request::builder()
        .method("GET")
        .uri(format!("/oidc/authorize?{query}"))
        .header("cookie", cookie)
        .body(axum::body::Body::empty())
        .unwrap();
    let res = svc.router().oneshot(req).await.unwrap();
    let location = res
        .headers()
        .get("location")
        .map(|v| v.to_str().unwrap().to_string())
        .expect("a redirect");
    let code = location
        .split_once('?')
        .and_then(|(_, q)| {
            q.split('&')
                .filter_map(|kv| kv.split_once('='))
                .find(|(k, _)| *k == "code")
                .and_then(|(_, v)| ordo_identity::federation::percent_decode(v))
        })
        .unwrap_or_else(|| panic!("a code: {location}"));
    let req = axum::http::Request::builder()
        .method("POST")
        .uri("/oidc/token")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(axum::body::Body::from(
            ordo_identity::federation::form_encode(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", redirect),
                ("client_id", client),
                ("code_verifier", VERIFIER_OF_SIGN_IN),
            ]),
        ))
        .unwrap();
    let res = svc.router().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
    assert_eq!(status, axum::http::StatusCode::OK, "{v}");
    v["id_token"].as_str().unwrap().to_string()
}
