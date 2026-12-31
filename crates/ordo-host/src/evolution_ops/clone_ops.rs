//! **The clone ops** (`plan-versions.md` §3.4): the clone in, which reads
//! a masked, sealed tenant from another deployment, makes a tenant here and
//! lands its version through the promotion gate, and the door's clone ops.
//! What a clone is (its settings, keys, masking, the clone out and the
//! `$clones` registry) is `ordo_evolution::clones`.

use std::collections::BTreeMap;
use std::sync::Arc;

use base64::Engine as _;
use ordo_api::{
    BoundParams, ExecError, ExecResult, FieldSpec, NotSyncable, OpCost, OpKind, OpSpec, ParamSpec,
    ParamTy, RefineTier, Syncability,
};
use ordo_crypto::recipient::RecipientError;
use ordo_crypto::{KeyProvider, SpaceId};
use ordo_exec::route::PoolResolver;
use ordo_exec::{sql_lit, Pool};
use serde_json::{json, Value};

use crate::environments::Environments;
use crate::step_door::{StepDoor, StepDoorError};
use ordo_evolution::clones::{
    aad, clone_out, clones, default_name, ensure_clones, find_tenant, own_key, reason_of,
    set_recipient, set_setting, settings, version_refusal, CloneAccess, CloneOut, CloneRecord,
    CloneRefusal, MaskReport, CLONES, CLONE_IN, CLONE_KEY, CLONE_OUT, CLONE_PRINCIPAL_PREFIX,
    FORMAT, MASKED_DATE, SET_CLONE_KEY, SET_CLONE_SETTING, SINKS,
};

fn unpack(bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, CloneRefusal> {
    let b64 = base64::engine::general_purpose::STANDARD;
    let v: Value = serde_json::from_slice(bytes)
        .map_err(|e| CloneRefusal::Bundle(format!("it is not a clone: {e}")))?;
    if v["format"].as_str() != Some(FORMAT) {
        return Err(CloneRefusal::Bundle(format!("it is not `{FORMAT}`")));
    }
    let mut out = BTreeMap::new();
    for (k, val) in v["members"].as_object().into_iter().flatten() {
        let text = val
            .as_str()
            .ok_or_else(|| CloneRefusal::Bundle(format!("`{k}` is not base64")))?;
        let bytes = b64
            .decode(text)
            .map_err(|_| CloneRefusal::Bundle(format!("`{k}` is not base64")))?;
        out.insert(k.clone(), bytes);
    }
    Ok(out)
}

// ── staging: the clone in ────────────────────────────────────────────────

/// What a clone into this deployment asks for.
pub struct CloneInRequest<'a> {
    /// The environment the tenant is cloned from. `production` by default.
    pub from: &'a str,
    /// The tenant there, by id or name.
    pub tenant: &'a str,
    /// The person's own token for that environment, from the same sign-in.
    /// Sent there once, never stored.
    pub token: &'a str,
    /// The new tenant's name here. [`default_name`] when left out.
    pub name: Option<&'a str>,
    pub reason: &'a str,
    /// This deployment's client for other deployments' doors, when it has
    /// one: a version that comes down with the clone has its `peer` blocks
    /// checked through it, as a promotion does.
    pub peers: Option<&'a crate::peer_client::PeerClient>,
}

/// What a clone into this deployment did.
#[derive(Debug, Clone)]
pub struct Cloned {
    pub record: CloneRecord,
    pub report: MaskReport,
    pub not_cloned: Vec<String>,
    /// The version that came down with the clone, when staging did not
    /// hold it. Stored, not activated, recorded in `$promotions` as a
    /// clone.
    pub arrived: Option<String>,
    /// Where the clone's rows are in staging.
    pub database: Storage,
    /// Production keeps the tenant's files in a bucket of its own. Files are
    /// never cloned; the clone's new files go to staging's file store.
    pub own_bucket: bool,
}

/// Where a clone's rows are in staging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Storage {
    /// Production's tenant shares its deployment's database, and so does
    /// the clone.
    Shared,
    /// A database of its own on staging's tenant cluster, by its label.
    Own(String),
    /// Production's tenant has a database of its own, and this server was
    /// assembled with no tenant databases to give: the clone shares
    /// staging's.
    NotGiven,
}

impl Storage {
    pub fn to_json(&self) -> Value {
        match self {
            Storage::Shared => json!({ "database": "shared" }),
            Storage::Own(label) => json!({ "database": "own", "label": label }),
            Storage::NotGiven => json!({
                "database": "shared",
                "note": "production's tenant has a database of its own, and this server gives \
                         no tenant a database of its own",
            }),
        }
    }
}

/// The stored version here whose source identity is `source_id`.
async fn version_here(pool: &Pool, source_id: &str) -> Result<Option<String>, CloneRefusal> {
    let versions = crate::versions::Versions::on(pool);
    versions.ensure().await.map_err(version_refusal)?;
    for (name, _, _) in versions.stored().await.map_err(version_refusal)? {
        let id = versions
            .identity(&name)
            .await
            .map_err(version_refusal)?
            .map(|(_, id)| id)
            .unwrap_or_default();
        if !source_id.is_empty() && id == source_id {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

fn check_tenant_name(name: &str) -> Result<String, CloneRefusal> {
    let name = name.trim();
    let n = name.chars().count();
    if n == 0 || n > 128 || name.chars().any(char::is_control) {
        return Err(CloneRefusal::Input(format!(
            "`{name}` is not a tenant name: 1 to 128 characters, none of them control \
             characters. `--name <name>`"
        )));
    }
    Ok(name.to_string())
}

/// **Clone a tenant from another deployment into a new tenant here.**
///
/// Reads the clone from `req.from`'s door as `actor`, with `req.token`.
/// The other deployment masks and seals it; this one opens it, makes a new
/// tenant pinned to the clone's version, writes its members with no sign-in
/// link, and imports the rows under its own keys. Recorded in `$clones`.
#[allow(clippy::too_many_arguments)]
pub async fn clone_in(
    pool: &Pool,
    pools: &dyn PoolResolver,
    keys: &Arc<dyn KeyProvider>,
    home: &str,
    tenants: Option<&crate::tenant_ops::TenantOps>,
    req: CloneInRequest<'_>,
    actor: &str,
    at: u64,
) -> Result<Cloned, CloneRefusal> {
    let reason = reason_of(req.reason)?;
    let envs = Environments::on(pool);
    let own = envs.own().await?;
    let from_env = if req.from.trim().is_empty() {
        crate::environments::DEFAULT_OWN
    } else {
        req.from.trim()
    };
    let from = envs.require(from_env).await?;
    if from.own {
        return Err(CloneRefusal::OwnEnv { env: from.name });
    }
    let Some(door) = from.door.clone() else {
        return Err(CloneRefusal::NoDoor { env: from.name });
    };
    let name = match req.name {
        Some(n) if !n.trim().is_empty() => Some(check_tenant_name(n)?),
        _ => None,
    };
    let source = |error: StepDoorError| match error.too_large() {
        Some(max) if max >= 1024 * 1024 => CloneRefusal::TooLarge {
            env: from.name.clone(),
            max_mib: (max / (1024 * 1024)) as u64,
        },
        _ => CloneRefusal::Source {
            env: from.name.clone(),
            error,
        },
    };
    let max_mib = settings(pool).await?.max_size_mib;
    let client =
        StepDoor::parse(&door.address, crate::step_door::plain_http_allowed()).map_err(source)?;
    let row = client
        .clone_out(
            &door.space,
            req.token,
            req.tenant,
            &own.name,
            max_mib as usize * 1024 * 1024,
        )
        .await
        .map_err(source)?;
    let out = CloneOut::from_json(&row).map_err(|why| {
        source(StepDoorError::Answer {
            address: door.address.clone(),
            why: format!("a clone that cannot be read: {why}"),
        })
    })?;
    if out.env != from.name {
        return Err(CloneRefusal::WrongSource {
            given: out.env,
            expected: from.name,
        });
    }
    if out.read_by != actor {
        return Err(CloneRefusal::NotSamePerson {
            env: from.name,
            there: out.read_by,
            here: actor.to_string(),
        });
    }
    // A version staging does not hold comes down with the clone, through
    // the promotion gate, read from production as the same person, and is
    // recorded as a clone (`promotion::arrive_with_clone`).
    let mut arrived = None;
    let local = match version_here(pool, &out.source_id).await? {
        Some(local) => local,
        None => {
            let p = crate::promotion_ops::arrive_with_clone(
                pool,
                pools,
                &from,
                &out.version,
                &crate::promotion::SourceCredential::Person {
                    token: req.token.to_string(),
                },
                &format!("with the clone of {}: {reason}", out.tenant),
                req.peers,
                actor,
                at,
            )
            .await
            .map_err(|e| CloneRefusal::Version {
                version: out.version.clone(),
                from: from.name.clone(),
                refusal: Box::new(e),
            })?;
            let Some(local) = version_here(pool, &out.source_id).await? else {
                return Err(CloneRefusal::Data(format!(
                    "{} arrived from `{}` and is not stored here under source {}",
                    out.version, from.name, out.source_id
                )));
            };
            arrived = Some(p.report.version.clone());
            local
        }
    };
    let secret = own_key(pool, keys.as_ref(), home, at).await?;
    let plain = secret
        .open(&out.sealed, &aad(&out.tenant, &out.source_id, &own.name))
        .map_err(|e: RecipientError| CloneRefusal::Bundle(e.to_string()))?;
    let mut members = unpack(&plain)?;

    let versions = crate::versions::Versions::on(pool);
    let artifact = versions
        .get(&local)
        .await
        .map_err(version_refusal)?
        .ok_or_else(|| CloneRefusal::Data(format!("{local} is not stored")))?;
    // The version's name here: the identity is the same, checked above.
    let mut manifest: Value = members
        .get("manifest.json")
        .and_then(|b| serde_json::from_slice(b).ok())
        .ok_or_else(|| CloneRefusal::Bundle("it has no manifest".to_string()))?;
    manifest["artifact"]["version"] = json!(local);
    members.insert(
        "manifest.json".to_string(),
        serde_json::to_vec_pretty(&manifest).expect("JSON"),
    );

    let id = crate::tenants::mint_space_id();
    let tenant_name = name.unwrap_or_else(|| default_name(&id));
    crate::tenants::ensure_table(pool).await?;
    crate::tenants::reserve(pool, &id, &tenant_name, actor, at, None).await?;
    // **Its own database, when production's tenant has one** (§3.4): made
    // on staging's own tenant cluster with staging's credential, as a new
    // tenant here gets one. Production's database is never named.
    let database = match (out.own_database, tenants) {
        (false, _) => Ok(Storage::Shared),
        (true, Some(t)) if t.gives_databases() => t
            .clone_database(&id)
            .await
            .map(Storage::Own)
            .map_err(|why| {
                // A busy store refuses nothing: the clone is asked again.
                if why.is_busy() {
                    return CloneRefusal::Store(ordo_exec::pool_of(&why));
                }
                CloneRefusal::Data(format!("the clone's own database could not be made: {why}"))
            }),
        (true, _) => Ok(Storage::NotGiven),
    };
    let landed = match database {
        Ok(database) => land(
            pool,
            pools,
            keys,
            &id,
            &local,
            &artifact,
            &members,
            matches!(database, Storage::Own(_)),
            actor,
            at,
        )
        .await
        .map(|r| (r, database)),
        Err(e) => Err(e),
    };
    match landed {
        Ok(((opens_as, rows), database)) => {
            let record = CloneRecord {
                space: id,
                name: tenant_name,
                from_env: from.name,
                from_tenant: out.tenant,
                version: local,
                source_id: out.source_id,
                opens_as,
                rows,
                actor: actor.to_string(),
                reason,
                at,
            };
            ensure_clones(pool).await?;
            pool.rows(&format!(
                "INSERT INTO \"$clones\" (\"space\", \"name\", \"from_env\", \"from_tenant\", \
                 \"version\", \"source_id\", \"opens_as\", \"rows\", \"actor\", \
                 \"reason\", \"at\") VALUES ({}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {})",
                sql_lit(&record.space),
                sql_lit(&record.name),
                sql_lit(&record.from_env),
                sql_lit(&record.from_tenant),
                sql_lit(&record.version),
                sql_lit(&record.source_id),
                sql_lit(&record.opens_as),
                record.rows,
                sql_lit(&record.actor),
                sql_lit(&record.reason),
                record.at
            ))
            .await?;
            Ok(Cloned {
                record,
                report: out.report,
                not_cloned: out.not_cloned,
                arrived,
                database,
                own_bucket: out.own_bucket,
            })
        }
        Err(e) => {
            let _ = crate::tenants::fail(pool, &id, &format!("clone: {e}"), at).await;
            Err(e)
        }
    }
}

/// The new tenant's custody, members, pin and rows. Answers the member a
/// staging admin opens it as, and the rows imported.
#[allow(clippy::too_many_arguments)]
async fn land(
    pool: &Pool,
    pools: &dyn PoolResolver,
    keys: &Arc<dyn KeyProvider>,
    id: &str,
    version: &str,
    artifact: &crate::versions::Artifact,
    members: &BTreeMap<String, Vec<u8>>,
    custody_made: bool,
    actor: &str,
    at: u64,
) -> Result<(String, u64), CloneRefusal> {
    let sid = SpaceId(id.to_string());
    // An own database's provisioning minted custody with it.
    if !custody_made {
        keys.create_space(&sid)
            .map_err(|e| CloneRefusal::Custody(e.to_string()))?;
    }
    let space_pool = pools
        .resolve(&sid)
        .await
        .map_err(|e| CloneRefusal::Data(format!("the new tenant's database: {e}")))?;

    // **The clone's database holds its version's schema** before a row is
    // written. A database of its own was made empty, or on whatever this
    // deployment serves, so it is brought to the clone's version as a
    // tenant's database is. The deployment's shared database is never
    // changed here (the promotion gate is what applies a version to it),
    // so one that lacks the version's tables is refused, naming the fix.
    let mut program = crate::schema_apply::Program::compile(&artifact.source)
        .map_err(|e| CloneRefusal::Data(format!("{version} does not compile here: {e}")))?;
    program.version = version.to_string();
    if custody_made {
        crate::schema_apply::bring_forward_from(&space_pool, Some(pool), &program, actor, CLONE_IN)
            .await
            .map_err(|e| {
                CloneRefusal::Data(format!(
                    "the clone's own database could not be brought to {version}: {e}"
                ))
            })?;
    } else {
        match crate::schema_apply::state_of(&space_pool, pool, version, Some(&[]), &program.schema)
            .await
            .map_err(|e| CloneRefusal::Store(ordo_exec::pool_of(&e)))?
        {
            crate::schema_apply::SchemaState::Matches { .. } => {}
            _ => {
                return Err(CloneRefusal::Data(format!(
                    "this deployment's database does not hold the tables of {version}, the \
                     clone's version, and a clone never changes it. Apply {version} here \
                     first: `ordo promote {version} --reason \"...\"`, or `ordo evolve --from \
                     <version> --to {version} --run`, then clone again"
                )))
            }
        }
    }

    // The members: kept ids and roles, masked names, no sign-in link.
    let body = members
        .get("data/members.jsonl")
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default();
    let mut people: Vec<(String, String)> = Vec::new();
    let mut owner: Option<String> = None;
    for line in body.lines().filter(|l| !l.trim().is_empty()) {
        let m: Value = serde_json::from_str(line)
            .map_err(|e| CloneRefusal::Bundle(format!("a member does not parse: {e}")))?;
        let mid = m["id"].as_str().unwrap_or_default().to_string();
        if !ordo_api::well_formed_space(&mid) {
            return Err(CloneRefusal::Bundle(format!("`{mid}` is not a member id")));
        }
        let text = |k: &str, d: &str| m[k].as_str().unwrap_or(d).to_string();
        let kind = text("kind", "principal");
        let role = m["role"].as_str().map(sql_lit).unwrap_or("NULL".into());
        let status = text("status", "active");
        if owner.is_none()
            && kind == "principal"
            && status == "active"
            && m["role"].as_str() == Some("owner")
        {
            owner = Some(mid.clone());
        }
        space_pool
            .rows(&format!(
                "INSERT INTO \"members\" (\"$space\", \"id\", \"rev\", \"principal\", \
                 \"displayName\", \"kind\", \"memberCount\", \"role\", \"status\", \"joined\") \
                 VALUES ({}, {}, 1, {}, {}, {}, {}, {role}, {}, {})",
                sql_lit(id),
                sql_lit(&mid),
                sql_lit(&format!("{CLONE_PRINCIPAL_PREFIX}{mid}")),
                sql_lit(&text("displayName", "Member")),
                sql_lit(&kind),
                m["memberCount"].as_i64().unwrap_or(1),
                sql_lit(&status),
                sql_lit(MASKED_DATE),
            ))
            .await?;
        people.push((mid.clone(), mid));
    }
    let opens_as = owner.ok_or_else(|| {
        CloneRefusal::Bundle("the tenant has no active owner to open it as".to_string())
    })?;

    crate::versions::Versions::on(pool)
        .pin(id, version, actor, at)
        .await
        .map_err(|e| CloneRefusal::Data(format!("pinning the clone to {version}: {e}")))?;
    // Its rows go in under that pin, fenced as a request's are.
    let space_pool = crate::versions::Versions::on(pool)
        .handle_of(&space_pool, &sid, &artifact.version)
        .await
        .map_err(|e| CloneRefusal::Data(format!("the clone's pin: {e}")))?;

    let compiled = crate::Fixture::from_source(&artifact.source, "")
        .map_err(|e| CloneRefusal::Data(format!("{version} does not compile here: {e}")))?;
    let mut fixture = compiled.in_space(id);
    fixture.keys = keys.clone();
    let fixture = Arc::new(fixture);
    let exec = ordo_exec::Executor {
        pool: space_pool,
        schema: fixture.schema.clone(),
        registry: fixture.registry.clone(),
        keys: keys.clone(),
        space: sid,
    };
    let mut source = ordo_exec::import::MemorySource::new();
    for (k, v) in members {
        source.put(k, v.clone());
    }
    // The import's name, recorded in `$importmap`. Its batch leases are
    // keyed by the space as well, so two clones never meet there.
    let import_name = format!("clone_{id}");
    let report = ordo_exec::import::import_space(
        &exec,
        &ordo_exec::import::ImportRequest {
            name: &import_name,
            fixture,
            artifact,
            // The founding owner the staging admin opens it as: access rows
            // are restored as the space's owner (`run_restore_on`).
            caller: &opens_as,
            batch: ordo_exec::import::BATCH,
            people: &people,
            blobs: None,
        },
        &source,
    )
    .await
    .map_err(|e| CloneRefusal::Data(format!("the import refused: {e}")))?;
    crate::tenants::activate(pool, id, at).await?;
    Ok((opens_as, report.rows() + people.len() as u64))
}

// ── the door ─────────────────────────────────────────────────────────────

/// What the clone ops need: the deploy door's state, the deployment's
/// keys, and who opens a clone.
pub struct CloneOps {
    pub apply: Arc<crate::deployment_ops::DeploymentOps>,
    pub keys: Arc<dyn KeyProvider>,
    pub access: Arc<CloneAccess>,
    /// What gives a clone a database of its own, when production's tenant
    /// has one. `None`: the clone shares this deployment's database.
    pub tenants: Option<Arc<crate::tenant_ops::TenantOps>>,
}

fn text<'a>(bound: &'a BoundParams, k: &str) -> Option<&'a str> {
    bound.0.get(k).and_then(|v| v.as_str())
}

ordo_api::op_enum! {
    /// Every clone op.
    enum CloneOp {
        Key => CLONE_KEY,
        SetKey => SET_CLONE_KEY,
        Out => CLONE_OUT,
        In => CLONE_IN,
        List => CLONES,
        Sinks => SINKS,
        SetSetting => SET_CLONE_SETTING,
    }
}

fn param(name: &str, max: u32, required: bool) -> ParamSpec {
    ParamSpec {
        name: name.to_string(),
        ty: ParamTy::Text { max_len: Some(max) },
        required,
        bounds: None,
    }
}

/// The clone ops' specs. Owner only, on the deployment's own space.
pub fn specs() -> Vec<OpSpec> {
    let spec = |name: &str, kind: OpKind, params: Vec<ParamSpec>, fields: &[&str]| OpSpec {
        name: name.to_string(),
        version_hash: crate::deployment_ops::PLATFORM_VERSION.to_string(),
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
    CloneOp::ALL
        .into_iter()
        .map(|op| match op {
            CloneOp::Key => spec(op.name(), OpKind::Read, vec![], &["key", "env"]),
            CloneOp::SetKey => spec(
                op.name(),
                OpKind::Write,
                vec![
                    param("env", 128, true),
                    param("key", 64, true),
                    param("reason", 4096, true),
                ],
                &["env", "key"],
            ),
            CloneOp::Out => spec(
                op.name(),
                OpKind::Write,
                vec![param("tenant", 128, true), param("env", 128, true)],
                &[
                    "env",
                    "tenant",
                    "version",
                    "sourceId",
                    "sealed",
                    "report",
                    "notCloned",
                    "readBy",
                    "ownDatabase",
                    "ownBucket",
                ],
            ),
            CloneOp::In => spec(
                op.name(),
                OpKind::Write,
                vec![
                    param("tenant", 128, true),
                    param("from", 128, false),
                    // The caller's own token for the environment cloned from,
                    // from the same sign-in. Sent there once, never stored.
                    param("fromToken", 8 * 1024, true),
                    param("name", 128, false),
                    param("reason", 4096, true),
                ],
                &[
                    "clone",
                    "report",
                    "notCloned",
                    "arrived",
                    "storage",
                    "ownBucket",
                ],
            ),
            CloneOp::List => spec(
                op.name(),
                OpKind::Read,
                vec![],
                &["clones", "mask", "readers", "sinks"],
            ),
            CloneOp::Sinks => spec(
                op.name(),
                OpKind::Read,
                vec![
                    param("tenant", 128, false),
                    ParamSpec {
                        name: "limit".to_string(),
                        ty: ParamTy::Int,
                        required: false,
                        bounds: None,
                    },
                ],
                &["entries"],
            ),
            CloneOp::SetSetting => spec(
                op.name(),
                OpKind::Write,
                vec![
                    param("setting", 64, true),
                    param("value", 4096, true),
                    param("reason", 4096, true),
                ],
                &["setting", "mask", "readers", "sinks"],
            ),
        })
        .collect()
}

impl CloneOps {
    /// Run one clone op. Bound to the deployment's own space.
    pub async fn execute(
        &self,
        peers: Option<&crate::peer_client::PeerClient>,
        name: &str,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        let ops = &self.apply;
        ops.home_only(space)?;
        let now = ordo_exec::clock::now_secs();
        let op = CloneOp::named(name)
            .ok_or_else(|| ExecError::internal(format!("`{name}` is not a clone op")))?;
        let row = match op {
            CloneOp::Key => {
                let key = own_key(&ops.pool, self.keys.as_ref(), &ops.home, now)
                    .await
                    .map_err(|e| e.to_exec_error("the clone key could not be read"))?;
                let env = Environments::on(&ops.pool)
                    .own()
                    .await
                    .map_err(|e| e.to_exec_error("the environment could not be read"))?;
                json!({ "key": key.public().hex(), "env": env.name })
            }
            CloneOp::SetKey => {
                let env = text(bound, "env").unwrap_or_default();
                let reason = text(bound, "reason").unwrap_or_default();
                let key = set_recipient(
                    &ops.pool,
                    env,
                    text(bound, "key").unwrap_or_default(),
                    caller,
                    reason,
                    now,
                )
                .await
                .map_err(|e| e.to_exec_error("the clone key was not recorded"))?;
                ops.record(
                    caller,
                    SET_CLONE_KEY,
                    "clone-key",
                    format!(
                        "environment={} key={} by={caller} reason={}",
                        env.trim(),
                        key.hex(),
                        reason.trim()
                    ),
                );
                json!({ "env": env.trim(), "key": key.hex() })
            }
            CloneOp::Out => {
                let tenant = text(bound, "tenant").unwrap_or_default();
                let env = text(bound, "env").unwrap_or_default();
                let out = clone_out(
                    &ops.pool,
                    ops.pools.as_ref(),
                    self.keys.as_ref(),
                    tenant,
                    env,
                    caller,
                )
                .await
                .map_err(|e| e.to_exec_error("the tenant was not cloned"))?;
                ops.record(
                    caller,
                    CLONE_OUT,
                    "cloned-out",
                    format!(
                        "tenant={} version={} to={} rows={} masked={} mask={} by={caller}",
                        out.tenant,
                        out.version,
                        env.trim(),
                        out.report.total_rows(),
                        out.report.masked.len(),
                        if out.report.mask_off { "off" } else { "deny" },
                    ),
                );
                out.to_json()
            }
            CloneOp::In => {
                let reason = text(bound, "reason").unwrap_or_default();
                let done = clone_in(
                    &ops.pool,
                    ops.pools.as_ref(),
                    &self.keys,
                    &ops.home,
                    self.tenants.as_deref(),
                    CloneInRequest {
                        from: text(bound, "from").unwrap_or_default(),
                        tenant: text(bound, "tenant").unwrap_or_default(),
                        token: text(bound, "fromToken").unwrap_or_default(),
                        name: text(bound, "name"),
                        reason,
                        peers,
                    },
                    caller,
                    now,
                )
                .await
                .map_err(|e| e.to_exec_error("the tenant was not cloned"))?;
                // The door opens the clone to admins from now on.
                let _ = self.access.refresh(&ops.pool).await;
                let r = &done.record;
                ops.record(
                    caller,
                    CLONE_IN,
                    "cloned-in",
                    format!(
                        "space={} from={} tenant={} version={} arrived={} rows={} by={caller} \
                         reason={}",
                        r.space,
                        r.from_env,
                        r.from_tenant,
                        r.version,
                        done.arrived.is_some(),
                        r.rows,
                        reason.trim()
                    ),
                );
                json!({
                    "clone": r.to_json(), "report": done.report.to_json(),
                    "notCloned": done.not_cloned, "arrived": done.arrived,
                    "storage": done.database.to_json(), "ownBucket": done.own_bucket,
                })
            }
            CloneOp::List => {
                let list = clones(&ops.pool)
                    .await
                    .map_err(|e| e.to_exec_error("the clones could not be read"))?;
                let s = settings(&ops.pool)
                    .await
                    .map_err(|e| e.to_exec_error("the clone settings could not be read"))?;
                json!({
                    "clones": list.iter().map(CloneRecord::to_json).collect::<Vec<_>>(),
                    "mask": s.mask.value(),
                    "readers": s.readers.iter().collect::<Vec<_>>(),
                    "sinks": s.sinks.word(),
                    "maxSize": format!("{}MiB", s.max_size_mib),
                })
            }
            CloneOp::Sinks => {
                let limit = bound
                    .0
                    .get("limit")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(100)
                    .clamp(1, i64::from(crate::sinks::READ_MAX)) as u32;
                // A tenant by id, or by name.
                let space = match text(bound, "tenant").map(str::trim) {
                    None | Some("") => None,
                    Some(t) => Some(match find_tenant(&ops.pool, t).await {
                        Ok(found) => found.id,
                        Err(CloneRefusal::NoTenant { .. }) => t.to_string(),
                        Err(e) => return Err(e.to_exec_error("the sinks could not be read")),
                    }),
                };
                let list = crate::sinks::entries(&ops.pool, space.as_deref(), limit)
                    .await
                    .map_err(|e| {
                        CloneRefusal::Store(e).to_exec_error("the sinks could not be read")
                    })?;
                json!({
                    "entries": list.iter().map(crate::sinks::SinkEntry::to_json).collect::<Vec<_>>(),
                })
            }
            CloneOp::SetSetting => {
                let setting = text(bound, "setting").unwrap_or_default();
                let value = text(bound, "value").unwrap_or_default();
                let reason = text(bound, "reason").unwrap_or_default();
                let s = set_setting(&ops.pool, setting, value, caller, reason, now)
                    .await
                    .map_err(|e| e.to_exec_error("the clone setting was not set"))?;
                let _ = self.access.refresh(&ops.pool).await;
                ops.record(
                    caller,
                    SET_CLONE_SETTING,
                    "clone-setting",
                    format!(
                        "setting={} value={} by={caller} reason={}",
                        setting.trim(),
                        value.trim(),
                        reason.trim()
                    ),
                );
                json!({
                    "setting": setting.trim(), "mask": s.mask.value(),
                    "readers": s.readers.iter().collect::<Vec<_>>(),
                    "sinks": s.sinks.word(),
                    "maxSize": format!("{}MiB", s.max_size_mib),
                })
            }
        };
        Ok(ExecResult {
            position: None,
            rows: vec![row],
            next_cursor: None,
        })
    }
}
