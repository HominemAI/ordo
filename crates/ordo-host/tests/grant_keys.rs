//! API keys under a grant, the record and its ops (`design-public-path.md`
//! §7, increment K1; owner, 2026-12-27), through the real door against real
//! Postgres.
//!
//! The program declares `grant billing as itself`, `grant viewer` (for a
//! person only) and `grant everything as itself { * }`.
//!
//! What it proves:
//!
//! - the deployment owner issues, lists and revokes a key, and nobody else
//!   does, nor in another space; each act is recorded;
//! - the secret is in the issue's answer and nowhere else: the row keeps
//!   its hash, and an `Idempotency-Key`, which would keep the answer, is
//!   refused;
//! - a key may be narrowed when it is made and never widened;
//! - a key ends after the default, its own `$expires`, or never;
//! - issuing and revoking ask a reauth by default, and not when
//!   `ORDO_STEP_UP_EXEMPT_OPS` names them;
//! - the row has room for an Ed25519 public key.
//!
//! A regression looks like a secret in the table, the listing or the
//! record, a key wider than its grant, or a key issued on a bare session at
//! the default level.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

mod grant_key_support;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use grant_key_support::*;
use ordo_host::grant_keys::{self, KeySettings, ISSUE, ISSUED, REVOKE, REVOKED};
use ordo_host::platform_ops;
use ordo_host::presence::PresencePolicy;
use serde_json::{json, Value};

#[tokio::test(flavor = "multi_thread")]
async fn the_deployment_owner_issues_lists_and_revokes_a_key_and_each_act_is_recorded() {
    let h = harness("ordo_gk_life").await;
    let made = issued(
        &h,
        json!({ "grant": "billing", "name": "key-nightly", "label": "Nightly report",
                "metadata": { "team": "billing" } }),
    )
    .await;
    assert_eq!(made["state"], "live");
    assert_eq!(made["credential"], "secret-sha256");
    assert_eq!(made["createdBy"], OWNER);
    assert_eq!(made["metadata"]["team"], "billing");
    assert_eq!(
        (&made["tenant"], &made["readOnly"], &made["ops"]),
        (&Value::Null, &json!(false), &Value::Null),
        "not narrowed"
    );
    let id = made["id"].as_str().unwrap().to_string();

    let rows = listed(&h).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], json!(id));
    assert_eq!(rows[0]["label"], "Nightly report");

    // Revoked, it stays in the list as revoked. Twice is once.
    for _ in 0..2 {
        let (s, v) = write(&h, HOME, OWNER, true, REVOKE, json!({ "key": id })).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["rows"][0]["state"], "revoked");
    }
    let rows = listed(&h).await;
    assert_eq!(rows[0]["state"], "revoked");
    assert_eq!(rows[0]["revokedBy"], OWNER);
    let (s, v) = write(&h, HOME, OWNER, true, REVOKE, json!({ "key": "none" })).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");

    // The record's words, as the plan names them.
    assert_eq!(ISSUED, "grant-key-issued");
    assert_eq!(REVOKED, "grant-key-revoked");
    let text = records(&h);
    assert_eq!(
        text.matches("act: \"grant-key-issued\"").count(),
        1,
        "{text}"
    );
    assert_eq!(
        text.matches("act: \"grant-key-revoked\"").count(),
        1,
        "{text}"
    );
    assert!(
        text.contains(&format!("key={id} name=key-nightly")),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_deployment_owner_reaches_the_keys_and_only_in_the_deployments_own_space() {
    let h = harness("ordo_gk_owner").await;
    let ask = json!({ "grant": "billing", "name": "key-a" });
    // An app owner or manager of that space is no deployment person.
    for who in [APP_OWNER, MANAGER] {
        let (s, v) = write(&h, HOME, who, true, ISSUE, ask.clone()).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{who}: {v}");
        let (s, v) = list_as(&h, HOME, who).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{who}: {v}");
    }
    // The tenant's own owner, in the tenant.
    let (s, v) = write(&h, &h.tenant, "mem_o", true, ISSUE, ask).await;
    assert!(s.is_client_error(), "{s} {v}");
    let (s, v) = list_as(&h, &h.tenant, "mem_o").await;
    assert!(s.is_client_error(), "{s} {v}");
    assert!(listed(&h).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_secret_is_shown_once_and_only_its_hash_is_stored() {
    let h = harness("ordo_gk_secret").await;
    let made = issued(&h, json!({ "grant": "billing", "name": "key-a" })).await;
    let key = made["key"].as_str().unwrap();
    let id = made["id"].as_str().unwrap();
    let secret = key
        .strip_prefix(&format!("ordo-key-v1:{id}:"))
        .expect("the id, then the secret");
    assert_eq!(secret.len(), 64);

    let stored = format!(
        "{:?}",
        h.pool
            .rows("SELECT \"$grantkeys\"::text FROM \"$grantkeys\"")
            .await
            .unwrap()
    );
    let hash = grant_keys::hash_of(secret);
    assert!(stored.contains(&hash), "{stored}");
    let list = format!("{:?}", listed(&h).await);
    let record = records(&h);
    for (place, text) in [("row", &stored), ("list", &list), ("record", &record)] {
        assert!(!text.contains(secret), "the secret is in the {place}");
    }
    assert!(!list.contains(&hash), "the list shows no hash");

    // An idempotency key would keep the whole answer for a retry.
    let (s, v) = send(
        &h,
        Request::post(format!("/op/{ISSUE}"))
            .header("x-ordo-space", HOME)
            .header("content-type", "application/json")
            .header("idempotency-key", "once")
            .header("authorization", format!("Bearer {}", token(OWNER, true)))
            .body(Body::from(
                json!({ "grant": "billing", "name": "key-b" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v.to_string().contains("Idempotency-Key"), "{v}");
    assert_eq!(listed(&h).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_is_narrowed_when_it_is_made_and_never_wider_than_its_grant() {
    let h = harness("ordo_gk_narrow").await;
    let made = issued(
        &h,
        json!({ "grant": "billing", "name": "key-narrow", "tenant": h.tenant,
                "readOnly": true, "ops": "std.journal.list" }),
    )
    .await;
    assert_eq!(made["tenant"], json!(h.tenant));
    assert_eq!(made["readOnly"], true);
    assert_eq!(made["ops"], json!(["std.journal.list"]));
    let kept = &listed(&h).await[0];
    assert_eq!(kept["ops"], made["ops"], "the narrowing is stored");
    assert_eq!(kept["tenant"], made["tenant"]);
    assert_eq!(kept["readOnly"], true);

    let ask = |ops: &str| json!({ "grant": "billing", "name": "key-wide", "ops": ops });
    let why = refused(&h, ask("addEntry, std.journal.get")).await;
    assert!(
        why.contains("std.journal.get") && !why.contains("addEntry"),
        "names only the op outside: {why}"
    );
    // It comes with `as itself` and acts for a person, so no key has it.
    let why = refused(&h, ask("std.space.setGrantee")).await;
    assert!(why.contains("std.space.setGrantee"), "{why}");
    // Named and empty is not the whole grant.
    refused(&h, ask(" , ")).await;
    let why = refused(
        &h,
        json!({ "grant": "billing", "name": "key-wide", "tenant": "spc_none" }),
    )
    .await;
    assert!(why.contains("std.deployment.tenants"), "{why}");

    // `*` in the grant is every program op, and a key may take one of them.
    issued(
        &h,
        json!({ "grant": "everything", "name": "key-one", "ops": "std.journal.get" }),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_needs_a_grant_as_itself_a_free_name_and_room_under_its_grant() {
    let h = harness("ordo_gk_rules").await;
    let ask = |grant: &str, name: &str| json!({ "grant": grant, "name": name });
    let why = refused(&h, ask("missing", "key-a")).await;
    assert!(why.contains("no `grant missing`"), "{why}");
    let why = refused(&h, ask("viewer", "key-a")).await;
    assert!(why.contains("mark it `grant viewer as itself"), "{why}");
    for bad in ["billing", "key-", "key-Not_One"] {
        let why = refused(&h, ask("billing", bad)).await;
        assert!(why.contains("`key-billing`"), "{why}");
    }

    let first = issued(&h, ask("billing", "key-a")).await;
    let why = refused(&h, ask("billing", "key-a")).await;
    assert!(why.contains("already named `key-a`"), "{why}");
    // Revoked, its name is free again under its own grant only.
    write(&h, HOME, OWNER, true, REVOKE, json!({ "key": first["id"] })).await;
    let why = refused(&h, ask("everything", "key-a")).await;
    assert!(why.contains("a name stays with its grant"), "{why}");
    issued(&h, ask("billing", "key-a")).await;

    // 3 live keys is this harness's most; the revoked one does not count.
    issued(&h, ask("billing", "key-b")).await;
    issued(&h, ask("billing", "key-c")).await;
    let why = refused(&h, ask("billing", "key-d")).await;
    assert!(why.contains("ORDO_GRANT_KEYS_MAX_PER_GRANT"), "{why}");
    issued(&h, ask("everything", "key-d")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_ends_after_90_days_by_default_after_its_own_time_or_never() {
    let h = harness("ordo_gk_expiry").await;
    let ask =
        |name: &str, expires: &str| json!({ "grant": "billing", "name": name, "expires": expires });
    let made = issued(&h, json!({ "grant": "billing", "name": "key-default" })).await;
    assert_eq!(made["expiresAt"], json!(NOW + 90 * DAY));
    let made = issued(&h, ask("key-week", "7d")).await;
    assert_eq!(made["expiresAt"], json!(NOW + 7 * DAY));
    let made = issued(&h, ask("key-forever", "0")).await;
    assert_eq!(made["expiresAt"], Value::Null);
    for bad in ["0d", "soon"] {
        let why = refused(&h, ask("key-bad", bad)).await;
        assert!(why.contains("`0` for a key with no end"), "{why}");
    }

    // Past its end a key lists as expired.
    h.pool
        .rows(&format!(
            "UPDATE \"$grantkeys\" SET \"expires_at\" = {NOW} WHERE \"name\" = 'key-week'"
        ))
        .await
        .unwrap();
    let states: Vec<Value> = listed(&h)
        .await
        .into_iter()
        .filter(|k| k["name"] == "key-week")
        .map(|k| k["state"].clone())
        .collect();
    assert_eq!(states, [json!("expired")]);

    // The setting at 0: no end unless the issuer gives one.
    let h = harness_with(
        "ordo_gk_expiry_off",
        PresencePolicy::standard(),
        KeySettings {
            default_days: 0,
            ..SETTINGS
        },
    )
    .await;
    let made = issued(&h, json!({ "grant": "billing", "name": "key-default" })).await;
    assert_eq!(made["expiresAt"], Value::Null);
    let made = issued(&h, ask("key-week", "7d")).await;
    assert_eq!(made["expiresAt"], json!(NOW + 7 * DAY));
}

#[tokio::test(flavor = "multi_thread")]
async fn issuing_and_revoking_ask_a_reauth_by_default_and_not_when_the_setting_exempts_them() {
    let ask = json!({ "grant": "billing", "name": "key-a" });
    let h = harness("ordo_gk_reauth").await;
    let (s, v) = write(&h, HOME, OWNER, false, ISSUE, ask.clone()).await;
    assert_eq!(
        (s, &v["error"]["code"]),
        (StatusCode::FORBIDDEN, &json!("presence_required")),
        "{v}"
    );
    let made = issued(&h, ask.clone()).await;
    let (s, v) = write(&h, HOME, OWNER, false, REVOKE, json!({ "key": made["id"] })).await;
    assert_eq!(
        (s, &v["error"]["code"]),
        (StatusCode::FORBIDDEN, &json!("presence_required")),
        "{v}"
    );
    assert_eq!(listed(&h).await[0]["state"], "live");

    // ORDO_STEP_UP_EXEMPT_OPS names both.
    let known: Vec<String> = platform_ops::specs().into_iter().map(|s| s.name).collect();
    let exempt = PresencePolicy::parse(&format!("{ISSUE},{REVOKE}"), &known).expect("exemptable");
    let h = harness_with("ordo_gk_exempt", exempt, SETTINGS).await;
    let (s, v) = write(&h, HOME, OWNER, false, ISSUE, ask).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let id = v["rows"][0]["id"].clone();
    let (s, v) = write(&h, HOME, OWNER, false, REVOKE, json!({ "key": id })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

/// Nothing issues a signed key yet. The table and the list already hold
/// one, so the increment that does needs no change to either.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_may_hold_an_ed25519_public_key_in_place_of_a_hash() {
    let h = harness("ordo_gk_signed").await;
    h.pool
        .rows(
            "INSERT INTO \"$grantkeys\" (\"key_id\", \"credential\", \"material\", \"name\", \
             \"grant\", \"label\", \"read_only\", \"metadata\", \"created_by\", \
             \"created_at\") VALUES ('k1', 'ed25519', 'a-public-key', 'key-signed', 'billing', \
             '', false, '{}', 'dep_owner', 0)",
        )
        .await
        .expect("stored");
    let rows = listed(&h).await;
    assert_eq!(rows[0]["credential"], "ed25519");
    assert_eq!(rows[0]["state"], "live");
}
