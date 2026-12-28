//! Who may call a platform op: owner-only, default roles, manager reach, and the name test.

use super::families::{declared, Who};
use super::person_scoped;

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
/// A declared family says so on each op's row ([`super::families`]); the
/// list below is the families not declared there.
pub fn owner_only(name: &str) -> bool {
    if let Some((_, op)) = declared(name) {
        return op.who != Who::Manager;
    }
    name == crate::exit_ops::EXPORT
        || name == crate::exit_ops::IMPORT
        || name == crate::exit_ops::DELETE
        // Nominating where a space's history is published is a custody
        // decision of the same class as export: it names a third party who
        // will hold signed statements about this chain forever. The owner's.
        //
        // `std.space.chainProof` is deliberately **absent** from this list.
        // The artifact it produces is positions, 32-byte digests and
        // signatures -- no rows, no images, no actors, no correlation ids --
        // so it discloses strictly less than `callersOf`, which names
        // principals by id. Refusing it to the manager would mean the role
        // that administers a space cannot check whether its history is
        // intact, which is `callersOf`'s own argument for a manager floor.
        || name == crate::attest_ops::ATTEST_TO
        // Reading the destination back, and the deliveries to it that gave
        // up, are the owner's who set it (owner ruling 2026-10-05).
        || name == crate::attest_ops::ATTESTATION
        || name == crate::attest_ops::ATTESTATION_DEAD_LETTERS
        // Attaching a bucket decides where a space's files live and who
        // can read them — which decides what leaving the platform means.
        // A manager administers who may do what; this is not that.
        || name == crate::bucket_ops::ATTACH_BUCKET
        // Detaching is the same decision run back (owner, 2026-10-05).
        || name == crate::bucket_ops::DETACH_BUCKET
        // 18l. Owner, and then narrower still: `DeploymentOps::apply` refuses
        // unless the bound space is the platform's own, because this list
        // decides a ROLE and the question here is also WHOSE deployment.
        // A manager administers who may do what inside a space; replacing
        // the program every space runs is not that.
        || name == crate::apply_op::APPLY
        // G1 to G3: the program's history, its rollback and its preview
        // are the deployment's, on `APPLY`'s terms.
        || crate::deploy_ops::OPS.contains(&name)
        // Between Ordo deployments (`plan-federation-grants.md` §4): the
        // deployment's, on `APPLY`'s terms. Another deployment reaches the
        // two it calls only through the door for other deployments
        // (`crate::peer_door`), as itself, never through a role.
        || crate::peer_ops::OPS.contains(&name)
        // Staging clones (`plan-versions.md` §3.4): the deployment's, on
        // `APPLY`'s terms. A clone discloses a tenant, masked.
        || crate::clones::OPS.contains(&name)
        // Dev branches (`plan-versions.md` §3.3): the deployment's, on
        // `APPLY`'s terms. Deleting one drops its tenant's database.
        || crate::branches::OPS.contains(&name)
        // The signed rehearsal (§3.2, 12b): the deployment's, on `APPLY`'s
        // terms. A `clone.readers` person may also rehearse (Q12): the
        // door lets them, not a role.
        || crate::rehearsals::OPS.contains(&name)
        // Maintenance windows (owner, 2026-11-04): the app developer's
        // contract with each tenant, set by the deployment owner on
        // `APPLY`'s terms. A tenant has no say in them through Ordo.
        || crate::window_ops::OPS.contains(&name)
        // Tenant builds (versions increment 16): the deployment's, on
        // `APPLY`'s terms.
        || crate::tenant_builds::OPS.contains(&name)
        // 17aa. Owner, and then narrower still for `APPLY`'s exact reason:
        // `TenantOps::create` refuses unless the bound space is the
        // platform's own. Creating the next tenant decides who the
        // deployment serves and who pays for it, which is not the
        // administration of a space that already exists.
        || name == crate::tenant_ops::CREATE
        || name == crate::reap_op::REAP
        // E3. Who is in a space, and at what level, is the owner's to
        // decide. See `crate::member_ops` for why a manager may not.
        || crate::member_ops::OPS.contains(&name)
        // G14. Which consoles may sign in as the deployment owner is the
        // owner's, and the ops answer only in the deployment's own space.
        || crate::console_keys::OPS.contains(&name)
        // 27ar. Pausing a tenant is a deployment operation (owner,
        // 2026-10-05), and the two answer only in its own space.
        || crate::pause::deployment_scoped(name)
        // L1 (owner, 2026-10-09). A tenant's own sign-in providers are its
        // owner's to add, change, retire and read.
        || crate::tenant_providers::OPS.contains(&name)
}

/// The roles that reach a platform op when nothing else names it: no access
/// template entry, no pause policy and no tenant setter rule. Every member
/// for leaving and the consent ceremony, the owner alone for
/// [`owner_only`] ops a manager cannot reach, and manager and owner for the
/// rest. The engine's registration loop and `ordo ops` both read it, so the
/// roles the CLI prints are the roles the door grants by default.
pub fn default_roles(name: &str) -> &'static [ordo_identity::principal::Role] {
    use ordo_identity::principal::Role;
    if person_scoped(name)
        || crate::release_ops::any_member(name)
        || crate::consent::any_member(name)
    {
        &[Role::Viewer, Role::Editor, Role::Manager, Role::Owner]
    } else if owner_only(name) && !manager_reachable(name) {
        &[Role::Owner]
    } else {
        &[Role::Manager, Role::Owner]
    }
}

/// Ops a tenant's **manager** may reach at the door besides its owners,
/// where the app developer and the tenant allow it: a tenant's recovery of a
/// member, the approval of one, and an objection to a case
/// ([`Who::OwnerOrAllowedManager`]).
pub fn manager_reachable(name: &str) -> bool {
    declared(name).is_some_and(|(_, op)| op.who == Who::OwnerOrAllowedManager)
}

pub use super::all_names::is_platform_op;
