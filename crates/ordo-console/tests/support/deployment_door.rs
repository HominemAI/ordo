//! A stand-in deployment for the console's version-screen tests
//! (`rollouts.rs`, `builds.rs`).
//!
//! The door's check is the real one, on a person's token from the identity
//! service ([`super::identity::Gate`]). The ops behind the check are
//! [`Ops`]: it records each call with its params, answers a canned row, or
//! refuses with a door code and message a test sets. The real ops are
//! covered in `ordo-host`'s own tests.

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

use super::identity::{self, console, door_error, header, key, serve, Gate, Issuer};

const HOME: &str = "home";

pub struct Door {
    pub gate: Gate,
    pub ops: Ops,
}

async fn op(
    State(d): State<Arc<Door>>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let space = header(&headers, "x-ordo-space");
    let mut engine = AccessEngine::new();
    Ops::grant(&mut engine);
    if let Err(refused) = d.gate.admit(engine, HOME, &headers, &space, &name).await {
        return refused;
    }
    let params: serde_json::Map<String, Value> = if body.is_empty() {
        query.into_iter().map(|(k, v)| (k, json!(v))).collect()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    match d.ops.execute(&name, &space, &params) {
        Ok(rows) => Json(json!({"rows": rows})).into_response(),
        Err((code, message)) => door_error(StatusCode::CONFLICT, &code, &message),
    }
}

pub type H = identity::H<Door>;

/// A console on the identity service in front of this door, a person
/// signed in there with a touch too old for a write.
pub async fn boot(name: &str) -> H {
    let signer = key(1);
    let issuer = Issuer::start(&[&signer]).await;
    let door = Arc::new(Door {
        gate: Gate::new(&issuer).await,
        ops: Ops::default(),
    });
    let url = serve(
        Router::new()
            .route("/op/{name}", any(op))
            .route(
                "/health/ready",
                get(|| async { Json(json!({"status": "ready", "quarantined": []})) }),
            )
            .with_state(door.clone()),
    )
    .await;
    let (db, dir) = identity::place("v", name).await;
    let console = console(&identity::vars(&db, &dir, &url, HOME, &issuer)).await;
    H::new(console, door, signer)
}

// ═════════════════════════════ the ops ═════════════════════════════

/// The rollout ops the stand-in answers, in the home space.
pub const ROLLOUT_OPS: [&str; 8] = [
    "std.deployment.rollout.status",
    "std.deployment.rollout.start",
    "std.deployment.rollout.resume",
    "std.deployment.rollout.skip",
    "std.deployment.rollout.retry",
    "std.deployment.rollout.abort",
    "std.deployment.rollout.finish",
    "std.deployment.rollout.hold",
];
pub const SOAK_OPS: [&str; 2] = ["std.deployment.closeSoak", "std.deployment.revertSoak"];
pub const BUILD_OPS: [&str; 5] = [
    "std.deployment.tenantBuilds",
    "std.deployment.setTenantBuild",
    "std.deployment.joinTenantBuild",
    "std.deployment.leaveTenantBuild",
    "std.deployment.removeTenantBuild",
];
pub const ROLLBACK_CHECK: &str = "std.deployment.rollbackCheck";

/// Ops that ask for the deployment owner's own touch at the door. The
/// rollout controls do not (owner, 2026-11-05).
fn touch_ops() -> Vec<&'static str> {
    let mut v = vec![BUILD_OPS[1], BUILD_OPS[2], BUILD_OPS[3], BUILD_OPS[4]];
    v.extend(SOAK_OPS);
    v
}

/// Records every op the door allowed, with its params, and answers a
/// canned row or a refusal a test set.
#[derive(Default)]
pub struct Ops {
    calls: Mutex<Vec<(String, Value)>>,
    refusals: Mutex<HashMap<String, (String, String)>>,
}

impl Ops {
    pub fn grant(engine: &mut AccessEngine) {
        for op in touch_ops() {
            engine.require_step_up(op);
        }
    }

    /// Make calls to `op` refuse with the door's `code` and `message`.
    pub fn refuse(&self, op: &str, code: &str, message: &str) {
        self.refusals
            .lock()
            .unwrap()
            .insert(op.into(), (code.into(), message.into()));
    }

    /// The params of every call to `op`, oldest first.
    pub fn calls_to(&self, op: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(n, _)| n == op)
            .map(|(_, p)| p.clone())
            .collect()
    }

    pub fn execute(
        &self,
        name: &str,
        _space: &str,
        params: &serde_json::Map<String, Value>,
    ) -> Result<Vec<Value>, (String, String)> {
        let params = Value::Object(params.clone());
        self.calls
            .lock()
            .unwrap()
            .push((name.to_string(), params.clone()));
        if let Some((code, message)) = self.refusals.lock().unwrap().get(name) {
            return Err((code.clone(), message.clone()));
        }
        if name == BUILD_OPS[0] {
            return Ok(vec![json!({"builds": [
                {"name": "beta", "version": "v2", "tenants": ["spc_a"]}
            ]})]);
        }
        if name == ROLLOUT_OPS[0] {
            return Ok(vec![json!({"open": {"id": "rol_1", "state": "running"}})]);
        }
        // Echo the params: a test reads what reached the door.
        let mut row = params;
        row["op"] = json!(name);
        row["id"] = json!("rol_1");
        row["strategy"] = json!("canary");
        Ok(vec![row])
    }
}
