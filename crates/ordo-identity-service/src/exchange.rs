//! Tokens for one Ordo deployment to call another
//! (`plan-federation-grants.md` 5 and 7, step G2).
//!
//! The **grantee** calls the **granter**'s door. Both are deployments
//! registered here. The token endpoint, `POST /oidc/token`, serves 2 more
//! grants beside `authorization_code`:
//!
//! | `grant_type` | What the grantee gets |
//! |---|---|
//! | `urn:ietf:params:oauth:grant-type:token-exchange` (RFC 8693) | on behalf of a person: `sub` the person, `act.sub` the grantee, `typ` `ordo-peer+jwt` |
//! | `client_credentials` | as itself: `sub` the grantee, `kind` `client`, `typ` `ordo-client+jwt` |
//!
//! Both carry `aud` `ordo-peer:<granter>`, `client_id` the grantee, `chain`
//! (the grantee's `ordo_chain` with the grantee added last), `from` (the
//! grantee's `ordo_space`, the space the call is made from, when it sends
//! one; `plan-federation-service-spaces.md` I1), `iss`
//! the OIDC issuer, a fresh `jti`, and live
//! `ORDO_IDENTITY_PEER_TOKEN_SECS`. A token on behalf of a person never
//! outlives the person's own token it was exchanged for. The granter decides
//! what either may do (G3); this service only says who is calling.
//!
//! # How the grantee proves itself
//!
//! With a client assertion (RFC 7523, `private_key_jwt`):
//! `client_assertion_type=urn:ietf:params:oauth:client-assertion-type:jwt-bearer`
//! and `client_assertion`, an EdDSA JWT whose `iss` and `sub` are its
//! handle, whose `aud` is this token endpoint or the issuer, with a `jti`
//! and an `exp` at most `ORDO_IDENTITY_CLIENT_ASSERTION_SECS` from now. It
//! is checked against the public half of the grantee key registered for
//! that handle ([`crate::deployments::Registered::grantee_key`]). Each
//! `jti` works once: its tagged hash is kept until the assertion expires.
//!
//! Its header `typ` is `ordo-client-assertion+jwt`, and the `JWT` most
//! libraries write is refused. A key rotation statement carries the same
//! `iss`, `sub` and `aud` under the same key, so the `typ` is the one thing
//! that says which of the 2 the grantee signed.
//!
//! The grantee key is derived from the deployment's master key
//! (`ordo_identity::peer_token::grantee_key`), so no person makes or
//! stores a private key. The public half is registered with the
//! deployment (`granteeKey`, `deployment add --grantee-key`) or later
//! (`POST /deployments/{handle}/grantee-key`, `deployment grantee-key`).
//! A deployment's own token registers its first key only. It replaces the
//! key with a statement signed by the key registered now
//! ([`Service::key_rotation`]); the service's own admin replaces a lost one
//! or removes it (G9).
//!
//! # What is refused
//!
//! - No assertion, or one that fails any check above, or a grantee with
//!   no key: `invalid_client`, 401. No audit row: nobody has proved who
//!   they are, so a stranger cannot grow the log.
//! - An `audience` that is not a live registered deployment, or is the
//!   grantee itself: `invalid_target`.
//! - A subject token that is not an ID token this service issued to the
//!   presenting grantee, live, for a person still a member of it:
//!   `invalid_grant`. The same for a session statement.
//! - A person who has not themselves signed in to the grantee since they
//!   became a member of it (owner, 2026-12-09): `invalid_grant`. An admin
//!   may add anyone to the grantee; only the person's own sign-in, the
//!   OIDC token step, lets the grantee act for them. A membership ended
//!   and made again needs a new sign-in.
//!
//! Once the grantee has proved itself, each try is an audit row:
//! `oidc.exchange` on behalf of a person (actor the person, when known),
//! `oidc.client-token` as itself, `ok` or `refused` with the reason.

use std::collections::HashMap;

use ordo_identity::jose::{self, Alg, Jwk, Jwks};
use ordo_identity::peer_token::{
    self, ASSERTION_TYPE, CHAIN_PARAM, FROM_CLAIM, KIND_CLIENT, KIND_PERSON,
    TOKEN_TYPE_ACCESS_TOKEN, TOKEN_TYPE_ID_TOKEN, TOKEN_TYPE_JWT, TYP_AS_ITSELF, TYP_ON_BEHALF,
    TYP_SESSION,
};
use ordo_identity::webauthn::{b64url_decode, b64url_encode};
use ordo_pool::sql_lit;
use serde_json::{json, Map, Value};

use crate::audit::{self, Entry};
use crate::deployments::{self, Registered};
use crate::error::IdentityError;
use crate::oidc::{ID_TOKEN_TYP, TOKEN_PATH};
use crate::secrets::{assertion_jti_hash, mint_secret, rotation_jti_hash};
use crate::server::Service;
use crate::store::dep;

/// The audit action of a token on behalf of a person.
pub const ACTION_EXCHANGE: &str = "oidc.exchange";
/// The audit action of a token for a grantee as itself.
pub const ACTION_CLIENT: &str = "oidc.client-token";
const MAX_JTI: usize = 255;

/// The form's value for `k`, when given and not empty.
fn get<'a>(f: &'a HashMap<String, String>, k: &str) -> Option<&'a str> {
    f.get(k).map(String::as_str).filter(|v| !v.is_empty())
}

fn need<'a>(f: &'a HashMap<String, String>, k: &str) -> Result<&'a str, IdentityError> {
    get(f, k).ok_or_else(|| IdentityError::BadRequest(format!("`{k}` is required")))
}

/// The claims of a JWT, decoded without checking its signature. Used only
/// to find which grantee's key to check it with.
fn unverified_claims(token: &str) -> Option<Map<String, Value>> {
    let payload = token.split('.').nth(1)?;
    match jose::strict_json(&b64url_decode(payload).ok()?).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// The header `typ` of a JWT, unverified.
fn header_typ(token: &str) -> Option<String> {
    let header = token.split('.').next()?;
    match jose::strict_json(&b64url_decode(header).ok()?).ok()? {
        Value::Object(m) => m.get("typ").and_then(Value::as_str).map(str::to_string),
        _ => None,
    }
}

/// Whether an `aud` claim, a string or a list, names `want`.
fn aud_names(aud: Option<&Value>, want: &[&str]) -> bool {
    match aud {
        Some(Value::String(a)) => want.contains(&a.as_str()),
        Some(Value::Array(list)) => list
            .iter()
            .any(|a| a.as_str().is_some_and(|a| want.contains(&a))),
        _ => false,
    }
}

impl Service {
    /// `grant_type=urn:ietf:params:oauth:grant-type:token-exchange`.
    pub(crate) async fn token_exchange(
        &self,
        f: &HashMap<String, String>,
    ) -> Result<Value, IdentityError> {
        let grantee = self.grantee(f).await?;
        let client = grantee.handle.as_str();
        let audience = need(f, "audience")?;
        let subject = need(f, "subject_token")?;
        let session = match get(f, "subject_token_type") {
            Some(TOKEN_TYPE_ID_TOKEN) => false,
            Some(TOKEN_TYPE_JWT) => true,
            _ => {
                return Err(IdentityError::BadRequest(format!(
                    "`subject_token_type` must be `{TOKEN_TYPE_ID_TOKEN}`, the person's ID \
                     token, or `{TOKEN_TYPE_JWT}`, the grantee's own session statement \
                     (`typ` `{TYP_SESSION}`)"
                )))
            }
        };
        no_extras(f)?;
        let chain = chain_of(f, client, self.config().peer_max_chain)?;
        let from = from_of(f)?;
        let now = self.now();
        let granter = match self.granter(client, audience).await {
            Ok(h) => h,
            Err(e) => {
                self.record(
                    ACTION_EXCHANGE,
                    "",
                    client,
                    "refused",
                    &format!("audience {audience}"),
                )
                .await?;
                return Err(e);
            }
        };
        let checked = if session {
            self.session_subject(&grantee, subject, now).await?
        } else {
            self.subject(client, subject, now).await?
        };
        let (person, subject_exp) = match checked {
            Ok(p) => p,
            Err((person, why)) => {
                self.record(
                    ACTION_EXCHANGE,
                    &person,
                    client,
                    "refused",
                    &format!("{why} aud={granter}"),
                )
                .await?;
                return Err(IdentityError::SubjectRefused);
            }
        };
        // A token on behalf of a person never outlives the ID token it was
        // exchanged for. A session statement lives a minute; the token it
        // buys lives its own span.
        let exp = if session {
            now + self.config().peer_token_secs
        } else {
            (now + self.config().peer_token_secs).min(subject_exp)
        };
        let mut claims = json!({
            "iss": self.oidc_issuer(),
            "sub": person,
            "aud": peer_token::audience(&granter),
            "act": { "sub": client },
            "client_id": client,
            "kind": KIND_PERSON,
            "iat": now,
            "exp": exp,
            "jti": mint_secret(),
            "chain": chain,
        });
        with_from(&mut claims, from);
        let token = self.sign_typed(&claims, TYP_ON_BEHALF, now)?;
        self.record(
            ACTION_EXCHANGE,
            &person,
            client,
            "ok",
            &format!("aud={granter}"),
        )
        .await?;
        Ok(issued(token, exp - now))
    }

    /// `grant_type=client_credentials`: the grantee as itself.
    pub(crate) async fn client_token(
        &self,
        f: &HashMap<String, String>,
    ) -> Result<Value, IdentityError> {
        let grantee = self.grantee(f).await?;
        let client = grantee.handle.as_str();
        let audience = need(f, "audience")?;
        no_extras(f)?;
        let chain = chain_of(f, client, self.config().peer_max_chain)?;
        let from = from_of(f)?;
        let granter = match self.granter(client, audience).await {
            Ok(h) => h,
            Err(e) => {
                self.record(
                    ACTION_CLIENT,
                    client,
                    client,
                    "refused",
                    &format!("audience {audience}"),
                )
                .await?;
                return Err(e);
            }
        };
        let now = self.now();
        let exp = now + self.config().peer_token_secs;
        let mut claims = json!({
            "iss": self.oidc_issuer(),
            "sub": client,
            "aud": peer_token::audience(&granter),
            "client_id": client,
            "kind": KIND_CLIENT,
            "iat": now,
            "exp": exp,
            "jti": mint_secret(),
            "chain": chain,
        });
        with_from(&mut claims, from);
        let token = self.sign_typed(&claims, TYP_AS_ITSELF, now)?;
        self.record(
            ACTION_CLIENT,
            client,
            client,
            "ok",
            &format!("aud={granter}"),
        )
        .await?;
        Ok(issued(token, exp - now))
    }

    /// The grantee, once its client assertion checks out. Spends the
    /// assertion's `jti`.
    async fn grantee(&self, f: &HashMap<String, String>) -> Result<Registered, IdentityError> {
        let assertion = get(f, "client_assertion");
        let claimed = get(f, "client_id")
            .map(str::to_string)
            .or_else(|| {
                assertion
                    .and_then(unverified_claims)
                    .and_then(|c| c.get("iss").and_then(Value::as_str).map(str::to_string))
            })
            .unwrap_or_default();
        let refused = || IdentityError::ClientAssertionRefused(claimed.clone());
        let (Some(assertion), Some(ASSERTION_TYPE)) = (assertion, get(f, "client_assertion_type"))
        else {
            return Err(refused());
        };
        let pool = self.store().pool();
        let Some(d) = deployments::get(pool, self.handle(), &claimed).await? else {
            return Err(refused());
        };
        let now = self.now();
        let verified = verify_grantee(&d.keys_at(now), assertion).ok_or_else(refused)?;
        let c = verified.claims().map_err(|_| refused())?;
        let text = |k: &str| c.get(k).and_then(Value::as_str);
        let endpoint = format!("{}{TOKEN_PATH}", self.config().public_url());
        let issuer = self.oidc_issuer();
        let leeway = self.config().clock_leeway_secs;
        let exp = c.get("exp").and_then(Value::as_u64);
        let jti = text("jti").filter(|j| j.len() <= MAX_JTI);
        let ok = header_typ(assertion).as_deref() == Some(peer_token::TYP_CLIENT_ASSERTION)
            && text("iss") == Some(d.handle.as_str())
            && text("sub") == Some(d.handle.as_str())
            && aud_names(c.get("aud"), &[&endpoint, &issuer])
            && exp.is_some_and(|e| {
                e > now && e <= now + self.config().client_assertion_secs + leeway
            })
            && c.get("iat")
                .is_none_or(|i| i.as_u64().is_some_and(|i| i <= now + leeway))
            && jti.is_some();
        let (true, Some(jti), Some(exp)) = (ok, jti, exp) else {
            return Err(refused());
        };
        // Spent by this try, whatever follows.
        let fresh = !pool
            .rows(&format!(
                "INSERT INTO client_assertions (deployment, client, jti_hash, expires_at, \
                 created_at) VALUES ({}, {}, {}, {exp}, {now}) ON CONFLICT DO NOTHING RETURNING 1",
                sql_lit(self.handle()),
                sql_lit(&d.handle),
                sql_lit(&assertion_jti_hash(jti)),
            ))
            .await?
            .is_empty();
        if !fresh {
            return Err(refused());
        }
        Ok(d)
    }

    /// A deployment's statement that rotates its own grantee key
    /// (`typ` `ordo-key-rotation+jwt`, G9), once it checks out. Spends its
    /// `jti`.
    ///
    /// Signed with the key registered for `handle` now. The key a rotation
    /// replaced does not sign one, though it still signs assertions for
    /// the overlap, so a key on its way out cannot pick the next. The one
    /// exception changes nothing: a statement naming the key already
    /// registered, the retry of a rotation that was taken.
    /// `iss` and `sub` the handle, `aud` this service's issuer, live for at
    /// most `ORDO_IDENTITY_CLIENT_ASSERTION_SECS`, the new key in
    /// `granteeKey` and, when the body names one too, the same.
    pub(crate) async fn key_rotation(
        &self,
        handle: &str,
        statement: &str,
        body_key: Option<&str>,
    ) -> Result<Rotation, IdentityError> {
        let refused = |why: &'static str| IdentityError::KeyRotationRefused {
            handle: handle.to_string(),
            why,
        };
        let pool = self.store().pool();
        let Some(d) = deployments::get(pool, self.handle(), handle).await? else {
            return Err(IdentityError::UnknownDeployment(handle.to_string()));
        };
        let Some(current) = d.grantee_key else {
            return Err(refused(
                "it has no grantee key registered, so nothing can sign one; register the \
                 first with a token for its admin (`std.peer.registerKey`)",
            ));
        };
        let now = self.now();
        let Some(verified) = verify_grantee(&d.keys_at(now), statement) else {
            return Err(refused(
                "it is not signed by the grantee key registered for it",
            ));
        };
        let Ok(c) = verified.claims() else {
            return Err(refused("it is not a claim set"));
        };
        let text = |k: &str| c.get(k).and_then(Value::as_str);
        // `consumerKey`, the claim's name before "consumer" became "grantee",
        // is read when `granteeKey` is missing: a grantee on the release
        // before signs only that one.
        let named = match (
            text(peer_token::CLAIM_NEW_KEY),
            text(peer_token::OLD_CLAIM_NEW_KEY),
        ) {
            (Some(a), Some(b)) if a != b => {
                return Err(refused(
                    "its `granteeKey` and `consumerKey` name different keys",
                ))
            }
            (Some(k), _) | (None, Some(k)) => Some(k),
            (None, None) => None,
        };
        let new = match named.map(deployments::parse_grantee_key) {
            Some(Ok(k)) => k,
            _ => return Err(refused("it names no new key in `granteeKey`")),
        };
        let by_current = verify_grantee(&[current], statement).is_some();
        let leeway = self.config().clock_leeway_secs;
        let exp = c.get("exp").and_then(Value::as_u64);
        let jti = text("jti").filter(|j| j.len() <= MAX_JTI);
        let why = if header_typ(statement).as_deref() != Some(peer_token::TYP_KEY_ROTATION) {
            "it is not a key rotation statement"
        } else if !by_current && new != current {
            "it is signed with a key a rotation replaced, not the one registered now"
        } else if text("iss") != Some(handle) || text("sub") != Some(handle) {
            "it is issued by another deployment"
        } else if !aud_names(c.get("aud"), &[&self.oidc_issuer()]) {
            "it is addressed to another service"
        } else if exp
            .is_none_or(|e| e <= now || e > now + self.config().client_assertion_secs + leeway)
            || c.get("iat")
                .is_some_and(|i| i.as_u64().is_none_or(|i| i > now + leeway))
        {
            "it is expired, or lives too long"
        } else if jti.is_none() {
            "it has no `jti`"
        } else if body_key.is_some_and(|b| deployments::parse_grantee_key(b).ok() != Some(new)) {
            "the body's `granteeKey` is not the key it signs for"
        } else {
            ""
        };
        if !why.is_empty() {
            return Err(refused(why));
        }
        let (Some(jti), Some(exp)) = (jti, exp) else {
            return Err(refused("it has no `jti`"));
        };
        let fresh = !pool
            .rows(&format!(
                "INSERT INTO client_assertions (deployment, client, jti_hash, expires_at, \
                 created_at) VALUES ({}, {}, {}, {exp}, {now}) ON CONFLICT DO NOTHING RETURNING 1",
                sql_lit(self.handle()),
                sql_lit(&d.handle),
                sql_lit(&rotation_jti_hash(jti)),
            ))
            .await?
            .is_empty();
        if !fresh {
            return Err(refused("it was used before; make a new one"));
        }
        Ok(Rotation {
            new,
            overlap_secs: c.get(peer_token::CLAIM_OVERLAP).and_then(Value::as_u64),
            guard: deployments::KeyGuard::Holds(current),
        })
    }

    /// The granter `audience` names: a live registered deployment that is
    /// not the grantee.
    async fn granter(&self, client: &str, audience: &str) -> Result<String, IdentityError> {
        if audience == client {
            return Err(IdentityError::TargetRefused(format!(
                "`{audience}` is the calling deployment; a deployment calls its own data \
                 directly"
            )));
        }
        match deployments::get(self.store().pool(), self.handle(), audience).await? {
            Some(d) => Ok(d.handle),
            None => Err(IdentityError::TargetRefused(format!(
                "`{audience}` is not a deployment registered with this identity service; name \
                 the granter by its handle (`ordo-identity-service deployment list`)"
            ))),
        }
    }

    /// The person a subject token names and when it expires, or the person
    /// (when known) and why it is refused.
    async fn subject(
        &self,
        client: &str,
        token: &str,
        now: u64,
    ) -> Result<Result<(String, u64), (String, &'static str)>, IdentityError> {
        let jwks = Jwks::parse(self.keys().jwks()?.to_string().as_bytes())
            .map_err(|e| IdentityError::Internal(format!("the service's own key set: {e:?}")))?;
        let Ok(verified) = jose::verify_with_jwks(token, &jwks, &[Alg::EdDSA]) else {
            return Ok(Err((String::new(), "not signed by this service")));
        };
        let Ok(c) = verified.claims() else {
            return Ok(Err((String::new(), "not a claim set")));
        };
        let person = c
            .get("sub")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let why = if header_typ(token).as_deref() != Some(ID_TOKEN_TYP) {
            "not an ID token"
        } else if c.get("iss").and_then(Value::as_str) != Some(self.oidc_issuer().as_str()) {
            "another issuer"
        } else if c.get("aud").and_then(Value::as_str) != Some(client) {
            "issued to another client"
        } else if person.is_empty() {
            "no subject"
        } else if c
            .get("exp")
            .and_then(Value::as_u64)
            .is_none_or(|e| e <= now)
        {
            "expired"
        } else {
            self.acting_refused(client, &person).await?
        };
        if !why.is_empty() {
            return Ok(Err((person, why)));
        }
        let exp = c.get("exp").and_then(Value::as_u64).unwrap_or(now);
        Ok(Ok((person, exp)))
    }

    /// The person a grantee's session statement names (`typ`
    /// `ordo-session+jwt`, step G5), or the person and why it is refused.
    ///
    /// Signed with the presenting grantee's own registered key, `iss` that
    /// grantee, `aud` this service's issuer, live for at most
    /// `ORDO_IDENTITY_CLIENT_ASSERTION_SECS`, and the person still a member
    /// of the grantee who has signed in to it themselves. The grantee says it holds a live session for them;
    /// the granter still decides what the person may do.
    async fn session_subject(
        &self,
        grantee: &Registered,
        token: &str,
        now: u64,
    ) -> Result<Result<(String, u64), (String, &'static str)>, IdentityError> {
        let keys = grantee.keys_at(now);
        if keys.is_empty() {
            return Ok(Err((String::new(), "no grantee key")));
        }
        let Some(verified) = verify_grantee(&keys, token) else {
            return Ok(Err((String::new(), "not signed by the grantee")));
        };
        let Ok(c) = verified.claims() else {
            return Ok(Err((String::new(), "not a claim set")));
        };
        let person = c
            .get("sub")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let leeway = self.config().clock_leeway_secs;
        let exp = c.get("exp").and_then(Value::as_u64);
        let why = if header_typ(token).as_deref() != Some(TYP_SESSION) {
            "not a session statement"
        } else if c.get("iss").and_then(Value::as_str) != Some(grantee.handle.as_str()) {
            "issued by another deployment"
        } else if c.get("aud").and_then(Value::as_str) != Some(self.oidc_issuer().as_str()) {
            "addressed to another service"
        } else if person.is_empty() {
            "no subject"
        } else if exp
            .is_none_or(|e| e <= now || e > now + self.config().client_assertion_secs + leeway)
        {
            "expired, or living too long"
        } else {
            self.acting_refused(&grantee.handle, &person).await?
        };
        if !why.is_empty() {
            return Ok(Err((person, why)));
        }
        Ok(Ok((person, exp.unwrap_or(now))))
    }

    /// Why `client` may not act for `person`, or empty when it may: they
    /// hold a live membership of it, and they have themselves signed in to
    /// it on that membership (owner, 2026-12-09). An admin may add anyone;
    /// only the person's own sign-in lets the deployment act for them. Both
    /// subject token kinds meet this one check.
    async fn acting_refused(
        &self,
        client: &str,
        person: &str,
    ) -> Result<&'static str, IdentityError> {
        Ok(
            match deployments::membership(self.store().pool(), self.handle(), client, person)
                .await?
            {
                None => "not a member",
                Some(m) if m.signed_in_at.is_none() => {
                    "never signed in to the grantee on this membership; they sign in to it once"
                }
                Some(_) => "",
            },
        )
    }

    /// Sign `claims` with the active token key under header `typ`.
    fn sign_typed(&self, claims: &Value, typ: &str, now: u64) -> Result<String, IdentityError> {
        let (kid, key) = self.keys().token_signer(now)?;
        Ok(peer_token::sign_jwt(
            &json!({ "alg": "EdDSA", "kid": kid, "typ": typ }),
            claims,
            &key,
        ))
    }

    /// One audit row for a try by a grantee that proved itself.
    async fn record(
        &self,
        action: &str,
        actor: &str,
        client: &str,
        outcome: &str,
        detail: &str,
    ) -> Result<(), IdentityError> {
        let tx = self.store().pool().begin().await?;
        audit::append(
            &tx,
            self.handle(),
            self.keys(),
            &Entry {
                actor,
                action,
                subject: client,
                outcome,
                client: "",
                detail,
            },
            self.now(),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

/// A key rotation that checked out ([`Service::key_rotation`]).
pub(crate) struct Rotation {
    pub new: [u8; 32],
    pub overlap_secs: Option<u64>,
    /// The key it was signed under: the write goes through only while the
    /// deployment still holds it.
    pub guard: deployments::KeyGuard,
}

/// Parameters this service does not serve, refused by name rather than
/// ignored: an actor token (the grantee is the actor, proved by its
/// assertion) and `resource` (name the granter in `audience`).
fn no_extras(f: &HashMap<String, String>) -> Result<(), IdentityError> {
    for (k, why) in [
        (
            "actor_token",
            "the calling deployment is the actor; its client assertion proves it",
        ),
        ("resource", "name the granter in `audience`"),
    ] {
        if f.contains_key(k) {
            return Err(IdentityError::BadRequest(format!(
                "`{k}` is not taken here: {why}"
            )));
        }
    }
    match get(f, "requested_token_type") {
        None | Some(TOKEN_TYPE_ACCESS_TOKEN) => Ok(()),
        Some(other) => Err(IdentityError::BadRequest(format!(
            "`requested_token_type` `{other}` is not issued here; leave it out, or ask for \
             `{TOKEN_TYPE_ACCESS_TOKEN}`"
        ))),
    }
}

/// The chain the token carries: the grantee's incoming chain
/// ([`CHAIN_PARAM`], when it sends one) with the grantee added last. The
/// granter refuses a call whose chain already names it (G3), so a loop of
/// grants between deployments ends at the first deployment it returns to.
fn chain_of(
    f: &HashMap<String, String>,
    client: &str,
    max: u64,
) -> Result<Vec<String>, IdentityError> {
    let mut chain = match get(f, CHAIN_PARAM) {
        Some(text) => {
            peer_token::parse_chain(text, max as usize, crate::config::PEER_MAX_CHAIN_ENV)
                .map_err(IdentityError::BadRequest)?
        }
        None => Vec::new(),
    };
    chain.push(client.to_string());
    Ok(chain)
}

/// The space in the grantee deployment the call is made from
/// ([`peer_token::SPACE_PARAM`], when the grantee sends one), checked for
/// shape. A malformed one is refused, naming the field; none stays none, so
/// a grantee on an older release keeps working (a call that needs it and
/// has none is refused by the granter, `plan-federation-service-spaces.md`
/// I3, not here).
fn from_of(f: &HashMap<String, String>) -> Result<Option<String>, IdentityError> {
    match f.get(peer_token::SPACE_PARAM) {
        None => Ok(None),
        Some(text) => peer_token::parse_space(text)
            .map(Some)
            .map_err(IdentityError::BadRequest),
    }
}

/// Write the calling space as [`FROM_CLAIM`], under the token's signature.
fn with_from(claims: &mut Value, from: Option<String>) {
    if let Some(space) = from {
        claims[FROM_CLAIM] = Value::String(space);
    }
}

/// RFC 8693 2.2.1's answer.
fn issued(token: String, expires_in: u64) -> Value {
    json!({
        "access_token": token,
        "issued_token_type": TOKEN_TYPE_ACCESS_TOKEN,
        "token_type": "Bearer",
        "expires_in": expires_in,
    })
}

/// Delete spent assertions' `jti`s once the assertion could no longer be
/// taken anyway. Run on the minute tick.
pub async fn sweep_assertions(
    pool: &ordo_pool::Pool,
    handle: &str,
    now: u64,
) -> Result<u64, IdentityError> {
    Ok(pool
        .rows(&format!(
            "DELETE FROM client_assertions WHERE {} AND expires_at <= {now} RETURNING 1",
            dep(handle)
        ))
        .await?
        .len() as u64)
}

/// `token` verified under the first of the grantee's accepted keys that
/// signed it: its current key, or the one a rotation replaced while the
/// overlap lasts ([`Registered::keys_at`]).
fn verify_grantee(keys: &[[u8; 32]], token: &str) -> Option<jose::Verified> {
    keys.iter().find_map(|public| {
        let jwk = Jwk::parse(&json!({
            "kty": "OKP",
            "crv": "Ed25519",
            "x": b64url_encode(public),
        }))
        .ok()?;
        jose::verify_with_key(token, &jwk, &[Alg::EdDSA]).ok()
    })
}
