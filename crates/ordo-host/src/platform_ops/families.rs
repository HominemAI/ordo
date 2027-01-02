//! A platform op family is one declaration: the table every other place an
//! op used to be named by hand is read from (SOLID audit finding 5,
//! 2026-12-27).
//!
//! # Adding an op to a family
//!
//! Add its row in [`Family::ops`]. From the row come whether the name is a
//! platform op ([`is_platform_op`]), who may call it by default (`gates`),
//! what it asks a person for ([`situation_of`]) or that it never asks
//! ([`never_asks`]), whether it answers on a paused tenant (`crate::pause`),
//! whether the door refuses an `Idempotency-Key` (`executor`) and what the
//! deployment must have set up for the binary to register it ([`Needs`],
//! `runtime::credentials`). Then write its spec and its arm where the
//! family's others are. A row with no spec, a spec with no row, and a read
//! declared as a write each fail a test, and `gates.snapshot` holds what a
//! door grants for each op.
//!
//! # Adding a family
//!
//! Add a [`Family`] variant. `specs::of_family` and `PlatformOps::run_family`
//! match on it with no catch-all, so the compiler names both.
//!
//! **A leaf.** It names op-name constants and sign-in's [`Situation`], never
//! a family's state or specs, so the presence policy, the pause gate and the
//! door can read it (`scripts/dep-graph/check.sh`).

// Where a family's own file reaches this table back, its names come from
// its leaf.
use super::kit;
use crate::apply_op::op_names as apply_op;
use crate::branch_ops::op_names as branch_ops;
use crate::consent::op_names as consent;
use crate::deploy_ops::op_names as deploy_ops;
use crate::fn_runs::op_names as fn_runs;
use crate::pause::op_names as pause;
use crate::secrets::op_names as secrets;
use crate::tenant_touches::op_names as tenant_touches;
use crate::{
    admission, attest_ops, bucket_ops, command_log_ops, contact_email, credential_ops, exit_ops,
    fleet, grant_keys, guess_limits, invite_ops, member_ops, observed_cost, people_ops, quotas,
    reap_op, release_ops, security_record, self_serve, session_policy, settings, share_links,
    share_ops, space_grantees, tenant_origins,
};
use ordo_evolution::{clones, rehearsals, revoked_moves, tenant_builds, window_ops};
use ordo_peer::peer_uses as peers;
use ordo_signin::recovery_ops as identity_ops;
use ordo_signin::security_level::{SecurityLevel, Situation};
use ordo_signin::{profile_ops, tenant_providers};

/// Who reaches an op by default, before an access template says otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Who {
    /// The owner alone. For a `std.deployment.*` op that is the deployment
    /// owner, and the op answers only in the deployment's own space.
    Owner,
    /// The owner, and a manager where the app developer's setting and the
    /// tenant's own allow it. The op checks both, so the door's grant alone
    /// opens nothing.
    OwnerOrAllowedManager,
    /// Managers and owners.
    Manager,
    /// Every role: the person's own act, or an answer about them alone. A
    /// guest, who holds no role, has none of these.
    AnyMember,
    /// The tenant roles the app developer's setting names, and none until it
    /// names some (`pause::PausePolicy`, `revoked_moves::MovePolicy`). Holds
    /// the setting's environment variable.
    Granted(&'static str),
}

/// What a deployment must have set up for an op to be registered. An op
/// whose state is missing answers as a name nobody registered, rather than
/// failing when it is called (`runtime::credentials::platform_specs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Needs {
    /// Nothing more: its state is in the control database or the process
    /// every assembly has, and one a setting switches off answers with that
    /// setting.
    Nothing,
    /// A folder to write bundles to.
    ExitBundles,
    /// A folder staged bundles are read from.
    ImportBundles,
    /// The checkpoint signer.
    CheckpointSigner,
    /// Bucket attachments that uploads honour.
    AttachedBuckets,
}

/// Why an op asks for no touch at any level, strict deployment or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeverAsks {
    /// Reading, declining, listing or ending a delegation takes nothing
    /// from anyone but the agent (11-4b).
    OwnDelegation,
    /// A move of a tenant between versions, a rollout's controls included.
    /// The owner, 2026-11-05: *"They could be moving many at a time, It
    /// would be ridiculous to ask for each one. If they are logged in they
    /// proved their access."* A system caller is never asked either (same
    /// day). Who may call it is unchanged, and a delegated token stays
    /// refused (`delegable.rs`).
    VersionMove,
}

/// An answer that holds a secret shown once. The replay cache would keep it,
/// so the door refuses an `Idempotency-Key`. The words finish the refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShownOnce {
    /// Whose secret: `key's`.
    pub whose: &'static str,
    /// What the refused call did not do: `was issued`.
    pub undone: &'static str,
    /// What to do when an answer is lost.
    pub if_lost: &'static str,
}

/// One platform op, as its family declares it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpDecl {
    pub name: &'static str,
    pub who: Who,
    /// The security level situation a write falls in. `None` is a read, or
    /// a write that never asks.
    pub asks: Option<Situation>,
    pub never_asks: Option<NeverAsks>,
    /// Does it answer on a paused tenant? What does lets people look, or
    /// takes access away (`crate::pause::answers_while_paused`).
    pub while_paused: bool,
    pub shown_once: Option<ShownOnce>,
    /// Fields of the answer, at any depth, that only the deployment owner is
    /// told: which layer set a value, and the program's exact version
    /// (owner, 2027-01-02). [`super::PlatformOps::execute`] leaves them out
    /// of anyone else's answer.
    pub deployment_only: &'static [&'static str],
    pub needs: Needs,
}

/// Which layer each value of a session policy came from.
const SESSION_SOURCES: &[&str] = &[
    "tokenSecsSource",
    "maxSecsSource",
    "rememberSource",
    "rememberSecsSource",
    "rememberMaxSecsSource",
];
const TOUCH_LAYERS: &[&str] = &["level", "levelAsks", "decidedBy"];

const fn read(name: &'static str, who: Who) -> OpDecl {
    OpDecl {
        name,
        who,
        asks: None,
        never_asks: None,
        while_paused: false,
        shown_once: None,
        deployment_only: &[],
        needs: Needs::Nothing,
    }
}

const fn write(name: &'static str, who: Who, asks: Situation) -> OpDecl {
    OpDecl {
        asks: Some(asks),
        ..read(name, who)
    }
}

/// A step of the consent ceremony other than the approval.
const fn own_delegation(name: &'static str) -> OpDecl {
    OpDecl {
        never_asks: Some(NeverAsks::OwnDelegation),
        ..read(name, Who::AnyMember)
    }
}

/// A move of a tenant between versions.
const fn version_move(name: &'static str, who: Who) -> OpDecl {
    OpDecl {
        never_asks: Some(NeverAsks::VersionMove),
        ..write(name, who, Situation::Deploying)
    }
}

impl OpDecl {
    const fn needs(self, needs: Needs) -> OpDecl {
        OpDecl { needs, ..self }
    }

    const fn while_paused(self) -> OpDecl {
        OpDecl {
            while_paused: true,
            ..self
        }
    }

    const fn shown_once(self, secret: ShownOnce) -> OpDecl {
        OpDecl {
            shown_once: Some(secret),
            ..self
        }
    }

    const fn deployment_only(self, fields: &'static [&'static str]) -> OpDecl {
        OpDecl {
            deployment_only: fields,
            ..self
        }
    }
}

/// Every op family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    CallersOf,
    Exit,
    Attest,
    Bucket,
    Apply,
    Reap,
    TenantCreate,
    Members,
    Leave,
    OwnTenants,
    Pause,
    TenantProviders,
    Consent,
    Profiles,
    Deploy,
    Peers,
    Clones,
    Branches,
    Rehearsals,
    Windows,
    TenantBuilds,
    RevokedMoves,
    People,
    Admission,
    Origins,
    Grantees,
    Credentials,
    Identity,
    Shares,
    Invites,
    SelfServe,
    Guest,
    SessionPolicy,
    GuessLimits,
    Touches,
    EmailPolicy,
    ShareLinks,
    ObservedCost,
    GrantKeys,
    Secrets,
    FnRuns,
    CommandLog,
    TenantList,
    Settings,
    Quotas,
    SecurityRecord,
}

impl Family {
    /// Every family, in the order the catalogue serves their specs
    /// (`specs.snapshot`). One left out is never constructed, which the
    /// compiler reports.
    pub const ALL: [Family; 46] = [
        Family::CallersOf,
        Family::Exit,
        Family::Attest,
        Family::Bucket,
        Family::Apply,
        Family::Reap,
        Family::TenantCreate,
        Family::Members,
        Family::Leave,
        Family::OwnTenants,
        Family::Pause,
        Family::TenantProviders,
        Family::Consent,
        Family::Profiles,
        Family::Deploy,
        Family::Peers,
        Family::Clones,
        Family::Branches,
        Family::Rehearsals,
        Family::Windows,
        Family::TenantBuilds,
        Family::RevokedMoves,
        Family::People,
        Family::Admission,
        Family::Origins,
        Family::Grantees,
        Family::Credentials,
        Family::Identity,
        Family::Shares,
        Family::Invites,
        Family::SelfServe,
        Family::Guest,
        Family::SessionPolicy,
        Family::GuessLimits,
        Family::Touches,
        Family::EmailPolicy,
        Family::ShareLinks,
        Family::ObservedCost,
        Family::GrantKeys,
        Family::Secrets,
        Family::FnRuns,
        Family::CommandLog,
        Family::TenantList,
        Family::Settings,
        Family::Quotas,
        Family::SecurityRecord,
    ];

    /// The family's ops.
    pub fn ops(self) -> &'static [OpDecl] {
        use Situation::{
            AccountSecurity, ApiKeys, ApprovingDelegation, BreakingGlass, CreatingTenant,
            DeletingTenant, Deploying, ExportImport, Membership, Recovery, TenantStorage,
        };
        use Who::{AnyMember, Granted, Manager, Owner, OwnerOrAllowedManager};
        match self {
            // The managers' to read: an audit surface its own administrator
            // cannot read pushes deployments to hand out owner.
            Family::CallersOf => {
                const OPS: &[OpDecl] = &[read(kit::CALLERS_OF, Manager).while_paused()];
                OPS
            }
            // Ending a space and disclosing all of it are not
            // administration, so they are the owner's alone. A paused
            // tenant can still leave; loading a bundle into it is something
            // new happening. The import has its own folder, so a deployment
            // may let tenants leave and stage nothing.
            Family::Exit => {
                const OPS: &[OpDecl] = &[
                    write(exit_ops::EXPORT, Owner, ExportImport)
                        .while_paused()
                        .needs(Needs::ExitBundles),
                    write(exit_ops::IMPORT, Owner, ExportImport).needs(Needs::ImportBundles),
                    write(exit_ops::DELETE, Owner, DeletingTenant)
                        .while_paused()
                        .needs(Needs::ExitBundles),
                ];
                OPS
            }
            // Nominating where a space's history is published names a third
            // party who will hold signed statements about its chain
            // forever: a custody decision, as export is. Reading the
            // destination back, and the deliveries to it that gave up, are
            // the owner's who set it (owner, 2026-10-05). A proof is
            // positions, digests and signatures: less than `callersOf`
            // discloses, so the managers' too.
            Family::Attest => {
                const SIGNER: Needs = Needs::CheckpointSigner;
                const OPS: &[OpDecl] = &[
                    write(attest_ops::ATTEST_TO, Owner, TenantStorage).needs(SIGNER),
                    read(attest_ops::CHAIN_PROOF, Manager)
                        .while_paused()
                        .needs(SIGNER),
                    read(attest_ops::ATTESTATION, Owner)
                        .while_paused()
                        .needs(SIGNER),
                    read(attest_ops::ATTESTATION_DEAD_LETTERS, Owner)
                        .while_paused()
                        .needs(SIGNER),
                ];
                OPS
            }
            // Attaching a bucket decides where a space's files live and who
            // can read them, which decides what leaving the platform means.
            // Detaching is the same decision run back (owner, 2026-10-05).
            Family::Bucket => {
                const OPS: &[OpDecl] = &[
                    write(bucket_ops::ATTACH_BUCKET, Owner, TenantStorage)
                        .needs(Needs::AttachedBuckets),
                    write(bucket_ops::DETACH_BUCKET, Owner, TenantStorage)
                        .needs(Needs::AttachedBuckets),
                ];
                OPS
            }
            // 27aq. Leaving is every member's own act: any role may ask, and
            // the program's release rule decides. A guest keeps
            // `/auth/share/leave`.
            Family::Leave => {
                const OPS: &[OpDecl] = &[write(release_ops::LEAVE, AnyMember, Membership)];
                OPS
            }
            // The person's own tenants (owner, 2026-09-29). It answers about
            // the caller and acts on no space, so it asks nothing, strict or
            // not (`kit::person_scoped`).
            Family::OwnTenants => {
                const OPS: &[OpDecl] = &[read(kit::MY_TENANTS, AnyMember).while_paused()];
                OPS
            }
            // 27ar. Pausing a tenant is a deployment operation (owner,
            // 2026-10-05): the deployment owner's two answer only in its own
            // space, and the tenant's two are the app developer's to grant.
            // All four answer while paused, or a resume could not.
            Family::Pause => {
                const OPS: &[OpDecl] = &[
                    write(pause::PAUSE, Granted(pause::PAUSE_ROLES_ENV), Membership).while_paused(),
                    write(pause::RESUME, Granted(pause::RESUME_ROLES_ENV), Membership)
                        .while_paused(),
                    write(pause::PAUSE_TENANT, Owner, Deploying).while_paused(),
                    write(pause::RESUME_TENANT, Owner, Deploying).while_paused(),
                ];
                OPS
            }
            // The tenant's own move off a revoked version is the app
            // developer's to grant (owner, 2026-11-05). Its version and
            // label (§1.9) are its managers' to read, as its other settings
            // are.
            Family::RevokedMoves => {
                const OPS: &[OpDecl] = &[
                    version_move(revoked_moves::MOVE_SELF, Granted(revoked_moves::ROLES_ENV))
                        .deployment_only(&["from", "to", "ordinal", "chosenBy"]),
                    read(revoked_moves::VERSION_SELF, Manager)
                        .deployment_only(&["version", "ordinal", "label"]),
                ];
                OPS
            }
            // G1 to G3 and what followed: the program's history, its
            // versions, environments, plans and rollouts are the
            // deployment's, on `APPLY`'s terms.
            Family::Deploy => {
                const OPS: &[OpDecl] = &[
                    read(deploy_ops::VERSIONS, Owner),
                    write(deploy_ops::ACTIVATE, Owner, Deploying),
                    write(deploy_ops::PLAN, Owner, Deploying),
                    write(deploy_ops::LABEL, Owner, Deploying),
                    read(deploy_ops::DIFF, Owner),
                    write(deploy_ops::REVOKE, Owner, Deploying),
                    write(deploy_ops::UNREVOKE, Owner, Deploying),
                    read(deploy_ops::REVOKED, Owner),
                    version_move(deploy_ops::PIN, Owner),
                    read(deploy_ops::TENANT_VERSION, Owner),
                    version_move(deploy_ops::MOVE_OFF_REVOKED, Owner),
                    version_move(deploy_ops::SET_MOVE_TARGET, Owner),
                    read(deploy_ops::VERSION_SETTINGS, Owner),
                    write(deploy_ops::SET_VERSION_SETTING, Owner, Deploying),
                    read(deploy_ops::ENVIRONMENTS, Owner),
                    write(deploy_ops::REGISTER_ENVIRONMENT, Owner, Deploying),
                    write(deploy_ops::SET_OWN_ENVIRONMENT, Owner, Deploying),
                    write(deploy_ops::REMOVE_ENVIRONMENT, Owner, Deploying),
                    write(deploy_ops::RENAME_ENVIRONMENT, Owner, Deploying),
                    read(deploy_ops::VERSION_SOURCE, Owner),
                    write(deploy_ops::PROMOTE, Owner, Deploying),
                    write(deploy_ops::SET_ENVIRONMENT_DOOR, Owner, Deploying),
                    write(deploy_ops::SET_PROMOTION_SETTING, Owner, Deploying),
                    write(deploy_ops::EVOLVE, Owner, Deploying),
                    read(deploy_ops::PLANS, Owner),
                    write(deploy_ops::REPLAY, Owner, Deploying),
                    read(deploy_ops::ROLLBACK_CHECK, Owner),
                    read(deploy_ops::FAILURES, Owner),
                    write(deploy_ops::REVERT_SOAK, Owner, Deploying),
                    write(deploy_ops::CLOSE_SOAK, Owner, Deploying),
                    version_move(deploy_ops::ROLLOUT_START, Owner),
                    read(deploy_ops::ROLLOUT_STATUS, Owner),
                    version_move(deploy_ops::ROLLOUT_RESUME, Owner),
                    version_move(deploy_ops::ROLLOUT_SKIP, Owner),
                    version_move(deploy_ops::ROLLOUT_RETRY, Owner),
                    version_move(deploy_ops::ROLLOUT_ABORT, Owner),
                    version_move(deploy_ops::ROLLOUT_FINISH, Owner),
                    version_move(deploy_ops::ROLLOUT_HOLD, Owner),
                    read(deploy_ops::ORPHANS, Owner),
                    write(deploy_ops::PRUNE, Owner, Deploying),
                    write(deploy_ops::REMOVE_VERSION, Owner, Deploying),
                    read(deploy_ops::BACKUPS, Owner),
                ];
                OPS
            }
            // 11-4b. A person lends their own rights, whatever their role,
            // and the delegation never exceeds that role. Only the approval
            // asks for presence. With no agent named in
            // `ORDO_DELEGATION_AGENTS` there is nothing for the five to find.
            Family::Consent => {
                const OPS: &[OpDecl] = &[
                    own_delegation(consent::REVIEW),
                    write(consent::APPROVE, AnyMember, ApprovingDelegation),
                    own_delegation(consent::DECLINE),
                    own_delegation(consent::MINE),
                    own_delegation(consent::REVOKE),
                ];
                OPS
            }
            // E4. How open a space is, is the owner's to decide, and to read.
            Family::Admission => {
                const OPS: &[OpDecl] = &[
                    write(admission::SET_ADMISSION, Owner, Membership)
                        .deployment_only(&["ceiling"]),
                    read(admission::ADMISSION, Owner)
                        .while_paused()
                        .deployment_only(&["ceiling"]),
                ];
                OPS
            }
            // Which other sites' pages may read the tenant's answers
            // (`design-public-path.md` §8). A stolen session that adds an
            // origin keeps a way in after it ends, so it reads as account
            // security.
            Family::Origins => {
                const OPS: &[OpDecl] = &[
                    write(tenant_origins::SET_ORIGINS, Owner, AccountSecurity),
                    read(tenant_origins::ORIGINS, Owner),
                ];
                OPS
            }
            // Which calling spaces of other deployments the tenant lets in is
            // its owner's to decide, and gives lasting reach to chosen data,
            // as a share link does (owner, 2026-12-15,
            // `federation-service-calls-past-own-space` asks 1 and 2). The
            // list is the managers' to read too, as `callersOf` is. While
            // paused, turning one off answers; letting one in is refused by
            // the op itself (`pause::held`).
            Family::Grantees => {
                const OPS: &[OpDecl] = &[
                    write(space_grantees::SET_GRANTEE, Owner, Membership).while_paused(),
                    read(space_grantees::GRANTEES, Manager).while_paused(),
                ];
                OPS
            }
            // E6. Making a person, and taking a credential from a person, are
            // the owner's.
            Family::Credentials => {
                const OPS: &[OpDecl] = &[
                    write(credential_ops::CREATE_PERSON, Owner, Membership),
                    write(credential_ops::RESET_CREDENTIAL, Owner, Recovery),
                    write(credential_ops::SET_TEMPORARY_PASSWORD, Owner, Recovery),
                ];
                OPS
            }
            // Recovery R5. Restoring a person's way in, and making a tenant's
            // owner, are the deployment owner's, and answer in its own space.
            // A tenant's manager may be allowed three of them
            // (`ORDO_RECOVERY_MANAGERS`, off unless set): recovering a member,
            // approving one, and objecting to a case about the tenant's owner
            // (owner, 2026-10-24).
            Family::Identity => {
                const OPS: &[OpDecl] = &[
                    write(identity_ops::RECOVER, Owner, Recovery),
                    write(identity_ops::RECOVERY_TICKET, Owner, Recovery),
                    write(identity_ops::CANCEL_RECOVERY, Owner, Recovery),
                    write(identity_ops::SUCCEED_OWNER, Owner, Recovery),
                    write(
                        identity_ops::RECOVER_MEMBER,
                        OwnerOrAllowedManager,
                        Recovery,
                    ),
                    write(identity_ops::SET_RECOVERY_POLICY, Owner, Recovery),
                    write(identity_ops::APPROVE_RECOVERY, Owner, Recovery),
                    write(
                        identity_ops::APPROVE_MEMBER_RECOVERY,
                        OwnerOrAllowedManager,
                        Recovery,
                    ),
                    write(
                        identity_ops::OBJECT_TO_CASE,
                        OwnerOrAllowedManager,
                        Recovery,
                    ),
                    write(identity_ops::RESOLVE_OBJECTION, Owner, Recovery),
                    read(identity_ops::OPEN_CASES, Owner),
                    write(identity_ops::CLOSE_CONTEST, Owner, Recovery),
                ];
                OPS
            }
            Family::Shares => {
                const OPS: &[OpDecl] = &[
                    write(share_ops::SHARE, Manager, Membership),
                    write(share_ops::REVOKE_SHARE, Manager, Membership).while_paused(),
                    read(share_ops::SHARES, Manager).while_paused(),
                ];
                OPS
            }
            Family::Invites => {
                const OPS: &[OpDecl] = &[
                    write(invite_ops::INVITE, Manager, Membership),
                    read(invite_ops::INVITATIONS, Manager).while_paused(),
                    write(invite_ops::REVOKE_INVITATION, Manager, Membership).while_paused(),
                ];
                OPS
            }
            // P2. Whether a sign-in gives a person a tenant, and how many
            // sign-ups an hour.
            Family::SelfServe => {
                const OPS: &[OpDecl] = &[write(self_serve::SET_SELF_SERVE, Owner, Deploying)];
                OPS
            }
            // §7A. Whether a new guest may be made.
            Family::Guest => {
                const OPS: &[OpDecl] = &[write(crate::auth::guest::SET_GUEST, Owner, Deploying)];
                OPS
            }
            // How long sessions last: a tenant's own values are its owner's,
            // unless the app developer's access template says otherwise.
            Family::SessionPolicy => {
                const OPS: &[OpDecl] = &[
                    write(session_policy::SET_APP, Owner, Deploying),
                    write(session_policy::SET_TENANT, Owner, Membership)
                        .deployment_only(SESSION_SOURCES),
                    read(session_policy::READ_TENANT, Manager).deployment_only(SESSION_SOURCES),
                ];
                OPS
            }
            // The password slowdown, on the session policy's terms.
            Family::GuessLimits => {
                const OPS: &[OpDecl] = &[
                    write(guess_limits::SET_APP, Owner, Deploying),
                    write(guess_limits::SET_TENANT, Owner, Membership)
                        .deployment_only(crate::guess_limits::LAYER_FIELDS),
                ];
                OPS
            }
            // Which touches tenants may choose is the deployment owner's; a
            // tenant's own choice is its owner's (owner, 2026-11-05), and
            // lowering one is lasting harm a stolen session could do. Reading
            // a tenant's touches is the manager's too.
            Family::Touches => {
                const OPS: &[OpDecl] = &[
                    read(tenant_touches::TOUCHES, Owner),
                    write(tenant_touches::EXPOSE, Owner, Deploying),
                    read(tenant_touches::SPACE_TOUCHES, Manager).deployment_only(TOUCH_LAYERS),
                    write(tenant_touches::SET_TOUCH, Owner, AccountSecurity)
                        .deployment_only(TOUCH_LAYERS),
                ];
                OPS
            }
            // Whether a person must have a verified email address.
            Family::EmailPolicy => {
                const OPS: &[OpDecl] = &[write(contact_email::SET_POLICY, Owner, Deploying)];
                OPS
            }
            // L1. Minting, revoking and listing are the manager's and the
            // owner's, like `share`. How long a tenant's links live and its
            // password limits are its owner's; the app developer's limits
            // answer only in the deployment's own space.
            Family::ShareLinks => {
                const OPS: &[OpDecl] = &[
                    write(share_links::SHARE_LINK, Manager, Membership).shown_once(ShownOnce {
                        whose: "link's",
                        undone: "was shared",
                        if_lost: "revoke that link and make another",
                    }),
                    write(share_links::REVOKE_LINK, Manager, Membership).while_paused(),
                    read(share_links::LINKS, Manager).while_paused(),
                    write(share_links::SET_LINK_LIFETIME, Owner, Membership)
                        .deployment_only(&["source", "deploymentDefaultSecs"]),
                    write(share_links::SET_LINK_PASSWORD, Manager, Membership),
                    write(share_links::SET_LINK_MAX_OPENS, Manager, Membership),
                    write(share_links::SET_PASSWORD_LIMITS, Owner, Membership)
                        .deployment_only(crate::link_password::LAYER_FIELDS),
                    write(share_links::SET_APP_PASSWORD_LIMITS, Owner, Deploying),
                ];
                OPS
            }
            // Observed op cost (`plan-tiers.md`, ruled 2026-10-23).
            Family::ObservedCost => {
                const OPS: &[OpDecl] = &[read(observed_cost::OBSERVED_COST, Owner)];
                OPS
            }
            // API keys. A key gives standing access to the deployment as
            // itself, so it asks by default and `ORDO_STEP_UP_EXEMPT_OPS`
            // takes it off (owner, 2026-12-27). `rotateKey` (increment K5)
            // asks the same.
            Family::GrantKeys => {
                const OPS: &[OpDecl] = &[
                    write(grant_keys::ISSUE, Owner, ApiKeys).shown_once(ShownOnce {
                        whose: "key's",
                        undone: "was issued",
                        if_lost: "revoke that key and issue another",
                    }),
                    read(grant_keys::KEYS, Owner),
                    write(grant_keys::REVOKE, Owner, ApiKeys),
                ];
                OPS
            }
            // Backend functions: the app secrets.
            Family::Secrets => {
                const OPS: &[OpDecl] = &[
                    write(secrets::SET, Owner, Deploying),
                    read(secrets::LIST, Owner),
                    write(secrets::REMOVE, Owner, Deploying),
                ];
                OPS
            }
            // Backend functions: every function run, and its log.
            Family::FnRuns => {
                const OPS: &[OpDecl] = &[read(fn_runs::RUNS, Owner), read(fn_runs::RUN, Owner)];
                OPS
            }
            // One tenant's command log. A prune destroys part of a tenant's
            // audit record for good, and a revert and its plan change a
            // tenant's data and show its values, so they ask where
            // destroying a tenant does.
            Family::CommandLog => {
                const OPS: &[OpDecl] = &[
                    read(command_log_ops::PRUNE_FLOOR, Owner),
                    write(command_log_ops::PRUNE_LOG, Owner, DeletingTenant),
                    read(command_log_ops::LOG_CONSUMERS, Owner),
                    write(command_log_ops::RETIRE_LISTENER, Owner, Deploying),
                    read(command_log_ops::ROUTINE_RUN, Owner),
                    write(command_log_ops::PLAN_REVERT, Owner, DeletingTenant),
                    write(command_log_ops::REVERT_GROUP, Owner, DeletingTenant),
                    // The deployed routine runs again, as it would have:
                    // no value is shown and nothing is destroyed, so it
                    // asks where retiring a listener does.
                    write(command_log_ops::REPLAY_DEAD_LETTERS, Owner, Deploying),
                ];
                OPS
            }
            // G4. The list of every tenant.
            Family::TenantList => {
                const OPS: &[OpDecl] = &[read(fleet::TENANTS, Owner)];
                OPS
            }
            // G7. Every setting the deployment took, and from where.
            Family::Settings => {
                const OPS: &[OpDecl] = &[read(settings::SETTINGS, Owner)];
                OPS
            }
            // G9. How much a tenant may use.
            Family::Quotas => {
                const OPS: &[OpDecl] = &[
                    read(quotas::QUOTAS, Owner),
                    write(quotas::SET_QUOTA, Owner, Deploying),
                ];
                OPS
            }
            // G8. The deployment's own security record names suspects across
            // every tenant.
            Family::SecurityRecord => {
                const OPS: &[OpDecl] = &[read(security_record::EVENTS, Owner)];
                OPS
            }
            // 18l. Owner, and then narrower still: `DeploymentOps::apply`
            // refuses unless the bound space is the platform's own, because
            // the question is also whose deployment. A manager administers
            // who may do what inside a space; replacing the program every
            // space runs is not that.
            Family::Apply => {
                const OPS: &[OpDecl] = &[write(apply_op::APPLY, Owner, Deploying)];
                OPS
            }
            // Staging clones (`plan-versions.md` §3.4): the deployment's, on
            // `APPLY`'s terms. A clone discloses a tenant, masked.
            Family::Clones => {
                const OPS: &[OpDecl] = &[
                    read(clones::CLONE_KEY, Owner),
                    write(clones::SET_CLONE_KEY, Owner, Deploying),
                    write(clones::CLONE_OUT, Owner, Deploying),
                    write(clones::CLONE_IN, Owner, Deploying),
                    read(clones::CLONES, Owner),
                    read(clones::SINKS, Owner),
                    write(clones::SET_CLONE_SETTING, Owner, Deploying),
                ];
                OPS
            }
            // Dev branches (`plan-versions.md` §3.3): the deployment's, on
            // `APPLY`'s terms. Deleting one drops its tenant's database.
            Family::Branches => {
                const OPS: &[OpDecl] = &[
                    read(branch_ops::BRANCHES, Owner),
                    write(branch_ops::DELETE_BRANCH, Owner, Deploying),
                    write(branch_ops::SET_SETTING, Owner, Deploying),
                ];
                OPS
            }
            Family::Reap => {
                const OPS: &[OpDecl] = &[write(reap_op::REAP, Owner, DeletingTenant)];
                OPS
            }
            // 17aa. Owner, and `TenantOps::create` refuses unless the bound
            // space is the platform's own: creating the next tenant decides
            // who the deployment serves and who pays for it.
            Family::TenantCreate => {
                const OPS: &[OpDecl] = &[write(crate::tenant_ops::CREATE, Owner, CreatingTenant)];
                OPS
            }
            // E3. Who is in a space, and at what level, is the owner's to
            // decide (`crate::member_ops`). An owner can still remove a
            // departing employee during a pause.
            Family::Members => {
                const OPS: &[OpDecl] = &[
                    write(member_ops::ADMIT, Owner, Membership),
                    write(member_ops::SET_ROLE, Owner, Membership).while_paused(),
                    write(member_ops::SUSPEND, Owner, Membership).while_paused(),
                    write(member_ops::REINSTATE, Owner, Membership).while_paused(),
                    write(member_ops::REMOVE, Owner, Membership).while_paused(),
                ];
                OPS
            }
            // L1 (owner, 2026-10-09). A tenant's own sign-in providers are
            // its owner's to add, change, retire and read. A stolen session
            // that adds one keeps a way in after it ends.
            Family::TenantProviders => {
                const OPS: &[OpDecl] = &[
                    write(tenant_providers::ADD, Owner, AccountSecurity),
                    write(tenant_providers::UPDATE, Owner, AccountSecurity),
                    write(tenant_providers::RETIRE, Owner, AccountSecurity),
                    read(tenant_providers::LIST, Owner),
                ];
                OPS
            }
            // 27ah. A tenant's own profile and groups. Who may call what is
            // read back while paused.
            Family::Profiles => {
                const OPS: &[OpDecl] = &[
                    read(profile_ops::PROFILE, Manager).while_paused(),
                    write(profile_ops::SET_OP_ACCESS, Manager, Membership),
                    write(profile_ops::RESET_OP_ACCESS, Manager, Membership),
                    write(profile_ops::SET_MEMBER_ACCESS, Manager, Membership),
                    write(profile_ops::CREATE_GROUP, Manager, Membership),
                    write(profile_ops::ADD_TO_GROUP, Manager, Membership),
                    write(profile_ops::REMOVE_FROM_GROUP, Manager, Membership),
                    write(profile_ops::DELETE_GROUP, Manager, Membership),
                    read(profile_ops::GROUPS, Manager).while_paused(),
                ];
                OPS
            }
            // G5. Who is in the tenant and what they may do.
            Family::People => {
                const OPS: &[OpDecl] = &[
                    read(people_ops::MEMBERS, Manager).while_paused(),
                    read(people_ops::GRANTS, Manager).while_paused(),
                    read(people_ops::GROUP_MEMBERS, Manager).while_paused(),
                    read(people_ops::CALLABLE_BY, Manager).while_paused(),
                ];
                OPS
            }
            // Between Ordo deployments (`plan-federation-grants.md` §4): the
            // deployment's, on `APPLY`'s terms. Another deployment reaches
            // the two it calls only through the door for other deployments
            // (`crate::peer_door`), as itself, never through a role. Letting
            // a calling space in through the grantee is the granter's
            // `setGrantee`, from the grantee's side: it asks as that does.
            Family::Peers => {
                const OPS: &[OpDecl] = &[
                    read(peers::GRANT, Owner),
                    write(peers::RECORD_USE, Owner, Deploying),
                    write(peers::REGISTER_KEY, Owner, Deploying),
                    write(peers::ROTATE_KEY, Owner, Deploying),
                    write(peers::SET_GRANTEE, Owner, Membership),
                    read(peers::KEY_STATUS, Owner),
                ];
                OPS
            }
            // The signed rehearsal (§3.2, 12b): the deployment's, on
            // `APPLY`'s terms. A `clone.readers` person may also rehearse
            // (Q12): the door lets them, not a role. Breaking glass on the
            // gate always asks the deployment owner to reauth, at every
            // level (owner, 2026-11-25).
            Family::Rehearsals => {
                const OPS: &[OpDecl] = &[
                    write(rehearsals::REHEARSE, Owner, Deploying),
                    read(rehearsals::REHEARSALS, Owner),
                    write(rehearsals::ACCEPT, Owner, Deploying),
                    write(rehearsals::BREAK_GLASS, Owner, BreakingGlass),
                ];
                OPS
            }
            // Maintenance windows (owner, 2026-11-04): the app developer's
            // contract with each tenant, set by the deployment owner on
            // `APPLY`'s terms. A tenant has no say in them through Ordo.
            Family::Windows => {
                const OPS: &[OpDecl] = &[
                    read(window_ops::WINDOWS, Owner),
                    write(window_ops::SET_WINDOW, Owner, Deploying),
                    write(window_ops::DELETE_WINDOW, Owner, Deploying),
                    write(window_ops::SKIP_WINDOW, Owner, Deploying),
                    write(window_ops::DELETE_SKIP, Owner, Deploying),
                ];
                OPS
            }
            // Tenant builds (versions increment 16): the deployment's, on
            // `APPLY`'s terms.
            Family::TenantBuilds => {
                const OPS: &[OpDecl] = &[
                    read(tenant_builds::BUILDS, Owner),
                    write(tenant_builds::SET_BUILD, Owner, Deploying),
                    write(tenant_builds::JOIN_BUILD, Owner, Deploying),
                    write(tenant_builds::LEAVE_BUILD, Owner, Deploying),
                    write(tenant_builds::REMOVE_BUILD, Owner, Deploying),
                ];
                OPS
            }
        }
    }
}

/// `op`'s family and its row. `None` for a name that is no platform op.
pub fn declared(op: &str) -> Option<(Family, &'static OpDecl)> {
    Family::ALL
        .into_iter()
        .find_map(|f| f.ops().iter().find(|d| d.name == op).map(|d| (f, d)))
}

/// Is `name` one of this build's platform ops? The same answer as asking
/// whether `platform_ops::specs` has an op of that name, without building
/// every spec.
pub fn is_platform_op(name: &str) -> bool {
    declared(name).is_some()
}

/// The situation a platform op that changes something falls in, from its
/// row. `None` for a read, for a step of the consent ceremony that never
/// asks, and for a name that is no platform op.
pub fn situation_of(op: &str) -> Option<Situation> {
    declared(op).and_then(|(_, d)| d.asks)
}

/// Why `op` asks for no touch whatever the level and the settings say, when
/// it never does.
pub fn never_asks(op: &str) -> Option<NeverAsks> {
    declared(op).and_then(|(_, d)| d.never_asks)
}

/// May every member call `op`, whatever their role?
pub fn any_member(op: &str) -> bool {
    declared(op).is_some_and(|(_, d)| d.who == Who::AnyMember)
}

/// Does `level` ask a person for a touch on this platform write? An op
/// [`situation_of`] does not place asks.
pub fn asks_for_op(level: SecurityLevel, op: &str) -> bool {
    situation_of(op).is_none_or(|s| level.asks(s))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn rows() -> impl Iterator<Item = (Family, &'static OpDecl)> {
        Family::ALL
            .into_iter()
            .flat_map(|f| f.ops().iter().map(move |d| (f, d)))
    }

    /// A row and no spec, a spec and no row, or a row in the wrong family.
    #[test]
    fn each_familys_rows_are_its_specs() {
        for f in Family::ALL {
            let rows: BTreeSet<String> = f.ops().iter().map(|d| d.name.to_string()).collect();
            let specs: BTreeSet<String> = super::super::specs::of_family(f)
                .into_iter()
                .map(|s| s.name)
                .collect();
            assert_eq!(rows, specs, "{f:?}");
        }
    }

    #[test]
    fn a_write_names_what_it_asks_and_a_read_does_not() {
        for (f, d) in rows() {
            let spec = super::super::specs::of_family(f)
                .into_iter()
                .find(|s| s.name == d.name)
                .expect("each row has a spec");
            // A step of the consent ceremony says for itself that it never
            // asks, read or write.
            assert_eq!(
                spec.kind != ordo_api::OpKind::Read
                    && d.never_asks != Some(NeverAsks::OwnDelegation),
                d.asks.is_some(),
                "{}: `write` in the table is a spec that changes something",
                d.name
            );
        }
    }

    #[test]
    fn an_op_is_declared_once() {
        let mut seen = BTreeSet::new();
        for (_, d) in rows() {
            assert!(seen.insert(d.name), "{} is declared twice", d.name);
        }
    }

    /// `Granted` is said of the ops a setting names roles for, and of no
    /// others.
    #[test]
    fn a_granted_op_has_a_setting_that_names_its_roles() {
        let pausing = crate::pause::PausePolicy::deployment_only();
        let moving = revoked_moves::MovePolicy::default();
        for (_, d) in rows() {
            let named = pausing.roles_for(d.name).or(moving.roles_for(d.name));
            assert_eq!(
                matches!(d.who, Who::Granted(_)),
                named.is_some(),
                "{}",
                d.name
            );
        }
    }

    /// Breaking glass on the rehearsal gate asks at every level.
    #[test]
    fn breaking_glass_asks_at_the_lowest_level() {
        assert!(asks_for_op(SecurityLevel::Low, rehearsals::BREAK_GLASS));
        assert!(!asks_for_op(SecurityLevel::Standard, apply_op::APPLY));
    }

    /// A write with no row asks a person at every level.
    #[test]
    fn an_op_with_no_row_asks_at_the_lowest_level() {
        assert_eq!(situation_of("std.deployment.somethingNew"), None);
        assert!(asks_for_op(
            SecurityLevel::Low,
            "std.deployment.somethingNew"
        ));
    }

    /// Each field held back is one the op answers, so a renamed field is not
    /// told to a tenant by mistake. `std.space.touches` nests 2 of its own.
    #[test]
    fn a_field_held_back_is_one_the_op_answers() {
        for (f, d) in rows().filter(|(_, d)| !d.deployment_only.is_empty()) {
            let spec = super::super::specs::of_family(f)
                .into_iter()
                .find(|s| s.name == d.name)
                .expect("each row has a spec");
            let answers: BTreeSet<&str> =
                spec.output_fields.iter().map(|f| f.name.as_str()).collect();
            for field in d.deployment_only {
                let nested = d.deployment_only == TOUCH_LAYERS && *field != "level";
                assert!(nested || answers.contains(field), "{}: {field}", d.name);
            }
        }
    }

    /// The layered limits name every field that says where a value came from.
    #[test]
    fn every_layer_word_is_held_back() {
        use crate::layered_limits::Family as _;
        for (fields, words) in [
            (
                crate::guess_limits::LAYER_FIELDS,
                crate::guess_limits::Field::ALL
                    .iter()
                    .flat_map(|f| [f.def().from_word, f.def().range_from_word])
                    .collect::<BTreeSet<_>>(),
            ),
            (
                crate::link_password::LAYER_FIELDS,
                crate::link_password::Field::ALL
                    .iter()
                    .flat_map(|f| [f.def().from_word, f.def().range_from_word])
                    .collect(),
            ),
        ] {
            assert_eq!(fields.iter().copied().collect::<BTreeSet<_>>(), words);
        }
    }

    /// The SDK mints no `Idempotency-Key` for an op the door refuses one on.
    #[test]
    fn the_sdk_knows_the_answers_shown_once() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../clients/ordo-sdk/src/core/client.ts"
        );
        let source = std::fs::read_to_string(path).expect("the SDK's client");
        let list = source
            .split_once("const SECRET_ANSWERS")
            .and_then(|(_, rest)| rest.split_once("])"))
            .map(|(list, _)| list)
            .expect("`SECRET_ANSWERS` in the SDK's client");
        let sdk: BTreeSet<&str> = list.split('\'').skip(1).step_by(2).collect();
        let door: BTreeSet<&str> = rows()
            .filter(|(_, d)| d.shown_once.is_some())
            .map(|(_, d)| d.name)
            .collect();
        assert_eq!(sdk, door, "SECRET_ANSWERS in {path}");
    }
}
