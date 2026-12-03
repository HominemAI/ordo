//! **`ordo promote`** (`plan-versions.md` §3.1): read a version from the
//! step before and land it here. The gate itself, its refusals and its
//! record are `crate::evolution::promotion`.

use ordo_exec::route::PoolResolver;
use ordo_exec::Pool;

use crate::environments::{self as envs_mod, EnvironmentRefusal, Environments};
use crate::evolution::promotion::{
    fetch_source, land, Promoted, PromotionRefusal, SourceCredential, Via,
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
    /// one: the version's `peer` blocks are checked against each holder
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
