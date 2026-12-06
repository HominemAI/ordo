//! **The promotion gate** (`plan-versions.md` §3.1, §4 row 4b). A version
//! moves from one environment to the next through the target, and the
//! target enforces the rules. The caller's own tree is never the source.
//!
//! The rules, each a refusal that says what to do:
//!
//! 1. The target has a step before it in its chain ([`NoStepBefore`]), and
//!    knows where that step's door is ([`NoDoor`]).
//! 2. **The target reads the version from the step before itself**
//!    (`promotion_ops::fetch_source`), as the person promoting (owner ruling 2026-11-24,
//!    Q11). The step before must answer as the environment the target
//!    expects ([`WrongSource`]), and must have read the same person
//!    ([`NotSamePerson`]).
//! 3. The step before has activated the version, as it says itself
//!    ([`NotActivated`]). Nothing the caller says about it is trusted.
//! 4. The files arrive with the identity the step before recorded. The
//!    target recomputes it and refuses a difference, naming the file
//!    ([`Edited`]).
//! 5. The target's own checks run before anything is stored: each secret a
//!    function declares has a value here ([`SecretsMissing`]), each external
//!    entity checks out ([`External`]), and each `reader` line has its role
//!    ([`Readers`]). The `requires` check is not here: the language has no
//!    `requires` yet (the parser refuses it, `ordo_syntax::auth`), and the
//!    host derives no needs (`plan-configuration-in-the-file.md` §3, step 2).
//! 6. The act is a named deployment owner's, recorded in `$promotions` and
//!    on the security stream.
//! 7. **Every deployment past the first step of its chain pins only a
//!    version that arrived through the gate** ([`require_arrival`]):
//!    staging and production alike (owner, 2026-11-24). Versions stored
//!    before the first environment was registered count as arrived, so a
//!    rollback to history still works.
//!
//! **Who reads the step before** is [`SourceCredential`], one seam. Today
//! it is the person promoting, with their own token for the step before
//! from the same sign-in. A GitHub workflow's token is a second variant
//! when it is built; nothing else in the gate changes. No machine key.
//!
//! `ordo promote` itself, and the reading, checking and landing of a
//! version, are in the host: `crate::promotion_ops`.
//!
//! [`NoStepBefore`]: PromotionRefusal::NoStepBefore
//! [`NoDoor`]: PromotionRefusal::NoDoor
//! [`WrongSource`]: PromotionRefusal::WrongSource
//! [`NotSamePerson`]: PromotionRefusal::NotSamePerson
//! [`NotActivated`]: PromotionRefusal::NotActivated
//! [`Edited`]: PromotionRefusal::Edited
//! [`SecretsMissing`]: PromotionRefusal::SecretsMissing
//! [`External`]: PromotionRefusal::External
//! [`Readers`]: PromotionRefusal::Readers

use ordo_api::{ErrorCode, ExecError};
use ordo_exec::{sql_lit, Pool, PoolError};

use crate::apply_refused::ApplyRefused;
use crate::environments::{self as envs_mod, EnvironmentRefusal, Environments};
use crate::step_door::StepDoorError;

/// The op string recorded for a promotion.
pub const OP_LABEL: &str = "std.deployment.promote";
/// The op string recorded for a version that came down with a staging
/// clone (`promotion_ops::arrive_with_clone`).
pub const CLONE_OP_LABEL: &str = "std.deployment.cloneIn";

/// `$promotions`, made or brought up to date.
pub const DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$promotions\" ( \
  \"seq\" bigserial PRIMARY KEY, \
  \"version\" text NOT NULL, \
  \"from_env\" text NOT NULL, \
  \"to_env\" text NOT NULL, \
  \"source_id\" text NOT NULL, \
  \"actor\" text NOT NULL, \
  \"reason\" text NOT NULL, \
  \"at\" bigint NOT NULL \
); \
ALTER TABLE \"$promotions\" ADD COLUMN IF NOT EXISTS \"via\" text NOT NULL DEFAULT 'promotion'";

/// **Who reads the version from the step before.** The one seam between
/// the gate and the credential it reads with.
pub enum SourceCredential {
    /// The person promoting: their own token for the step before, from the
    /// same sign-in at the identity service. The step before checks the
    /// token and that they are an admin there; the target checks the step
    /// before read the same person it is serving.
    Person { token: String },
}

impl SourceCredential {
    /// The token sent to the step before.
    pub fn bearer(&self) -> &str {
        match self {
            SourceCredential::Person { token } => token,
        }
    }
}

impl std::fmt::Debug for SourceCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SourceCredential::Person { .. } => f.write_str("SourceCredential::Person(..)"),
        }
    }
}

/// One stored promotion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Promotion {
    pub version: String,
    pub from_env: String,
    pub to_env: String,
    pub source_id: String,
    pub actor: String,
    pub reason: String,
    pub at: u64,
    /// `promotion`, or `clone` for a version that came down with a staging
    /// clone ([`Via`]).
    pub via: String,
}

/// Why a promotion or a pin was refused, and what the caller can do.
#[derive(Debug)]
pub enum PromotionRefusal {
    /// This deployment is the first of its chain. Apply to it directly.
    NoStepBefore {
        own: String,
    },
    /// This deployment does not know where the step before answers.
    /// Record its door.
    NoDoor {
        env: String,
    },
    /// The step before's door answers as another environment. Correct the
    /// door recorded for it.
    WrongSource {
        given: String,
        expected: String,
    },
    /// The step before read the version as someone else. Sign in to both
    /// as the same person.
    NotSamePerson {
        env: String,
        there: String,
        here: String,
    },
    /// Reading from the step before failed.
    Source {
        env: String,
        error: StepDoorError,
        skip_hint: bool,
    },
    /// The step before has not activated the version. Activate it there.
    NotActivated {
        env: String,
        version: String,
        skip_hint: bool,
    },
    /// A file differs from what the step before recorded: its stored copy
    /// was changed after it was applied there.
    Edited {
        file: String,
        why: String,
    },
    /// Secrets a function declares have no value here. Set each.
    SecretsMissing(Vec<String>),
    /// An external entity does not check out here.
    External(Vec<String>),
    /// A `reader` line has no usable role here. The refusal names the
    /// setting.
    Readers(String),
    /// The program was refused as an apply would refuse it.
    Apply(ApplyRefused),
    /// The version did not arrive through the gate. Promote it.
    NotPromoted {
        version: String,
        own: String,
        before: String,
        first: String,
    },
    Environment(EnvironmentRefusal),
    Store(PoolError),
}

/// The line that names `promotion.skip_staging`, for a refusal about a
/// step before that is staging.
fn skip_line(skip_hint: bool) -> String {
    if skip_hint {
        format!(
            ". To promote from the step before staging instead, set {}: `ordo environments \
             set skip-staging on --reason \"...\"`",
            envs_mod::SKIP_STAGING
        )
    } else {
        String::new()
    }
}

impl std::fmt::Display for PromotionRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PromotionRefusal::NoStepBefore { own } => write!(
                f,
                "`{own}` is the first step of this deployment's chain, so nothing is promoted \
                 into it. Apply to it directly: `ordo apply <path> --host <this deployment>`"
            ),
            PromotionRefusal::NoDoor { env } => write!(
                f,
                "this deployment does not know where `{env}`, the step before it, answers, so \
                 it cannot read the version there. Record it: `{}`",
                envs_mod::door_command(env)
            ),
            PromotionRefusal::WrongSource { given, expected } => write!(
                f,
                "the door recorded for `{expected}` answers as `{given}`. Record `{expected}`'s \
                 own door: `{}`",
                envs_mod::door_command(expected)
            ),
            PromotionRefusal::NotSamePerson { env, there, here } => write!(
                f,
                "`{env}` read the version as `{there}`, and this deployment serves you as \
                 `{here}`. A promotion is one person's act: sign in to both through the same \
                 identity service (`ordo login`), as an admin of both, and pass that \
                 sign-in's token for `{env}`"
            ),
            PromotionRefusal::Source {
                env,
                error,
                skip_hint,
            } => write!(f, "reading from `{env}`: {error}{}", skip_line(*skip_hint)),
            PromotionRefusal::NotActivated {
                env,
                version,
                skip_hint,
            } => write!(
                f,
                "`{env}` has not activated {version}. Activate it there first (`ordo apply` \
                 or `ordo rollback` on `{env}`), then promote it{}",
                skip_line(*skip_hint)
            ),
            PromotionRefusal::Edited { file, why } => write!(
                f,
                "{file} {why}. A promotion carries exactly what the step before recorded. \
                 Apply the version again on the step before, then promote it"
            ),
            PromotionRefusal::SecretsMissing(names) => write!(
                f,
                "a function declares secrets this deployment has no value for: {}. Set each: \
                 `ordo secret set <name>`",
                names.join(", ")
            ),
            PromotionRefusal::External(lines) => write!(
                f,
                "an external entity does not check out on this deployment: {}",
                lines.join("; ")
            ),
            PromotionRefusal::Readers(why) => {
                write!(
                    f,
                    "a `reader` line does not check out on this deployment: {why}"
                )
            }
            PromotionRefusal::Apply(a) => write!(f, "{a}"),
            PromotionRefusal::NotPromoted {
                version,
                own,
                before,
                first,
            } => write!(
                f,
                "{version} did not arrive through the promotion gate, and `{own}` takes only \
                 versions that did. Promote it from `{before}`: `ordo promote {version} --host \
                 <this deployment> --reason \"...\"`. A change starts on `{first}`: `ordo \
                 apply <path> --host <{first}'s address>`"
            ),
            PromotionRefusal::Environment(e) => write!(f, "{e}"),
            PromotionRefusal::Store(e) => write!(f, "{e}"),
        }
    }
}

impl From<PoolError> for PromotionRefusal {
    fn from(e: PoolError) -> Self {
        PromotionRefusal::Store(e)
    }
}

impl From<EnvironmentRefusal> for PromotionRefusal {
    fn from(e: EnvironmentRefusal) -> Self {
        PromotionRefusal::Environment(e)
    }
}

impl PromotionRefusal {
    pub fn to_exec_error(&self, what: &str) -> ExecError {
        let message = format!("{what}: {self}");
        match self {
            PromotionRefusal::Environment(e) => e.to_exec_error(what),
            PromotionRefusal::Store(e) => {
                ExecError::of_fault(e.class(), ErrorCode::SpaceUnavailable, message)
            }
            PromotionRefusal::Source { error, .. } if error.retryable() => {
                ExecError::new(ErrorCode::SpaceUnavailable, message)
            }
            PromotionRefusal::Apply(a) => ExecError::new(a.code(), message),
            _ => ExecError::new(ErrorCode::ApplyRefused, message),
        }
    }
}

/// How a version arrived: what `$promotions` records beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// `ordo promote`, from the step before.
    Promotion,
    /// With a staging clone, from the environment the tenant was cloned
    /// from (`plan-versions.md` §3.4): "a version staging never saw comes
    /// down with the clone, recompiled, gated and recorded as a clone".
    Clone,
}

impl Via {
    pub fn word(self) -> &'static str {
        match self {
            Via::Promotion => "promotion",
            Via::Clone => "clone",
        }
    }
}

/// Record one promotion in `$promotions`. Answers its sequence number.
pub async fn record(pool: &Pool, p: &Promotion) -> Result<i64, PoolError> {
    let rows = pool
        .rows(&format!(
            "INSERT INTO \"$promotions\" (\"version\", \"from_env\", \"to_env\", \"source_id\", \
             \"actor\", \"reason\", \"at\", \"via\") VALUES ({}, {}, {}, {}, {}, {}, {}, {}) \
             RETURNING \"seq\"::text",
            sql_lit(&p.version),
            sql_lit(&p.from_env),
            sql_lit(&p.to_env),
            sql_lit(&p.source_id),
            sql_lit(&p.actor),
            sql_lit(&p.reason),
            p.at,
            sql_lit(&p.via)
        ))
        .await?;
    Ok(rows
        .first()
        .and_then(|r| r.first().cloned().flatten())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0))
}

/// Every stored promotion, newest first.
pub async fn promotions(pool: &Pool, limit: usize) -> Result<Vec<Promotion>, PoolError> {
    // An older table gains its `via` column here, so a read before the
    // next promotion still finds it.
    pool.rows(DDL).await?;
    let sql = format!(
        "SELECT \"version\", \"from_env\", \"to_env\", \"source_id\", \"actor\", \"reason\", \
         \"at\"::text, \"via\" FROM \"$promotions\" ORDER BY \"seq\" DESC LIMIT {}",
        limit.clamp(1, 500)
    );
    match pool.rows(&sql).await {
        Ok(rows) => Ok(rows
            .into_iter()
            .filter_map(|r| {
                let g = |i: usize| r.get(i).cloned().flatten();
                Some(Promotion {
                    version: g(0)?,
                    from_env: g(1)?,
                    to_env: g(2)?,
                    source_id: g(3)?,
                    actor: g(4)?,
                    reason: g(5)?,
                    at: g(6)?.parse().ok()?,
                    via: g(7).unwrap_or_else(|| Via::Promotion.word().to_string()),
                })
            })
            .collect()),
        Err(e) if e.is_missing_table() => Ok(vec![]),
        Err(e) => Err(e),
    }
}

/// **A deployment past the first step of its chain pins only a version
/// that arrived through the gate**: staging and production alike (owner,
/// 2026-11-24). The first step, and a deployment that registered nothing,
/// are not held to this. A version stored before the first environment was
/// registered counts as arrived.
pub async fn require_arrival(pool: &Pool, version: &str) -> Result<(), PromotionRefusal> {
    let envs = Environments::on(pool);
    let chain = envs.chain().await?;
    let Some(own) = chain.iter().find(|e| e.own).cloned() else {
        return Ok(());
    };
    let Some(first) = chain.iter().min_by_key(|e| e.position).cloned() else {
        return Ok(());
    };
    if own.position <= first.position {
        return Ok(());
    }
    let sql = format!(
        "SELECT 1 FROM \"$promotions\" WHERE \"version\" = {} AND \"to_env\" = {} LIMIT 1",
        sql_lit(version),
        sql_lit(&own.name)
    );
    match pool.rows(&sql).await {
        Ok(rows) if !rows.is_empty() => return Ok(()),
        Ok(_) => {}
        Err(e) if e.is_missing_table() => {}
        Err(e) => return Err(e.into()),
    }
    if let Some(first) = envs.first_registered_at().await? {
        let versions = crate::versions::Versions::on(pool);
        versions
            .ensure()
            .await
            .map_err(|e| PromotionRefusal::Apply(ApplyRefused::from_fault(e.class(), e)))?;
        let stored = versions
            .stored()
            .await
            .map_err(|e| PromotionRefusal::Apply(ApplyRefused::from_fault(e.class(), e)))?;
        if stored.iter().any(|(v, t, _)| v == version && t.0 < first) {
            return Ok(());
        }
    }
    let settings = envs.promotion_settings().await?;
    let before = envs_mod::promotion_source(&chain, &own, settings)
        .map(|e| e.name.clone())
        .unwrap_or_default();
    Err(PromotionRefusal::NotPromoted {
        version: version.to_string(),
        own: own.name,
        before,
        first: first.name,
    })
}
