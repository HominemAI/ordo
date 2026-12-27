//! Which names belong to the platform, told from the op-name constants
//! alone. A leaf: it names only other leaves and lower crates, so a feature
//! may ask "is this a platform op?" without reaching the catalogue
//! ([`super::specs`]) that names every feature.

/// The name prefixes the platform keeps for itself.
pub const RESERVED_PREFIXES: [&str; 3] = ["std.space.", "std.person.", "std.deployment."];

/// Every platform op whose name is outside [`RESERVED_PREFIXES`]. A test
/// holds this list equal to the catalogue's names outside those prefixes.
pub const UNPREFIXED: [&str; 18] = [
    crate::consent::REVIEW,
    crate::consent::APPROVE,
    crate::consent::DECLINE,
    crate::consent::MINE,
    crate::consent::REVOKE,
    ordo_signin::recovery_ops::RECOVER,
    ordo_signin::recovery_ops::RECOVERY_TICKET,
    ordo_signin::recovery_ops::CANCEL_RECOVERY,
    ordo_signin::recovery_ops::APPROVE_RECOVERY,
    ordo_signin::recovery_ops::RESOLVE_OBJECTION,
    ordo_signin::recovery_ops::OPEN_CASES,
    ordo_signin::recovery_ops::CLOSE_CONTEST,
    ordo_peer::peer_uses::GRANT,
    ordo_peer::peer_uses::RECORD_USE,
    ordo_peer::peer_uses::REGISTER_KEY,
    ordo_peer::peer_uses::ROTATE_KEY,
    ordo_peer::peer_uses::KEY_STATUS,
    ordo_peer::peer_uses::SET_GRANTEE,
];

/// Is `op` under a reserved prefix, or one of the platform ops outside
/// them? For every name this answers as "a reserved prefix, or a name in
/// [`super::specs`]".
pub fn reserved_or_platform(op: &str) -> bool {
    RESERVED_PREFIXES.iter().any(|p| op.starts_with(p)) || UNPREFIXED.contains(&op)
}

/// Does `op` act on the deployment itself, not on the app? These are what a
/// deployment owner uses before there is a program (applying one is among
/// them), so a deployment with none still answers them.
pub fn acts_on_the_deployment(op: &str) -> bool {
    ["std.deployment.", "std.identity."]
        .iter()
        .any(|family| op.starts_with(family))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn unprefixed_is_the_catalogue_outside_the_prefixes() {
        let catalogue: BTreeSet<String> = super::super::specs()
            .into_iter()
            .map(|s| s.name)
            .filter(|n| !RESERVED_PREFIXES.iter().any(|p| n.starts_with(p)))
            .collect();
        let listed: BTreeSet<String> = UNPREFIXED.iter().map(|n| n.to_string()).collect();
        assert_eq!(listed, catalogue);
    }
}
