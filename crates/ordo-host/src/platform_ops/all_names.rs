//! The name of every platform op, read from the op-name constants rather
//! than from the catalogue ([`super::specs`]), which builds each op's whole
//! spec and so names every feature. A test holds the two equal.

/// The platform op names no [`super::families`] row declares yet, grouped by
/// the module that defines them.
const GROUPS: &[&[&str]] = &[
    &[super::kit::CALLERS_OF, super::kit::MY_TENANTS],
    &[
        crate::exit_ops::EXPORT,
        crate::exit_ops::IMPORT,
        crate::exit_ops::DELETE,
    ],
    &crate::attest_ops::OPS,
    &[
        crate::bucket_ops::ATTACH_BUCKET,
        crate::bucket_ops::DETACH_BUCKET,
    ],
    &[crate::apply_op::APPLY],
    &[crate::reap_op::REAP],
    &[crate::tenant_ops::CREATE],
    &crate::member_ops::OPS,
    &crate::release_ops::OPS,
    &crate::pause::OPS,
    &crate::tenant_providers::OPS,
    &crate::consent::OPS,
    &crate::profile_ops::OPS,
    &crate::console_keys::OPS,
    &crate::deploy_ops::OPS,
    &crate::peer_ops::OPS,
    &crate::clones::OPS,
    &crate::branches::OPS,
    &crate::rehearsals::OPS,
    &crate::window_ops::OPS,
    &crate::tenant_builds::OPS,
    &crate::revoked_moves::OPS,
    &crate::people_ops::OPS,
];

/// Is `name` one of this build's platform ops? The same answer as asking
/// whether [`super::specs`] has an op of that name.
pub fn is_platform_op(name: &str) -> bool {
    super::families::declared(name).is_some() || named_by_hand(name)
}

/// Is `name` in [`GROUPS`]?
pub(super) fn named_by_hand(name: &str) -> bool {
    GROUPS.iter().any(|group| group.contains(&name))
}

#[cfg(test)]
mod tests {
    use super::super::families::Family;
    use std::collections::BTreeSet;

    #[test]
    fn the_names_are_the_catalogue() {
        let catalogue: BTreeSet<String> =
            super::super::specs().into_iter().map(|s| s.name).collect();
        let listed: BTreeSet<String> = super::GROUPS
            .iter()
            .flat_map(|g| g.iter().map(|n| n.to_string()))
            .chain(
                Family::ALL
                    .iter()
                    .flat_map(|f| f.ops().iter().map(|d| d.name.to_string())),
            )
            .collect();
        assert_eq!(
            listed.difference(&catalogue).collect::<Vec<_>>(),
            Vec::<&String>::new(),
            "listed but not in the catalogue"
        );
        assert_eq!(
            catalogue.difference(&listed).collect::<Vec<_>>(),
            Vec::<&String>::new(),
            "in the catalogue but not listed"
        );
    }
}
