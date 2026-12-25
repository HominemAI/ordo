//! The console key ops (`plan-console.md` 8.2, G14) and where a console
//! key session may go. The keys, their store and sign-in by challenge
//! and signature are in sign-in (`ordo_signin::console_keys`); the facade
//! `crate::console_keys` names both halves at one path.

use std::sync::Arc;

use ordo_api::{
    BoundParams, ErrorCode, ExecError, ExecResult, FieldSpec, NotSyncable, OpCost, OpKind, OpSpec,
    ParamSpec, ParamTy, RefineTier, Syncability,
};
use ordo_identity::webauthn::b64url_decode;
use ordo_identity::{Timestamp, TokenClaims};
use ordo_signin::console_keys::{
    is_console_session, mint_id, record, ConsoleKeys, KeyRow, Reach, ADD, AUTH_ROUTES_OPEN, LIST,
    MAX_LIVE_PER_OWNER, MAX_NAME, REVOKE, TENANT_REACH_SECS,
};
use serde_json::{json, Value};

mod never_exempt;
pub use never_exempt::NEVER_EXEMPT;

/// The ops a console session may call in a tenant's own space, outside the
/// deployment's. The one list; nothing else lets a console session leave
/// the home space.
///
/// - Step 5 (`plan-console.md` 4.4): the tenant's exit and bucket ops,
///   owner-only there.
/// - Step 9 (4.7, 4.8): the tenant's links, shares and security record.
/// - Step 8 (4.5, People): the G5 reads, the groups and `callersOf`, and
///   the writes the People screen makes: invite, list and revoke
///   invitations; change a role, suspend, reinstate, remove; make and
///   delete a group, add to and take out of one; read and change the
///   access profile and a member's own access; read and set admission; a
///   tenant's recovery of a member it created, its approval, and its
///   recovery settings.
/// - Federation I8 (owner, 2026-12-24, ask 13): the tenant's list of the
///   calling spaces it let in, and turning a row on or off. The list is
///   the same at every deployment; with no grant marked `as itself` it is
///   empty.
///
/// The door still asks whether the deployment owner holds a role there
/// that may call the op: the owner role for the exit, bucket, membership
/// and admission ops, manager or owner for the rest. A tenant where the
/// owner holds no role answers nothing. Owner succession
/// (`std.space.succeedOwner`) answers in the deployment's own space, so it
/// is not listed here.
pub const TENANT_OPS_OPEN: [&str; 37] = [
    crate::exit_ops::EXPORT,
    crate::exit_ops::DELETE,
    crate::bucket_ops::ATTACH_BUCKET,
    crate::bucket_ops::DETACH_BUCKET,
    crate::people_ops::MEMBERS,
    crate::people_ops::GRANTS,
    crate::people_ops::GROUP_MEMBERS,
    crate::people_ops::CALLABLE_BY,
    crate::profile_ops::GROUPS,
    crate::platform_ops::CALLERS_OF,
    crate::invite_ops::INVITE,
    crate::member_ops::SET_ROLE,
    crate::member_ops::REMOVE,
    crate::profile_ops::ADD_TO_GROUP,
    crate::share_links::LINKS,
    crate::share_links::REVOKE_LINK,
    crate::share_ops::SHARES,
    crate::share_ops::REVOKE_SHARE,
    crate::serve::SECEVENTS_OP,
    // Step 8, session 2: the rest of People.
    crate::member_ops::SUSPEND,
    crate::member_ops::REINSTATE,
    crate::profile_ops::CREATE_GROUP,
    crate::profile_ops::DELETE_GROUP,
    crate::profile_ops::REMOVE_FROM_GROUP,
    crate::profile_ops::PROFILE,
    crate::profile_ops::SET_OP_ACCESS,
    crate::profile_ops::RESET_OP_ACCESS,
    crate::profile_ops::SET_MEMBER_ACCESS,
    crate::invite_ops::INVITATIONS,
    crate::invite_ops::REVOKE_INVITATION,
    crate::admission::ADMISSION,
    crate::admission::SET_ADMISSION,
    crate::identity_ops::RECOVER_MEMBER,
    crate::identity_ops::APPROVE_MEMBER_RECOVERY,
    crate::identity_ops::SET_RECOVERY_POLICY,
    // Federation I8: the Grantees screen.
    crate::space_grantees::GRANTEES,
    crate::space_grantees::SET_GRANTEE,
];

/// The one check of where a console key session may go: the relayed touch
/// and its logout among the `/auth/*` routes, and the door in the
/// deployment's own space. Any other token passes. The error is the reason
/// for the security record.
///
/// **One way out of the home space** (step 5): an op in
/// [`TENANT_OPS_OPEN`], in a session the owner touched for in the last
/// [`TENANT_REACH_SECS`]. The console key alone never leaves the home
/// space: a key with no touch behind it reaches no tenant.
pub fn console_may(claims: &TokenClaims, reach: Reach<'_>) -> Result<(), &'static str> {
    if !is_console_session(claims) {
        return Ok(());
    }
    match reach {
        Reach::Auth(path) if AUTH_ROUTES_OPEN.contains(&path) => Ok(()),
        Reach::Auth(_) => Err("console-session-not-for-this-route"),
        Reach::Space { space, home, .. } if home == Some(space) => Ok(()),
        Reach::Space { op, now, home, .. } if home.is_some() && TENANT_OPS_OPEN.contains(&op) => {
            let touched = claims
                .user_presence_at
                .is_some_and(|t| t.0 <= now && now - t.0 <= TENANT_REACH_SECS);
            if touched {
                Ok(())
            } else {
                Err("console-session-tenant-op-without-touch")
            }
        }
        Reach::Space { .. } => Err("console-session-outside-home-space"),
    }
}

/// The three ops' specs.
pub fn specs() -> Vec<OpSpec> {
    let text = |name: &str, max: u32, required: bool| ParamSpec {
        name: name.to_string(),
        ty: ParamTy::Text { max_len: Some(max) },
        required,
        bounds: None,
    };
    let fields = [
        "id",
        "principal",
        "name",
        "publicKey",
        "createdAt",
        "lastUsedAt",
        "revokedAt",
        "revokedBy",
    ];
    let spec = |name: &str, kind: OpKind, params: Vec<ParamSpec>| OpSpec {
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
    vec![
        spec(
            ADD,
            OpKind::Write,
            vec![
                text("publicKey", 64, true),
                text("name", MAX_NAME as u32, true),
            ],
        ),
        spec(LIST, OpKind::Read, vec![]),
        spec(REVOKE, OpKind::Write, vec![text("id", 64, true)]),
    ]
}

/// What the three ops need.
pub struct ConsoleKeyOps {
    pub keys: Arc<ConsoleKeys>,
    /// The deny list the door consults, so a revocation ends the key's
    /// sessions now rather than at their expiry. `None` ends none, and the
    /// answer says so.
    pub revocations: Option<Arc<dyn ordo_identity::session::SessionRevocations>>,
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub stream: Option<Arc<ordo_secevent::Recorder>>,
}

fn param<'a>(bound: &'a BoundParams, name: &str) -> Option<&'a str> {
    bound
        .0
        .get(name)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn refused(why: impl Into<String>) -> ExecError {
    ExecError::new(ErrorCode::TenantRefused, why)
}

impl ConsoleKeyOps {
    pub async fn execute(
        &self,
        name: &str,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        if space != self.keys.home {
            return Err(ExecError::new(
                ErrorCode::NotFound,
                "console keys are the deployment's and these ops answer only in the \
                 deployment's own space",
            ));
        }
        // With the identity service a new console key could never sign in,
        // so none is made (step 8). Listing and revoking stay, so a key
        // left from before can be seen and ended.
        if let (ADD, Some(setting)) = (name, self.keys.closed_by) {
            return Err(refused(ConsoleKeys::closed_add_message(setting)));
        }
        let now = (self.now)();
        let rows = match name {
            ADD => vec![self.add(bound, caller, now).await?],
            LIST => self
                .keys
                .store
                .list()
                .await
                .map_err(ExecError::from)?
                .iter()
                .map(KeyRow::json)
                .collect(),
            REVOKE => vec![self.revoke(bound, caller, now).await?],
            other => {
                return Err(ExecError::internal(format!(
                    "{other} is not a console key op"
                )))
            }
        };
        Ok(ExecResult {
            rows,
            next_cursor: None,
            position: None,
        })
    }

    async fn add(&self, bound: &BoundParams, caller: &str, now: u64) -> Result<Value, ExecError> {
        let public_key = param(bound, "publicKey").unwrap_or_default();
        let ok_key = b64url_decode(public_key)
            .ok()
            .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
            .is_some_and(|b| ed25519_dalek::VerifyingKey::from_bytes(&b).is_ok());
        if !ok_key {
            return Err(refused(
                "publicKey must be a 32-byte Ed25519 public key in base64url, as the console \
                 makes it",
            ));
        }
        let name = param(bound, "name").unwrap_or_default();
        if name.is_empty()
            || name.chars().count() > MAX_NAME
            || name.chars().any(|c| c.is_control())
        {
            return Err(refused(format!(
                "name must be 1 to {MAX_NAME} printable characters"
            )));
        }
        let row = KeyRow {
            id: mint_id(),
            principal: caller.to_string(),
            name: name.to_string(),
            public_key: public_key.to_string(),
            created_at: now,
            last_used_at: None,
            revoked_at: None,
            revoked_by: None,
        };
        if !self
            .keys
            .store
            .insert(&row)
            .await
            .map_err(ExecError::from)?
        {
            return Err(refused(format!(
                "this owner already holds {MAX_LIVE_PER_OWNER} live console keys, or this \
                 public key is already enrolled; revoke one with {REVOKE} first"
            )));
        }
        if let Some(s) = &self.stream {
            record(
                s,
                caller,
                ADD,
                "added",
                format!("key={} principal={caller}", row.id),
                now,
            );
        }
        Ok(row.json())
    }

    async fn revoke(
        &self,
        bound: &BoundParams,
        caller: &str,
        now: u64,
    ) -> Result<Value, ExecError> {
        let id = param(bound, "id").unwrap_or_default();
        let Some(row) = self
            .keys
            .store
            .revoke(id, caller, now)
            .await
            .map_err(ExecError::from)?
        else {
            return Err(ExecError::new(
                ErrorCode::NotFound,
                format!("no live console key has the id `{id}`; {LIST} lists them"),
            ));
        };
        let sessions = self
            .keys
            .store
            .sessions_of(&row.id, now)
            .await
            .map_err(ExecError::from)?;
        let mut ended = 0u64;
        if let Some(rev) = &self.revocations {
            for (s, until) in &sessions {
                let id = ordo_identity::session::SessionId(s.clone());
                if rev.revoke(&id, Timestamp(*until)).is_ok() {
                    ended += 1;
                }
            }
        }
        if let Some(s) = &self.stream {
            record(
                s,
                caller,
                REVOKE,
                "revoked",
                format!(
                    "key={} principal={} sessions_ended={ended}",
                    row.id, row.principal
                ),
                now,
            );
        }
        let mut out = row.json();
        out["sessionsEnded"] = json!(ended);
        out["sessionsOpen"] = json!(sessions.len() as u64 - ended);
        Ok(out)
    }
}
