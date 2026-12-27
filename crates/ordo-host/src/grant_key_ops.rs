//! `std.deployment.issueKey`, `keys` and `revokeKey`: the ops over the API
//! keys a deployment issues under its grants (`design-public-path.md` §7,
//! increment K1). The record and every rule about it are
//! `ordo_peer::grant_keys`; the facade `crate::grant_keys` names both
//! halves at one path.
//!
//! The deployment owner's, in the deployment's own space. Issuing and
//! revoking ask a reauth at the default security level
//! (`security_level::Situation::ApiKeys`), and `ORDO_STEP_UP_EXEMPT_OPS`
//! takes it off.

use std::sync::Arc;

use ordo_api::{
    BoundParams, ErrorCode, ExecError, ExecResult, FieldSpec, NotSyncable, OpCost, OpKind, OpSpec,
    ParamSpec, ParamTy, RefineTier, Syncability,
};
use ordo_exec::clock::duration_secs;
use ordo_peer::grant_keys::{
    GrantKeyError, GrantKeys, Life, Narrowing, NewKey, ISSUE, KEYS, REVOKE,
};
use ordo_signin::console_keys::MAX_NAME;
use serde_json::{json, Map, Value};

/// The three ops' specs.
pub fn specs() -> Vec<OpSpec> {
    let param = |name: &str, ty: ParamTy, required: bool| ParamSpec {
        name: name.to_string(),
        ty,
        required,
        bounds: None,
    };
    let text = |max: u32| ParamTy::Text { max_len: Some(max) };
    let listed = [
        "id",
        "name",
        "grant",
        "label",
        "credential",
        "tenant",
        "readOnly",
        "ops",
        "metadata",
        "createdBy",
        "createdAt",
        "expiresAt",
        "state",
        "revokedAt",
        "revokedBy",
    ];
    let spec = |name: &str, kind: OpKind, params: Vec<ParamSpec>, more: &[&str]| OpSpec {
        name: name.to_string(),
        version_hash: crate::platform_ops::PLATFORM_VERSION.to_string(),
        kind,
        params,
        output_fields: listed
            .iter()
            .chain(more)
            .map(|f| FieldSpec::new(*f))
            .collect(),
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
    vec![
        spec(
            ISSUE,
            OpKind::Write,
            vec![
                param("grant", text(64), true),
                param("name", text(63), true),
                param("label", text(MAX_NAME as u32), false),
                param("tenant", text(64), false),
                param("readOnly", ParamTy::Bool, false),
                // Comma-separated, as `std.space.share` takes its ops.
                param("ops", ParamTy::Text { max_len: None }, false),
                param("expires", text(16), false),
                param("metadata", ParamTy::Json, false),
            ],
            // The key, in this answer and no other.
            &["key"],
        ),
        spec(KEYS, OpKind::Read, vec![], &[]),
        spec(
            REVOKE,
            OpKind::Write,
            vec![param("key", text(64), true)],
            &[],
        ),
    ]
}

/// What the three ops need.
pub struct GrantKeyOps {
    pub keys: GrantKeys,
    /// The deployment's own space, the only one the ops answer in.
    pub home: String,
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
}

/// Refuse an `Idempotency-Key` on the issue: the replay cache keeps a
/// write's whole answer, and this one holds the secret nothing may keep.
pub fn refuse_replay(op: &str, keyed: bool) -> Result<(), ExecError> {
    if keyed && op == ISSUE {
        return Err(ExecError::new(
            ErrorCode::InvalidParam,
            format!(
                "{ISSUE} takes no `Idempotency-Key` header: the answer holds the key's secret, \
                 and the header would keep a copy of it for a retry. Nothing was issued. Fix: \
                 send the call without it; if an answer is lost, revoke that key and issue \
                 another"
            ),
        ));
    }
    Ok(())
}

fn given<'a>(bound: &'a BoundParams, name: &str) -> Option<&'a str> {
    bound
        .0
        .get(name)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// What the issuer asks for, from the op's parameters.
fn asked(bound: &BoundParams) -> Result<NewKey, ExecError> {
    let word = |name: &str| given(bound, name).unwrap_or_default().to_string();
    let life = match given(bound, "expires") {
        None => Life::Default,
        Some("0") => Life::NoEnd,
        Some(d) => Life::Secs(duration_secs(d).ok_or(GrantKeyError::BadLife)?),
    };
    // Given and blank is a list of no ops, which is refused, and never the
    // whole grant.
    let ops = bound.0.get("ops").and_then(Value::as_str).map(|list| {
        let mut ops: Vec<String> = list
            .split(',')
            .map(|o| o.trim().to_string())
            .filter(|o| !o.is_empty())
            .collect();
        ops.sort();
        ops.dedup();
        ops
    });
    let metadata = match bound.0.get("metadata") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => {
            return Err(ExecError::new(
                ErrorCode::InvalidParam,
                "`$metadata` is a JSON object, like `{\"team\": \"billing\"}`",
            ))
        }
    };
    Ok(NewKey {
        grant: word("grant"),
        name: word("name"),
        label: word("label"),
        narrowing: Narrowing {
            tenant: bound
                .0
                .get("tenant")
                .and_then(Value::as_str)
                .map(|t| t.trim().to_string()),
            read_only: bound
                .0
                .get("readOnly")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            ops,
        },
        life,
        metadata,
    })
}

impl GrantKeyOps {
    /// Run one of the three for `caller`, the principal the door proved.
    pub async fn execute(
        &self,
        name: &str,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        if space != self.home {
            // `not_found`, as every deployment op answers outside its home.
            return Err(ExecError::new(
                ErrorCode::NotFound,
                "API keys are the deployment's: these ops answer only in the deployment's own \
                 space",
            ));
        }
        let now = (self.now)();
        let rows = match name {
            ISSUE => {
                let issued = self
                    .keys
                    .issue(asked(bound)?, &self.home, caller, now)
                    .await?;
                let mut row = issued.row.json(now);
                row["key"] = json!(issued.key);
                vec![row]
            }
            KEYS => self
                .keys
                .list()
                .await?
                .iter()
                .map(|k| k.json(now))
                .collect(),
            REVOKE => {
                let id = given(bound, "key").unwrap_or_default();
                vec![self.keys.revoke(id, caller, now).await?.json(now)]
            }
            other => return Err(ExecError::internal(format!("`{other}` is not a key op"))),
        };
        Ok(ExecResult {
            position: None,
            rows,
            next_cursor: None,
        })
    }
}
