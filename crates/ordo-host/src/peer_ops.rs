//! The peer ops (`plan-federation-grants.md` 4, step G4): their specs and
//! the state they run on. Operations, so they stay in the host; what they
//! keep and check, the op names and the recorded uses, is `peer_uses`,
//! re-exported here so every `peer_ops::` path still resolves.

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
        live_capable: false,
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
    vec![
        spec(
            GRANT,
            OpKind::Read,
            vec![],
            &["consumer", "version", "release", "grants", "ops"],
        ),
        spec(
            RECORD_USE,
            OpKind::Write,
            // `ops` is a JSON array of op names; `release` the consumer's
            // Ordo release.
            vec![
                text("version", 128),
                text("ops", 128 * 1024),
                ParamSpec {
                    required: false,
                    ..text("release", 64)
                },
            ],
            &["consumer", "version", "ops", "release", "holderVersion"],
        ),
        spec(
            REGISTER_KEY,
            OpKind::Write,
            // A token for an admin of this deployment at the identity
            // service. Held for the one request and never stored.
            vec![text("token", 16 * 1024)],
            &[
                "handle",
                "consumerKey",
                "previousConsumerKey",
                "version",
                "registered",
            ],
        ),
        spec(
            ROTATE_KEY,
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
                "consumerKey",
                "previousConsumerKey",
                "version",
                "registered",
            ],
        ),
        spec(
            KEY_STATUS,
            OpKind::Read,
            vec![],
            &[
                "handle",
                "consumerKey",
                "version",
                "registered",
                "registeredAt",
                "replaces",
            ],
        ),
    ]
}

// ── the ops ───────────────────────────────────────────────────────────────

/// The state the ops run on. The runtime gives it the door and the client
/// once each is built.
pub struct PeerOps {
    /// The control database: where `$peeruses` and the versions are.
    pub pool: Pool,
    /// The deployment's own space.
    pub home: String,
    pub door: OnceLock<Arc<crate::peer_door::PeerDoor>>,
    pub client: OnceLock<Arc<PeerClient>>,
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// [`MAX_OPS_ENV`], or why its value is refused.
    pub max_ops: Result<usize, String>,
}

impl PeerOps {
    pub fn new(pool: Pool, home: &str, now: Arc<dyn Fn() -> u64 + Send + Sync>) -> Arc<PeerOps> {
        Arc::new(PeerOps {
            pool,
            home: home.to_string(),
            door: OnceLock::new(),
            client: OnceLock::new(),
            now,
            max_ops: crate::peer_client::whole_setting(
                &|k| std::env::var(k).ok(),
                MAX_OPS_ENV,
                DEFAULT_MAX_OPS,
                1,
                100_000,
            )
            .map(|n| n as usize),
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
        let row = match name {
            REGISTER_KEY => self.register_key(bound).await?,
            ROTATE_KEY => self.rotate_key(bound).await?,
            KEY_STATUS => self.key_status().await?,
            _ => {
                let consumer = caller.strip_prefix("consumer:").ok_or_else(|| {
                    ExecError::new(
                        ErrorCode::NotFound,
                        format!(
                            "`{name}` answers another Ordo deployment calling as itself, with a \
                             token from the identity service"
                        ),
                    )
                })?;
                if name == GRANT {
                    self.grant(consumer).await?
                } else {
                    self.record_use(consumer, bound).await?
                }
            }
        };
        Ok(ExecResult {
            position: None,
            rows: vec![row],
            next_cursor: None,
        })
    }

    async fn grant(&self, consumer: &str) -> Result<Value, ExecError> {
        let door = self
            .door
            .get()
            .ok_or_else(|| ExecError::internal("the door for other deployments is not wired"))?;
        let (version, grants) = door
            .grants_for(consumer)
            .await
            .map_err(|e| ExecError::new(ErrorCode::ServerBusy, e))?;
        let open: BTreeSet<&str> = grants
            .iter()
            .flat_map(|g| g.ops.iter().map(String::as_str))
            .collect();
        // Each granted op's shape, from the serving version's document.
        let doc: Value = crate::schema_apply::deployed_artifact(&self.pool)
            .await
            .and_then(|a| serde_json::from_str(&a.artifact).ok())
            .unwrap_or(Value::Null);
        let ops: Vec<Value> = doc["ops"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|o| o["op"].as_str().is_some_and(|n| open.contains(n)))
            .map(|o| json!({ "op": o["op"], "kind": o["kind"], "params": o["params"] }))
            .collect();
        Ok(json!({
            "consumer": consumer,
            "version": version,
            "release": ordo_plan::artifact::ORDO_RELEASE,
            "grants": grants.iter().map(|g| json!({
                "name": g.name,
                "provider": g.provider,
                "asItself": g.as_itself,
                "ops": g.ops,
            })).collect::<Vec<_>>(),
            "ops": ops,
        }))
    }

    async fn record_use(&self, consumer: &str, bound: &BoundParams) -> Result<Value, ExecError> {
        let text = |k: &str| {
            bound
                .0
                .get(k)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        let bad = |why: &str| ExecError::new(ErrorCode::InvalidParam, why.to_string());
        let version = text("version");
        if version.is_empty() {
            return Err(bad(
                "`version` names the consumer's version that calls the ops",
            ));
        }
        let ops: Vec<String> = serde_json::from_str(&text("ops"))
            .map_err(|_| bad("`ops` is a JSON array of op names"))?;
        let max = self
            .max_ops
            .clone()
            .map_err(|why| ExecError::new(ErrorCode::PeerRefused, why))?;
        if ops.len() > max {
            return Err(bad(&format!(
                "`ops` holds {} op names, and this deployment records at most {max} \
                 ({MAX_OPS_ENV}). Fix: raise {MAX_OPS_ENV} on this deployment",
                ops.len()
            )));
        }
        if ops
            .iter()
            .any(|o| o.is_empty() || o.len() > 128 || o.contains(char::is_whitespace))
        {
            return Err(bad(
                "`ops` holds op names, each at most 128 characters with no space",
            ));
        }
        let release = Some(text("release")).filter(|r| !r.is_empty());
        let used = RecordedUse {
            consumer: consumer.to_string(),
            version: version.clone(),
            ops: ops.clone(),
            release: release.clone(),
            recorded_at: (self.now)(),
        };
        record(&self.pool, &used)
            .await
            .map_err(|e| ExecError::new(ErrorCode::ServerBusy, e.to_string()))?;
        let serving = crate::schema_apply::deployed_artifact(&self.pool)
            .await
            .map(|a| a.version)
            .unwrap_or_default();
        Ok(json!({
            "consumer": consumer, "version": version, "ops": ops,
            "release": ordo_plan::artifact::ORDO_RELEASE, "holderVersion": serving,
        }))
    }

    fn key_client(&self) -> Result<&Arc<PeerClient>, ExecError> {
        self.client.get().ok_or_else(|| {
            PeerClientError::Setting {
                setting: crate::identity_keys::URL_ENV.into(),
                why: "is unset, or the consumer key could not be derived, so this deployment \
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
            "consumerKey": state.public,
            "version": state.version,
            "registered": state.registered,
            "registeredAt": state.registered_at,
            "replaces": state.replaces,
        }))
    }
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
