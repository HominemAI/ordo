//! A stand-in deployment for the suites of the screens that work on
//! tenants (`tenants.rs`, `people.rs`, `shares.rs`, `usage.rs`).
//!
//! The door's check is the real one, on a person's token from the identity
//! service ([`super::identity::Gate`]). The ops behind it are the memory
//! stand-ins beside this file, the same ones `examples/e2e_door.rs` serves.

#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Json, Router};
use ordo_identity::AccessEngine;
use serde_json::{json, Value};

use super::identity::{self, console, door_error, header, key, serve, Gate, Issuer, START};
use super::people_door::{self, People};
use super::shares_door::{self, Shares};
use super::tenants_door::{self, Tenants};
use super::usage_door::{self, Usage};

pub const HOME: &str = "home";

pub struct Door {
    pub gate: Gate,
    /// What the deployment's history names as the program in force:
    /// `Some(None)` for none applied. Unset, the history says nothing.
    pub active: Mutex<Option<Option<&'static str>>>,
    /// The app answers a busy store's refusal while this is set.
    pub busy: Mutex<bool>,
    pub tenants: Tenants,
    pub people: People,
    pub shares: Shares,
    pub usage: Usage,
    /// Each op the door allowed, as (space, op), oldest first.
    calls: Mutex<Vec<(String, String)>>,
}

impl Door {
    /// The ops that ask for a touch. Who may call them is the identity
    /// service's word: no app role here names the person.
    fn engine(&self) -> AccessEngine {
        let mut engine = AccessEngine::new();
        self.tenants.grant(&mut engine, None);
        People::grant(&mut engine, None);
        Shares::grant(&mut engine, None);
        Usage::grant(&mut engine);
        engine
    }

    #[allow(clippy::result_large_err)]
    async fn admit(&self, headers: &HeaderMap, space: &str, op: &str) -> Result<String, Response> {
        let who = self
            .gate
            .admit(self.engine(), HOME, headers, space, op)
            .await?;
        self.calls
            .lock()
            .unwrap()
            .push((space.to_string(), op.to_string()));
        Ok(who)
    }

    /// Whether the door let `op` run in `space`.
    pub fn ran(&self, space: &str, op: &str) -> bool {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .any(|(s, o)| s == space && o == op)
    }
}

async fn op(
    State(d): State<Arc<Door>>,
    method: axum::http::Method,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    // The real door serves a delete op on DELETE only (`method_mismatch`).
    // A stand-in that took any method hid a console that posted it.
    if name == tenants_door::DELETE && method != axum::http::Method::DELETE {
        return door_error(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_mismatch",
            "op `std.space.delete` is a delete op — call it with DELETE",
        );
    }
    let space = header(&headers, "x-ordo-space");
    let who = match d.admit(&headers, &space, &name).await {
        Ok(who) => who,
        Err(refused) => return refused,
    };
    let active = *d.active.lock().unwrap();
    if let ("std.deployment.versions", Some(active)) = (name.as_str(), active) {
        return Json(json!({"rows": [{"active": active}]})).into_response();
    }
    // With nothing applied the app is refused; a busy store refuses all.
    let unapplied = active == Some(None);
    if (unapplied && !name.starts_with("std.deployment.")) || *d.busy.lock().unwrap() {
        return door_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "space_unavailable",
            "service unavailable",
        );
    }
    // With nothing applied there is no tenant to list.
    if name == tenants_door::LIST && unapplied {
        return Json(json!({"rows": []})).into_response();
    }
    let params: serde_json::Map<String, Value> = if body.is_empty() {
        query.into_iter().map(|(k, v)| (k, json!(v))).collect()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    let answer = if shares_door::OPS.contains(&name.as_str()) {
        d.shares.execute(&name, &params)
    } else if usage_door::OPS.contains(&name.as_str()) {
        d.usage.execute(&name, &params)
    } else if people_door::answers(&name) {
        d.people.execute(&name, &space, &params)
    } else {
        d.tenants.execute(&name, &space, &params, &who)
    };
    match answer {
        Ok(rows) => Json(json!({"rows": rows})).into_response(),
        Err((code, message)) => door_error(StatusCode::CONFLICT, &code, &message),
    }
}

/// `GET /usage`: checked in the deployment's own space, whichever space it
/// names, as the real route is.
async fn usage_route(
    State(d): State<Arc<Door>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Err(refused) = d.admit(&headers, HOME, usage_door::USAGE_OP).await {
        return refused;
    }
    let n = |k: &str| query.get(k).and_then(|v| v.parse::<u64>().ok());
    let (Some(space), Some(from), Some(to)) = (query.get("space"), n("from"), n("to")) else {
        return door_error(
            StatusCode::BAD_REQUEST,
            "invalid_param",
            "space, from and to",
        );
    };
    (
        StatusCode::OK,
        [("content-type", "application/x-ndjson")],
        d.usage.usage(space, from, to),
    )
        .into_response()
}

/// `GET /security/events`: checked in **the space it names**, as the real
/// route is, so a tenant's record asks for a fresh touch.
async fn events_route(
    State(d): State<Arc<Door>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let space = query.get("space").cloned().unwrap_or_default();
    if let Err(refused) = d.admit(&headers, &space, shares_door::SECEVENTS_OP).await {
        return refused;
    }
    let n = |k: &str| query.get(k).and_then(|v| v.parse::<usize>().ok());
    Json(
        d.shares
            .tenant_events(&space, n("from").unwrap_or(0), n("limit").unwrap_or(200)),
    )
    .into_response()
}

async fn ready(State(d): State<Arc<Door>>) -> Response {
    Json(json!({"status": "ready", "quarantined": d.tenants.quarantined()})).into_response()
}

pub type H = identity::H<Door>;

/// A console on the identity service in front of this door, a person
/// signed in there with a touch too old for a write.
pub async fn boot(suite: &str, name: &str) -> H {
    let signer = key(1);
    let issuer = Issuer::start(&[&signer]).await;
    let door = Arc::new(Door {
        gate: Gate::new(&issuer).await,
        active: Mutex::new(None),
        busy: Mutex::new(false),
        tenants: Tenants::new(START),
        people: People::default(),
        shares: Shares::new(START),
        usage: Usage::new(START),
        calls: Mutex::default(),
    });
    let url = serve(
        Router::new()
            .route("/op/{name}", any(op))
            .route("/usage", get(usage_route))
            .route("/security/events", get(events_route))
            .route("/health/ready", get(ready))
            .with_state(door.clone()),
    )
    .await;
    let (db, dir) = identity::place(suite, name).await;
    let console = console(&identity::vars(&db, &dir, &url, HOME, &issuer)).await;
    H::new(console, door, signer)
}
