//! **`ordo promote`** (`plan-versions.md` §3.1): read a version from the
//! step before and land it here, and a version that comes down with a
//! staging clone (`plan-versions.md` §3.4). Both read the version from
//! another deployment's door, check it, compile it and run the apply. The
//! gate's refusals and its record are `ordo_evolution::promotion`.

use std::collections::BTreeMap;

use ordo_exec::route::PoolResolver;
use ordo_exec::Pool;

use crate::apply_op::{self, CodeFiles};
use crate::apply_refused::ApplyRefused;
use crate::environments::{self as envs_mod, Environment, EnvironmentRefusal, Environments};
use crate::schema_apply::Program;
use crate::step_door::{StepDoor, StepDoorError};
use ordo_evolution::promotion::{
    record, Promotion, PromotionRefusal, SourceCredential, Via, CLONE_OP_LABEL, DDL, OP_LABEL,
};

/// What a promotion asks for: which version, read as whom, and whether to
/// activate it here.
pub struct PromoteRequest<'a> {
    /// The version's name or order number on the step before.
    pub version: &'a str,
    pub credential: &'a SourceCredential,
    pub reason: &'a str,
    pub activate: bool,
    /// This deployment's client for other deployments' doors, when it has
    /// one: the version's `peer` blocks are checked against each granter
    /// through it before anything is stored, as an apply checks them.
    pub peers: Option<&'a crate::peer_client::PeerClient>,
}

/// **Promote a version into this deployment.** Reads it from the step
/// before as `actor`, checks every gate rule and the target's own checks
/// before it stores anything, then stores the version, records the
/// promotion and activates it when asked.
pub async fn promote(
    pool: &Pool,
    pools: &dyn PoolResolver,
    req: PromoteRequest<'_>,
    actor: &str,
    at: u64,
) -> Result<Promoted, PromotionRefusal> {
    let PromoteRequest {
        version,
        credential,
        reason,
        activate,
        peers,
    } = req;
    crate::versions::check_reason(reason)
        .map_err(|e| PromotionRefusal::Environment(EnvironmentRefusal::Reason(e.to_string())))?;
    let envs = Environments::on(pool);
    let chain = envs.chain().await?;
    let own = envs.own().await?;
    let settings = envs.promotion_settings().await?;
    let Some(before) = envs_mod::promotion_source(&chain, &own, settings).cloned() else {
        return Err(PromotionRefusal::NoStepBefore { own: own.name });
    };
    // Name `promotion.skip_staging` when the step before is staging and
    // the setting is off.
    let skip_hint = before.name == envs_mod::STAGING
        && !settings.skip_staging
        && own.name != envs_mod::STAGING
        && chain.iter().any(|e| e.position < before.position);
    let src = fetch_source(&before, version, credential, actor, skip_hint).await?;
    if !src.activated {
        return Err(PromotionRefusal::NotActivated {
            env: src.env,
            version: src.version,
            skip_hint,
        });
    }
    land(
        pool,
        pools,
        src,
        &own,
        Via::Promotion,
        reason,
        activate,
        peers,
        actor,
        at,
    )
    .await
}

/// One version as the step before holds it: what the target read.
#[derive(Debug, Clone)]
pub struct SourceVersion {
    /// The step before's environment, as it names itself.
    pub env: String,
    /// The version's name there.
    pub version: String,
    /// The definition file's text.
    pub source: String,
    /// The source identity the step before recorded.
    pub source_id: String,
    /// Each function's code hash by code path, as the step before recorded.
    pub code_hashes: BTreeMap<String, String>,
    /// Each function's code, by path.
    pub code: CodeFiles,
    /// Whether the step before has activated it, as the step before says.
    pub activated: bool,
    /// Who the step before read this as: the principal its door proved.
    pub read_by: String,
}

impl SourceVersion {
    /// What `std.deployment.versionSource` answers, read.
    pub fn from_answer(row: &serde_json::Value) -> Result<SourceVersion, String> {
        let text = |k: &str| {
            row[k]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("no `{k}`"))
        };
        Ok(SourceVersion {
            env: text("env")?,
            version: text("version")?,
            source: text("source")?,
            source_id: text("sourceId")?,
            code_hashes: serde_json::from_value(row["codeHashes"].clone())
                .map_err(|_| "`codeHashes` is not an object of text".to_string())?,
            code: apply_op::parse_code(row["code"].as_str()).map_err(|e| e.to_string())?,
            activated: row["activated"]
                .as_bool()
                .ok_or_else(|| "no `activated`".to_string())?,
            read_by: text("readBy")?,
        })
    }
}

/// **The one place the source of a promotion comes from**: the step
/// before's own door, read as `credential`. Refused when no door is
/// recorded for it, when the door answers as another environment, and when
/// it read a different person than `caller`.
pub async fn fetch_source(
    before: &Environment,
    version: &str,
    credential: &SourceCredential,
    caller: &str,
    skip_hint: bool,
) -> Result<SourceVersion, PromotionRefusal> {
    let Some(door) = &before.door else {
        return Err(PromotionRefusal::NoDoor {
            env: before.name.clone(),
        });
    };
    let source = |error| PromotionRefusal::Source {
        env: before.name.clone(),
        error,
        skip_hint,
    };
    let client =
        StepDoor::parse(&door.address, crate::step_door::plain_http_allowed()).map_err(source)?;
    let row = client
        .version_source(&door.space, credential.bearer(), version)
        .await
        .map_err(source)?;
    let src = SourceVersion::from_answer(&row).map_err(|why| {
        source(StepDoorError::Answer {
            address: door.address.clone(),
            why: format!("a version that cannot be read: {why}"),
        })
    })?;
    if src.env != before.name {
        return Err(PromotionRefusal::WrongSource {
            given: src.env,
            expected: before.name.clone(),
        });
    }
    match credential {
        SourceCredential::Person { .. } if src.read_by != caller => {
            Err(PromotionRefusal::NotSamePerson {
                env: before.name.clone(),
                there: src.read_by,
                here: caller.to_string(),
            })
        }
        SourceCredential::Person { .. } => Ok(src),
    }
}

/// Recompute what the step before recorded from the files it answered.
/// Refuses naming the first file that differs.
fn check_files(src: &SourceVersion) -> Result<(), PromotionRefusal> {
    for (path, recorded) in &src.code_hashes {
        let Some(file) = src.code.get(path) else {
            return Err(PromotionRefusal::Edited {
                file: format!("`{path}`"),
                why: "was not in what the step before answered".to_string(),
            });
        };
        let got = ordo_plan::artifact::code_hash(file.text.as_bytes());
        if &got != recorded {
            return Err(PromotionRefusal::Edited {
                file: format!("`{path}`"),
                why: format!(
                    "is not what `{}` recorded: it hashes to {got}, and {} recorded {recorded}",
                    src.env, src.env
                ),
            });
        }
    }
    use ordo_plan::artifact as a;
    let id = a::source_identity(
        &src.source,
        ordo_plan::edition::of_source(&src.source),
        &src.code_hashes,
    );
    if id != src.source_id {
        return Err(PromotionRefusal::Edited {
            file: "the definition file".to_string(),
            why: format!(
                "is not what `{}` recorded: its identity is {id}, and {} recorded {}",
                src.env, src.env, src.source_id
            ),
        });
    }
    Ok(())
}

/// The secrets the program declares that have no value in this deployment.
async fn missing_secrets(pool: &Pool, program: &Program) -> Result<Vec<String>, PromotionRefusal> {
    if program.schema.secrets.is_empty() {
        return Ok(vec![]);
    }
    let set: Vec<String> = match pool.rows("SELECT \"name\" FROM \"$secrets\"").await {
        Ok(rows) => rows
            .into_iter()
            .filter_map(|r| r.into_iter().next().flatten())
            .collect(),
        Err(e) if e.is_missing_table() => vec![],
        Err(e) => return Err(e.into()),
    };
    Ok(program
        .schema
        .secrets
        .iter()
        .map(|s| s.name.name.clone())
        .filter(|n| !set.contains(n))
        .collect())
}

/// What a promotion did.
#[derive(Debug)]
pub struct Promoted {
    pub via: Via,
    pub from: String,
    pub to: String,
    pub source_id: String,
    pub report: apply_op::Report,
}

/// **A version that comes down with a staging clone** (`plan-versions.md`
/// §3.4). Read from `from`, the environment the tenant is cloned from, as
/// the person cloning, then every gate a promotion passes: the files match
/// what `from` recorded, the program compiles here to the same identity,
/// and this deployment's own checks (secrets, externals, readers) pass.
/// Stored, never activated, and recorded in `$promotions` as a clone.
///
/// `from` need not be the step before: a clone comes from production,
/// after staging. Nor need the version be active there: the tenant is
/// pinned to it, which production's clone answer said.
#[allow(clippy::too_many_arguments)]
pub async fn arrive_with_clone(
    pool: &Pool,
    pools: &dyn PoolResolver,
    from: &Environment,
    version: &str,
    credential: &SourceCredential,
    reason: &str,
    peers: Option<&crate::peer_client::PeerClient>,
    actor: &str,
    at: u64,
) -> Result<Promoted, PromotionRefusal> {
    let own = Environments::on(pool).own().await?;
    let src = fetch_source(from, version, credential, actor, false).await?;
    land(
        pool,
        pools,
        src,
        &own,
        Via::Clone,
        reason,
        false,
        peers,
        actor,
        at,
    )
    .await
}

/// The gate's checks on a version read from another environment, then the
/// store, the record and, when asked, the activation. Called by
/// [`arrive_with_clone`] and by [`promote`].
#[allow(clippy::too_many_arguments)]
pub async fn land(
    pool: &Pool,
    pools: &dyn PoolResolver,
    src: SourceVersion,
    own: &Environment,
    via: Via,
    reason: &str,
    activate: bool,
    peers: Option<&crate::peer_client::PeerClient>,
    actor: &str,
    at: u64,
) -> Result<Promoted, PromotionRefusal> {
    check_files(&src)?;

    let (mut program, broken, notes) =
        apply_op::compile_checked(&src.source).map_err(PromotionRefusal::Apply)?;
    if !broken.is_empty() {
        return Err(PromotionRefusal::Apply(ApplyRefused::Broken {
            ops: broken,
        }));
    }
    let to_store = apply_op::bind_code(&mut program, &src.code).map_err(PromotionRefusal::Apply)?;
    if program.source_id != src.source_id {
        return Err(PromotionRefusal::Edited {
            file: "the definition file".to_string(),
            why: format!(
                "compiles here to identity {}, and {} recorded {}",
                program.source_id, src.env, src.source_id
            ),
        });
    }

    // The target's own checks, before anything is stored.
    let missing = missing_secrets(pool, &program).await?;
    if !missing.is_empty() {
        return Err(PromotionRefusal::SecretsMissing(missing));
    }
    let external = crate::external_check::check(pool, &program.schema)
        .await
        .map_err(|e| PromotionRefusal::Apply(ApplyRefused::from_fault(e.class(), e)))?;
    if !external.problems.is_empty() {
        return Err(PromotionRefusal::External(external.refusals()));
    }
    // The granters this version calls are checked by the store sequence
    // (`apply_op::run_program_with`), through `peers`, as for an apply.

    for bytes in to_store.values() {
        crate::functions::store_code(pool, bytes)
            .await
            .map_err(|e| PromotionRefusal::Apply(ApplyRefused::from_fault(e.class(), e)))?;
    }
    crate::versions::Versions::on(pool)
        .ensure()
        .await
        .map_err(|e| PromotionRefusal::Apply(ApplyRefused::from_fault(e.class(), e)))?;
    // The version's name here, so its record is written before the
    // activation that reads it, and taken back when the apply fails.
    let named = match via {
        Via::Promotion => crate::schema_apply::name_version(pool, &program).await,
        Via::Clone => crate::schema_apply::name_arrival(pool, &program).await,
    }
    .map_err(|e| {
        PromotionRefusal::Apply(match e {
            crate::schema_apply::NameRefusal::Registry(f) => {
                ApplyRefused::from_fault(f.class(), format!("Registry({:?})", f.reason()))
            }
            other => ApplyRefused::Internal(format!("{other:?}")),
        })
    })?;
    pool.rows(DDL).await?;
    let seq = record(
        pool,
        &Promotion {
            version: named.version.clone(),
            from_env: src.env.clone(),
            to_env: own.name.clone(),
            source_id: src.source_id.clone(),
            actor: actor.to_string(),
            reason: reason.trim().to_string(),
            at,
            via: via.word().to_string(),
        },
    )
    .await?;
    match apply_op::run_program_with(
        pool,
        pools,
        &program,
        notes,
        actor,
        match via {
            Via::Promotion => OP_LABEL,
            Via::Clone => CLONE_OP_LABEL,
        },
        activate,
        &crate::versions::Provenance::default(),
        peers,
    )
    .await
    {
        Ok(report) => Ok(Promoted {
            via,
            from: src.env,
            to: own.name.clone(),
            source_id: src.source_id,
            report,
        }),
        Err(e) => {
            let _ = pool
                .rows(&format!(
                    "DELETE FROM \"$promotions\" WHERE \"seq\" = {seq}"
                ))
                .await;
            Err(PromotionRefusal::Apply(e))
        }
    }
}
