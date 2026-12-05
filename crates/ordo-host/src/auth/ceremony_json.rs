//! A passkey ceremony's JSON, both ways: the creation and request options a
//! browser is given, and the [`CompleteRequest`] read out of what it sends
//! back.
//!
//! A leaf: it names no route and no other part of `auth`.

use ordo_identity::provider::CompleteRequest;
use serde_json::{json, Value};

/// The registration options, in the shape `navigator.credentials.create`
/// takes once the byte strings are decoded. `user.name` and
/// `user.display_name` are shown by the authenticator and by nothing else.
pub(super) fn creation_options_json(
    options: &ordo_identity::CreationOptions,
    rp_name: &str,
    display: &str,
    timeout: u64,
) -> Value {
    json!({
        "challenge": options.challenge,
        "method": "passkey",
        "rp_id": options.rp_id,
        "rp_name": rp_name,
        "user": {"id": options.user_handle, "name": display, "display_name": display},
        "algorithms": options.algorithms,
        "user_verification": options.user_verification,
        "resident_key": "required",
        "attestation": "none",
        "exclude_credentials": options.exclude_credentials,
        "timeout_ms": timeout,
    })
}

/// How long a browser is told to wait for the person: the challenge's own
/// life, so the page gives up when the server would.
pub(super) fn timeout_ms(secs: u64) -> u64 {
    secs.saturating_mul(1000)
}

/// The sign-in request options, in the shape `navigator.credentials.get`
/// takes once the byte strings are decoded. The shape is this route's:
/// `RequestOptions` is plain data with no serializer of its own.
pub(super) fn request_options_json(options: &ordo_identity::RequestOptions, timeout: u64) -> Value {
    json!({
        "challenge": options.challenge,
        "method": "passkey",
        "rp_id": options.rp_id,
        "user_verification": options.user_verification,
        "allow_credentials": options.allow_credentials,
        "timeout_ms": timeout,
    })
}

/// Read a [`CompleteRequest`] out of JSON.
///
/// Byte strings arrive base64url, and `client_data_json` in particular is
/// **signed as bytes**, so it is decoded once here and passed through
/// untouched. Re-encoding it anywhere on the way in would break the
/// verification it exists for.
pub(super) fn parse_complete(body: &Value) -> Option<CompleteRequest> {
    let s = |k: &str| body.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let b = |k: &str| body.get(k).and_then(|v| v.as_str()).and_then(b64);
    let challenge = || s("challenge").map(ordo_identity::ChallengeId);
    match body.get("kind").and_then(|k| k.as_str())? {
        "password" => Some(CompleteRequest::Password {
            challenge: challenge()?,
            identifier: s("identifier")?,
            password: s("password")?,
        }),
        "passkey_registration" => Some(CompleteRequest::PasskeyRegistration {
            challenge: challenge()?,
            client_data_json: b("client_data_json")?,
            attestation_object: b("attestation_object")?,
        }),
        "passkey_assertion" => Some(CompleteRequest::PasskeyAssertion {
            challenge: challenge()?,
            credential_id: b("credential_id")?,
            client_data_json: b("client_data_json")?,
            authenticator_data: b("authenticator_data")?,
            signature: b("signature")?,
        }),
        // What a browser brings back, and nothing about who the person is:
        // a `subject` or `nonce` in the body is not read (§0.3 item 3).
        "oidc_callback" => Some(CompleteRequest::OidcCallback {
            state: s("state")?,
            code: s("code")?,
            iss: s("iss"),
        }),
        // A redirect method's handoff, with the binder `begin` gave the page.
        "handoff" => Some(CompleteRequest::Handoff {
            handoff: s("handoff")?,
            binder: s("binder")?,
        }),
        // An emailed code, with the binder `begin` gave the page. The
        // address is not read from the body: the ceremony holds it.
        "email_code" => Some(CompleteRequest::EmailCode {
            challenge: challenge()?,
            binder: s("binder")?,
            code: s("code")?,
        }),
        // A guest coming back with its secret (§7A). A new guest is never
        // parsed from a body: `guest::new_guest` mints its secret.
        "resume" => Some(CompleteRequest::GuestResume {
            secret: s("secret")?,
        }),
        _ => None,
    }
}

/// base64url without padding, which is what WebAuthn puts on the wire.
fn b64(s: &str) -> Option<Vec<u8>> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for c in s.bytes() {
        if c == b'=' {
            break;
        }
        let v = T.iter().position(|t| *t == c)? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}
