//! A provider's two-step claim (`plan-auth-federated.md` §8.2): where a
//! tenant's acceptance counts, and the acceptance the deployment installed.
//! A leaf: the admission ops read it without reaching the presence policy.

use std::sync::OnceLock;

/// The acts on the deployment itself. A tenant's acceptance of a provider's
/// two-step claim never reaches them, in whatever space they are called;
/// only the app developer's `on` does. Every op in the deployment's own
/// space is one as well.
pub const DEPLOYMENT_ACTS: &[&str] = &[
    "std.deployment.*",
    "std.space.create",
    "std.space.delete",
    "std.space.reap",
];

/// The acceptance every engine is built with, from the OIDC connections'
/// settings. A connection not configured is `off`.
pub fn acceptance<'a>(
    connections: impl IntoIterator<Item = &'a ordo_identity::oidc::OidcConnection>,
    deployment_space: &str,
) -> ordo_identity::UpstreamAcceptance {
    let connections: Vec<&ordo_identity::oidc::OidcConnection> = connections.into_iter().collect();
    // One deployment-wide window (`ORDO_AUTH_UPSTREAM_PRESENCE_SECS`), read
    // into every connection's rule. The shortest wins if they ever differ.
    let max_age_secs = connections
        .iter()
        .map(|c| c.presence.max_age_secs)
        .min()
        .unwrap_or(ordo_identity::upstream::DEFAULT_MAX_AGE_SECS);
    let mut a = ordo_identity::UpstreamAcceptance::new()
        .with_deployment_space(ordo_identity::SpaceId(deployment_space.to_string()))
        .with_deployment_ops(DEPLOYMENT_ACTS)
        .with_max_age(max_age_secs);
    for c in &connections {
        a = a.with_connection(&c.name, c.presence.mode);
    }
    a
}

static UPSTREAM: OnceLock<std::sync::Arc<ordo_identity::UpstreamAcceptance>> = OnceLock::new();

/// Install the deployment's acceptance. Once, by `assemble`, before any
/// engine is built, for the reason [`super::install`] gives.
pub fn install_upstream(acceptance: std::sync::Arc<ordo_identity::UpstreamAcceptance>) {
    let _ = UPSTREAM.set(acceptance);
}

/// The acceptance engines are built with. `None`, the default, is no
/// provider's claim counting anywhere.
pub fn upstream() -> Option<std::sync::Arc<ordo_identity::UpstreamAcceptance>> {
    UPSTREAM.get().cloned()
}
