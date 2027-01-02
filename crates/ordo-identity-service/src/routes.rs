//! The HTTP shape of every route. What each does is in [`crate::flows`].
//!
//! | Route | Caller | What |
//! |---|---|---|
//! | `GET /health/live`, `/health/ready` | anyone | liveness; readiness with the database, 503 while the signing keys are too old to use |
//! | `GET /.well-known/jwks.json` | anyone | the token keys, with an `ETag`; 304 to an `If-None-Match` that names it |
//! | `GET /.well-known/ordo-audit-keys.json` | anyone | the audit checkpoint keys |
//! | `POST /join/begin`, `/join/finish` | invite holder | sign up by invite link (5.3) |
//! | `POST /sign-up/begin`, `/sign-up/finish` | anyone | `{deployment}`: open sign-up into a deployment whose mode is `open`; an app member of it only |
//! | `POST /sign-up/join` | browser session, the service's own page only | `{deployment}`: the signed-in person joins an open deployment as an app member |
//! | `POST /sign-in/begin`, `/sign-in/finish` | anyone | passkey sign-in (5.4) |
//! | `POST /sign-in/return` | the page | `{deployment?, return}`: where sign-in may send the browser back to, or `return_refused` |
//! | `POST /recover` | code holder | recovery code sign-in |
//! | `GET /.well-known/openid-configuration`, `GET /oidc/authorize`, `POST /oidc/token` | an app | the service as an OIDC provider for app users ([`crate::oidc`]) |
//! | `POST /token` | session | `{aud}`: a token for the service's own deployment or a registered one the person is a member of (5.4, 5.5) |
//! | `POST /sessions/end` | session | sign out |
//! | `POST /touch/begin`, `/touch/finish` | browser session | a fresh touch and a token carrying it; `aud` in the finish body names the deployment, default the service's own; with no `aud`, from the service's page or `ORDO_IDENTITY_CLIENT_ORIGINS` only |
//! | `POST /passkeys/begin`, `/passkeys/finish` | browser session | enrol another passkey |
//! | `POST /recovery-codes` | browser session | a new set of recovery codes |
//! | `POST /me` | browser session | who is signed in, their passkeys, codes left (the account page) |
//! | `POST /passkeys/{id}/remove` | browser session | remove one passkey, never the last |
//! | `POST /cli/approve` | browser session, from the service's page or `ORDO_IDENTITY_CLIENT_ORIGINS` | a CLI code for `ordo login` (5.5) |
//! | `POST /cli/redeem` | the CLI | the code and the PKCE verifier for a CLI session |
//! | `POST /machine/begin`, `/machine/complete` | machine | machine key sign-in (5.6) |
//! | `GET /invites`, `POST /invites`, `POST /invites/{id}/revoke` | bearer | invites |
//! | `GET /people`, `POST /people/{id}/end` | bearer | people (5.7) |
//! | `GET /machine-keys`, `POST /machine-keys`, `POST /machine-keys/{id}/end` | bearer | machine keys |
//! | `GET /audit?before=&limit=` | bearer | the audit log, newest first, and whether the chain checks out now (plan 7) |
//! | `GET /deployments`, `POST /deployments`, `POST /deployments/{handle}/end` | bearer, the service's own | the deployments registered here ([`crate::deployments`]) |
//! | `POST /deployments/{handle}/sign-up` | bearer, the service's own | `{signUp: "invite" \| "open"}`: how people join it |
//! | `POST /deployments/{handle}/addresses` | bearer, the service's own | `{clientOrigins?, returnUrls?}`: replace either list |
//! | `POST /deployments/{handle}/grantee-key` | bearer, the service's own; that deployment's for its first key only; or no bearer and `{rotation}`, signed with its key registered now | `{granteeKey: "<base64url>" \| null, overlapSecs?}`: set, replace or remove the public half of its grantee key ([`crate::exchange`]); `{rotation, granteeKey?}` replaces it with the key the statement names; a replaced key stays accepted for `overlapSecs` (at most `ORDO_IDENTITY_GRANTEE_KEY_OVERLAP_SECS`, 3600 by default) |
//! | `GET /deployments/{handle}/members`, `POST /deployments/{handle}/members`, `POST /deployments/{handle}/members/{person}/end` | bearer | a deployment's members |
//!
//! A bearer token for a registered deployment reaches that deployment's
//! people and invites only: its members, invites into it, ending a
//! membership. Machine keys, the audit log and the registry answer the
//! service's own token alone (`home_only`).
//!
//! Bodies are JSON objects; binary fields are base64url, as the console's.
//!
//! The service's own page (sign-up, sign-in, CLI approval, account) is
//! served beside these by [`crate::page`].

use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::header::{
    AUTHORIZATION, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, ETAG, IF_NONE_MATCH,
    LOCATION, ORIGIN, SET_COOKIE,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ordo_identity::deployment_token::{JWKS_PATH, KEY_SET_MARK_HEADER};
use ordo_identity::origin::Origin;
use ordo_identity::webauthn::b64url_decode;
use ordo_identity::{ChallengeId, CompleteRequest};
use serde_json::{json, Value};

use crate::cli::Redeemed;
use crate::error::IdentityError;
use crate::flows::{Caller, Registration};
use crate::keys::KeyRing;
use crate::oidc::{self, Authorized};
use crate::page::PAGE_CSP;
use crate::server::Service;
use crate::sessions::Opened;
use crate::throttle::Source;
use crate::token::Issued;
use crate::{deployments, invites, machine, people};

/// An answer: a JSON body, and a session cookie to set or clear.
struct Reply {
    body: Value,
    cookie: Option<String>,
}

impl Reply {
    fn json(body: Value) -> Reply {
        Reply { body, cookie: None }
    }
}

fn respond(r: Result<Reply, IdentityError>) -> Response {
    match r {
        Ok(reply) => {
            let mut res = Json(reply.body).into_response();
            if let Some(c) = reply.cookie.and_then(|c| HeaderValue::from_str(&c).ok()) {
                res.headers_mut().insert(SET_COOKIE, c);
            }
            res
        }
        Err(e) => e.into_response(),
    }
}

fn parse(body: &Bytes) -> Result<Value, IdentityError> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(v @ Value::Object(_)) => Ok(v),
        _ => Err(IdentityError::BadRequest(
            "the body is not a JSON object".into(),
        )),
    }
}

fn text<'a>(v: &'a Value, name: &str) -> Result<&'a str, IdentityError> {
    v.get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| IdentityError::BadRequest(format!("`{name}` is required, as a string")))
}

fn bytes(v: &Value, name: &str) -> Result<Vec<u8>, IdentityError> {
    b64url_decode(text(v, name)?)
        .map_err(|_| IdentityError::BadRequest(format!("`{name}` is not base64url")))
}

fn registration(v: &Value) -> Result<Registration, IdentityError> {
    Ok(Registration {
        challenge: text(v, "challenge")?.to_string(),
        client_data_json: bytes(v, "clientDataJSON")?,
        attestation_object: bytes(v, "attestationObject")?,
    })
}

fn assertion(v: &Value) -> Result<CompleteRequest, IdentityError> {
    Ok(CompleteRequest::PasskeyAssertion {
        challenge: ChallengeId(text(v, "challenge")?.to_string()),
        credential_id: bytes(v, "credentialId")?,
        client_data_json: bytes(v, "clientDataJSON")?,
        authenticator_data: bytes(v, "authenticatorData")?,
        signature: bytes(v, "signature")?,
    })
}

fn token_json(issued: &Issued) -> Value {
    json!({
        "token": issued.token,
        "exp": issued.claims.exp,
        "sid": issued.claims.sid,
    })
}

fn signed_in(s: &Service, person: &str, opened: &Opened, mut body: Value) -> Reply {
    body["person"] = json!(person);
    body["sessionEndsAt"] = json!(opened.ends_at);
    Reply {
        body,
        cookie: Some(s.session_cookie(&opened.secret)),
    }
}

/// The page a browser call came from, when it sent one.
fn origin_of(headers: &HeaderMap) -> Option<Origin> {
    headers
        .get(ORIGIN)
        .and_then(|v| v.to_str().ok())
        .and_then(Origin::parse)
}

async fn caller(s: &Service, headers: &HeaderMap) -> Result<Caller, IdentityError> {
    let token = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or(IdentityError::NotSignedIn)?;
    s.caller(token.trim()).await
}

pub(crate) fn routes() -> Router<Service> {
    Router::new()
        .route("/health/live", get(live))
        .route("/health/ready", get(ready))
        .route(JWKS_PATH, get(jwks))
        .route("/.well-known/ordo-audit-keys.json", get(audit_keys))
        .route(oidc::DISCOVERY_PATH, get(discovery))
        .route(oidc::AUTHORIZE_PATH, get(authorize))
        .route(oidc::TOKEN_PATH, post(oidc_token))
        .route("/join/begin", post(join_begin))
        .route("/join/finish", post(join_finish))
        .route("/sign-up/begin", post(sign_up_begin))
        .route("/sign-up/finish", post(sign_up_finish))
        .route("/sign-up/join", post(sign_up_join))
        .route("/sign-in/begin", post(sign_in_begin))
        .route("/sign-in/finish", post(sign_in_finish))
        .route("/sign-in/return", post(sign_in_return))
        .route("/recover", post(recover))
        .route("/token", post(token))
        .route("/sessions/end", post(sign_out))
        .route("/touch/begin", post(touch_begin))
        .route("/touch/finish", post(touch_finish))
        .route("/passkeys/begin", post(passkeys_begin))
        .route("/passkeys/finish", post(passkeys_finish))
        .route("/recovery-codes", post(recovery_codes))
        .route("/me", post(me))
        .route("/passkeys/{id}/remove", post(passkey_remove))
        .route("/cli/approve", post(cli_approve))
        .route("/cli/redeem", post(cli_redeem))
        .route("/machine/begin", post(machine_begin))
        .route("/machine/complete", post(machine_complete))
        .route("/invites", get(invites_list).post(invites_create))
        .route("/invites/{id}/revoke", post(invite_revoke))
        .route("/people", get(people_list))
        .route("/people/{id}/end", post(person_end))
        .route(
            "/machine-keys",
            get(machine_keys_list).post(machine_keys_create),
        )
        .route("/machine-keys/{id}/end", post(machine_key_end))
        .route("/audit", get(audit_page))
        .route(
            "/deployments",
            get(deployments_list).post(deployments_register),
        )
        .route("/deployments/{handle}/end", post(deployment_end))
        .route("/deployments/{handle}/sign-up", post(deployment_sign_up))
        .route(
            "/deployments/{handle}/addresses",
            post(deployment_addresses),
        )
        .route(
            "/deployments/{handle}/grantee-key",
            post(deployment_grantee_key),
        )
        // The path before "consumer" became "grantee" (owner, 2026-12-12).
        // A grantee on an older release, or on this one, posts here: it
        // reaches identity services on releases before the rename too.
        .route(
            "/deployments/{handle}/consumer-key",
            post(deployment_grantee_key),
        )
        .route(
            "/deployments/{handle}/members",
            get(members_list).post(member_add),
        )
        .route(
            "/deployments/{handle}/members/{person}/end",
            post(member_end),
        )
}

async fn live() -> Json<Value> {
    Json(json!({ "status": "live" }))
}

async fn ready(State(s): State<Service>) -> Response {
    // A replica that publishes and signs nothing is not one to send people to.
    if let Err(e) = s.keys().fresh() {
        return e.into_response();
    }
    let db = tokio::time::timeout(Duration::from_secs(1), s.store().pool().rows("SELECT 1")).await;
    let database = match db {
        Ok(Ok(_)) => "ok",
        _ => "unreachable",
    };
    Json(json!({ "status": "ready", "identityDatabase": database })).into_response()
}

/// The token keys. `no-cache`, so a proxy or a verifier that keeps the
/// answer asks again before each use: a key retired by `rotate-keys --now`
/// must not live on in a cache. Asking is cheap: with the `ETag` it holds,
/// it is answered 304 from memory.
async fn jwks(State(s): State<Service>, headers: HeaderMap) -> Response {
    // Before the keys: a change between the two then shows as newer keys under
    // an older mark, which a door asks about again, and never the reverse.
    let mark = s.keys().mark();
    let keys = match s.keys().jwks() {
        Ok(keys) => keys,
        Err(e) => return e.into_response(),
    };
    let tag = KeyRing::revision(&keys);
    let named = headers.get(IF_NONE_MATCH).and_then(|v| v.to_str().ok());
    let mut res = if ordo_api::public::not_modified(named, &tag) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        Json(keys).into_response()
    };
    let h = res.headers_mut();
    h.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if let Ok(v) = HeaderValue::from_str(&tag) {
        h.insert(ETAG, v);
    }
    // Which of two replicas is behind, so that no door goes back.
    if let Ok(v) = HeaderValue::from_str(&mark) {
        h.insert(KEY_SET_MARK_HEADER, v);
    }
    res
}

async fn audit_keys(State(s): State<Service>) -> Response {
    let mut res = Json(s.keys().audit_keys()).into_response();
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("max-age=600"));
    res
}

// ─────────────────────────── OIDC provider ───────────────────────────

async fn discovery(State(s): State<Service>) -> Response {
    let mut res = Json(s.discovery()).into_response();
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("max-age=600"));
    res
}

/// The browser's authorization request: back to the app, to the page to
/// sign in, or a refusal shown here.
async fn authorize(State(s): State<Service>, headers: HeaderMap, uri: Uri) -> Response {
    let cookie = s.cookie(&headers);
    let mut res = match s
        .authorize(uri.query().unwrap_or(""), cookie.as_deref())
        .await
    {
        Ok(Authorized::Back(to) | Authorized::Page(to)) => match HeaderValue::from_str(&to) {
            Ok(v) => (StatusCode::SEE_OTHER, [(LOCATION, v)]).into_response(),
            Err(_) => IdentityError::Internal("a redirect that is not a header value".into())
                .into_response(),
        },
        Err(e) => {
            let shown = if e.status().is_server_error() {
                eprintln!("ordo-identity-service: {e}");
                IdentityError::Internal("the identity service failed; its log has the cause".into())
            } else {
                e
            };
            let mut r = (
                shown.status(),
                oidc::refusal_page(&shown, &s.config().base_path),
            )
                .into_response();
            let h = r.headers_mut();
            h.insert(
                CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            h.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(PAGE_CSP));
            r
        }
    };
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

/// The app's server exchanging a code: a form body, a JSON answer.
async fn oidc_token(State(s): State<Service>, body: Bytes) -> Response {
    let mut res = match std::str::from_utf8(&body) {
        Ok(text) => match s.oidc_token(text).await {
            Ok(v) => Json(v).into_response(),
            Err(e) => e.into_response(),
        },
        Err(_) => IdentityError::BadRequest("the body is not UTF-8".into()).into_response(),
    };
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

// ───────────────────────── sign-up and sign-in ─────────────────────────

async fn join_begin(
    State(s): State<Service>,
    from: Source,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    respond(
        async {
            s.origin_ok(&headers)?;
            let b = parse(&body)?;
            Ok(Reply::json(s.join_begin(text(&b, "secret")?, &from).await?))
        }
        .await,
    )
}

async fn join_finish(
    State(s): State<Service>,
    from: Source,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    respond(
        async {
            s.origin_ok(&headers)?;
            let b = parse(&body)?;
            let joined = s
                .join_finish(
                    text(&b, "secret")?,
                    text(&b, "displayName")?,
                    registration(&b)?,
                    &from,
                )
                .await?;
            Ok(signed_in(
                &s,
                &joined.person,
                &joined.session,
                json!({ "recoveryCodes": joined.recovery_codes }),
            ))
        }
        .await,
    )
}

async fn sign_up_begin(
    State(s): State<Service>,
    from: Source,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    respond(
        async {
            s.origin_ok(&headers)?;
            let b = parse(&body)?;
            Ok(Reply::json(
                s.open_begin(text(&b, "deployment")?, &from).await?,
            ))
        }
        .await,
    )
}

async fn sign_up_finish(
    State(s): State<Service>,
    from: Source,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    respond(
        async {
            s.origin_ok(&headers)?;
            let b = parse(&body)?;
            let deployment = text(&b, "deployment")?;
            let joined = s
                .open_finish(
                    deployment,
                    text(&b, "displayName")?,
                    registration(&b)?,
                    &from,
                )
                .await?;
            Ok(signed_in(
                &s,
                &joined.person,
                &joined.session,
                json!({ "recoveryCodes": joined.recovery_codes, "deployment": deployment }),
            ))
        }
        .await,
    )
}

async fn sign_up_join(State(s): State<Service>, headers: HeaderMap, body: Bytes) -> Response {
    respond(
        async {
            // Joining spends the session cookie with no passkey, so only the
            // service's own page asks it.
            s.own_page_ok(&headers, "join an app")?;
            let b = parse(&body)?;
            let live = session(&s, &headers, &b).await?;
            let deployment = text(&b, "deployment")?;
            s.open_join(&live, deployment).await?;
            Ok(Reply::json(
                json!({ "deployment": deployment, "member": live.subject }),
            ))
        }
        .await,
    )
}

async fn sign_in_begin(State(s): State<Service>, headers: HeaderMap) -> Response {
    respond(
        async {
            s.origin_ok(&headers)?;
            Ok(Reply::json(s.sign_in_begin().await?))
        }
        .await,
    )
}

async fn sign_in_finish(State(s): State<Service>, headers: HeaderMap, body: Bytes) -> Response {
    respond(
        async {
            s.origin_ok(&headers)?;
            let b = parse(&body)?;
            let client = match b.get("client").and_then(Value::as_str) {
                None | Some("console") => "console",
                Some(_) => {
                    return Err(IdentityError::BadRequest(
                        "`client` is `console` or absent".into(),
                    ))
                }
            };
            let (person, opened) = s.sign_in_finish(assertion(&b)?, client).await?;
            Ok(signed_in(&s, &person, &opened, json!({})))
        }
        .await,
    )
}

/// Where the page may send the browser once signed in. A refusal sends
/// it to the account page instead.
async fn sign_in_return(State(s): State<Service>, headers: HeaderMap, body: Bytes) -> Response {
    respond(
        async {
            s.origin_ok(&headers)?;
            let b = parse(&body)?;
            let deployment = b.get("deployment").and_then(Value::as_str);
            let to = s.return_to(deployment, text(&b, "return")?)?;
            Ok(Reply::json(json!({ "to": to })))
        }
        .await,
    )
}

async fn recover(
    State(s): State<Service>,
    from: Source,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    respond(
        async {
            s.origin_ok(&headers)?;
            let b = parse(&body)?;
            let (person, opened) = s.recover(text(&b, "code")?, &from).await?;
            Ok(signed_in(
                &s,
                &person,
                &opened,
                json!({ "mustEnrol": true }),
            ))
        }
        .await,
    )
}

// ─────────────────────────────── sessions ───────────────────────────────

async fn token(State(s): State<Service>, headers: HeaderMap, body: Bytes) -> Response {
    respond(
        async {
            let b = parse(&body)?;
            let secret = s.secret(&headers, &b)?;
            let issued = s
                .token_from(&secret, text(&b, "aud")?, origin_of(&headers).as_ref())
                .await?;
            Ok(Reply::json(token_json(&issued)))
        }
        .await,
    )
}

async fn sign_out(State(s): State<Service>, headers: HeaderMap, body: Bytes) -> Response {
    let run = async {
        let b = parse(&body)?;
        let secret = s.secret(&headers, &b)?;
        s.sign_out(&secret).await
    };
    match run.await {
        Ok(()) | Err(IdentityError::NotSignedIn) => respond(Ok(Reply {
            body: json!({ "ended": true }),
            cookie: Some(s.clear_cookie()),
        })),
        Err(e) => e.into_response(),
    }
}

/// The live browser session a call carries.
async fn session(
    s: &Service,
    headers: &HeaderMap,
    b: &Value,
) -> Result<crate::sessions::Live, IdentityError> {
    let secret = s.secret(headers, b)?;
    s.browser(&secret).await
}

async fn touch_begin(State(s): State<Service>, headers: HeaderMap, body: Bytes) -> Response {
    respond(
        async {
            let b = parse(&body)?;
            let live = session(&s, &headers, &b).await?;
            Ok(Reply::json(s.touch_begin(&live).await?))
        }
        .await,
    )
}

async fn touch_finish(State(s): State<Service>, headers: HeaderMap, body: Bytes) -> Response {
    respond(
        async {
            let b = parse(&body)?;
            let live = session(&s, &headers, &b).await?;
            // `aud` named: a token for that deployment, for its members.
            // None: the person's own account pages; the touch counts for
            // everyone, and the service's own token comes with it only for
            // a person who holds one. So none is asked only from the
            // service's page or a client origin of its own deployment.
            if let Some(aud) = b.get("aud").and_then(Value::as_str) {
                let issued = s
                    .touch_finish_for(&live, assertion(&b)?, aud, origin_of(&headers).as_ref())
                    .await?;
                let mut out = token_json(&issued);
                out["touchedAt"] = json!(issued.claims.touched_at);
                return Ok(Reply::json(out));
            }
            s.home_origin_ok(&headers, "reauth with no `aud`")?;
            let fresh = s.touch(&live, assertion(&b)?).await?;
            let mut out = match s.home_token_after_touch(&fresh).await? {
                Some(issued) => token_json(&issued),
                None => json!({}),
            };
            out["touchedAt"] = json!(fresh.touched_at);
            Ok(Reply::json(out))
        }
        .await,
    )
}

async fn passkeys_begin(State(s): State<Service>, headers: HeaderMap, body: Bytes) -> Response {
    respond(
        async {
            let b = parse(&body)?;
            let live = session(&s, &headers, &b).await?;
            Ok(Reply::json(s.passkey_begin(&live).await?))
        }
        .await,
    )
}

async fn passkeys_finish(State(s): State<Service>, headers: HeaderMap, body: Bytes) -> Response {
    respond(
        async {
            let b = parse(&body)?;
            let live = session(&s, &headers, &b).await?;
            let codes = s.passkey_finish(&live, registration(&b)?).await?;
            Ok(Reply::json(match codes {
                Some(c) => json!({ "added": true, "recoveryCodes": c }),
                None => json!({ "added": true }),
            }))
        }
        .await,
    )
}

async fn recovery_codes(State(s): State<Service>, headers: HeaderMap, body: Bytes) -> Response {
    respond(
        async {
            let b = parse(&body)?;
            let live = session(&s, &headers, &b).await?;
            Ok(Reply::json(
                json!({ "recoveryCodes": s.renew_recovery(&live).await? }),
            ))
        }
        .await,
    )
}

async fn me(State(s): State<Service>, headers: HeaderMap, body: Bytes) -> Response {
    respond(
        async {
            let b = parse(&body)?;
            let live = session(&s, &headers, &b).await?;
            let a = s.account(&live).await?;
            let keys: Vec<Value> = a
                .passkeys
                .iter()
                .map(|k| {
                    json!({
                        "id": k.id,
                        "userHandle": k.user_handle,
                        "registeredAt": k.registered_at,
                        "lastUsedAt": k.last_used_at,
                        "backedUp": k.backed_up,
                    })
                })
                .collect();
            let cfg = s.config();
            Ok(Reply::json(json!({
                "person": a.person.id,
                "displayName": a.person.display_name,
                "role": a.person.role,
                "passkeys": keys,
                "recoveryCodesLeft": a.recovery_codes_left,
                "mustEnrol": a.must_enrol,
                "touchFresh": a.touch_fresh,
                "sessionEndsAt": a.session_ends_at,
                "rpId": cfg.rp_id,
                "sessionIdleHours": cfg.session_idle_hours,
                "sessionMaxHours": cfg.session_max_hours,
            })))
        }
        .await,
    )
}

async fn passkey_remove(
    State(s): State<Service>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    respond(
        async {
            let b = parse(&body)?;
            let live = session(&s, &headers, &b).await?;
            s.remove_passkey(&live, &id).await?;
            Ok(Reply::json(json!({ "removed": id })))
        }
        .await,
    )
}

// ───────────────────────────────── CLI ─────────────────────────────────

async fn cli_approve(State(s): State<Service>, headers: HeaderMap, body: Bytes) -> Response {
    respond(
        async {
            s.home_origin_ok(&headers, "approve a CLI sign-in")?;
            let b = parse(&body)?;
            let live = session(&s, &headers, &b).await?;
            let code = s.cli_approve(&live, text(&b, "codeChallenge")?).await?;
            Ok(Reply::json(json!({ "code": code })))
        }
        .await,
    )
}

async fn cli_redeem(
    State(s): State<Service>,
    from: Source,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    respond(
        async {
            s.origin_ok(&headers)?;
            let b = parse(&body)?;
            let existing = b.get("session").and_then(Value::as_str);
            Ok(Reply::json(
                match s
                    .cli_redeem(text(&b, "code")?, text(&b, "verifier")?, existing, &from)
                    .await?
                {
                    Redeemed::Opened { person, session } => json!({
                        "person": person,
                        "session": session.secret,
                        "sid": session.id,
                        "sessionEndsAt": session.ends_at,
                    }),
                    Redeemed::Touched { person, session_id } => json!({
                        "person": person,
                        "sid": session_id,
                        "touched": true,
                    }),
                },
            ))
        }
        .await,
    )
}

// ─────────────────────────────── machines ───────────────────────────────

async fn machine_begin(State(s): State<Service>, body: Bytes) -> Response {
    respond(
        async {
            let b = parse(&body)?;
            Ok(Reply::json(
                json!({ "challenge": s.machine_begin(text(&b, "key")?) }),
            ))
        }
        .await,
    )
}

async fn machine_complete(State(s): State<Service>, from: Source, body: Bytes) -> Response {
    respond(
        async {
            let b = parse(&body)?;
            let issued = s
                .machine_complete(
                    text(&b, "key")?,
                    text(&b, "challenge")?,
                    text(&b, "signature")?,
                    &from,
                )
                .await?;
            Ok(Reply::json(token_json(&issued)))
        }
        .await,
    )
}

// ────────────────────────────── admin acts ──────────────────────────────

async fn invites_list(State(s): State<Service>, headers: HeaderMap) -> Response {
    respond(
        async {
            let c = caller(&s, &headers).await?;
            let list = invites::list(s.store().pool(), s.handle(), s.scope_of(&c), s.now()).await?;
            Ok(Reply::json(json!({ "invites": list })))
        }
        .await,
    )
}

async fn invites_create(State(s): State<Service>, headers: HeaderMap, body: Bytes) -> Response {
    respond(
        async {
            let c = caller(&s, &headers).await?;
            c.may_admin(s.now())?;
            let b = parse(&body)?;
            if let Some(role) = b.get("role") {
                if role.as_str() != Some(ordo_identity::deployment_token::ROLE_ADMIN) {
                    return Err(IdentityError::BadRequest(
                        "`role` is `admin`, the only role for now".into(),
                    ));
                }
            }
            let label = b.get("label").and_then(Value::as_str).unwrap_or("");
            // A registered deployment's token invites into it; the
            // service's own may name any registered deployment.
            let target = match s.scope_of(&c) {
                Some(t) => Some(t.to_string()),
                None => b
                    .get("deployment")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            };
            let m = s.invite_into(c.actor(), label, target.as_deref()).await?;
            Ok(Reply::json(json!({
                "id": m.id,
                "link": m.link,
                "expiresAt": m.expires_at,
                "deployment": target.unwrap_or_else(|| s.handle().to_string()),
            })))
        }
        .await,
    )
}

async fn invite_revoke(
    State(s): State<Service>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    respond(
        async {
            let c = caller(&s, &headers).await?;
            c.may_admin(s.now())?;
            s.revoke_invite_in(c.actor(), &id, s.scope_of(&c)).await?;
            Ok(Reply::json(json!({ "revoked": id })))
        }
        .await,
    )
}

async fn people_list(State(s): State<Service>, headers: HeaderMap) -> Response {
    respond(
        async {
            let c = caller(&s, &headers).await?;
            let found = match s.scope_of(&c) {
                None => people::list(s.store().pool(), s.handle()).await?,
                Some(t) => deployments::members(s.store().pool(), s.handle(), t).await?,
            };
            let list: Vec<Value> = found
                .into_iter()
                .map(|p| {
                    json!({
                        "id": p.id,
                        "displayName": p.display_name,
                        "role": p.role,
                        "createdAt": p.created_at,
                        "endedAt": p.ended_at,
                    })
                })
                .collect();
            Ok(Reply::json(json!({ "people": list })))
        }
        .await,
    )
}

async fn person_end(
    State(s): State<Service>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    respond(
        async {
            let c = caller(&s, &headers).await?;
            c.may_admin(s.now())?;
            // A registered deployment's token ends the membership, never
            // the account.
            if let Some(t) = s.scope_of(&c) {
                s.end_member(c.actor(), t, &id).await?;
                return Ok(Reply::json(json!({ "ended": id, "deployment": t })));
            }
            let e = s.end_person(c.actor(), &id).await?;
            Ok(Reply::json(json!({
                "ended": id,
                "sessions": e.sessions,
                "recoveryCodes": e.recovery_codes,
                "invites": e.invites,
            })))
        }
        .await,
    )
}

async fn machine_keys_list(State(s): State<Service>, headers: HeaderMap) -> Response {
    respond(
        async {
            let c = caller(&s, &headers).await?;
            // Machine keys are the service's own: a registered deployment's
            // console sees none, and where they are managed.
            if !c.home {
                return Ok(Reply::json(
                    json!({ "machineKeys": [], "managedAt": s.handle() }),
                ));
            }
            let list = machine::list(s.store().pool(), s.handle()).await?;
            Ok(Reply::json(json!({ "machineKeys": list })))
        }
        .await,
    )
}

async fn machine_keys_create(
    State(s): State<Service>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    respond(
        async {
            let c = caller(&s, &headers).await?;
            s.home_only(&c, "making a machine key")?;
            c.may_write(s.now())?;
            let b = parse(&body)?;
            let public = match b.get("publicKey").and_then(Value::as_str) {
                None => None,
                Some(p) => Some(
                    b64url_decode(p)
                        .ok()
                        .and_then(|k| <[u8; 32]>::try_from(k).ok())
                        .ok_or_else(|| {
                            IdentityError::BadRequest(
                                "`publicKey` is 32 bytes of Ed25519 public key, base64url".into(),
                            )
                        })?,
                ),
            };
            let grants = machine::KeyGrants::from_body(&b)?;
            let made = s
                .add_machine_key(&c, text(&b, "name")?, public, &grants)
                .await?;
            Ok(Reply::json(json!({
                "id": made.id,
                "name": made.name,
                "secret": made.secret,
                "grants": grants.grants,
                "mints": grants.mints,
                "createdBy": c.sub,
            })))
        }
        .await,
    )
}

async fn machine_key_end(
    State(s): State<Service>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    respond(
        async {
            let c = caller(&s, &headers).await?;
            s.home_only(&c, "ending a machine key")?;
            c.may_admin(s.now())?;
            let sessions = s.end_machine_key(c.actor(), &id).await?;
            Ok(Reply::json(json!({ "ended": id, "sessions": sessions })))
        }
        .await,
    )
}

/// One page of the audit log, newest first, and a check of the whole
/// chain and its checkpoints against the audit keys, run now. A break is
/// an answer, not a failure: the console shows it as a red line.
async fn audit_page(
    State(s): State<Service>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    respond(
        async {
            let c = caller(&s, &headers).await?;
            s.home_only(&c, "reading the audit log")?;
            let number = |k: &str| -> Result<Option<u64>, IdentityError> {
                q.get(k)
                    .map(|v| {
                        v.parse::<u64>().map_err(|_| {
                            IdentityError::BadRequest(format!("`{k}` is a whole number"))
                        })
                    })
                    .transpose()
            };
            let pool = s.store().pool();
            let rows =
                crate::audit::page(pool, s.handle(), number("before")?, number("limit")?.unwrap_or(50))
                    .await?;
            let verifiers = crate::audit::verifiers(pool, s.handle()).await?;
            let verified = match crate::audit::verify(pool, s.handle(), &verifiers).await {
                Ok(c) => json!({ "ok": true, "rows": c.rows, "checkpoints": c.checkpoints, "at": s.now() }),
                Err(IdentityError::AuditBroken(b)) => {
                    json!({ "ok": false, "problem": b.to_string(), "at": s.now() })
                }
                Err(e) => return Err(e),
            };
            let entries: Vec<Value> = rows
                .into_iter()
                .map(|r| {
                    json!({
                        "seq": r.seq,
                        "at": r.at,
                        "actor": r.actor,
                        "action": r.action,
                        "subject": r.subject,
                        "outcome": r.outcome,
                        "client": r.client,
                        "detail": r.detail,
                    })
                })
                .collect();
            Ok(Reply::json(json!({ "entries": entries, "verified": verified })))
        }
        .await,
    )
}

// ─────────────────────────── the registry ───────────────────────────

async fn deployments_list(State(s): State<Service>, headers: HeaderMap) -> Response {
    respond(
        async {
            let c = caller(&s, &headers).await?;
            s.home_only(&c, "listing the registered deployments")?;
            let list: Vec<Value> = deployments::list(s.store().pool(), s.handle())
                .await?
                .iter()
                .map(deployments::Registered::json)
                .collect();
            Ok(Reply::json(
                json!({ "home": s.handle(), "deployments": list }),
            ))
        }
        .await,
    )
}

/// Register a deployment: `{handle, clientOrigins, returnUrls?, signUp?,
/// granteeKey?}`, or an external service: `{handle, granteeKey}`.
/// An admin of the service's own deployment, with a fresh touch, or a
/// machine key holding the `deployment` grant (the provisioner key made from
/// `ORDO_IDENTITY_PROVISIONER_KEY`).
async fn deployments_register(
    State(s): State<Service>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    respond(
        async {
            let c = caller(&s, &headers).await?;
            s.home_only(&c, "registering a deployment")?;
            c.may_admin(s.now())?;
            let b = parse(&body)?;
            let asked = deployments::Registration::from_body(&b)?;
            let made = s.register_deployment(c.actor(), &asked).await?;
            Ok(Reply::json(made.json()))
        }
        .await,
    )
}

async fn deployment_end(
    State(s): State<Service>,
    Path(handle): Path<String>,
    headers: HeaderMap,
) -> Response {
    respond(
        async {
            let c = caller(&s, &headers).await?;
            s.home_only(&c, "ending a deployment")?;
            c.may_admin(s.now())?;
            s.end_deployment(c.actor(), &handle).await?;
            Ok(Reply::json(json!({ "ended": handle })))
        }
        .await,
    )
}

/// `{signUp: "invite" | "open"}`: how people join a registered deployment.
/// The same callers as registering it.
async fn deployment_sign_up(
    State(s): State<Service>,
    Path(handle): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    respond(
        async {
            let c = caller(&s, &headers).await?;
            s.home_only(&c, "changing a deployment's sign-up")?;
            c.may_admin(s.now())?;
            let b = parse(&body)?;
            let mode = deployments::SignUp::from_body(&b)?.ok_or_else(|| {
                IdentityError::BadRequest("`signUp` is required: `invite` or `open`".into())
            })?;
            s.set_sign_up(c.actor(), &handle, mode).await?;
            Ok(Reply::json(
                json!({ "handle": handle, "signUp": mode.as_str() }),
            ))
        }
        .await,
    )
}

/// `{clientOrigins?, returnUrls?}`: replace a registered deployment's
/// client origins, its return URLs, or both. The same callers as
/// registering it.
async fn deployment_addresses(
    State(s): State<Service>,
    Path(handle): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    respond(
        async {
            let c = caller(&s, &headers).await?;
            s.home_only(&c, "changing a deployment's addresses")?;
            c.may_admin(s.now())?;
            let b = parse(&body)?;
            let asked = deployments::Addresses::from_body(&b)?;
            let made = s.set_addresses(c.actor(), &handle, &asked).await?;
            Ok(Reply::json(made.json()))
        }
        .await,
    )
}

/// `{granteeKey: "<base64url>" | null}`: set, replace or remove a
/// registered deployment's grantee key (G9).
///
/// - An admin of the service's own deployment: set, replace or remove it.
///   The recovery for a lost key.
/// - An admin of that deployment itself: set it while the service holds
///   none, so a deployment registers its first key with a token it
///   already holds. Never replace or remove it, so a stolen token cannot
///   swap in a key of its own.
/// - No token, `{rotation}`: a statement signed with the key registered
///   now, naming the next one ([`Service::key_rotation`]). How a
///   deployment rotates its key with nobody signing in.
async fn deployment_grantee_key(
    State(s): State<Service>,
    Path(handle): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    respond(
        async {
            let b = parse(&body)?;
            let given_key = key_field(&b)?;
            if let Some(statement) = b.get("rotation") {
                let Some(statement) = statement.as_str() else {
                    return Err(IdentityError::BadRequest(
                        "`rotation` is the signed key rotation statement, a compact JWT".into(),
                    ));
                };
                let body_key = match given_key {
                    None => None,
                    Some(Value::String(k)) => Some(k.as_str()),
                    Some(_) => {
                        return Err(IdentityError::BadRequest(
                            "`granteeKey` beside `rotation` is the new public key, base64url; \
                             a rotation never removes the key"
                                .into(),
                        ))
                    }
                };
                let r = s.key_rotation(&handle, statement, body_key).await?;
                s.set_grantee_key(
                    crate::people::Actor {
                        id: &handle,
                        client: "key-rotation",
                    },
                    &handle,
                    Some(&r.new),
                    r.overlap_secs,
                    r.guard,
                )
                .await?;
                return key_answer(&s, &handle, Some(&r.new)).await;
            }
            let c = caller(&s, &headers).await?;
            may_reach(&s, &c, &handle)?;
            c.may_admin(s.now())?;
            let key = match given_key {
                Some(Value::Null) => None,
                Some(Value::String(k)) => Some(deployments::parse_grantee_key(k)?),
                _ => {
                    return Err(IdentityError::BadRequest(
                        "`granteeKey` is required: the public key, base64url, or null to \
                         remove it"
                            .into(),
                    ))
                }
            };
            let overlap = match b.get("overlapSecs") {
                None | Some(Value::Null) => None,
                Some(v) => Some(v.as_u64().ok_or_else(|| {
                    IdentityError::BadRequest(
                        "`overlapSecs` is a whole number of seconds: how long the key this \
                         replaces stays accepted, at most \
                         ORDO_IDENTITY_GRANTEE_KEY_OVERLAP_SECS"
                            .into(),
                    )
                })?),
            };
            // A home admin's reset is the act for a lost or stolen key, so
            // the key it replaces stops at once unless `overlapSecs` asks
            // otherwise (owner, 2026-11-30, ask 23).
            let overlap = if c.home { overlap.or(Some(0)) } else { overlap };
            // A deployment's own token sets its first key only.
            let guard = if c.home {
                deployments::KeyGuard::Any
            } else if key.is_none() {
                return Err(IdentityError::GranteeKeyHeld {
                    handle: handle.clone(),
                    home: s.handle().to_string(),
                });
            } else {
                deployments::KeyGuard::Unset
            };
            s.set_grantee_key(c.actor(), &handle, key.as_ref(), overlap, guard)
                .await?;
            key_answer(&s, &handle, key.as_ref()).await
        }
        .await,
    )
}

/// What a grantee key change answers: the key now, and the one it
/// replaced while that is still accepted.
async fn key_answer(
    s: &Service,
    handle: &str,
    key: Option<&[u8; 32]>,
) -> Result<Reply, IdentityError> {
    let now = s.now();
    let kept = s.deployment(handle).await?;
    let previous = kept
        .as_ref()
        .and_then(|d| d.previous_key)
        .filter(|(_, until)| now < *until);
    Ok(Reply::json(json!({
        "handle": handle,
        "granteeKey": key.map(|k| ordo_identity::webauthn::b64url_encode(k)),
        "previousGranteeKey": previous.map(|(k, _)| ordo_identity::webauthn::b64url_encode(&k)),
        "previousGranteeKeyUntil": previous.map(|(_, until)| until),
        // The same, under the names before "consumer" became "grantee"
        // (owner, 2026-12-12), for a grantee on the release before.
        "consumerKey": key.map(|k| ordo_identity::webauthn::b64url_encode(k)),
        "previousConsumerKey": previous.map(|(k, _)| ordo_identity::webauthn::b64url_encode(&k)),
        "previousConsumerKeyUntil": previous.map(|(_, until)| until),
    })))
}

/// The key a request names: `granteeKey`, or `consumerKey`, its name before
/// "consumer" became "grantee" (owner, 2026-12-12), which a grantee on the
/// release before sends. Both, naming different keys, is refused.
fn key_field(b: &Value) -> Result<Option<&Value>, IdentityError> {
    use ordo_identity::peer_token::{CLAIM_NEW_KEY, OLD_CLAIM_NEW_KEY};
    match (b.get(CLAIM_NEW_KEY), b.get(OLD_CLAIM_NEW_KEY)) {
        (Some(n), Some(o)) if n != o => Err(IdentityError::BadRequest(
            "`granteeKey` and `consumerKey` name different keys; send `granteeKey` alone \
             (`consumerKey` is its earlier name)"
                .into(),
        )),
        (n, o) => Ok(n.or(o)),
    }
}

/// The service's own token reaches every deployment's members; a
/// registered deployment's token reaches its own only.
fn may_reach(s: &Service, c: &Caller, handle: &str) -> Result<(), IdentityError> {
    match s.scope_of(c) {
        Some(own) if own != handle => Err(IdentityError::UnknownDeployment(handle.to_string())),
        _ => Ok(()),
    }
}

async fn members_list(
    State(s): State<Service>,
    Path(handle): Path<String>,
    headers: HeaderMap,
) -> Response {
    respond(
        async {
            let c = caller(&s, &headers).await?;
            may_reach(&s, &c, &handle)?;
            let list: Vec<Value> = deployments::members(s.store().pool(), s.handle(), &handle)
                .await?
                .into_iter()
                .map(|p| {
                    json!({
                        "id": p.id,
                        "displayName": p.display_name,
                        "role": p.role,
                        "since": p.created_at,
                        "endedAt": p.ended_at,
                    })
                })
                .collect();
            Ok(Reply::json(
                json!({ "deployment": handle, "members": list }),
            ))
        }
        .await,
    )
}

/// `{person}`: make an account a member of this deployment.
async fn member_add(
    State(s): State<Service>,
    Path(handle): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    respond(
        async {
            let c = caller(&s, &headers).await?;
            may_reach(&s, &c, &handle)?;
            c.may_admin(s.now())?;
            let b = parse(&body)?;
            let person = text(&b, "person")?;
            s.add_member(c.actor(), &handle, person).await?;
            Ok(Reply::json(
                json!({ "deployment": handle, "member": person }),
            ))
        }
        .await,
    )
}

async fn member_end(
    State(s): State<Service>,
    Path((handle, person)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    respond(
        async {
            let c = caller(&s, &headers).await?;
            may_reach(&s, &c, &handle)?;
            c.may_admin(s.now())?;
            s.end_member(c.actor(), &handle, &person).await?;
            Ok(Reply::json(
                json!({ "deployment": handle, "ended": person }),
            ))
        }
        .await,
    )
}
