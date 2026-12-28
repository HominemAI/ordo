//! Tenant credentials, legacy and bucket routing, and the platform ops a
//! deployment registers.

use crate::settings_needed as needed;
use std::sync::Arc;

use super::config::{required, BlobRouting, BootRefusal, RuntimeConfig};

/// One line per named deployment owner, so the log says what the boot did.
pub(super) fn report_deployment_owners(
    done: Vec<(String, crate::provision::OwnerOutcome)>,
    home: &str,
) {
    use crate::provision::OwnerOutcome;
    for (principal, outcome) in done {
        match outcome {
            OwnerOutcome::Added => {
                println!("deployment owner {principal}: added to `{home}` as owner")
            }
            OwnerOutcome::AlreadyOwner => {}
            OwnerOutcome::Kept { role, status } => println!(
                "deployment owner {principal}: already holds a {status} `{role}` row in \
                 `{home}` and it was left alone"
            ),
            OwnerOutcome::Waiting(why) => {
                println!("deployment owner {principal}: not written yet, {why}")
            }
        }
    }
}

/// Which tenant credential provider the deployment configured:
/// `ORDO_TENANT_CREDENTIALS`.
///
/// **Two plans named this differently and only one shipped.**
/// `plan-space-routing.md` §9.1 R-C3 proposed `ORDO_DB_CREDENTIALS`;
/// `plan-tenant-storage.md` §3 B-K1 is the later refinement, arguing that
/// object storage takes the database's provider rather than one of its
/// own, and it renames the selector to `ORDO_TENANT_CREDENTIALS` along the
/// way. The later name is what this binary reads. `ORDO_DB_CREDENTIALS` is
/// not recognized and never was wired.
///
/// **Unset is not a refusal here** (ruled 2026-10-06: configuring nothing
/// must work). Every tenant database on the deployment's own cluster is
/// dialled under `$deployment`, which [`tenant_credentials`] answers with
/// the deployment's own password, so a provider is needed only for a
/// cluster dialled under a label of its own. A deployment that sets it must
/// get a fully working provider or a refusal, never a silent partial one;
/// a deployment that never sets it gets `None`, and every other label is
/// refused at its use, naming this setting.
pub fn credentials_from_env() -> Result<Option<Arc<ordo_exec::creds::Dir>>, BootRefusal> {
    let Ok(spec) = std::env::var("ORDO_TENANT_CREDENTIALS") else {
        return Ok(None);
    };
    let spec = spec.trim();
    if spec.is_empty() {
        return Ok(None);
    }
    let bad = |detail: String| BootRefusal::Invalid {
        var: "ORDO_TENANT_CREDENTIALS",
        detail,
    };
    match spec {
        "dir" => {
            let dir = required(
                needed::TENANT_CREDENTIALS_DIR,
                "the `dir` provider reads one mounted directory; there is no default \
                 mount point to fall back to",
            )?;
            let provider = ordo_exec::creds::Dir::open(std::path::Path::new(&dir)).map_err(bad)?;
            Ok(Some(Arc::new(provider)))
        }
        other => Err(bad(format!("`{other}` is not a provider (dir)"))),
    }
}

/// `ORDO_REPLICA_ID`'s default: eight random hex characters, drawn fresh
/// per process. For an identifier that must not repeat across replicas,
/// not a key — [`ordo_crypto::fill_random`]'s own posture.
pub(super) fn random_replica_id() -> String {
    let mut bytes = [0u8; 4];
    ordo_crypto::fill_random(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `ORDO_EXIT_BUNDLE_DIR`: unset is `None`; set must be an absolute path.
///
/// Absolute because a relative one resolves against whatever directory the
/// process was started in, and an export bundle holds a space's whole
/// contents: where it lands should not depend on how the binary was
/// launched. Whether the directory can be created is
/// checked at assembly, since that is I/O.
pub(super) fn exit_bundles_from_env() -> Result<Option<std::path::PathBuf>, BootRefusal> {
    let Ok(raw) = std::env::var("ORDO_EXIT_BUNDLE_DIR") else {
        return Ok(None);
    };
    let path = std::path::PathBuf::from(raw.trim());
    if raw.trim().is_empty() || !path.is_absolute() {
        return Err(BootRefusal::Invalid {
            var: "ORDO_EXIT_BUNDLE_DIR",
            detail: format!(
                "`{raw}` is not an absolute path; export bundles must land somewhere that \
                 does not depend on the directory the binary was started in"
            ),
        });
    }
    Ok(Some(path))
}

/// `ORDO_IMPORT_BUNDLE_DIR`: unset is `None`; set must be an absolute path.
///
/// Absolute for `exit_bundles_from_env`'s reason, and one more that is
/// sharper on this side: this directory is an **input**, so a relative path
/// would make which bytes a deployment imports depend on the directory the
/// binary was started in. Whether it exists is checked at assembly.
pub(super) fn import_bundles_from_env() -> Result<Option<std::path::PathBuf>, BootRefusal> {
    let Ok(raw) = std::env::var("ORDO_IMPORT_BUNDLE_DIR") else {
        return Ok(None);
    };
    let path = std::path::PathBuf::from(raw.trim());
    if raw.trim().is_empty() || !path.is_absolute() {
        return Err(BootRefusal::Invalid {
            var: "ORDO_IMPORT_BUNDLE_DIR",
            detail: format!(
                "`{raw}` is not an absolute path; which bundle a deployment imports must \
                 not depend on the directory the binary was started in"
            ),
        });
    }
    Ok(Some(path))
}

/// What a leftover `ORDO_PG_ROUTING` means at boot (ruled 2026-10-06).
///
/// Unset is the ordinary case. `attached` asked for what every deployment
/// now does, so it is a warning. Any other value, `single` above all,
/// asked for a deployment that serves tenants from one database, which no
/// longer exists, and it refuses: booting anyway would serve differently
/// from what the deployment owner wrote down.
pub fn legacy_routing(value: Option<&str>) -> Result<(), BootRefusal> {
    match value.map(str::trim) {
        None | Some("") => Ok(()),
        Some("attached") => {
            eprintln!(
                "  ORDO_PG_ROUTING is set and the setting is gone: every tenant has a \
                 database of its own, which is now the only behaviour. Remove the line"
            );
            Ok(())
        }
        Some(other) => Err(BootRefusal::Invalid {
            var: "ORDO_PG_ROUTING",
            detail: format!(
                "`{other}`: the setting is gone. Every tenant has a database of its own \
                 (ruled 2026-09-25 and 2026-10-06), so no deployment serves its tenants \
                 from one database. Remove the line; ORDO_PG_TENANT_HOST and its siblings \
                 choose the cluster tenants' databases go on"
            ),
        }),
    }
}

/// A default tenant cluster that names a credential label of its own needs
/// somewhere to read it from.
///
/// `ORDO_PG_TENANT_CREDENTIAL` unset means `$deployment`, which the server
/// answers with its own password, so the zero-configuration deployment
/// needs no credential provider. A label of the deployment owner's own
/// choosing is read from `ORDO_TENANT_CREDENTIALS`, and without one every
/// tenant creation would fail at its dial. Refused here instead, where the
/// fix is one line.
pub(super) fn default_tenant_credential_is_answerable(provider: bool) -> Result<(), BootRefusal> {
    let label = std::env::var("ORDO_PG_TENANT_CREDENTIAL").unwrap_or_default();
    let label = label.trim();
    if provider || label.is_empty() || label == ordo_exec::route::OWN_CREDENTIAL {
        return Ok(());
    }
    Err(BootRefusal::Invalid {
        var: "ORDO_PG_TENANT_CREDENTIAL",
        detail: format!(
            "names the label `{label}` and no credential provider is configured to answer \
             it: set ORDO_TENANT_CREDENTIALS=dir and ORDO_TENANT_CREDENTIALS_DIR, or leave \
             ORDO_PG_TENANT_CREDENTIAL unset to dial with the deployment's own password"
        ),
    })
}

/// The credential provider every tenant database is dialled with.
///
/// The label `$deployment` always answers, with the deployment's own
/// password (`own`), so a deployment that configured no credential
/// provider still gives every tenant a database on its own cluster. Any
/// other label is read from the credentials directory when there is one,
/// and refused naming `ORDO_TENANT_CREDENTIALS` when there is not.
pub fn tenant_credentials(
    dir: Option<Arc<ordo_exec::creds::Dir>>,
    own: Option<String>,
) -> Arc<dyn ordo_exec::route::DbCredentials> {
    let inner: Arc<dyn ordo_exec::route::DbCredentials> = match dir {
        Some(dir) => dir,
        None => Arc::new(ordo_exec::route::Unconfigured),
    };
    ordo_exec::route::WithOwnCredential::wrapping(inner, own)
}

/// The credential provider `BlobRouting::Attached` signs to buckets with.
///
/// [`tenant_credentials`]' twin, over the same
/// [`ordo_exec::creds::Dir`] and through the other of its two traits. One
/// provider answering both questions is §3 B-K1's whole point: two would
/// be two rotation procedures, two boot refusals and two label lists on
/// one node.
///
/// Fallible in type for that function's stated reason: an embedder who
/// hand-builds a `RuntimeConfig` gets the refusal rather than a resolver
/// that signs as nobody. It is unreachable with `None` from the ordinary
/// path, which `RuntimeConfig::from_env` already refused.
pub(super) fn bucket_credentials_for_routing(
    cfg: &RuntimeConfig,
) -> Result<Arc<dyn ordo_exec::creds::BucketCredentials>, BootRefusal> {
    match &cfg.credentials {
        Some(dir) => Ok(dir.clone()),
        None => Err(BootRefusal::Invalid {
            var: "ORDO_BLOB_ROUTING",
            detail: "`attached` needs a credential provider and this runtime was built \
                     without one"
                .into(),
        }),
    }
}

/// The platform ops this deployment registers, from what it has wired.
///
/// `PlatformOps` requires that an op with no state behind it is
/// **unregistered**, so the door answers for it as it does for any name
/// nobody registered, rather than registered and failing at call time.
///
/// - `std.space.callersOf`: always. Its state is the access engine, the
///   grant registry and the delegation registry, which every deployment has.
/// - the exit ops: when `ORDO_EXIT_BUNDLE_DIR` is set.
/// - the attestation ops: when the checkpoint signer is, which is the
///   attestation worker's own enabling condition.
/// - `std.space.attachBucket`: **when `ORDO_BLOB_ROUTING=attached` and
///   this deployment has both a store and a credential provider** (18p
///   U6). Three blockers closed in turn, and the order they closed in is
///   the argument for the condition:
///
///   1. No configuration for the credential material. Closed 2026-09-22 by
///      T3/U4's provider (`ordo_exec::creds::Dir`), which holds labels for
///      buckets as well as databases.
///   2. A blob tier that resolved every space to one `SingleStore` which
///      does not read attachments — and that blocker was the *disclosure*
///      rather than the plumbing. `attach` writes a custody event and
///      returns the sentence a consent page prints, which says the
///      tenant's objects live in the tenant's bucket. While every upload
///      resolved to the deployment's one store that sentence was false,
///      and a false custody disclosure is worse than an op a caller cannot
///      reach: one is a missing feature and the other is a promise the
///      platform is not keeping. U5's `AttachedStores` closed it.
///   3. The op itself: the refusals, the attach-time probe that proves the
///      credential signs, and the custody event. 18p U6.
///
///   So the condition is not "U6 shipped" but "this node honours an
///   attachment". On `single` every upload still resolves to the one
///   `ORDO_BLOB_STORE`, so registering the op there would put the
///   disclosure of (2) back. See [`buckets_wired`], which is where the
///   condition is written; the census says which part is missing on the
///   node it is printed on.
/// - `std.deployment.apply` (18l): always. Its state is the control pool
///   and the deployment's own space name, both of which every deployment
///   has by the time it is assembled — and a deployment that could not be
///   deployed to is the state 17t's readiness ruling says a platform must
///   not be in.
pub(super) fn platform_specs(
    exit: bool,
    imports: bool,
    attest: bool,
    buckets: bool,
) -> Vec<ordo_api::OpSpec> {
    use crate::{apply_op, attest_ops, bucket_ops, exit_ops, platform_ops};
    platform_ops::specs()
        .into_iter()
        .filter(|s| match s.name.as_str() {
            platform_ops::CALLERS_OF => true,
            // A person's own tenants (owner, 2026-09-29): wired by nothing
            // beyond the engine, so it is served wherever platform ops are.
            platform_ops::MY_TENANTS => true,
            apply_op::APPLY => true,
            // G1 to G3, wired with `APPLY`'s state.
            name if crate::deploy_ops::OPS.contains(&name) => true,
            // Between Ordo deployments (step G4), wired beside `APPLY`.
            name if crate::peer_ops::OPS.contains(&name) => true,
            // Staging clones (versions increment 12), wired with
            // `APPLY`'s state and the deployment's keys.
            name if crate::clones::OPS.contains(&name) => true,
            // Dev branches (versions increment 5), wired with `APPLY`'s
            // state, the tenant ops and reap.
            name if crate::branches::OPS.contains(&name) => true,
            // The signed rehearsal (12b), wired with the clone ops' state.
            name if crate::rehearsals::OPS.contains(&name) => true,
            // Maintenance windows, wired with the same state.
            name if crate::window_ops::OPS.contains(&name) => true,
            // Tenant builds (16), the same state.
            name if crate::tenant_builds::OPS.contains(&name) => true,
            // The tenant's own move off a revoked version, the same state.
            crate::revoked_moves::MOVE_SELF => true,
            crate::revoked_moves::VERSION_SELF => true,
            // 17aa piece 3 and 11-15: wired unconditionally in `assemble`
            // (`with_tenants`, `with_reap`), and until 2026-09-29 missing
            // here, so the binary answered 404 for both.
            crate::tenant_ops::CREATE | crate::reap_op::REAP => true,
            exit_ops::EXPORT | exit_ops::DELETE => exit,
            exit_ops::IMPORT => imports,
            name if attest_ops::OPS.contains(&name) => attest,
            bucket_ops::ATTACH_BUCKET | bucket_ops::DETACH_BUCKET => buckets,
            // E3: the membership commands are served wherever platform
            // ops are, and are wired unconditionally in `platform_ops_for`.
            name if crate::member_ops::OPS.contains(&name) => true,
            // 27aq: leaving a tenant, wired beside the membership commands.
            name if crate::release_ops::OPS.contains(&name) => true,
            // E4 and E5: admission policy, first-comer included.
            crate::admission::SET_ADMISSION | crate::admission::ADMISSION => true,
            // A tenant's own CORS origins. Always registered: off, they
            // answer with the setting that switches them on.
            name if crate::tenant_origins::OPS.contains(&name) => true,
            // A tenant's list of calling spaces let in, in the control
            // database every assembly has.
            name if crate::space_grantees::OPS.contains(&name) => true,
            // E6: the password give and the reset.
            name if crate::credential_ops::OPS.contains(&name) => true,
            // G2: sharing between tenants.
            name if crate::share_ops::OPS.contains(&name) => true,
            // L1 to L3: open share links.
            name if crate::share_links::OPS.contains(&name) => true,
            // 24e: tenant invitations.
            name if crate::invite_ops::OPS.contains(&name) => true,
            // P2: the self-serve provisioning setting.
            name if crate::self_serve::OPS.contains(&name) => true,
            // Observed op cost, read from the metrics registry every
            // assembly has.
            name if crate::observed_cost::OPS.contains(&name) => true,
            // G14: console keys. Always registered: with no sign-in they
            // answer with the setting that switches it on.
            name if crate::console_keys::OPS.contains(&name) => true,
            // API keys under a grant, in the control database every
            // assembly has.
            name if crate::grant_keys::OPS.contains(&name) => true,
            // Backend functions: the app secrets, in the control database
            // every assembly has.
            name if crate::secrets::OPS.contains(&name) => true,
            // Backend functions: the runs and their logs, in the control
            // database every assembly has.
            name if crate::fn_runs::OPS.contains(&name) => true,
            // Pruning, log cursors and routine runs, over the pools every
            // assembly has.
            name if crate::command_log_ops::OPS.contains(&name) => true,
            // G4: the list of tenants, read from the registry every
            // assembly has.
            name if crate::fleet::OPS.contains(&name) => true,
            // G8: the deployment's security record, in the control
            // database every assembly has.
            name if crate::security_record::OPS.contains(&name) => true,
            // G7: the deployment's settings, read from this process and
            // the control database every assembly has.
            name if crate::settings::OPS.contains(&name) => true,
            // G9: the quotas, in the control database every assembly has.
            name if crate::quotas::OPS.contains(&name) => true,
            // §7A: the guest sign-in setting.
            name if crate::auth::guest::OPS.contains(&name) => true,
            // How long sessions last, in three layers.
            name if crate::session_policy::OPS.contains(&name) => true,
            // The password slowdown, in three layers.
            name if crate::guess_limits::OPS.contains(&name) => true,
            // The touches tenants may choose, in the control database every
            // assembly has.
            name if crate::tenant_touches::OPS.contains(&name) => true,
            // Whether a person must have a verified email address.
            name if crate::contact_email::OPS.contains(&name) => true,
            // Recovery R5: the deployment owner's recovery and succession
            // ops. Registered wherever platform ops are, and refused with
            // a sentence where recovery is not configured, as E6's are.
            name if crate::identity_ops::OPS.contains(&name) => true,
            // 27ar: pausing a tenant, wired unconditionally beside reap.
            name if crate::pause::OPS.contains(&name) => true,
            // L1: a tenant's own sign-in providers. Always registered: off,
            // they answer with the setting that switches them on.
            name if crate::tenant_providers::OPS.contains(&name) => true,
            // 11-4b: the consent ceremony. Always registered: with no agent
            // named in `ORDO_DELEGATION_AGENTS` no request is accepted, so
            // there is nothing for the five ops to find.
            name if crate::consent::OPS.contains(&name) => true,
            // 27ah: a tenant's own profile and groups, wired beside the
            // membership commands.
            name if crate::profile_ops::OPS.contains(&name) => true,
            // G5: who is in a tenant and what they may do, read from the
            // membership state wired beside the profile ops.
            name if crate::people_ops::OPS.contains(&name) => true,
            _ => false,
        })
        .collect()
}

/// Does this configuration honour a bucket attachment?
///
/// The one place the condition is written, read by [`platform_specs`], by
/// [`census`] and by the wiring in [`assemble`], so the op cannot be
/// registered without its state or wired without being registered — which
/// is the invariant `PlatformOps` requires and the one a second spelling of
/// this condition would let drift.
///
/// All three parts are load-bearing: `attached` because on `single` an
/// attachment is recorded and never honoured; a store because
/// `AttachedStores` resolves a space with no row to the deployment's own
/// and there has to be one; a credential provider because an attachment
/// names a label and a node holding none can sign for nothing.
pub(super) fn buckets_wired(cfg: &RuntimeConfig) -> bool {
    matches!(cfg.blob_routing, BlobRouting::Attached)
        && cfg.blob.is_some()
        && cfg.credentials.is_some()
}

#[cfg(test)]
mod registration {
    use super::*;

    /// **`std.space.attachBucket` is registered only where an attachment is
    /// honoured** (18p U6).
    ///
    /// A unit test on the filter rather than only a boot test, because the
    /// boot test can drive one configuration per process and the property is
    /// about the gate: the op appears when the gate is true and not when it
    /// is false, and every other op in the same `filter` is unaffected
    /// either way.
    ///
    /// What a regression looks like: the op registered on a `single`
    /// deployment, where every upload still resolves to the one
    /// `ORDO_BLOB_STORE`. The door would accept an attachment, record a
    /// custody change, print the consent sentence saying the objects live in
    /// the tenant's bucket, and put every byte in the platform's — worse
    /// than the op being absent, because a false custody disclosure is a
    /// promise rather than a missing feature.
    /// `std.space.import` is registered exactly when a bundle has somewhere
    /// to be staged, and its gate is its own.
    ///
    /// The `PlatformOps` invariant is that a registered op has state behind
    /// it. An import registered on a deployment with no staging root would
    /// answer `internal` to an owner who had done nothing wrong, and it would
    /// answer it after the door had already told the caller the op exists.
    ///
    /// The second half of the assertion is that the gate is **separate** from
    /// the exit ops'. A deployment can legitimately serve one and not the
    /// other: letting a tenant leave is a promise, and letting anyone stage
    /// bytes on the deployment's disk is an operator's decision.
    #[test]
    fn the_import_op_is_registered_only_where_a_bundle_can_be_staged() {
        let names = |imports| -> Vec<String> {
            platform_specs(true, imports, true, true)
                .into_iter()
                .map(|s| s.name)
                .collect()
        };
        let on = names(true);
        let off = names(false);
        assert!(on.iter().any(|n| n == crate::exit_ops::IMPORT));
        assert!(!off.iter().any(|n| n == crate::exit_ops::IMPORT));
        assert_eq!(on.len(), off.len() + 1, "the gate is this op's alone");
        // The exit ops are gated on their own directory and must be present
        // either way, which is what "separate gate" means.
        for other in [crate::exit_ops::EXPORT, crate::exit_ops::DELETE] {
            assert!(off.iter().any(|n| n == other), "{other}");
        }
    }

    #[test]
    fn the_attach_bucket_op_is_registered_only_where_an_attachment_is_honoured() {
        let names = |buckets| -> Vec<String> {
            platform_specs(true, true, true, buckets)
                .into_iter()
                .map(|s| s.name)
                .collect()
        };
        let on = names(true);
        let off = names(false);
        for op in [
            crate::bucket_ops::ATTACH_BUCKET,
            crate::bucket_ops::DETACH_BUCKET,
        ] {
            assert!(on.iter().any(|n| n == op), "{op}");
            assert!(!off.iter().any(|n| n == op), "{op}");
        }
        // And nothing else moved with them: the gate is the attach and the
        // detach's alone, and the two go together.
        assert_eq!(on.len(), off.len() + 2);
        for other in [
            crate::platform_ops::CALLERS_OF,
            crate::apply_op::APPLY,
            crate::exit_ops::EXPORT,
            crate::exit_ops::IMPORT,
            crate::exit_ops::DELETE,
            crate::attest_ops::ATTEST_TO,
            crate::attest_ops::CHAIN_PROOF,
        ] {
            assert!(off.iter().any(|n| n == other), "{other}");
        }
    }

    /// Enrolment E3 to E5: every membership and admission op the platform
    /// defines is registered on a deployment, whatever else is switched off.
    /// `platform_specs` is a filter that answers `false` for a name it does
    /// not know, so an op added to `platform_ops::specs` and not named here
    /// exists in the code and is a 404 on the binary.
    /// Every op `platform_ops::specs` defines is served when every feature is
    /// on. `platform_specs` answers `false` for a name it does not know, so
    /// without this an op can be defined, wired and tested through a harness
    /// that registers `specs()` directly, and still be a 404 on the binary.
    /// That happened to `std.space.create` and `std.space.reap`.
    #[test]
    fn every_platform_op_is_served_when_every_feature_is_on() {
        let served: Vec<String> = platform_specs(true, true, true, true)
            .into_iter()
            .map(|s| s.name)
            .collect();
        for spec in crate::platform_ops::specs() {
            assert!(
                served.contains(&spec.name),
                "{} is defined and not served",
                spec.name
            );
        }
    }

    #[test]
    fn the_membership_and_admission_ops_are_registered_whatever_is_switched_off() {
        let served: Vec<String> = platform_specs(false, false, false, false)
            .into_iter()
            .map(|s| s.name)
            .collect();
        let wanted = crate::member_ops::OPS
            .iter()
            .copied()
            .chain(crate::identity_ops::OPS)
            .chain(crate::profile_ops::OPS)
            .chain(crate::people_ops::OPS)
            .chain([crate::admission::SET_ADMISSION, crate::admission::ADMISSION]);
        for op in wanted {
            assert!(served.iter().any(|n| n == op), "{op} is not registered");
        }
    }
}
