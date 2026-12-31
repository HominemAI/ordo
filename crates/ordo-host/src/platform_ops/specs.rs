//! The served list of platform `OpSpec`s: `specs()` joins each family's own
//! `specs()`, in order. `callersOf` and `std.person.tenants` are written here.

use ordo_api::{
    FieldSpec, NotSyncable, OpCost, OpKind, OpSpec, ParamSpec, ParamTy, RefineTier, Syncability,
};

use super::families::Family;
use super::{CALLERS_OF, MY_TENANTS};
use crate::deployment_ops::PLATFORM_VERSION;

/// The platform ops this build serves.
///
/// A function rather than a constant so the specs are owned values the
/// registry can take, and so adding the rest of `std.space.*` is one entry
/// here rather than a change of shape.
pub fn specs() -> Vec<OpSpec> {
    of_family(Family::CallersOf)
        .into_iter()
        .chain(of_family(Family::Exit))
        .chain(of_family(Family::Attest))
        .chain(of_family(Family::Bucket))
        .chain(of_family(Family::Apply))
        .chain(of_family(Family::Reap))
        .chain(of_family(Family::TenantCreate))
        .chain(of_family(Family::Members))
        .chain(of_family(Family::Leave))
        .chain(of_family(Family::OwnTenants))
        .chain(crate::pause::specs())
        .chain(of_family(Family::TenantProviders))
        .chain(of_family(Family::Consent))
        .chain(of_family(Family::Profiles))
        .chain(crate::deploy_ops::specs())
        .chain(of_family(Family::Peers))
        .chain(of_family(Family::Clones))
        .chain(of_family(Family::Branches))
        .chain(of_family(Family::Rehearsals))
        .chain(of_family(Family::Windows))
        .chain(of_family(Family::TenantBuilds))
        .chain(crate::revoked_moves::specs())
        .chain(of_family(Family::People))
        .chain(
            Family::ALL
                .into_iter()
                .filter(|f| !PLACED.contains(f))
                .flat_map(of_family),
        )
        .collect()
}

/// The families [`specs`] lists by name, at the place their specs hold in
/// the served order (`specs.snapshot`), between families not declared yet.
const PLACED: [Family; 20] = [
    Family::CallersOf,
    Family::Exit,
    Family::Attest,
    Family::Bucket,
    Family::Leave,
    Family::OwnTenants,
    Family::Consent,
    Family::Apply,
    Family::Reap,
    Family::TenantCreate,
    Family::Members,
    Family::TenantProviders,
    Family::Profiles,
    Family::Peers,
    Family::Clones,
    Family::Branches,
    Family::Rehearsals,
    Family::Windows,
    Family::TenantBuilds,
    Family::People,
];

/// The specs of one declared family ([`super::families`]).
pub(super) fn of_family(family: Family) -> Vec<OpSpec> {
    match family {
        Family::CallersOf => callers_of_specs(),
        Family::Exit => crate::exit_ops::specs(),
        Family::Attest => crate::attest_ops::specs(),
        Family::Bucket => crate::bucket_ops::specs(),
        Family::Leave => crate::release_ops::specs(),
        Family::OwnTenants => own_tenants_specs(),
        Family::Consent => crate::consent::specs(),
        Family::Admission => crate::admission_ops::specs(),
        Family::Origins => crate::tenant_origins::specs(),
        Family::Grantees => crate::space_grantees::specs(),
        Family::Credentials => crate::credential_ops::specs(),
        Family::Identity => crate::identity_ops::specs(),
        Family::Shares => crate::share_ops::specs(),
        Family::Invites => crate::invite_ops::specs(),
        Family::SelfServe => crate::self_serve_ops::specs(),
        Family::Guest => crate::auth::guest::specs(),
        Family::SessionPolicy => crate::session_policy::specs(),
        Family::GuessLimits => crate::guess_limits::specs(),
        Family::Touches => crate::tenant_touches::specs(),
        Family::EmailPolicy => crate::contact_email::specs(),
        Family::ShareLinks => crate::share_links::specs(),
        Family::ObservedCost => crate::observed_cost::specs(),
        Family::GrantKeys => crate::grant_keys::specs(),
        Family::Secrets => crate::secrets::specs(),
        Family::FnRuns => crate::fn_runs::specs(),
        Family::CommandLog => crate::command_log_ops::specs(),
        Family::TenantList => crate::fleet::specs(),
        Family::Settings => crate::settings::specs(),
        Family::Quotas => crate::quotas::specs(),
        Family::SecurityRecord => crate::security_record::specs(),
        Family::Apply => crate::apply_op::specs(),
        Family::Clones => crate::clones::specs(),
        Family::Branches => crate::branches::specs(),
        Family::Reap => crate::reap_op::specs(),
        Family::TenantCreate => crate::tenant_ops::specs(),
        Family::Members => crate::member_ops::specs(),
        Family::TenantProviders => crate::tenant_providers::specs(),
        Family::Profiles => crate::profile_ops::specs(),
        Family::People => crate::people_ops::specs(),
        Family::Peers => crate::peer_ops::specs(),
        Family::Rehearsals => crate::rehearsals::specs(),
        Family::Windows => crate::window_ops::specs(),
        Family::TenantBuilds => crate::tenant_builds::specs(),
    }
}

/// `std.space.callersOf`: one read.
fn callers_of_specs() -> Vec<OpSpec> {
    vec![OpSpec {
        name: CALLERS_OF.to_string(),
        version_hash: PLATFORM_VERSION.to_string(),
        kind: OpKind::Read,
        params: vec![ParamSpec {
            name: "op".to_string(),
            ty: ParamTy::Text { max_len: Some(256) },
            required: true,
            bounds: None,
        }],
        output_fields: vec![
            FieldSpec::new("principal"),
            FieldSpec::new("via"),
            FieldSpec::new("detail"),
        ],
        // A live subscription would have to invalidate on membership,
        // profile and grant writes — three sources, one of which
        // (`$capabilitygrant`) is not a domain table and publishes no
        // staleness signal. DL §5's "named ⇒ subscribable" is about
        // *compiled* reads over entities; this is neither, and claiming
        // live-capability the invalidation path cannot honour would make a
        // subscriber believe a stale answer was current.
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(NotSyncable::NoAnchor),
        requires_idempotency_key: false,
        public: Default::default(),
        // No refinement surface. `$refine` is validated against
        // `output_fields`, and a condition over `principal` would be a
        // filtered enumeration — the shape every oracle in the security
        // review takes.
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        // The honest registration for an op no planner classified. It is
        // read from the access engine's in-memory state plus one indexed
        // registry lookup keyed on `(space, op)`, which is bounded by the
        // space's membership — not by anything a caller supplies. `Sql` is
        // the class; `refine_candidate_bounded: false` is what refuses a
        // refinement outright rather than serving one on a fact nobody
        // established.
        cost: OpCost::default(),
    }]
}

/// `std.person.tenants`: one read, no parameter.
fn own_tenants_specs() -> Vec<OpSpec> {
    vec![OpSpec {
        name: MY_TENANTS.to_string(),
        version_hash: PLATFORM_VERSION.to_string(),
        kind: OpKind::Read,
        params: Vec::new(),
        output_fields: vec![
            FieldSpec::new("space"),
            FieldSpec::new("name"),
            FieldSpec::new("role"),
            FieldSpec::new("status"),
        ],
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(NotSyncable::NoAnchor),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    }]
}

#[cfg(test)]
mod snapshot_tests {
    use sha2::{Digest, Sha256};

    /// The whole served list, in order: one line per op with its name, kind,
    /// parameter names and a hash of every field of the spec. A changed line
    /// is a changed platform surface; copy the printed list into the fixture
    /// when the change is meant.
    #[test]
    fn specs_match_the_snapshot() {
        let got: String = super::specs()
            .iter()
            .map(|s| {
                let params: Vec<&str> = s.params.iter().map(|p| p.name.as_str()).collect();
                let hash: String = Sha256::digest(format!("{s:?}").as_bytes())
                    .iter()
                    .take(8)
                    .map(|b| format!("{b:02x}"))
                    .collect();
                format!("{} {:?} ({}) {hash}\n", s.name, s.kind, params.join(","))
            })
            .collect();
        assert!(
            got == include_str!("specs.snapshot"),
            "specs() changed; it is now:\n{got}"
        );
    }
}
