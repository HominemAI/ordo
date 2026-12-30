//! A platform op family is one declaration: the table every other place an
//! op used to be named by hand is read from (SOLID audit finding 5,
//! 2026-12-27).
//!
//! # Adding an op to a family
//!
//! Add its row in [`Family::ops`]. From the row come whether the name is a
//! platform op (`all_names`), who may call it by default (`gates`), what it
//! asks a person for ([`situation_of`]), whether it answers on a paused
//! tenant (`crate::pause`), whether the door refuses an `Idempotency-Key`
//! (`executor`) and that the binary registers it (`runtime::credentials`).
//! Then write its spec and its arm where the family's others are. A row with
//! no spec, a spec with no row, and a read declared as a write each fail a
//! test.
//!
//! # Adding a family
//!
//! Add a [`Family`] variant. `specs::of_family` and `PlatformOps::run_family`
//! match on it with no catch-all, so the compiler names both.
//!
//! # What is not here yet
//!
//! The families still named by hand are in `all_names::GROUPS`, and every
//! reader of this table falls back to the hand-written list for them.
//!
//! **A leaf.** It names op-name constants and sign-in's [`Situation`], never
//! a family's state or specs, so the presence policy, the pause gate and the
//! door can read it (`scripts/dep-graph/check.sh`).

// Where a family's own file reaches this table back, its names come from
// its leaf.
use crate::fn_runs::op_names as fn_runs;
use crate::secrets::op_names as secrets;
use crate::tenant_touches::op_names as tenant_touches;
use crate::{
    admission, command_log_ops, contact_email, credential_ops, fleet, grant_keys, guess_limits,
    invite_ops, observed_cost, quotas, security_record, self_serve, session_policy, settings,
    share_links, share_ops, space_grantees, tenant_origins,
};
use ordo_signin::recovery_ops as identity_ops;
use ordo_signin::security_level::{SecurityLevel, Situation};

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
    /// The security level situation a write falls in; `None` is a read.
    pub asks: Option<Situation>,
    /// Does it answer on a paused tenant? What does lets people look, or
    /// takes access away (`crate::pause::answers_while_paused`).
    pub while_paused: bool,
    pub shown_once: Option<ShownOnce>,
}

const fn read(name: &'static str, who: Who) -> OpDecl {
    OpDecl {
        name,
        who,
        asks: None,
        while_paused: false,
        shown_once: None,
    }
}

const fn write(name: &'static str, who: Who, asks: Situation) -> OpDecl {
    OpDecl {
        asks: Some(asks),
        ..read(name, who)
    }
}

impl OpDecl {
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
}

/// The families declared here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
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
    /// Every family. One left out is never constructed, which the compiler
    /// reports.
    pub const ALL: [Family; 23] = [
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
            AccountSecurity, ApiKeys, DeletingTenant, Deploying, Membership, Recovery,
        };
        use Who::{Manager, Owner, OwnerOrAllowedManager};
        match self {
            // E4. How open a space is, is the owner's to decide, and to read.
            Family::Admission => {
                const OPS: &[OpDecl] = &[
                    write(admission::SET_ADMISSION, Owner, Membership),
                    read(admission::ADMISSION, Owner).while_paused(),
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
                    write(session_policy::SET_TENANT, Owner, Membership),
                    read(session_policy::READ_TENANT, Manager),
                ];
                OPS
            }
            // The password slowdown, on the session policy's terms.
            Family::GuessLimits => {
                const OPS: &[OpDecl] = &[
                    write(guess_limits::SET_APP, Owner, Deploying),
                    write(guess_limits::SET_TENANT, Owner, Membership),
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
                    read(tenant_touches::SPACE_TOUCHES, Manager),
                    write(tenant_touches::SET_TOUCH, Owner, AccountSecurity),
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
                    write(share_links::SET_LINK_LIFETIME, Owner, Membership),
                    write(share_links::SET_LINK_PASSWORD, Manager, Membership),
                    write(share_links::SET_LINK_MAX_OPENS, Manager, Membership),
                    write(share_links::SET_PASSWORD_LIMITS, Owner, Membership),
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
        }
    }
}

/// `op`'s family and its row. `None` for a name no family here declares.
pub fn declared(op: &str) -> Option<(Family, &'static OpDecl)> {
    Family::ALL
        .into_iter()
        .find_map(|f| f.ops().iter().find(|d| d.name == op).map(|d| (f, d)))
}

/// The situation a platform op that changes something falls in: from the
/// op's row, or from sign-in's table for the families not declared here.
pub fn situation_of(op: &str) -> Option<Situation> {
    match declared(op) {
        Some((_, d)) => d.asks,
        None => ordo_signin::security_level::situation_of(op),
    }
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
            assert_eq!(
                spec.kind != ordo_api::OpKind::Read,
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
            assert!(
                !super::super::all_names::named_by_hand(d.name),
                "{} is declared here and in `all_names::GROUPS`",
                d.name
            );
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
