//! Who may call a platform op: owner-only, default roles, manager reach, and the name test.

use super::families::{declared, Who};

/// Which platform ops are **owner-only**.
///
/// The policy lives beside the ops rather than in the registration loop,
/// because a role list assembled where the engine is built is a role list
/// that gets loosened by whoever is editing the engine. `callersOf` is
/// manager-and-owner (an audit surface its own administrator cannot read
/// pushes deployments to hand out owner); the exit ops are the owner's
/// alone, because ending a space and disclosing all of it are not
/// administration.
///
/// Each op's row says who may call it ([`super::families`]).
pub fn owner_only(name: &str) -> bool {
    declared(name).is_some_and(|(_, op)| matches!(op.who, Who::Owner | Who::OwnerOrAllowedManager))
}

/// The roles that reach a platform op when nothing else names it: no access
/// template entry, no pause policy and no tenant setter rule. Every member
/// for leaving and the consent ceremony, the owner alone for
/// [`owner_only`] ops a manager cannot reach, and manager and owner for the
/// rest. The engine's registration loop and `ordo ops` both read it, so the
/// roles the CLI prints are the roles the door grants by default.
pub fn default_roles(name: &str) -> &'static [ordo_identity::principal::Role] {
    use ordo_identity::principal::Role;
    match declared(name).map(|(_, op)| op.who) {
        Some(Who::AnyMember) => &[Role::Viewer, Role::Editor, Role::Manager, Role::Owner],
        Some(Who::Owner) => &[Role::Owner],
        // The door never asks this of a `Granted` op: its setting answers
        // first, with nobody by default. What stands here is what
        // `ordo ops` prints for one.
        Some(Who::OwnerOrAllowedManager | Who::Manager | Who::Granted) | None => {
            &[Role::Manager, Role::Owner]
        }
    }
}

/// Ops a tenant's **manager** may reach at the door besides its owners,
/// where the app developer and the tenant allow it: a tenant's recovery of a
/// member, the approval of one, and an objection to a case
/// ([`Who::OwnerOrAllowedManager`]).
pub fn manager_reachable(name: &str) -> bool {
    declared(name).is_some_and(|(_, op)| op.who == Who::OwnerOrAllowedManager)
}
