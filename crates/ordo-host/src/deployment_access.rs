//! The realm boundary at the door (`plan-identity-service.md` 4.3): what a
//! verified deployment token may reach.
//!
//! | Caller | Platform op, home space | [`TENANT_OPS_OPEN`] in a tenant | App op, any space | Other op in a tenant |
//! |---|---|---|---|---|
//! | Person, touch fresh | allowed | allowed | denied | denied |
//! | Person, touch stale | reads allowed, a write the touch gate names: `presence_required` | `presence_required` | denied | denied |
//! | Machine key | allowed with grant `deployment`, writes included | denied | denied | `std.space.import` with grant `import`; denied otherwise |
//!
//! A break-glass token is a person here: it carries a fresh touch.
//!
//! **A machine key's grants** (owner, 2026-11-05) are on its token
//! ([`ordo_identity::deployment_token::GRANTS`]). `deployment` is what every
//! key held before grants existed. `import` lets a system import into a
//! tenant: the developer gives it per key, off by default, and no touch is
//! asked. The bundle must still be staged under that tenant's own directory
//! (`exit_ops`), so the grant reaches only what the deployment owner staged.
//!
//! "A write the touch gate names" is the deployment's own presence policy
//! for platform ops (`presence.rs`, `ORDO_STEP_UP_EXEMPT_OPS`,
//! `ORDO_PRESENCE_ON_READS`), as the access engine holds it: the same gate
//! an app session meets, with `touched_at` as its presence. A machine key
//! needs no touch in the home space (owner, 2026-10-27, Q2).
//!
//! A tenant op asks for a touch in the last [`TENANT_REACH_SECS`], read or
//! write.
//!
//! **An app session is outside this table and reaches none of it**: an owner
//! of the deployment's own space owns the app's data there, and
//! [`deployments_own`] is what the door refuses them. With no identity
//! service nobody manages the deployment through the door.
//!
//! [`decide`] is the one decision. `IdentityAccess::check` runs it, and
//! `IdentityAccess::presence_required` asks it again after a denial.

use ordo_identity::deployment_token::{DeploymentClaims, DeploymentTokenError, Kind};
use ordo_secevent::{RecordedDecision, Subject, TokenFacts};

/// How recent a person's touch must be to reach a tenant's space at all:
/// the 300 seconds a touch keeps a session present.
pub const TENANT_REACH_SECS: u64 = 300;

/// The ops a deployment person may call in a tenant's own space, outside
/// the deployment's. The one list: nothing else lets a deployment person
/// leave the home space.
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
/// Owner succession (`std.space.succeedOwner`) answers in the deployment's
/// own space, so it is not listed here.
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

/// How far a token's `touched_at` may sit ahead of the door's clock.
const TOUCH_LEEWAY_SECS: u64 = ordo_identity::deployment_token::DEFAULT_LEEWAY_SECS;

/// The platform surfaces outside the op catalog that the door also checks
/// by name (`serve::authorize_in`): health, metrics, alerts, the security
/// record, usage.
const PLATFORM_SURFACES: [&str; 5] = [
    crate::serve::HEALTH_DEEP_OP,
    crate::serve::METRICS_OP,
    crate::serve::ALERTS_OP,
    crate::serve::SECEVENTS_OP,
    crate::serve::USAGE_OP,
];

/// Is `op` one of this build's platform ops, or a platform surface the door
/// checks by name?
pub fn is_platform_op(op: &str) -> bool {
    crate::platform_ops::is_platform_op(op) || PLATFORM_SURFACES.contains(&op)
}

/// Is `op` an act on the deployment itself, bound to its own space? Only a
/// deployment person or a machine key makes one: an app session, a
/// capability and an agent are refused it there, whatever role the person
/// holds in that space (`plan-identity-service.md` 4.3).
///
/// What a space's owner does in any space stays the app's: members,
/// admission, export, and that space's own security record. So does
/// `std.peer.setGrantee`, by which a person lets another deployment in to
/// their space.
pub fn deployments_own(op: &str) -> bool {
    crate::platform_ops::names::acts_on_the_deployment(op)
        || (crate::peer_ops::OPS.contains(&op) && op != crate::peer_ops::SET_GRANTEE)
        || [
            crate::tenant_ops::CREATE,
            crate::reap_op::REAP,
            crate::identity_ops::SUCCEED_OWNER,
        ]
        .contains(&op)
        || (PLATFORM_SURFACES.contains(&op) && op != crate::serve::SECEVENTS_OP)
}

/// What [`decide`] answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Realm {
    Allow,
    /// Allowed once the person touches again. Recorded as `StepUpStale`;
    /// the wire answers `presence_required`.
    PresenceRequired,
    /// Outside the realm. Recorded as [`RecordedDecision::OutsideDeploymentRealm`];
    /// the wire answers `access_denied`.
    Deny,
}

/// Was the touch at `touched_at` within `window` seconds of `now`?
fn fresh(touched_at: Option<u64>, window: u64, now: u64) -> bool {
    touched_at.is_some_and(|t| {
        t <= now.saturating_add(TOUCH_LEEWAY_SECS) && now.saturating_sub(t) <= window
    })
}

/// The realm table. `home` is the deployment's own space (`None` when the
/// door was not told it: then nothing is reached). `touch_window` is the
/// touch the op asks of a person in the home space, `None` for none.
pub fn decide(
    claims: &DeploymentClaims,
    home: Option<&str>,
    space: &str,
    op: &str,
    touch_window: Option<u64>,
    now: u64,
) -> Realm {
    let Some(home) = home else {
        return Realm::Deny;
    };
    if !is_platform_op(op) {
        return Realm::Deny;
    }
    let person = matches!(claims.kind, Kind::Person | Kind::Breakglass);
    if !person {
        return machine(claims, home, space, op);
    }
    if space == home {
        return match touch_window {
            None => Realm::Allow,
            Some(window) if fresh(claims.touched_at, window, now) => Realm::Allow,
            Some(_) => Realm::PresenceRequired,
        };
    }
    if !TENANT_OPS_OPEN.contains(&op) {
        return Realm::Deny;
    }
    if fresh(claims.touched_at, TENANT_REACH_SECS, now) {
        Realm::Allow
    } else {
        Realm::PresenceRequired
    }
}

/// The ops [`decide`] opens to a deployment token's holder in a tenant's own
/// space, given a fresh touch, for a list that tells them so
/// (`std.deployment.tenants`, `yourDeploymentOps`). `sub` is a verified
/// token's. A machine key has none of these: its grants are its own.
pub fn tenant_ops_of(sub: &str) -> &'static [&'static str] {
    match Kind::of_sub(sub) {
        Some(Kind::Person | Kind::Breakglass) => &TENANT_OPS_OPEN,
        Some(Kind::Machine) | None => &[],
    }
}

/// Does this token speak for the deployment owner: a person's, or a machine
/// key's with the deployment's grant? A machine key that may only import
/// does not. Said once, on the door's decision
/// (`ordo_api::AccessDecision::Allow`).
pub fn speaks_for_owner(claims: &DeploymentClaims) -> bool {
    match claims.kind {
        Kind::Person | Kind::Breakglass => true,
        Kind::Machine => claims.holds(ordo_identity::deployment_token::GRANT_DEPLOYMENT),
    }
}

/// **A person opening a staging clone** (`plan-versions.md` §3.4, owner
/// ruling 2026-11-23, Q12): the caller found the tenant is a clone and the
/// person may open it (`clones::CloneAccess`). A person with a touch in the
/// last [`TENANT_REACH_SECS`] runs the app's ops there; a stale touch is
/// asked again; a machine key is never let in.
pub fn clone_realm(claims: &DeploymentClaims, now: u64) -> Realm {
    if !matches!(claims.kind, Kind::Person | Kind::Breakglass) {
        return Realm::Deny;
    }
    if fresh(claims.touched_at, TENANT_REACH_SECS, now) {
        Realm::Allow
    } else {
        Realm::PresenceRequired
    }
}

/// A machine key's row of the table: never asked for a touch, and only
/// what its grants name.
fn machine(claims: &DeploymentClaims, home: &str, space: &str, op: &str) -> Realm {
    use ordo_identity::deployment_token::{GRANT_DEPLOYMENT, GRANT_IMPORT};
    // **Break-glass is a named person's act** (`plan-versions.md` §3.2
    // item 6: "a named deployment owner may promote with a recorded
    // reason"). No grant reaches it.
    if op == crate::rehearsals::BREAK_GLASS {
        return Realm::Deny;
    }
    let granted = if space == home {
        claims.holds(GRANT_DEPLOYMENT)
    } else {
        // A tenant, never the public `system` space everyone reads
        // (security audit 2026-11-05, L1).
        space != crate::provision::SYSTEM_SPACE
            && op == crate::exit_ops::IMPORT
            && claims.holds(GRANT_IMPORT)
    };
    if granted {
        Realm::Allow
    } else {
        Realm::Deny
    }
}

/// The security record's word for a deployment token that did not verify.
pub fn refused_as(e: &DeploymentTokenError) -> RecordedDecision {
    match e {
        DeploymentTokenError::WrongIssuer => RecordedDecision::DeploymentTokenWrongIssuer,
        DeploymentTokenError::WrongAudience => RecordedDecision::DeploymentTokenWrongAudience,
        DeploymentTokenError::Expired => RecordedDecision::DeploymentTokenExpired,
        DeploymentTokenError::Unverifiable(_)
        | DeploymentTokenError::NotYetValid
        | DeploymentTokenError::Malformed(_) => RecordedDecision::DeploymentTokenRefused,
    }
}

/// The security record's subject for a verified deployment token: `sub`,
/// with the token's `kind`, `client` and `sid` beside it (plan section 7).
pub fn subject(claims: &DeploymentClaims) -> Subject {
    Subject::deployment(
        &claims.sub,
        TokenFacts {
            kind: claims.kind.as_str().to_string(),
            client: claims.client.clone(),
            sid: claims.sid.clone(),
            from: None,
        },
    )
}

/// The metric's principal kind for a deployment token's holder.
pub fn metric_kind(claims: &DeploymentClaims) -> &'static str {
    match claims.kind {
        Kind::Person => "deployment-person",
        Kind::Machine => "deployment-machine",
        Kind::Breakglass => "deployment-breakglass",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ordo_identity::deployment_token::{audience, ROLE_ADMIN};

    const NOW: u64 = 10_000;
    const HOME: &str = "system";
    const APPLY: &str = "std.deployment.apply";

    fn person(touched_at: Option<u64>) -> DeploymentClaims {
        DeploymentClaims {
            iss: "https://id.example.com".into(),
            aud: audience("main"),
            sub: "p_1".into(),
            kind: Kind::Person,
            role: ROLE_ADMIN.into(),
            client: "console".into(),
            sid: "s_1".into(),
            touched_at,
            grants: Vec::new(),
            iat: NOW,
            exp: NOW + 600,
            jti: "j".into(),
        }
    }

    /// Every op that answers only in the deployment's own space is closed
    /// to an app session there, and a space owner's own ops are not.
    #[test]
    fn the_deployments_own_ops_are_told_from_a_space_owners() {
        for op in crate::platform_ops::specs().iter().map(|s| s.name.as_str()) {
            if op.starts_with("std.deployment.") || op.starts_with("std.identity.") {
                assert!(deployments_own(op), "{op}");
            }
            if TENANT_OPS_OPEN.contains(&op) || crate::platform_ops::person_scoped(op) {
                assert!(!deployments_own(op), "{op}");
            }
        }
        for op in [
            "std.space.create",
            "std.space.reap",
            "std.space.succeedOwner",
            "std.peer.grant",
            crate::serve::METRICS_OP,
            crate::serve::HEALTH_DEEP_OP,
        ] {
            assert!(deployments_own(op), "{op}");
        }
        for op in [
            "std.space.admit",
            "std.space.setAdmission",
            "std.peer.setGrantee",
            "listNotes",
        ] {
            assert!(!deployments_own(op), "{op}");
        }
    }

    #[test]
    fn every_tenant_open_op_is_a_platform_op() {
        for op in TENANT_OPS_OPEN {
            assert!(is_platform_op(op), "{op}");
        }
        assert!(is_platform_op(APPLY));
        assert!(!is_platform_op("notes.create"));
    }

    /// The set the door once built from the whole catalogue plus the
    /// surfaces is exactly what the name list answers.
    #[test]
    fn the_name_list_answers_as_the_catalogue_did() {
        let catalogue: std::collections::BTreeSet<String> = crate::platform_ops::specs()
            .into_iter()
            .map(|s| s.name)
            .chain(PLATFORM_SURFACES.iter().map(|s| s.to_string()))
            .collect();
        for op in &catalogue {
            assert!(is_platform_op(op), "{op}");
        }
        for surface in PLATFORM_SURFACES {
            assert!(is_platform_op(surface), "{surface}");
        }
        for near in ["std.deployment", "std.", "", "std.deployment.apply2"] {
            assert_eq!(is_platform_op(near), catalogue.contains(near), "{near}");
        }
    }

    /// What the list of tenants says a holder may call there is what the
    /// door decides, op by op.
    #[test]
    fn the_ops_told_to_a_holder_are_the_ops_decide_opens() {
        let fresh = person(Some(NOW - 10));
        let mut breakglass = fresh.clone();
        breakglass.kind = Kind::Breakglass;
        breakglass.sub = "breakglass:ops".into();
        let mut machine = person(None);
        machine.kind = Kind::Machine;
        machine.sub = "m_ci".into();
        machine.grants = vec![ordo_identity::deployment_token::GRANT_DEPLOYMENT.into()];
        for who in [&fresh, &breakglass, &machine] {
            for spec in crate::platform_ops::specs() {
                assert_eq!(
                    tenant_ops_of(&who.sub).contains(&spec.name.as_str()),
                    decide(who, Some(HOME), "tenant-a", &spec.name, None, NOW) == Realm::Allow,
                    "{} {}",
                    who.sub,
                    spec.name
                );
            }
        }
        assert!(!tenant_ops_of("p_1").is_empty());
        assert!(tenant_ops_of("usr_1").is_empty());
    }

    #[test]
    fn the_table_cell_by_cell() {
        let fresh = person(Some(NOW - 10));
        let stale = person(Some(NOW - 1_000));
        let mut machine = person(None);
        machine.kind = Kind::Machine;
        machine.sub = "m_ci".into();
        machine.grants = vec![ordo_identity::deployment_token::GRANT_DEPLOYMENT.into()];
        let tenant_op = TENANT_OPS_OPEN[0];
        let d = |c: &DeploymentClaims, space: &str, op: &str, w: Option<u64>| {
            decide(c, Some(HOME), space, op, w, NOW)
        };
        assert_eq!(d(&fresh, HOME, APPLY, Some(300)), Realm::Allow);
        assert_eq!(d(&stale, HOME, APPLY, Some(300)), Realm::PresenceRequired);
        assert_eq!(d(&stale, HOME, APPLY, None), Realm::Allow);
        assert_eq!(d(&machine, HOME, APPLY, Some(300)), Realm::Allow);
        assert_eq!(d(&fresh, "t1", tenant_op, None), Realm::Allow);
        assert_eq!(d(&stale, "t1", tenant_op, None), Realm::PresenceRequired);
        assert_eq!(d(&machine, "t1", tenant_op, None), Realm::Deny);
        assert_eq!(d(&fresh, "t1", APPLY, None), Realm::Deny);
        for c in [&fresh, &stale, &machine] {
            assert_eq!(d(c, HOME, "notes.create", None), Realm::Deny);
            assert_eq!(d(c, "t1", "notes.create", None), Realm::Deny);
        }
        assert_eq!(decide(&fresh, None, HOME, APPLY, None, NOW), Realm::Deny);
        // A touch from the future past the leeway is not a touch.
        let ahead = person(Some(NOW + 600));
        assert_eq!(d(&ahead, HOME, APPLY, Some(300)), Realm::PresenceRequired);
    }

    #[test]
    fn a_clone_opens_to_a_person_with_a_fresh_touch_alone() {
        let fresh = person(Some(NOW - 10));
        let stale = person(Some(NOW - TENANT_REACH_SECS - 10));
        let mut machine = person(None);
        machine.kind = Kind::Machine;
        assert_eq!(clone_realm(&fresh, NOW), Realm::Allow);
        assert_eq!(clone_realm(&stale, NOW), Realm::PresenceRequired);
        assert_eq!(clone_realm(&machine, NOW), Realm::Deny);
    }

    /// **Break-glass is a named person's act** (§3.2 item 6): a machine key
    /// with the `deployment` grant reaches every other platform op, and
    /// not this one. A person does.
    #[test]
    fn a_machine_key_never_breaks_glass() {
        let glass = crate::rehearsals::BREAK_GLASS;
        let mut machine = person(None);
        machine.kind = Kind::Machine;
        machine.grants = vec![ordo_identity::deployment_token::GRANT_DEPLOYMENT.into()];
        assert!(is_platform_op(glass));
        assert_eq!(
            decide(&machine, Some(HOME), HOME, glass, None, NOW),
            Realm::Deny
        );
        assert_eq!(
            decide(&machine, Some(HOME), HOME, APPLY, None, NOW),
            Realm::Allow
        );
        let fresh = person(Some(NOW - 10));
        assert_eq!(
            decide(&fresh, Some(HOME), HOME, glass, None, NOW),
            Realm::Allow
        );
    }

    /// **A system importing into a tenant** (owner, 2026-11-05): only with
    /// the `import` grant, only `std.space.import`, never asked for a touch.
    /// A key without `deployment` reaches nothing in the home space.
    #[test]
    fn a_machine_key_reaches_what_its_grants_name() {
        use ordo_identity::deployment_token::{GRANT_DEPLOYMENT, GRANT_IMPORT};
        let import = crate::exit_ops::IMPORT;
        let key = |grants: &[&str]| {
            let mut m = person(None);
            m.kind = Kind::Machine;
            m.sub = "m_sync".into();
            m.grants = grants.iter().map(|g| g.to_string()).collect();
            m
        };
        let d = |c: &DeploymentClaims, space: &str, op: &str| {
            decide(c, Some(HOME), space, op, Some(300), NOW)
        };
        let both = key(&[GRANT_DEPLOYMENT, GRANT_IMPORT]);
        let only_import = key(&[GRANT_IMPORT]);
        // Who reads what only the deployment owner is told.
        for (who, is) in [
            (&person(None), true),
            (&both, true),
            (&only_import, false),
            (&key(&[]), false),
        ] {
            assert_eq!(speaks_for_owner(who), is, "{:?}", who.grants);
        }
        let only_deployment = key(&[GRANT_DEPLOYMENT]);
        let none = key(&[]);
        assert_eq!(d(&both, "t1", import), Realm::Allow);
        assert_eq!(d(&only_import, "t1", import), Realm::Allow);
        assert_eq!(d(&only_deployment, "t1", import), Realm::Deny);
        assert_eq!(d(&none, "t1", import), Realm::Deny);
        // The grant is import, not the tenant.
        assert_eq!(d(&both, "t1", crate::exit_ops::EXPORT), Realm::Deny);
        assert_eq!(d(&both, "t1", TENANT_OPS_OPEN[0]), Realm::Deny);
        assert_eq!(d(&only_import, HOME, APPLY), Realm::Deny);
        assert_eq!(d(&none, HOME, APPLY), Realm::Deny);
        assert_eq!(d(&only_deployment, HOME, APPLY), Realm::Allow);
        // Where the home is not `system`, the public space is no tenant.
        let elsewhere =
            |c: &DeploymentClaims, space: &str| decide(c, Some("home2"), space, import, None, NOW);
        assert_eq!(elsewhere(&only_import, "t1"), Realm::Allow);
        assert_eq!(
            elsewhere(&only_import, crate::provision::SYSTEM_SPACE),
            Realm::Deny
        );
    }
}
