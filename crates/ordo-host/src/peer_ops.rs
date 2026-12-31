//! The peer ops (`plan-federation-grants.md` 4, step G4): their specs and
//! the state they run on. Operations, so they stay in the host; the op
//! names and what each side checks and keeps are `peer_uses`, re-exported
//! here so every `peer_ops::` path still resolves.
//!
//! `std.peer.grant` is live-capable: a grantee follows it with `?live=1`,
//! and an activation here pushes a fresh answer (the deploy listener
//! signals the read; `peer_watch` in `ordo-peer`).

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use ordo_api::{
    BoundParams, ErrorCode, ExecError, ExecResult, FieldSpec, NotSyncable, OpCost, OpKind, OpSpec,
    ParamSpec, ParamTy, RefineTier, Syncability,
};
use ordo_exec::Pool;
use serde_json::{json, Value};

use crate::peer_client::{PeerClient, PeerClientError};
pub use crate::peer_uses::*;

/// The specs of the ops.
pub fn specs() -> Vec<OpSpec> {
    let spec = |name: &str, kind: OpKind, params: Vec<ParamSpec>, fields: &[&str]| OpSpec {
        name: name.to_string(),
        version_hash: crate::platform_ops::PLATFORM_VERSION.to_string(),
        kind,
        params,
        output_fields: fields.iter().map(|f| FieldSpec::new(*f)).collect(),
        // A grantee follows its grant live; an activation here signals it.
        live_capable: name == GRANT,
        reads_external: false,
        sync: Syncability::NotSyncable(if kind == OpKind::Read {
            NotSyncable::NoAnchor
        } else {
            NotSyncable::NotARead
        }),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    };
    let text = |name: &str, max: u32| ParamSpec {
        name: name.to_string(),
        ty: ParamTy::Text { max_len: Some(max) },
        required: true,
        bounds: None,
    };
    PeerOp::ALL
        .into_iter()
        .map(|op| match op {
            PeerOp::Grant => spec(
                op.name(),
                OpKind::Read,
                vec![],
                // `consumer` is `grantee` under its name before the rename
                // (owner, 2026-12-12), for a grantee on the release before.
                &["grantee", "consumer", "version", "release", "grants", "ops"],
            ),
            PeerOp::RecordUse => spec(
                op.name(),
                OpKind::Write,
                // Accepted and not stored ([`RECORD_USE`]). The params a 0.5.x
                // grantee sends, so its call still binds.
                vec![
                    text("version", 128),
                    text("ops", 128 * 1024),
                    ParamSpec {
                        required: false,
                        ..text("release", 64)
                    },
                ],
                &[
                    "grantee",
                    "consumer",
                    "version",
                    "ops",
                    "release",
                    "granterVersion",
                    "holderVersion",
                ],
            ),
            PeerOp::RegisterKey => spec(
                op.name(),
                OpKind::Write,
                // A token for an admin of this deployment at the identity
                // service. Held for the one request and never stored.
                vec![text("token", 16 * 1024)],
                &[
                    "handle",
                    "granteeKey",
                    "previousGranteeKey",
                    "consumerKey",
                    "previousConsumerKey",
                    "version",
                    "registered",
                ],
            ),
            PeerOp::RotateKey => spec(
                op.name(),
                OpKind::Write,
                vec![
                    // How long the key it replaces stays accepted, in seconds;
                    // the identity service's setting when absent.
                    ParamSpec {
                        name: "overlapSecs".to_string(),
                        ty: ParamTy::Int,
                        required: false,
                        bounds: None,
                    },
                ],
                &[
                    "handle",
                    "granteeKey",
                    "previousGranteeKey",
                    "consumerKey",
                    "previousConsumerKey",
                    "version",
                    "registered",
                ],
            ),
            PeerOp::SetGrantee => spec(
                op.name(),
                OpKind::Write,
                vec![
                    text("peer", 63),
                    text("space", ordo_identity::principal::MAX_SPACE_LEN as u32),
                    ParamSpec {
                        name: "on".to_string(),
                        ty: ParamTy::Bool,
                        required: true,
                        bounds: None,
                    },
                ],
                &["grantee", "from", "on", "by", "at", "outcome"],
            ),
            PeerOp::KeyStatus => spec(
                op.name(),
                OpKind::Read,
                vec![],
                &[
                    "handle",
                    "granteeKey",
                    "consumerKey",
                    "version",
                    "registered",
                    "registeredAt",
                    "replaces",
                ],
            ),
        })
        .collect()
}

// ── the ops ───────────────────────────────────────────────────────────────

/// The state the ops run on. The runtime gives it the door and the client
/// once each is built.
pub struct PeerOps {
    /// The control database: where the grants and the versions are.
    pub pool: Pool,
    /// The deployment's own space.
    pub home: String,
    pub door: OnceLock<Arc<crate::peer_door::PeerDoor>>,
    pub client: OnceLock<Arc<PeerClient>>,
    /// The reads over the client, which also make the call a person's
    /// `std.peer.setGrantee` is (`crate::peer_reads`).
    pub reads: OnceLock<Arc<crate::peer_reads::DoorReads>>,
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl PeerOps {
    pub fn new(pool: Pool, home: &str, now: Arc<dyn Fn() -> u64 + Send + Sync>) -> Arc<PeerOps> {
        Arc::new(PeerOps {
            pool,
            home: home.to_string(),
            door: OnceLock::new(),
            client: OnceLock::new(),
            reads: OnceLock::new(),
            now,
        })
    }

    /// Run one of [`OPS`].
    pub async fn execute(
        &self,
        name: &str,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        if space != self.home {
            return Err(ExecError::new(
                ErrorCode::NotFound,
                format!("`{name}` answers only in this deployment's own space"),
            ));
        }
        let row = match op_named(name)? {
            PeerOp::Grant => self.grant(calling_grantee(name, caller)?).await?,
            PeerOp::RecordUse => self.record_use(calling_grantee(name, caller)?, bound).await,
            PeerOp::RegisterKey => self.register_key(bound).await?,
            PeerOp::RotateKey => self.rotate_key(bound).await?,
            PeerOp::KeyStatus => self.key_status().await?,
            // Runs in the space the person is in, so dispatch takes it
            // before this home-space check.
            PeerOp::SetGrantee => {
                return Err(ExecError::internal(
                    "`std.peer.setGrantee` runs in the space the person is in",
                ))
            }
        };
        Ok(ExecResult {
            position: None,
            rows: vec![row],
            next_cursor: None,
        })
    }

    /// [`RECORD_USE`]: what a 0.5.x grantee's apply asks, answered in the
    /// shape it had, with nothing stored (owner, 2026-11-30, ask 29: the
    /// granter keeps no record of a grantee). Dropped the release after.
    async fn record_use(&self, grantee: &str, bound: &BoundParams) -> Value {
        let text = |k: &str| {
            bound
                .0
                .get(k)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        let ops: Vec<String> = serde_json::from_str(&text("ops")).unwrap_or_default();
        let serving = crate::schema_apply::deployed_artifact(&self.pool)
            .await
            .map(|a| a.version)
            .unwrap_or_default();
        json!({
            "grantee": grantee, "version": text("version"), "ops": ops,
            "release": ordo_plan::artifact::ORDO_RELEASE, "granterVersion": serving,
            // `grantee` under its name before "consumer" became "grantee"
            // (owner, 2026-12-12): the grantee this op answers reads only
            // that. Dropped with the op.
            "consumer": grantee,
            // The same value under its name before "holder" was retired
            // (owner, 2026-12-10): the grantee this op answers reads
            // only that. Dropped with the op.
            "holderVersion": serving,
        })
    }

    async fn grant(&self, grantee: &str) -> Result<Value, ExecError> {
        let door = self
            .door
            .get()
            .ok_or_else(|| ExecError::internal("the door for other deployments is not wired"))?;
        let (version, mut grants) = door
            .grants_for(grantee)
            .await
            .map_err(crate::op_store_unavailable)?;
        // Each granted op's shape, from the serving version's document.
        let doc: Value = crate::schema_apply::deployed_artifact(&self.pool)
            .await
            .and_then(|a| serde_json::from_str(&a.artifact).ok())
            .unwrap_or(Value::Null);
        // A read-only API key is shown its reads alone, which are all the
        // door admits. An op the document does not say reads is left out.
        if door.is_read_only_key(grantee) {
            let reads: BTreeSet<&str> = doc["ops"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|o| o["kind"] == "read")
                .filter_map(|o| o["op"].as_str())
                .collect();
            for g in &mut grants {
                g.ops.retain(|o| reads.contains(o.as_str()));
            }
        }
        let open: BTreeSet<&str> = grants
            .iter()
            .flat_map(|g| g.ops.iter().map(String::as_str))
            .collect();
        let mut ops: Vec<Value> = doc["ops"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|o| o["op"].as_str().is_some_and(|n| open.contains(n)))
            .map(|o| json!({ "op": o["op"], "kind": o["kind"], "params": o["params"] }))
            .collect();
        // A platform op a grant names (`std.person.tenants`) is in no
        // program's document.
        ops.extend(
            crate::grantee_grants::GRANTABLE_PLATFORM_OPS
                .iter()
                .filter(|p| open.contains(*p))
                .filter_map(|p| crate::grantee_grants::platform_op_shape(p)),
        );
        Ok(json!({
            "grantee": grantee,
            // The same under its name before "consumer" became "grantee"
            // (owner, 2026-12-12), for a grantee on the release before.
            "consumer": grantee,
            "version": version,
            "release": ordo_plan::artifact::ORDO_RELEASE,
            "grants": grants.iter().map(|g| json!({
                "name": g.name,
                "provider": g.provider,
                "asItself": g.as_itself,
                "ops": g.ops,
                // The ops that came with `as itself`, named or not
                // (owner, 2026-12-24, ask 13).
                "comesWithAsItself": g.comes_with_as_itself(),
            })).collect::<Vec<_>>(),
            "ops": ops,
        }))
    }

    fn key_client(&self) -> Result<&Arc<PeerClient>, ExecError> {
        self.client.get().ok_or_else(|| {
            PeerClientError::Setting {
                setting: crate::identity_keys::URL_ENV.into(),
                why: "is unset, or the grantee key could not be derived, so this deployment \
                      has no client for another deployment's door"
                    .into(),
            }
            .to_exec_error()
        })
    }

    async fn register_key(&self, bound: &BoundParams) -> Result<Value, ExecError> {
        let client = self.key_client()?;
        let token = token_param(bound);
        let done = client
            .register_key(&token)
            .await
            .map_err(|e| e.to_exec_error())?;
        Ok(json!({
            "handle": client.handle(),
            "granteeKey": done.public,
            "previousGranteeKey": done.replaced,
            // The names before "consumer" became "grantee" (owner,
            // 2026-12-12), for an `ordo` command line on the release before.
            "consumerKey": done.public,
            "previousConsumerKey": done.replaced,
            "version": client.key_version(),
            "registered": true,
        }))
    }

    async fn rotate_key(&self, bound: &BoundParams) -> Result<Value, ExecError> {
        let client = self.key_client()?;
        let overlap = bound.0.get("overlapSecs").and_then(|v| v.as_u64());
        let done = client
            .rotate_key(overlap)
            .await
            .map_err(|e| e.to_exec_error())?;
        Ok(json!({
            "handle": client.handle(),
            "granteeKey": done.public,
            "previousGranteeKey": done.previous,
            "consumerKey": done.public,
            "previousConsumerKey": done.previous,
            "version": done.version,
            "registered": true,
        }))
    }

    async fn key_status(&self) -> Result<Value, ExecError> {
        let client = self.key_client()?;
        let state = client.key_state().await.map_err(|e| e.to_exec_error())?;
        Ok(json!({
            "handle": client.handle(),
            "granteeKey": state.public,
            "consumerKey": state.public,
            "version": state.version,
            "registered": state.registered,
            "registeredAt": state.registered_at,
            "replaces": state.replaces,
        }))
    }
}

/// The op `name` names. Any other name is refused, never run as another op.
fn op_named(name: &str) -> Result<PeerOp, ExecError> {
    PeerOp::named(name).ok_or_else(|| ExecError::internal(format!("`{name}` is not a peer op")))
}

/// The grantee calling as itself, which [`GRANT`] and [`RECORD_USE`] answer
/// and nobody else.
fn calling_grantee<'a>(name: &str, caller: &'a str) -> Result<&'a str, ExecError> {
    crate::peer_door::grantee_of(caller).ok_or_else(|| {
        ExecError::new(
            ErrorCode::NotFound,
            format!(
                "`{name}` answers another Ordo deployment calling as itself, with a token from \
                 the identity service"
            ),
        )
    })
}

/// The identity service token a key op carries. Held for the one request
/// and never stored.
fn token_param(bound: &BoundParams) -> String {
    bound
        .0
        .get("token")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name with no arm used to run [`GRANT`]'s code and answer the
    /// caller its grants.
    #[test]
    fn an_unknown_name_is_refused_and_not_granted() {
        for name in ["std.peer.nothing", "", "grant"] {
            let refused = op_named(name).expect_err("an unknown name is refused");
            assert_eq!(refused.code, ErrorCode::Internal, "{name}");
            assert!(refused.message.contains("is not a peer op"), "{name}");
        }
        for name in OPS {
            assert_eq!(op_named(name).expect("a peer op").name(), name);
        }
    }

    #[test]
    fn both_grantee_ops_refuse_a_caller_who_is_no_grantee() {
        for name in GRANTEE_OPS {
            let refused = calling_grantee(name, "ada").expect_err("a person is refused");
            assert_eq!(refused.code, ErrorCode::NotFound, "{name}");
            assert_eq!(calling_grantee(name, "grantee:viewer").ok(), Some("viewer"));
        }
    }
}
