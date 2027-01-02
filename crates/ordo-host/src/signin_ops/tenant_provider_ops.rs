//! Tenant-owned sign-in providers in the host: the four platform ops
//! ([`ADD`], [`UPDATE`], [`RETIRE`], [`LIST`]), and [`TenantConnections`],
//! which finds a tenant's database through its members and wires the
//! arrival. The settings, the rows, the sealed secret, the building of a
//! provider and the originating-admin check are in sign-in
//! (`ordo_signin::tenant_providers`); the facade `crate::tenant_providers`
//! names both halves at one path.
//!
//! Each `begin` and callback reads the row, so a retired connection stops
//! new sign-ins on the next request, on every replica. The routes are
//! `crate::auth::tenant`'s.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ordo_api::{
    BoundParams, ErrorCode, ExecError, ExecResult, FieldSpec, NotSyncable, OpCost, OpKind, OpSpec,
    ParamSpec, ParamTy, RefineTier, Syncability,
};
use ordo_crypto::KeyProvider;
use ordo_exec::{Pool, TxConn};
use ordo_identity::oauth2::valid_connection_name;
use ordo_identity::oidc::TransportFactory;
use ordo_identity::{AuthenticatorId, CeremonyStore, DirectoryStore};
use ordo_signin::tenant_providers::{
    list, no_originating_admin, off, refused, Kind, Resolved, Row, Settings,
    TenantProviderResolver, Without, ADD, DEFAULT_LOCK_WAIT_MS, LIST, RETIRE, UPDATE,
};
use serde_json::{json, Map, Value};

use crate::member_ops::{MemberOps, ROLES};
use crate::platform_ops::PLATFORM_VERSION;

ordo_api::op_enum! {
    /// The four ops, in the order of their specs.
    enum ProviderOp {
        Add => ADD,
        Update => UPDATE,
        Retire => RETIRE,
        List => LIST,
    }
}

/// The tenants' own connections, as the host serves them.
pub struct TenantConnections {
    /// `ORDO_AUTH_TENANT_PROVIDERS`.
    pub enabled: bool,
    /// Which database a tenant's rows are in, and its members.
    pub members: Arc<MemberOps>,
    /// The rows, the sealed secrets, the built providers and the
    /// originating-admin check.
    pub resolver: TenantProviderResolver,
    /// The deployment's own space, where these ops are refused.
    pub home: String,
    /// The admission the arrival runs through.
    pub admission: Option<Arc<crate::admission::Admission>>,
    /// `ORDO_AUTH_TENANT_LOCK_WAIT_MS`: how long a guarded change waits for
    /// its tenant's lock.
    pub lock_wait_ms: u64,
}

impl TenantConnections {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        enabled: bool,
        members: Arc<MemberOps>,
        directory: Arc<dyn DirectoryStore>,
        keys: Arc<dyn KeyProvider>,
        ceremonies: Arc<dyn CeremonyStore>,
        transports: Arc<dyn TransportFactory>,
        public_url: &str,
        returns: ordo_identity::origin::OriginList,
        home: &str,
    ) -> TenantConnections {
        TenantConnections {
            enabled,
            members,
            resolver: TenantProviderResolver::new(
                keys, directory, ceremonies, transports, public_url, returns,
            ),
            home: home.to_string(),
            admission: None,
            lock_wait_ms: DEFAULT_LOCK_WAIT_MS,
        }
    }

    /// Give a tenant's connections the deployment's OIDC layer.
    pub fn with_oidc_defaults(mut self, oidc: crate::oidc::OidcDefaults) -> Self {
        self.resolver.oidc = oidc;
        self
    }

    /// Set [`TenantConnections::lock_wait_ms`].
    pub fn with_lock_wait_ms(mut self, ms: u64) -> Self {
        self.lock_wait_ms = ms;
        self
    }

    pub fn with_admission(mut self, admission: Arc<crate::admission::Admission>) -> Self {
        self.admission = Some(admission);
        self
    }

    /// The address to register at the provider:
    /// `<ORDO_PUBLIC_URL>/auth/callback/t/<tenant>/<name>`.
    pub fn callback_url(&self, space: &str, name: &str) -> String {
        self.resolver.callback_url(space, name)
    }

    /// `space`'s database, with the table made.
    async fn pool(&self, space: &str) -> Result<Pool, ExecError> {
        let pool = self.members.pool_of(space).await?;
        self.resolver.store.ensure(&pool, space).await?;
        Ok(pool)
    }

    async fn rows(&self, space: &str, name: Option<&str>) -> Result<Vec<Row>, ExecError> {
        let pool = self.pool(space).await?;
        self.resolver.store.rows(&pool, space, name).await
    }

    /// The active connection `name` of tenant `space`, built. `Ok(None)` for
    /// a tenant or a name that has none, and for a retired one. Read from the
    /// tenant's database on every call; built again only when its revision
    /// or key changed.
    pub async fn resolve(
        &self,
        space: &str,
        name: &str,
    ) -> Result<Option<Resolved>, ordo_identity::StoreFault> {
        if !self.enabled
            || space == self.home
            || !ordo_api::well_formed_space(space)
            || !valid_connection_name(name)
        {
            return Ok(None);
        }
        let rows = self
            .rows(space, Some(name))
            .await
            .map_err(crate::auth::store_failure::exec_fault)?;
        let Some(row) = rows.into_iter().find(|r| r.state == "active") else {
            return Ok(None);
        };
        self.resolver.resolve_row(space, name, row).map(Some)
    }

    /// The tenant's active connections, as a sign-in page shows them:
    /// `(name, kind)` by name. **Empty for every tenant that has none**,
    /// including one that does not exist, the home space, a badly formed
    /// name and a database that cannot be read, so the answer does not
    /// tell a name that exists from one that does not. Never a secret, a
    /// client id or an issuer.
    pub async fn public_list(&self, space: &str) -> Vec<(String, Kind)> {
        if !self.enabled || space == self.home || !ordo_api::well_formed_space(space) {
            return Vec::new();
        }
        match self.rows(space, None).await {
            Ok(rows) => rows
                .into_iter()
                .filter(|r| r.state == "active")
                .map(|r| (r.name, r.settings.kind))
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    // ── the originating admin ────────────────────────────────────────────

    /// Is `id` a sign-in through one of `space`'s own connections?
    pub fn tenant_owned(id: &AuthenticatorId, space: &str) -> bool {
        TenantProviderResolver::tenant_owned(id, space)
    }

    /// Take `space`'s lock: a transaction holding an advisory lock in the
    /// tenant's own database, so every replica sees it
    /// ([`TenantProviderResolver::lock_on`]).
    ///
    /// The wait is [`TenantConnections::lock_wait_ms`] of wall-clock time,
    /// measured from the call.
    pub async fn lock(&self, space: &str) -> Result<TxConn, ExecError> {
        let deadline = Instant::now() + Duration::from_millis(self.lock_wait_ms);
        // The table first, on its own connection, before the lock is held.
        let pool = self.pool(space).await?;
        TenantProviderResolver::lock_on(&pool, space, deadline, self.lock_wait_ms).await
    }

    /// Let go of locks [`TenantConnections::lock`] took.
    pub async fn release(held: Vec<TxConn>) {
        TenantProviderResolver::release(held).await
    }

    /// Run `write` only if, after it, `space` keeps an owner who signs in
    /// without its own providers (`plan-tenant-providers.md` §8). The check
    /// and the write happen under the tenant's lock, so two changes at the
    /// same moment are taken one after the other: the second is checked
    /// against what the first did.
    pub async fn guarded<T, F, Fut>(
        &self,
        space: &str,
        without: Without<'_>,
        force: bool,
        write: F,
    ) -> Result<T, ExecError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, ExecError>>,
    {
        let tx = self.lock(space).await?;
        match self.resolver.keeps_on(&tx, space, without, force).await {
            Ok(true) => {}
            Ok(false) => {
                let _ = tx.rollback().await;
                return Err(no_originating_admin());
            }
            Err(e) => {
                let _ = tx.rollback().await;
                return Err(e);
            }
        }
        let out = write().await;
        let _ = tx.commit().await;
        out
    }

    /// Lock `space` and check it keeps its originating admin after
    /// `without`. The lock is the caller's to [`TenantConnections::release`]
    /// once its write is done. `Ok(None)` when it would not keep one.
    pub async fn hold_if_kept(
        &self,
        space: &str,
        without: Without<'_>,
    ) -> Result<Option<TxConn>, ExecError> {
        let tx = self.lock(space).await?;
        match self.resolver.keeps_on(&tx, space, without, false).await {
            Ok(true) => Ok(Some(tx)),
            Ok(false) => {
                let _ = tx.rollback().await;
                Ok(None)
            }
            Err(e) => {
                let _ = tx.rollback().await;
                Err(e)
            }
        }
    }

    /// What a membership command takes away, when it can take away an
    /// owner. `None` for one that cannot.
    pub fn member_change<'a>(op: &str, bound: &'a BoundParams) -> Option<Without<'a>> {
        use crate::member_ops::{REMOVE, SET_ROLE, SUSPEND};
        let text = |n: &str| bound.0.get(n).and_then(Value::as_str).map(str::trim);
        let member = text("member")?;
        (op == REMOVE || op == SUSPEND || (op == SET_ROLE && text("role") != Some("owner")))
            .then_some(Without::Member(member))
    }

    // ── the arrival ──────────────────────────────────────────────────────

    /// A person signed in through `resolved`: admit them to its tenant at
    /// its role, under the deployment's ceiling. The words `/auth/complete`
    /// answers.
    pub async fn arrive(&self, principal: &str, resolved: &Resolved) -> &'static str {
        use crate::admission::Outcome;
        let Some(admission) = &self.admission else {
            return "refused";
        };
        match admission
            .admit_by_connection(principal, &resolved.space, &resolved.role)
            .await
        {
            Ok(Outcome::Admitted { .. }) => "admitted",
            Ok(Outcome::AlreadyMember { .. }) => "already-member",
            _ => "refused",
        }
    }

    // ── the ops ──────────────────────────────────────────────────────────

    /// Run one of the four ops.
    pub async fn execute(
        &self,
        op: &str,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        if !self.enabled {
            return Err(off());
        }
        if space == self.home {
            return Err(refused(
                "the deployment's own space signs in through the app developer's settings, not \
                 through a tenant's connection",
            )
            .with_deployment_note("They are ORDO_AUTH_METHODS and ORDO_AUTH_<NAME>_*"));
        }
        let op = ProviderOp::named(op)
            .ok_or_else(|| ExecError::internal(format!("`{op}` is not a tenant connection op")))?;
        match op {
            ProviderOp::Add => self.add(space, bound, caller).await,
            ProviderOp::Update => self.update(space, bound, caller).await,
            ProviderOp::Retire => self.retire(space, bound, caller).await,
            ProviderOp::List => self.list(space).await,
        }
    }

    fn answer_row(&self, space: &str, r: &Row) -> Value {
        let mut v = r.settings.to_json();
        v["name"] = json!(r.name);
        v["key"] = json!(r.key);
        v["state"] = json!(r.state);
        v["secret"] = json!("set");
        v["callback"] = json!(self.callback_url(space, &r.name));
        v
    }

    fn one(&self, space: &str, r: &Row, outcome: &str) -> ExecResult {
        let mut v = self.answer_row(space, r);
        v["outcome"] = json!(outcome);
        ExecResult {
            position: None,
            rows: vec![v],
            next_cursor: None,
        }
    }

    async fn add(
        &self,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        let p = &bound.0;
        let name = text(p, "name").ok_or_else(|| refused("`name` is required"))?;
        if !valid_connection_name(&name) {
            return Err(refused(
                "`name` is 1 to 32 of a-z, 0-9 and -: what a page passes to /auth/begin",
            ));
        }
        let kind = Kind::parse(&text(p, "kind").unwrap_or_default())
            .ok_or_else(|| refused("`kind` is `oidc` or `oauth2`"))?;
        let secret =
            text(p, "clientSecret").ok_or_else(|| refused("`clientSecret` is required"))?;
        let settings = Settings {
            kind,
            issuer: text(p, "issuer"),
            authorize_url: text(p, "authorizeUrl"),
            token_url: text(p, "tokenUrl"),
            jwks_url: text(p, "jwksUrl"),
            userinfo_url: text(p, "userinfoUrl"),
            client_id: text(p, "clientId").ok_or_else(|| refused("`clientId` is required"))?,
            scope: text(p, "scope").unwrap_or_else(|| match kind {
                Kind::Oidc => "openid email profile".into(),
                Kind::OAuth2 => String::new(),
            }),
            display_claims: text(p, "displayClaims")
                .map(|t| list(&t))
                .unwrap_or_else(|| vec!["name".into(), "preferred_username".into()]),
            avatar_claim: text(p, "avatarClaim"),
            use_email: p.get("useEmail").and_then(Value::as_bool).unwrap_or(true),
            subject_claim: text(p, "subjectClaim").unwrap_or_else(|| "sub".into()),
            email_claim: text(p, "emailClaim"),
            email_verified_claim: text(p, "emailVerifiedClaim"),
            role: role_of(p)?.unwrap_or_else(|| crate::admission::DEFAULT_ROLE.into()),
        };
        self.resolver
            .check(space, &name, &settings)
            .map_err(refused)?;
        // One owner stays able to sign in without the tenant's providers,
        // checked under the tenant's lock with the insert.
        self.guarded(space, Without::Nothing, true, || {
            self.insert(space, &name, kind, &settings, &secret, caller)
        })
        .await
    }

    async fn insert(
        &self,
        space: &str,
        name: &str,
        kind: Kind,
        settings: &Settings,
        secret: &str,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        let pool = self.pool(space).await?;
        let row = self
            .resolver
            .store
            .insert(
                &pool,
                space,
                name,
                kind,
                settings,
                secret,
                caller,
                self.members.at(),
            )
            .await?;
        self.members.note(
            space,
            caller,
            "connection-added",
            format!(
                "name={name} key={} kind={} role={}",
                row.key,
                kind.as_str(),
                row.settings.role,
            ),
        );
        Ok(self.one(space, &row, "added"))
    }

    async fn active_row(&self, space: &str, bound: &BoundParams) -> Result<Row, ExecError> {
        let name = text(&bound.0, "name").ok_or_else(|| refused("`name` is required"))?;
        self.rows(space, Some(&name))
            .await?
            .into_iter()
            .find(|r| r.state == "active")
            .ok_or_else(|| {
                ExecError::new(
                    ErrorCode::NotFound,
                    format!("this tenant has no active connection `{name}`"),
                )
            })
    }

    async fn update(
        &self,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        let p = &bound.0;
        let row = self.active_row(space, bound).await?;
        for fixed in ["kind", "issuer"] {
            if let Some(v) = text(p, fixed) {
                let same = match fixed {
                    "kind" => v == row.settings.kind.as_str(),
                    _ => row.settings.issuer.as_deref() == Some(v.as_str()),
                };
                if !same {
                    return Err(refused(format!(
                        "`{fixed}` cannot change: a subject id is unique only within its issuer, \
                         so people would sign in as somebody else. Add a new connection with \
                         {ADD} and retire this one"
                    )));
                }
            }
        }
        let mut s = row.settings.clone();
        let set = |field: &mut Option<String>, k: &str| {
            if let Some(v) = p.get(k).and_then(Value::as_str) {
                let v = v.trim();
                *field = (!v.is_empty()).then(|| v.to_string());
            }
        };
        set(&mut s.authorize_url, "authorizeUrl");
        set(&mut s.token_url, "tokenUrl");
        set(&mut s.jwks_url, "jwksUrl");
        set(&mut s.userinfo_url, "userinfoUrl");
        set(&mut s.avatar_claim, "avatarClaim");
        set(&mut s.email_claim, "emailClaim");
        set(&mut s.email_verified_claim, "emailVerifiedClaim");
        if let Some(v) = text(p, "clientId") {
            s.client_id = v;
        }
        if let Some(v) = text(p, "scope") {
            s.scope = v;
        }
        if let Some(v) = text(p, "displayClaims") {
            s.display_claims = list(&v);
        }
        if let Some(v) = text(p, "subjectClaim") {
            s.subject_claim = v;
        }
        if let Some(v) = p.get("useEmail").and_then(Value::as_bool) {
            s.use_email = v;
        }
        if let Some(r) = role_of(p)? {
            s.role = r;
        }
        self.resolver.check(space, &row.name, &s).map_err(refused)?;
        let secret = match text(p, "clientSecret") {
            Some(plain) => self.resolver.store.seal(space, &row.key, &plain)?,
            None => row.secret.clone(),
        };
        let pool = self.pool(space).await?;
        let done = self
            .resolver
            .store
            .rewrite(&pool, space, &row, &s, &secret, caller, self.members.at())
            .await?;
        if !done {
            return Err(ExecError::new(
                ErrorCode::NotFound,
                format!("this tenant has no active connection `{}`", row.name),
            ));
        }
        self.members.note(
            space,
            caller,
            "connection-updated",
            format!(
                "name={} key={} secret_replaced={}",
                row.name,
                row.key,
                text(p, "clientSecret").is_some()
            ),
        );
        let fresh = Row {
            settings: s,
            rev: row.rev + 1,
            ..row
        };
        Ok(self.one(space, &fresh, "updated"))
    }

    async fn retire(
        &self,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        let row = self.active_row(space, bound).await?;
        let pool = self.pool(space).await?;
        self.resolver
            .store
            .retire(&pool, space, &row, caller, self.members.at())
            .await?;
        self.resolver.forget(space, &row.name);
        self.members.note(
            space,
            caller,
            "connection-retired",
            format!("name={} key={}", row.name, row.key),
        );
        let gone = Row {
            state: "retired".into(),
            rev: row.rev + 1,
            ..row
        };
        Ok(self.one(space, &gone, "retired"))
    }

    async fn list(&self, space: &str) -> Result<ExecResult, ExecError> {
        let rows = self.rows(space, None).await?;
        Ok(ExecResult {
            position: None,
            rows: rows.iter().map(|r| self.answer_row(space, r)).collect(),
            next_cursor: None,
        })
    }
}

fn text(p: &Map<String, Value>, k: &str) -> Option<String> {
    p.get(k)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn role_of(p: &Map<String, Value>) -> Result<Option<String>, ExecError> {
    match text(p, "role") {
        None => Ok(None),
        Some(r) if ROLES.contains(&r.as_str()) => Ok(Some(r)),
        Some(_) => Err(refused(
            "`role` is the role a newcomer is admitted at: owner, manager, editor or viewer",
        )),
    }
}

/// The specs of this module's ops.
pub fn specs() -> Vec<OpSpec> {
    let param = |name: &str, ty: ParamTy, required: bool| ParamSpec {
        name: name.to_string(),
        ty,
        required,
        bounds: None,
    };
    let text = |name: &str, max: u32, required: bool| {
        param(name, ParamTy::Text { max_len: Some(max) }, required)
    };
    let out: Vec<FieldSpec> = [
        "name",
        "key",
        "kind",
        "state",
        "issuer",
        "authorizeUrl",
        "tokenUrl",
        "jwksUrl",
        "userinfoUrl",
        "clientId",
        "secret",
        "scope",
        "displayClaims",
        "avatarClaim",
        "useEmail",
        "subjectClaim",
        "emailClaim",
        "emailVerifiedClaim",
        "role",
        "callback",
        "outcome",
    ]
    .iter()
    .map(|f| FieldSpec::new(*f))
    .collect();
    let spec = |name: &str, kind: OpKind, params: Vec<ParamSpec>| OpSpec {
        name: name.to_string(),
        version_hash: PLATFORM_VERSION.to_string(),
        sync: if kind == OpKind::Read {
            Syncability::NotSyncable(NotSyncable::NoAnchor)
        } else {
            Syncability::NotSyncable(NotSyncable::NotARead)
        },
        kind,
        params,
        output_fields: out.clone(),
        live_capable: false,
        reads_external: false,
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    };
    let settings = |name_required: bool, kind_required: bool, secret_required: bool| {
        vec![
            text("name", 32, name_required),
            text("kind", 8, kind_required),
            text("issuer", 2048, false),
            text("authorizeUrl", 2048, false),
            text("tokenUrl", 2048, false),
            text("jwksUrl", 2048, false),
            text("userinfoUrl", 2048, false),
            text("clientId", 1024, kind_required),
            text("clientSecret", 4096, secret_required),
            text("scope", 1024, false),
            text("displayClaims", 512, false),
            text("avatarClaim", 128, false),
            param("useEmail", ParamTy::Bool, false),
            text("subjectClaim", 128, false),
            text("emailClaim", 128, false),
            text("emailVerifiedClaim", 128, false),
            text("role", 32, false),
        ]
    };
    ProviderOp::ALL
        .into_iter()
        .map(|op| match op {
            ProviderOp::Add => spec(op.name(), OpKind::Write, settings(true, true, true)),
            ProviderOp::Update => spec(op.name(), OpKind::Write, settings(true, false, false)),
            ProviderOp::Retire => spec(op.name(), OpKind::Write, vec![text("name", 32, true)]),
            ProviderOp::List => spec(op.name(), OpKind::Read, Vec::new()),
        })
        .collect()
}
