//! The door's reader of roles for recovery: wiring, so the recovery hold
//! (`crate::recovery_hold`) does not name the door. Reached at its old paths,
//! `crate::recovery_hold::roles_from` and `crate::recovery::roles_from`.

use std::sync::Arc;

/// [`RolesOf`](crate::recovery::RolesOf) read from the door's engine: each tenant a person is an
/// active member of, with the role held there.
pub fn roles_from(door: Arc<crate::runtime::SwappableAccess>) -> crate::recovery::RolesOf {
    Box::new(move |person| {
        door.current()
            .engine
            .spaces_of(&ordo_identity::PrincipalId(person.to_string()))
            .into_iter()
            .filter(|(_, _, status)| *status == ordo_identity::MembershipStatus::Active)
            .filter_map(|(space, role, _)| role.map(|r| (space.0, r.as_str().to_string())))
            .collect()
    })
}
