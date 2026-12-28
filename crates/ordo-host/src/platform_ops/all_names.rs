//! The name of every platform op, read from the op-name constants rather
//! than from the catalogue ([`super::specs`]), which builds each op's whole
//! spec and so names every feature. A test holds the two equal.

/// Every platform op name, grouped by the module that defines them.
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
    &[crate::admission::SET_ADMISSION, crate::admission::ADMISSION],
    &crate::tenant_origins::OPS,
    &crate::space_grantees::OPS,
    &crate::credential_ops::OPS,
    &crate::identity_ops::OPS,
    &crate::share_ops::OPS,
    &crate::invite_ops::OPS,
    &crate::self_serve::OPS,
    &crate::auth::guest::OPS,
    &crate::session_policy::OPS,
    &crate::guess_limits::OPS,
    &crate::tenant_touches::OPS,
    &crate::contact_email::OPS,
    &[
        crate::share_links::SHARE_LINK,
        crate::share_links::REVOKE_LINK,
        crate::share_links::LINKS,
        crate::share_links::SET_LINK_LIFETIME,
        crate::share_links::SET_LINK_PASSWORD,
        crate::share_links::SET_LINK_MAX_OPENS,
        crate::share_links::SET_PASSWORD_LIMITS,
        crate::share_links::SET_APP_PASSWORD_LIMITS,
    ],
    &crate::pause::OPS,
    &crate::tenant_providers::OPS,
    &crate::consent::OPS,
    &crate::profile_ops::OPS,
    &crate::observed_cost::OPS,
    &crate::console_keys::OPS,
    &crate::grant_keys::OPS,
    &crate::secrets::OPS,
    &crate::fn_runs::OPS,
    &crate::command_log_ops::OPS,
    &crate::deploy_ops::OPS,
    &crate::peer_ops::OPS,
    &crate::clones::OPS,
    &crate::branches::OPS,
    &crate::rehearsals::OPS,
    &crate::window_ops::OPS,
    &crate::tenant_builds::OPS,
    &crate::revoked_moves::OPS,
    &crate::fleet::OPS,
    &crate::settings::OPS,
    &crate::quotas::OPS,
    &crate::people_ops::OPS,
    &crate::security_record::OPS,
];

/// Is `name` one of this build's platform ops? The same answer as asking
/// whether [`super::specs`] has an op of that name.
pub fn is_platform_op(name: &str) -> bool {
    GROUPS.iter().any(|group| group.contains(&name))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    #[test]
    fn the_names_are_the_catalogue() {
        let catalogue: BTreeSet<String> =
            super::super::specs().into_iter().map(|s| s.name).collect();
        let listed: BTreeSet<String> = super::GROUPS
            .iter()
            .flat_map(|g| g.iter().map(|n| n.to_string()))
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
