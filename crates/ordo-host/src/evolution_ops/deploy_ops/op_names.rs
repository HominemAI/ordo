//! The deploy ops' names. A leaf: the op families read these without
//! reaching the deploy door.

/// **Move one tenant to a stored version, now** (`plan-versions.md` §1.3,
/// increment 3): the move on demand (owner, 2026-11-05). A door op, so the
/// app developer's own system can drive moves as well as a person.
pub const PIN: &str = "std.deployment.pin";
/// **Move one tenant off a revoked version, now** (ruled 2026-11-05): the
/// move on demand, by the deployment owner or the app developer's own
/// system, to the target the developer chose.
pub const MOVE_OFF_REVOKED: &str = "std.deployment.moveOffRevoked";
/// Where one tenant goes off a revoked version, set or cleared.
pub const SET_MOVE_TARGET: &str = "std.deployment.setMoveTarget";

/// G1.
pub const VERSIONS: &str = "std.deployment.versions";
/// G2.
pub const ACTIVATE: &str = "std.deployment.activate";
/// G3.
pub const PLAN: &str = "std.deployment.plan";
/// A stored version's label (`plan-versions.md` §4 row 2).
pub const LABEL: &str = "std.deployment.label";
/// Two stored versions, compared.
pub const DIFF: &str = "std.deployment.diff";
/// Mark a stored version revoked (D8).
pub const REVOKE: &str = "std.deployment.revoke";
/// Lift a revoke mark (ask 20).
pub const UNREVOKE: &str = "std.deployment.unrevoke";
/// The revoked versions and the tenants pinned to them.
pub const REVOKED: &str = "std.deployment.revoked";
/// One tenant's version, epoch and pin history.
pub const TENANT_VERSION: &str = "std.deployment.tenantVersion";
/// **The three version settings and their history** (owner, 2026-11-05:
/// they live in Ordo, not the environment).
pub const VERSION_SETTINGS: &str = "std.deployment.versionSettings";
/// **Change one version setting**, or clear it, with a reason. A deployment
/// write, so it asks a touch only at `ORDO_SECURITY_LEVEL=high`
/// (`security_level::Situation::Deploying`); a machine key with the
/// `deployment` grant may call it.
pub const SET_VERSION_SETTING: &str = "std.deployment.setVersionSetting";

/// **The chain of environments** and which one this deployment is
/// (`plan-versions.md` §3.1). With a name, a command that names an
/// environment: refused when it is not registered.
pub const ENVIRONMENTS: &str = "std.deployment.environments";
/// **Register an environment** in the chain, with a reason.
pub const REGISTER_ENVIRONMENT: &str = "std.deployment.registerEnvironment";

/// Say which environment this deployment is.
pub const SET_OWN_ENVIRONMENT: &str = "std.deployment.setOwnEnvironment";
/// Remove an environment from the chain.
pub const REMOVE_ENVIRONMENT: &str = "std.deployment.removeEnvironment";
/// Rename an environment in the chain.
pub const RENAME_ENVIRONMENT: &str = "std.deployment.renameEnvironment";
pub use crate::step_door::VERSION_SOURCE;
/// **Promote a version into this deployment**, through the gate.
pub const PROMOTE: &str = "std.deployment.promote";
/// Where an environment's deployment answers.
pub const SET_ENVIRONMENT_DOOR: &str = "std.deployment.setEnvironmentDoor";
/// Set a promotion setting (`promotion.skip_staging`).
pub const SET_PROMOTION_SETTING: &str = "std.deployment.setPromotionSetting";

/// **Render, check and store a plan** from one stored version to another
/// (`plan-versions.md` §2.3), and run it on the deployment's own database
/// when asked. What `ordo evolve --from --to` does.
pub const EVOLVE: &str = crate::evolve::EVOLVE;
/// The stored plans, or one edge's.
pub const PLANS: &str = crate::evolve::PLANS;
/// Replay the stored path on one tenant's database, then pin it.
pub const REPLAY: &str = crate::evolve::REPLAY;
/// What a rollback to a version would find: its externals and peers now.
pub const ROLLBACK_CHECK: &str = crate::evolve::ROLLBACK_CHECK;
/// The rows a backfill function failed on, and those that took a fallback.
pub const FAILURES: &str = crate::evolve::FAILURES;
/// A tenant in its soak back on the version it moved from (increment 11a).
pub const REVERT_SOAK: &str = crate::evolve::REVERT_SOAK;
/// End a tenant's soak now (increment 11a).
pub const CLOSE_SOAK: &str = crate::evolve::CLOSE_SOAK;
/// **Rollouts** (`plan-versions.md` §3.7, increment 10): start one, read
/// where it stands, resume, skip a tenant, retry one, abort, finish by
/// hand, and hold a tenant ([`crate::rollouts`]). What `ordo rollout` does.
pub const ROLLOUT_START: &str = crate::rollouts::START;
pub const ROLLOUT_STATUS: &str = crate::rollouts::STATUS;
pub const ROLLOUT_RESUME: &str = crate::rollouts::RESUME;
pub const ROLLOUT_SKIP: &str = crate::rollouts::SKIP;
pub const ROLLOUT_RETRY: &str = crate::rollouts::RETRY;
pub const ROLLOUT_ABORT: &str = crate::rollouts::ABORT;
pub const ROLLOUT_FINISH: &str = crate::rollouts::FINISH;
pub const ROLLOUT_HOLD: &str = crate::rollouts::HOLD;

/// What versions left behind in every database (`$orphans`).
pub const ORPHANS: &str = crate::orphan_ops::ORPHANS;
/// Remove one orphan from every database, once asked twice.
pub const PRUNE: &str = crate::orphan_ops::PRUNE;
/// The bundles Ordo took, newest first (`$backups`, §2.9).
pub const BACKUPS: &str = crate::backups::BACKUPS;
/// Remove a stored version, moving its tenants first (§1.6).
pub const REMOVE_VERSION: &str = crate::version_removal::REMOVE_VERSION;

pub const OPS: [&str; 42] = [
    VERSIONS,
    ACTIVATE,
    PLAN,
    LABEL,
    DIFF,
    REVOKE,
    UNREVOKE,
    REVOKED,
    PIN,
    TENANT_VERSION,
    MOVE_OFF_REVOKED,
    SET_MOVE_TARGET,
    VERSION_SETTINGS,
    SET_VERSION_SETTING,
    ENVIRONMENTS,
    REGISTER_ENVIRONMENT,
    SET_OWN_ENVIRONMENT,
    REMOVE_ENVIRONMENT,
    RENAME_ENVIRONMENT,
    VERSION_SOURCE,
    PROMOTE,
    SET_ENVIRONMENT_DOOR,
    SET_PROMOTION_SETTING,
    EVOLVE,
    PLANS,
    REPLAY,
    ROLLBACK_CHECK,
    FAILURES,
    REVERT_SOAK,
    CLOSE_SOAK,
    ROLLOUT_START,
    ROLLOUT_STATUS,
    ROLLOUT_RESUME,
    ROLLOUT_SKIP,
    ROLLOUT_RETRY,
    ROLLOUT_ABORT,
    ROLLOUT_FINISH,
    ROLLOUT_HOLD,
    ORPHANS,
    PRUNE,
    REMOVE_VERSION,
    BACKUPS,
];
